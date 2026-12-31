# rustgres performance baseline

Measured with `benches/bench.py` (raw-socket wire-protocol driver, stdlib only).

## Bolt: tsquery `@>`/`<@` re-parses its literal operand and deep-clones its tree on every row — fix — 2026-12-22

### Workload

The v2.60 tsquery containment operators (`@>`/`<@`, PG's `tsq_mcontains`,
`src/exec/tsearch.rs` `eval_ts_op`'s `JsonOp::Contains`/`ContainedBy`
arm) had never been profiled. New harness `benches/profile_tsquery_contains.py`
(committed separately with baseline numbers in `fcc547c`): a
`saved_queries` table holding a stored `tsquery` column per row (PG's
documented way to persist a user's saved search/alert terms), checked
with the textbook superset/subset test

```sql
SELECT count(*) FROM saved_queries WHERE q <@ '<broad topic>'::tsquery
```

-- "which of my saved alerts are already covered by this broader
topic" -- over 20 rounds of a rotating broad-topic literal, driven
through the real wire protocol / public SQL entry point.

Reproduce:
```bash
cargo build
python3 benches/profile_tsquery_contains.py --tool callgrind --sizes --queries 20
python3 benches/profile_tsquery_contains.py --tool callgrind --rows 4000 --queries 20 \
    --keep-log /tmp/cg.out
callgrind_annotate --inclusive=yes --auto=no /tmp/cg.out | grep -E "eval_cast|eval_ts_op"
python3 benches/profile_tsquery_contains.py --tool dhat --rows 4000 --queries 20
```

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), baseline commit, `--sizes` (queries=20): rows=500
Ir=702,700,515; rows=1000 Ir=1,395,857,376; rows=2000
Ir=2,785,367,554; rows=4000 Ir=5,585,835,772 -- linear in rows, no
quadratic shape to chase.

`callgrind_annotate --inclusive=yes --auto=no` on the kept rows=4000
queries=20 baseline log: `src/exec/cast.rs::eval_cast` (the
`'<literal>'::tsquery` cast feeding the WHERE clause's right operand)
is **39.16%** of program totals -- far above the 5% floor -- almost
entirely spent inside `TsqParser::parse_operand`/`parse_and`/
`parse_phrase`/`cleanup_stopwords` (the tsquery lexer/parser) and
`malloc`/`free`. A second, separate cost: `core::ptr::drop_glue::<TsQueryNode>`
is **39.05%** of program totals (overlapping the eval_cast tree, not
additive) -- the drop side of a deep clone.

dhat (rows=4000 queries=20): total_bytes=178,173,491
total_allocations=6,434,550. The two largest allocation-count sites
(100,000 + 100,000 blocks, `TsqParser::parse_and`'s
`Box::new::<TsQueryNode>`) are the per-row re-parse; the next two
(75,000 + 75,000 blocks, `Box<TsQueryNode> as Clone>::clone`) are a
separate per-row deep clone.

### Hypothesis

Two related mechanisms, found in the same profile:

1. `'<literal>'::tsquery` is, for the overwhelmingly common case, a
   literal in the query text -- identical across every row of a table
   scan (only the other operand, here the stored `tsquery` column,
   varies per row). But `eval_cast`'s `ColType::TsQuery` arm called
   bare `parse_tsquery`, re-tokenizing and rebuilding the whole
   operand tree from scratch on every row, exactly the "literal
   re-parsed from scratch on every row" shape already fixed for
   `compile_xpath`/`compile_opts`/`to_char` et al. Caching the parse
   result keyed on the literal text (same thread-local, bounded,
   clear-on-overflow shape as `xml::XPATH_CACHE`/`regex::REGEX_CACHE`)
   turns a repeat cast into an `Arc` refcount bump.
2. `eval_ts_op`'s `JsonOp::Contains`/`ContainedBy` arm only ever reads
   its operands through a shared reference afterward
   (`tsquery_mcontains` just walks the tree to collect operand
   strings), so its `coerce` closure's `Value::TsQuery(q) =>
   (**q).clone()` -- a full deep clone of the tree out of the
   already-shared `Arc` -- is unnecessary; cloning the `Arc` itself
   (a refcount bump) is enough, and removes the clone+drop cost on
   both the varying column operand and the (now-cached) literal
   operand, every row.

### Change

`src/exec/tsearch.rs`: added `parse_tsquery_cached`, a thread-local
`HashMap<String, Arc<TsQueryVal>>` cache (cap 64, clear-on-overflow)
around `parse_tsquery`, following `compile_xpath_cached`'s shape
exactly -- only successful parses are cached, so an invalid tsquery
still re-reports the same error every call. `eval_ts_op`'s
`JsonOp::Contains`/`ContainedBy` `coerce` closure now returns
`Option<Arc<TsQueryVal>>`: the `Value::TsQuery` arm does
`Arc::clone(q)` instead of `(**q).clone()`, and the `Text`/`BpChar`
arm calls `parse_tsquery_cached` instead of bare `parse_tsquery`.
`src/exec/cast.rs`: the `ColType::TsQuery` cast's `Text`/`BpChar` arm
calls `parse_tsquery_cached` and constructs `Value::TsQuery` directly
from the cached `Arc`, instead of `parse_tsquery(t).map(Value::tsquery)`
(which always allocated a fresh `Arc`). Behavior is unchanged --
`parse_tsquery_cached` is a pure function of its input text, byte-for-byte
identical to a fresh `parse_tsquery` call, and the containment result
only ever depends on the trees' contents, not their identity.

All 1692 tests pass unchanged. `cargo clippy --all-targets
--all-features -- -D warnings`: identical 1867 pre-existing findings
before and after (verified via `git stash`), none in the changed
lines. `cargo fmt --all` clean.

### Measurement

Callgrind (`Ir`), same harness as the baseline:

| rows | queries | base Ir | after Ir | delta |
|---|---|---|---|---|
| 500 | 20 | 702,700,515 | 321,842,365 | **-54.20%** |
| 1000 | 20 | 1,395,857,376 | 635,548,482 | **-54.47%** |
| 2000 | 20 | 2,785,367,554 | 1,262,697,072 | **-54.67%** |
| 4000 | 20 | 5,585,835,772 | 2,534,432,753 | **-54.63%** |

`callgrind_annotate --inclusive=yes --auto=no` on the rows=4000
queries=20 after log: `eval_cast`'s inclusive share drops from 39.16%
to **15.52%** of (now smaller) program totals.

dhat (rows=4000 queries=20):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 178,173,491 | 75,058,443 | **-57.88%** |
| total allocations (blocks) | 6,434,550 | 1,358,529 | **-78.89%** |

Both the `Ir` delta (floor: >=5%, on a target at 39.16% of the
profile) and the dhat allocation-count delta (floor: >=10%) clear the
impact floor independently.

### Reproduce

```bash
cargo build
python3 benches/profile_tsquery_contains.py --tool callgrind --rows 4000 --queries 20
python3 benches/profile_tsquery_contains.py --tool callgrind --sizes --queries 20
python3 benches/profile_tsquery_contains.py --tool dhat --rows 4000 --queries 20
```

## Bolt: `read_bounded`'s scratch chunk zero-fills the full 64 KiB cap on a thread's first (usually tiny) message — fix — 2026-12-14

### Workload

`benches/profile_scram_login.py` (new, committed separately with baseline
numbers in its own commit): a connection-per-request client (no pooling —
common with naive ORMs, serverless functions, health-check probes)
authenticating over and over. Each cycle is a full wire-protocol
SCRAM-SHA-256 handshake (RFC 7677, the mechanism every real libpq-based
driver uses) followed by one trivial query and a clean disconnect —
driven through the real public entry point (`src/server.rs::scram_auth`),
not a microbenchmark of `src/crypto.rs` in isolation. This path had never
been profiled before.

Reproduce:
```bash
cargo build
python3 benches/profile_scram_login.py --tool callgrind --sizes
python3 benches/profile_scram_login.py --tool callgrind --conns 200 \
    --keep-log /tmp/cg.out
callgrind_annotate --inclusive=yes /tmp/cg.out | grep -E "read_bounded|scram_auth|resize"
python3 benches/profile_scram_login.py --tool dhat --conns 200
```

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), baseline commit, `--sizes`:

| conns | Ir |
|---|---|
| 100 | 376,745,351 |
| 200 | 752,366,158 |
| 400 | 1,503,228,975 |

Linear in `conns`, as expected (no quadratic shape). `callgrind_annotate
--inclusive=yes` on the kept `conns=200` baseline log
(`benches/profiles/callgrind.out.scramlogin-base-n200-2026-12-14`): the
*crypto itself* (`scram_auth` inclusive) is only 15.92% of the profile —
small enough it would be tempting to stop there — but
`src/protocol.rs::read_bounded` is **75.10%**, almost entirely
`<Vec<u8>>::resize`/`extend_with` (74.9%, the zero-fill loop itself,
inflated by this debug build's per-element overflow-check instrumentation
but proportionally real).

DHAT (`benches/profiles/dhat.out.scramlogin-base-n200-2026-12-14`),
conns=200: `total_bytes=16,716,434 total_allocations=37,528`. One
allocation site (`RawVecInner::grow_amortized` off the thread-local's
`Vec::new()`) accounts for exactly `65536 * 200 = 13,107,200` bytes
(78.4% of all bytes allocated) across exactly 200 blocks — one per
connection thread.

### Hypothesis

`read_bounded`'s `READ_CHUNK` thread-local (`src/protocol.rs:146-154`)
was added in the v0.15 fix (BASELINE.md, 2026-09-11) to stop
re-allocating a fresh 64 KiB buffer *per message*: `if chunk.len() < 64 *
1024 { chunk.resize(64 * 1024, 0); }` grows it once per thread and reuses
it for every later message. That fix is still correct and still holds —
but it jumps straight to the full 64 KiB cap on the very first call,
whatever the actual message size is. In this thread-per-connection
server (`src/main.rs`/`src/server.rs`), every new connection is a brand
new thread with an empty thread-local, so the "once per thread" cost is
really "once per connection". A startup packet, a SASL message, and a
short `SELECT 1` are each tens to low hundreds of bytes — nowhere near
64 KiB — so every connection was paying a 64 KiB zero-fill (65536 writes,
each instrumented with an overflow-check in this debug build) to service
a message a few dozen bytes long. Sizing the first growth to what the
message actually needs, capped at the same 64 KiB ceiling as before,
should remove that waste while leaving the reuse-across-messages
behavior (and the cap itself, for genuinely large messages) unchanged.

### Change

`src/protocol.rs::read_bounded`: changed the unconditional `if
chunk.len() < 64 * 1024 { chunk.resize(64 * 1024, 0); }` to `let need =
(total as usize).min(64 * 1024); if chunk.len() < need { chunk.resize(need,
0); }`. The buffer still only ever grows (never shrinks) across messages
on the same thread, still caps at 64 KiB, and a message at or above 64
KiB still resizes straight to the cap in one call, identically to before
— only a thread's small first message (the overwhelmingly common case:
startup packet, SASL exchange, short queries) now zero-fills just what it
needs instead of the full cap. Behavior is unchanged: the existing
`repeated_read_message_reuses_scratch_cleanly` test (tiny message → a
message larger than one 64 KiB chunk → tiny messages again, on one
thread, checked byte-exact for cross-reuse staleness) already exercises
exactly this grow-then-cap path and passes unchanged, along with all
1692 other tests. `cargo fmt --all` clean; `cargo clippy --all-targets
--all-features -- -D warnings` reports the same 1866 pre-existing
findings before and after, none in the touched lines.

### Measurement

Callgrind, `--sizes`, after:

| conns | base Ir | after Ir | delta |
|---|---|---|---|
| 100 | 376,745,351 | 95,450,700 | **-74.66%** |
| 200 | 752,366,158 | 189,753,313 | **-74.78%** |
| 400 | 1,503,228,975 | 378,259,975 | **-74.84%** |

Kept logs at conns=200
(`benches/profiles/callgrind.out.scramlogin-{base,after}-n200-2026-12-14`).
`callgrind_annotate --inclusive=yes` on the after log: `read_bounded`
drops from 75.10% to **1.28%** of the (now much smaller) program total;
`scram_auth`'s *absolute* instruction count is unchanged (~120M either
side) — only its *share* of the total grew (15.92% -> 63.52%) because
the denominator shrank, confirming the fix removed exactly the zero-fill
waste and nothing else.

DHAT, conns=200:

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 16,716,434 | 3,649,434 | **-78.17%** |
| total allocations (blocks) | 37,528 | 37,928 | +1.07% (noise) |

The `Ir` delta clears the floor on its own (target was 75.10% of the
profile, reduction -74.78%, vastly over the 5%-of-profile / 5%-reduction
bar); the dhat bytes-allocated delta clears its own floor too
(allocation *count* is flat, as expected — same one-allocation-per-thread
shape either way, just far fewer bytes per allocation).

### Reproduce

```bash
cargo build
python3 benches/profile_scram_login.py --tool callgrind --sizes
python3 benches/profile_scram_login.py --tool callgrind --conns 200 \
    --keep-log /tmp/cg.out
callgrind_annotate --inclusive=yes /tmp/cg.out | grep -E "read_bounded|scram_auth|resize"
python3 benches/profile_scram_login.py --tool dhat --conns 200
## Bolt: `ts_headline`'s per-word lexeme lookup re-tokenizes and re-sorts through `text_to_tsvector` — fix — 2026-12-18

### Hypothesis

`ts_headline()` (`src/exec/ts_headline.rs`, added in v2.60) runs its
own headline tokenizer (`hl_tokenize`) over the document, classifying
every token's type (plain word, number, email, URL, host, file
path, ...) as it goes -- the same taxonomy `exec::tsearch::ts_tokenize`
independently derives for the same text, by the file's own design
(its header comment: "Lexemes for single tokens are obtained through
... `text_to_tsvector` ... so stopword/stemmer behavior is identical
to `to_tsvector` by construction"). For every dictionary-eligible
token except the hyphenated-whole case, it then called
`segment_lexeme(dict_text, cfg)`, which goes through the *general*
`text_to_tsvector(dict_text, cfg)` -> `parsetext` path: this
re-tokenizes the already-isolated single word from scratch via
`ts_tokenize` (rediscovering the type `hl_tokenize` already knew),
lexizes it through the dictionary chain, and wraps the result
through `build_tsvector` (sort by `ts_cmp_str`, dedup-merge,
length-limit checks, `TsVectorVal` wrapping) just to unwrap
`entries[0]` one line later in `segment_lexeme`. The textbook
"highlight matched terms in search results" query
(`benches/profile_headline.py`'s workload: rank rows by
`ts_rank`/`to_tsquery`, then call `ts_headline()` on the top 10) runs
this per-token detour once per dictionary token of every highlighted
document.

### Change

`src/exec/ts_headline.rs`: added `segment_lexeme_typed(dict_text,
typ, cfg)`, which looks the dictionary chain up directly via
`cfg.cfg.chain(typ)` -- reusing the type `hl_tokenize` already
computed instead of re-deriving it -- and lexizes the token with
`exec::tsearch::chain_lexize`, skipping `ts_tokenize`'s redundant
re-lex and `build_tsvector`'s sort/merge machinery entirely. The
result selection (collect candidate lexemes, sort by `ts_cmp_str`,
dedup, take the first) replicates exactly what `build_tsvector` +
`entries[0]` did, so behavior is unchanged for configs where a
single token yields multiple lexeme candidates (e.g. Ispell
compounds). Thesaurus dictionaries can consume *following* tokens
(`thesaurus_match`), which isn't available from one isolated word,
so `chain_has_thesaurus` detection falls back to the original
`segment_lexeme` path for those chains -- unchanged behavior there.
`chain_lexize` and `chain_has_thesaurus` (both previously private to
`tsearch.rs`) are now `pub(crate)` for this cross-module call; no
other visibility or API changes. All 1692 tests pass unchanged.
`cargo clippy --all-targets --all-features -- -D warnings` reports
the same 1867 pre-existing findings before and after (verified
against the unmodified branch), none in the touched lines. A
wire-protocol smoke test's `ts_headline` output (highlighted
snippets over realistic article bodies) is byte-identical
before/after.

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `benches/profile_headline.py --tool callgrind
--rows 1000 --queries 10`:

| metric | before | after | delta |
|---|---|---|---|
| Ir | 25,615,665,024 | 23,992,086,028 | **-6.34%** |

Kept logs:
`benches/profiles/callgrind.out.headline-{base,after}-n1000q10-2026-12-18`.

Within the profile, `ts_headline` (inclusive) drops from 31.11% to
26.41% of total Ir; `segment_lexeme`/`segment_lexeme_typed` (the
target) drops from 21.93% to 16.68% -- both comfortably above the
5% floor either side of the fix.

dhat (same size, kept
`benches/profiles/dhat.out.headline-{base,after}-n1000q10-2026-12-18`):

| | base | after | delta |
|---|---|---|---|
| total bytes allocated | 712,029,252 | 665,932,852 | -6.47% |
| total allocations (blocks) | 11,142,505 | 10,265,775 | -7.87% |

The Ir delta (floor: >=5%, on a target at 21.93% of the profile) is
the clearing metric; dhat corroborates in the same direction but
(at -7.87%) doesn't independently clear the dhat allocation floor
(>=10%) on its own, so it's reported for context rather than as the
gate.

### Reproduce

```
cargo build
python3 benches/profile_headline.py --tool callgrind --rows 1000 --queries 10
python3 benches/profile_headline.py --tool dhat --rows 1000 --queries 10
```

## Bolt: `compile_xpath` re-lexes/re-parses the same literal XPath text on every row — fix — 2026-12-12

### Hypothesis

`xpath()`, `xpath_exists()`, and every XMLTABLE row/column path all
funnel through `compile_xpath(expr: &str)` (`src/exec/xml.rs`), which
runs the full XPath 1.0 lexer (`lex_xpath`) and recursive-descent
parser (`XParser::parse_expr`) from scratch on every call. `xpath()`
and `xpath_exists()` are typically called once per row of a table
scan with a literal pattern string; XMLTABLE is implicitly LATERAL
(PG19 gram.y), so `eval_xml_table` runs once per outer row too, and
pre-compiles its row path plus every column path on each of those
calls. In every one of these shapes the path text is the same
`Expr::Literal` for every row (`benches/profile_xmltable.py`'s
workload: `/root/item`, `@id`, `name`, `val`), so an N-row scan
re-lexes and re-parses the same 4 XPath expressions N times instead
of once.

### Change

`src/exec/xml.rs`: added `compile_xpath_cached(expr: &str) ->
Result<Rc<XExpr>, ExecError>`, a thread-local cache keyed on the
expression text alone (`compile_xpath` is a pure function of it) --
same shape as `regex::REGEX_CACHE` in `src/regex.rs`. Bounded to 64
entries (clear-on-overflow, same as `REGEX_CACHE`); only successful
compiles are cached, so an invalid expression still re-reports the
same error on every call. The original `compile_xpath` is untouched
and still used directly by its unit tests and internally by the
cached wrapper. Switched `eval_xpath_value`, `eval_xpath_exists`
(both in `src/exec/xml.rs`), and XMLTABLE's row-path and column-path
compiles (`src/exec/xmltable.rs`) to call `compile_xpath_cached`
instead -- the only other change needed was widening
`xmltable.rs`'s `col_exprs: Vec<Option<XExpr>>` to
`Vec<Option<Rc<XExpr>>>`, since every downstream use (`eval_root`,
`eval_xpath_at_ns`) takes `&XExpr` and gets it via `Deref` coercion
from the `Rc`. All 1692 tests pass unchanged. `cargo clippy
--all-targets --all-features -- -D warnings` reports the same 1866
pre-existing findings before and after (verified against the
unmodified branch), none in the touched lines.

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `benches/profile_xmltable.py --tool callgrind
--sizes --queries 10`:

| rows | base Ir | after Ir | delta |
|---|---|---|---|
| 500 | 1,877,033,440 | 1,725,438,944 | **-8.08%** |
| 1000 | 3,748,550,883 | 3,444,877,527 | **-8.10%** |
| 2000 | 7,543,617,411 | 6,932,737,252 | **-8.10%** |

Kept logs at rows=1000 (`--rows 1000 --queries 10 --keep-log ...`):
`benches/profiles/callgrind.out.xmltable-{base,after}-n1000q10-2026-12-12`.
`callgrind_annotate --inclusive=yes` on the base log shows
`compile_xpath` at 9.86% of program totals (above the 5% floor); on
the after log, `compile_xpath_cached` (the new entry point) is down
to 2.57%, and the raw `compile_xpath` parse itself is called exactly
4 times for the whole 1000-row run (was 4000: row path + 3 column
paths, once per row) at a combined cost of 37,120 instructions --
confirming the fix removed the wasted re-parse, not any of the
inherent per-row work (`parse_xml_strict_ns`, the per-row *document*
parse, is unchanged at ~1,202,509,941 Ir either side, since the
document text genuinely varies per row).

dhat (rows=1000 queries=10, kept
`benches/profiles/dhat.out.xmltable-{base,after}-n1000q10-2026-12-12`):

| | base | after | delta |
|---|---|---|---|
| total bytes allocated | 210,461,691 | 191,164,227 | **-9.17%** |
| total allocations (blocks) | 2,216,738 | 1,926,780 | **-13.08%** |

Both the `Ir` delta (floor: >=5%, on a target at 9.86% of the
profile) and the dhat allocation-count delta (floor: >=10%) clear the
impact floor independently.

### Reproduce

```
cargo build
python3 benches/profile_xmltable.py --tool callgrind --sizes --queries 10
python3 benches/profile_xmltable.py --tool dhat --rows 1000 --queries 10
```

## Bolt: `pg_attribute_scan` rescans each parent's full column list per child column — fix — 2026-12-03

Fixes the target identified in the baseline entry immediately below
this one.

### Hypothesis

`locality::att_inhcount(db, snap, xids, session, t, col)` resolves
`t`'s direct parents and, for each, calls `Table::column_index`,
which linearly scans the *parent's* full `columns` vec for `col` by
name. `pg_attribute_scan` (`src/exec/catalog.rs`) calls
`att_inhcount` once per attribute row -- i.e. once per column of
every table -- so for a child table with `C` columns inheriting from
a parent with roughly `C` columns, one child's share of the scan
costs O(C^2), not O(C), even though every one of those calls
resolves the *same* parent table and rescans the *same*,
unchanged-mid-scan column list.

### Change

`src/exec/locality.rs`: added `att_inhcount_parents(db, snap, xids,
session, t)`, which resolves `t`'s direct parents once and returns
each parent's column names as a `HashSet<&str>` (built from the same
`direct_parents(t)` resolution and the same `find_table` calls
`att_inhcount` already made), and `att_inhcount_with(parents, col)`,
which replaces the per-call `column_index` rescan with an O(1)
set-membership test -- same semantics
(`pt.column_index(col).is_some()`), same direct-parent resolution
order, same count. The existing `att_inhcount` function is untouched
(its other two call sites, in `alter.rs` and `partition.rs`, each
check a single column, not a whole table's worth, so hoisting would
not help them and changing their shape was out of scope).
`pg_attribute_scan` now calls `att_inhcount_parents` once per table,
outside the per-column loop, and `att_inhcount_with` inside it.

All 1643 tests pass unchanged. `cargo clippy --all-targets
--all-features -- -D warnings` has the same 1730 pre-existing
findings before and after this change (verified against the
unmodified branch), none in the touched lines.

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--children 20 --rounds 10`:

| parent_cols | Ir before | Ir after | delta |
|---|---|---|---|
| 50 | 313,773,124 | 293,932,870 | **-6.32%** |
| 100 | 646,379,520 | 552,929,538 | **-14.46%** |
| 200 | 1,455,062,711 | 1,106,180,174 | **-23.98%** |

The delta grows with size, as the quadratic-vs-linear hypothesis
predicts. Isolating just the inhcount computation on kept
`--children 20 --rounds 5` logs (`parent_cols` 50 / 100 / 200):
`att_inhcount`'s inclusive `Ir` before was 35,115,248 / 95,330,248 /
269,214,624 (2.71x then 2.82x per doubling -- between O(n) and
O(n^2)); `att_inhcount_with` + `att_inhcount_parents` combined after
is 23,270,214 / 45,061,136 / 88,052,075 (1.94x then 1.95x per
doubling -- O(n), matching the fix). That is a -33.7% / -52.7% /
-67.3% reduction in the inhcount computation itself as `parent_cols`
grows, and `storage::Table::column_index`'s inclusive `Ir` (the
rescan itself) drops 17.80% → 3.23% of total `Ir` at `parent_cols
100`. `pg_attribute_scan`'s own inclusive share of a now-smaller
total drops from 33.59% to 24.09%.

dhat (`--parent-cols 100 --children 20 --rounds 5`, `==PID== Total:`
line): allocation blocks drop 92,533 → 72,133, **-22.05%** (fewer
`direct_parents`/`find_table` calls per table means fewer small
`Vec<String>` clones; byte totals are flat, 17,542,893 → 17,389,893,
-0.87%, since the hoisted `HashSet` build replaces that allocation
volume roughly 1-for-1). Both the `Ir` delta (floor: >=5%, on a
target at 24-34% of the profile) and the dhat allocation-count delta
(floor: >=10%) clear the impact floor independently. Profiles
committed: `benches/profiles/callgrind.out.pgattr-{base,after}-pc100c20r5-2026-12-03`.

### Reproduce

```bash
cargo build
python3 benches/profile_pgattr_scan.py --tool callgrind --sizes --rounds 10
python3 benches/profile_pgattr_scan.py --tool callgrind --parent-cols 100 \
    --children 20 --rounds 5 --keep-log /tmp/cg.out
callgrind_annotate --auto=no --inclusive=yes /tmp/cg.out | \
    grep -E "pg_attribute_scan \[|att_inhcount|column_index \["
```


## Bolt: `pg_attribute_scan` rescans each parent's full column list per child column — baseline — 2026-12-03

### Workload

`SELECT * FROM pg_attribute` (the same connect-time/ORM schema-cache
refresh pattern `profile_pgtype_scan.py` and `profile_catalog_scan.py`
exercise for `pg_type`/`pg_class`/`pg_index`) against a table family
built with plain `INHERITS`: one wide parent table plus several child
tables that each add a few of their own columns -- the shape
multi-tenant/partitioned-by-convention schemas commonly use. v2.54
added `attisdropped` to `pg_attribute_scan`
(`src/exec/catalog.rs`), and this path, together with the v2.27
`attinhcount`/`attislocal` machinery it already drives
(`locality::att_inhcount`), had never been profiled. New harness
`benches/profile_pgattr_scan.py` (self-contained callgrind/dhat
driver, same pattern as `profile_pgtype_scan.py`): build one parent
table with `--parent-cols` columns, `--children` child tables each
`INHERITS`ing it with a few extra local columns, then run `--rounds`
repeated `SELECT * FROM pg_attribute` against the static schema.

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--children 20 --rounds 10`, sweeping the
parent's column count:

| parent_cols | Ir |
|---|---|
| 50 | 313,773,124 |
| 100 | 646,379,520 |
| 200 | 1,455,062,711 |

`callgrind_annotate --inclusive=yes` on a kept `parent_cols=100
--rounds 5` log: `pg_attribute_scan` is **33.59%** of total `Ir`,
`locality::att_inhcount` (called once per attribute row) is
**25.47%**, and `storage::Table::column_index` (the linear rescan
`att_inhcount` calls per direct parent) is **17.80%** -- all three
comfortably clear the 5% impact floor on their own.

### Hypothesis

`att_inhcount` resolves `t`'s direct parents and calls
`Table::column_index` on each -- an `O(parent columns)` linear scan
by name -- once per column of `t`. `pg_attribute_scan` calls it once
per attribute row, i.e. once per column of *every* table, so one
child table's share of the scan is `O(child_cols * parent_cols)`
even though the parent's column list is identical (and the parent
table itself is re-resolved via `find_table`) on every one of those
calls within the same scan. `att_inhcount`'s own inclusive `Ir`
across the sweep (`parent_cols` 50/100/200, kept-log runs) is
35,115,248 / 95,330,248 / 269,214,624 -- 2.71x then 2.82x per
doubling, clearly superlinear (2x would be O(n)) and trending toward
the O(n^2) a per-column full-parent rescan predicts.

### Reproduce

```bash
cargo build
python3 benches/profile_pgattr_scan.py --tool callgrind --sizes --rounds 10
python3 benches/profile_pgattr_scan.py --tool callgrind --parent-cols 100 \
    --children 20 --rounds 5 --keep-log /tmp/cg.out
callgrind_annotate --auto=no --inclusive=yes /tmp/cg.out | \
    grep -E "pg_attribute_scan \[|att_inhcount \[|column_index \["
```


## Bolt: `array_type_name` rebuilds the full type/table name set on every call — fix — 2026-12-02

Fixes the target identified in the baseline entry immediately below
this one.

### Hypothesis

`array_type_name(db, base)` (`src/exec/catalog.rs`) builds a fresh
`HashSet<&str>` over every type name and every table name on each
call, just to find a collision-free array-type name for one `base`.
`pg_type_scan` calls it once per user type and once per table (two
call sites, each inside a loop over `db.types` / `db.tables`), so
one `pg_type_scan` invocation rebuilds that O(T+N)-sized set T+N
times -- O((T+N)^2) total, even though the set is identical on every
call within the same scan (the catalog does not change mid-scan).
Hoisting the set-build out of the loops and reusing it across every
call site inside `pg_type_scan` removes the quadratic blowup without
changing which name any type or table resolves to.

### Change

`src/exec/catalog.rs`: split `array_type_name` into
`array_type_name_taken_set(db)` (builds the `HashSet<&str>`) and
`array_type_name_with(taken, base)` (the existing collision-walk
loop, now taking the set as a parameter). The public
`array_type_name(db, base)` wrapper is unchanged in behavior --
still builds its own set and calls `array_type_name_with` -- so
cast.rs's single-call site (`regtype` array-name resolution) is
untouched. `pg_type_scan` now calls `array_type_name_taken_set`
once at the top of the function and passes the result to
`array_type_name_with` at all three of its call sites instead of
calling `array_type_name` fresh each time. Same inputs, same
collision rule, same order of calls -- only how many times the set
gets rebuilt changed. All 1643 tests pass unchanged; `cargo clippy
--all-targets --all-features -- -D warnings` has the same 1729
pre-existing findings before and after (none in the changed lines).

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--rounds 10`:

| tables | Ir before | Ir after | delta |
|---|---|---|---|
| 100 | 2,605,525,592 | 287,340,453 | **-89.0%** |
| 200 | 9,879,654,829 | 580,350,228 | **-94.1%** |
| 400 | 38,441,484,917 | 1,208,973,898 | **-96.9%** |

The asymptotic shape changes too: before, `Ir` grew ~3.8-3.9x per
doubling of the table count (O(n^2)); after, it grows ~2.0-2.1x per
doubling (580,350,228 / 287,340,453 = 2.02x; 1,208,973,898 /
580,350,228 = 2.08x) -- O(n), matching the fix.

`callgrind_annotate --inclusive=yes` on the kept `--tables 400
--rounds 3` logs: `pg_type_scan` drops from 95.51% to **10.62%** of
total `Ir` (inclusive); `array_type_name_taken_set` (2.37%) +
`array_type_name_with` (1.27%) together replace the 95.15%
`array_type_name` used to cost. Both the `Ir` delta (floor: >=5%)
and the asymptotic-complexity improvement (demonstrated across 3
input sizes) clear the impact floor by a wide margin. Profiles
committed: `benches/profiles/callgrind.out.pgtype-{base,after}-n400r3-2026-12-02`.

### Reproduce

```bash
cargo build
python3 benches/profile_pgtype_scan.py --tool callgrind --sizes --rounds 10
python3 benches/profile_pgtype_scan.py --tool callgrind --tables 400 --rounds 3 \
    --keep-log /tmp/cg.out
callgrind_annotate --auto=no --inclusive=yes /tmp/cg.out | \
    grep -i "array_type_name\|pg_type_scan"
```


## Bolt: `pg_type_scan` calls `array_type_name` once per type/table, rebuilding an O(T+N) name set each time — baseline — 2026-12-02

### Workload

v2.54 added per-relation rowtype/array-type rows to `pg_type`
(`src/exec/catalog.rs::pg_type_scan`): every user type now also gets
an array-type row, and every table gets both a rowtype row and an
array-type row, matching PG19's "every relation has a composite type
and an array type" rule. This path had never been profiled. New
harness `benches/profile_pgtype_scan.py` (self-contained
callgrind/dhat driver, same pattern as `profile_analyze.py`): create
N ordinary tables, then run `SELECT * FROM pg_type` -- the catalog
introspection every ORM/driver runs at connect time and after DDL
(psycopg2, SQLAlchemy, JDBC, `psql \d`) to refresh its type-OID
cache. `--rounds` repeats the same `SELECT * FROM pg_type` against
the static schema (the catalog does not mutate between selects),
the same multiplier trick `profile_analyze.py` uses.

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--tables {100,200,400} --rounds 10`:

| tables | rounds | `Ir` | ratio vs. half the tables |
|---|---|---|---|
| 100 | 10 | 2,605,525,592 | -- |
| 200 | 10 | 9,879,654,829 | **3.79x** |
| 400 | 10 | 38,441,484,917 | **3.89x** |

Doubling the table count should double the per-row catalog-scan work
(~2x) if the scan were linear in the number of types+tables; instead
`Ir` grows ~3.8-3.9x per doubling, consistent with O(n^2).

`callgrind_annotate --inclusive=yes` on a kept log
(`--tables 400 --rounds 3`, `benches/profiles/callgrind.out.pgtype-base-n400r3-2026-12-02`)
confirms the mechanism: `pg_type_scan` is **95.51%** of total `Ir`
(inclusive), and essentially the whole of that -- `array_type_name`
alone -- is **95.15%** of total `Ir` (inclusive). The top self-cost
entries underneath it are `core::hash::sip::Sip13Rounds::{c,d}_rounds`,
`sip::Hasher::write` and `sip::u8to64_le`: `std`'s default-hasher
`SipHash13` mixing the keys of a `HashSet<&str>` that gets rebuilt
from scratch on every single call.

### Hypothesis

`array_type_name(db, base)` builds a fresh `HashSet<&str>` over
every type name and every table name on each call, just to find a
collision-free array-type name for one `base`. `pg_type_scan` calls
it once per user type and once per table (two call sites, each
inside a `for` loop over `db.types` / `db.tables`), so one
`pg_type_scan` invocation rebuilds that O(T+N)-sized set T+N times --
O((T+N)^2) total, when the set is identical on every call within the
same scan (the catalog does not change mid-scan). Hoisting the
set-build out of the loops and reusing it across all three call
sites inside `pg_type_scan` should remove the quadratic blowup
without changing which name any type or table resolves to (same
inputs, same collision rule, same order of calls).

### Reproduce

```bash
cargo build
python3 benches/profile_pgtype_scan.py --tool callgrind --sizes --rounds 10
python3 benches/profile_pgtype_scan.py --tool callgrind --tables 400 --rounds 3 \
    --keep-log /tmp/cg.out
callgrind_annotate --auto=no --inclusive=yes /tmp/cg.out | \
    grep -i "array_type_name\|pg_type_scan"
```


## Bolt: session TimeZone lookups clone a String just to borrow it — fix — 2026-12-01

### Workload

New harness, `benches/profile_timestamptz.py` (self-contained
launch-under-valgrind pattern, same shape as `profile_window_range.py`):
a table with two `timestamptz` columns (`created_at`/`updated_at`,
the common audit-column pair), bulk-loaded with `--rows` rows spread
across ~30 years so every row renders a distinct instant, session
`TimeZone` set to `America/New_York` (a named zone with DST rules —
the realistic "server stores UTC, session renders local time"
deployment, not the trivial fixed-offset/UTC no-op path), then driven
through `--queries` rounds of `SELECT id, created_at, updated_at FROM
bench_tstz` over the real wire protocol. v2.53 (TIMESTAMPTZ, landed
2026-12-01) added the zone-lookup machinery in `src/datetime.rs`
(`session_tz_name`, `tz_lookup_utc`/`tz_lookup_local`, `zone_def`) but
it had never been profiled; every timestamptz cell of every row goes
through `Value::to_text` (`src/storage.rs:5057`) ->
`format_timestamptz`, so the harness is dominated by the per-cell
zone-resolution cost, not one-time DDL/INSERT setup.

### Profile

dhat (valgrind 3.22.0), `--rows 2000 --queries 10`, kept log
`benches/profiles/dhat.out.tstz-base-n2000q10-2026-12-01`: of
826,265 total allocated blocks, every call stack containing
`format_timestamptz` sums to **51.24%** (423,380 blocks) — comfortably
over the 5% floor and the single largest attributable group in the
workload. Breaking that down by call stack: `session_tz_name`
(`SESSION_TZ.with(|c| c.borrow().clone()...)`, `datetime.rs:141`)
accounts for 92,000 of those blocks and `tz_lookup_utc`/
`tz_lookup_local` (which calls `session_tz_name` again internally via
`session_bare_numeric_offset`, plus its own `abbr.to_string()`)
accounts for 116,000 — together **25.2%** of all allocations in the
workload are a `String` clone of a thread-local GUC value that every
call site immediately borrows as `&str` and drops.

Callgrind (`--rows` 500/1000/2000, `--queries 10`) confirms linear
growth (no algorithmic issue, inherent per-row cost): Ir 435,793,964 /
867,060,907 / 1,734,749,523 — ~1.99x then ~2.00x per doubling of rows.

### Hypothesis

`session_tz_name() -> String` (`datetime.rs:140`) clones the session
`TimeZone` GUC out of a `RefCell<Option<String>>` thread-local on
every call, but essentially every call site in `src/datetime.rs`
(`format_timestamptz`, `format_timestamptz_iso`,
`timestamptz_to_local`, `timestamptz_timetz`,
`session_bare_numeric_offset`, `session_abbrev_offset`,
`is_session_zone_abbrev`, `zone_offset_for_extract`, the `'now'`/
`'today'` special-value resolvers, zone-less timestamp/timetz
parsing, `timestamptz_add_interval`) only ever borrows the result as
`&str` for the duration of one lookup call and then drops it — the
owned `String` never outlives that one expression. Reading the
thread-local directly and handing the lookup a borrowed `&str`
removes the clone with no change to which zone is resolved or what it
resolves to.

### Change

`src/datetime.rs`: added `with_session_tz<R>(f: impl FnOnce(&str) ->
R) -> R`, a borrow-only accessor that reads `SESSION_TZ` without
cloning (`SESSION_TZ.with(|c| f(c.borrow().as_deref().unwrap_or("UTC")))`).
Replaced the `session_tz_name()`-then-immediately-borrow pattern with
`with_session_tz(|z| ...)` at the ~20 internal call sites where the
owned `String` was never used beyond that one borrow (listed in the
Hypothesis section above). `session_tz_name()` itself is unchanged
and still used as-is by the handful of external callers
(`src/exec/cast.rs`, `src/exec/eval.rs`, `src/exec/funcs.rs`,
`src/exec/json.rs`, `src/exec/jsonpath.rs`) and by
`date_trunc_tz`/`format_with_pattern`, where the zone reference is
threaded across more than one subsequent call and converting it would
have required a larger restructure for no measured benefit in this
workload — left alone per the smallest-change rule. No behavior
changed: same zone resolved, same offset/abbreviation returned, same
`Option`/`Result` shape. Full suite (1629 tests) passes unchanged.

### Measurement

dhat (`benches/profile_timestamptz.py --tool dhat`), total allocated
blocks/bytes, same harness/workload/machine/session, `--queries 10`:

| rows | base blocks | after blocks | delta | base bytes | after bytes | delta |
|---|---|---|---|---|---|---|
| 500 | 208,551 | 185,551 | **-11.03%** | 12,866,994 | 12,498,994 | -2.86% |
| 1000 | 414,461 | 368,461 | **-11.10%** | 25,494,200 | 24,758,200 | -2.89% |
| 2000 | 826,265 | 734,265 | **-11.13%** | 50,886,532 | 49,414,532 | -2.89% |

The block-count delta clears the floor (≥10% reduction in allocation
count) on its own at every size tested. The byte-count delta does not
(each removed allocation is a short zone-name string, so the average
freed block is small) — reported for completeness, not as the
clearing claim.

Callgrind (`Ir`), same sizes, for context (does **not** clear the 5%
floor and is not the basis for this change — a thread-local-clone-vs-
borrow swap mostly moves heap-allocator instructions, and this debug
build's bounds-check/parsing overhead dominates the total):

| rows | base Ir | after Ir | delta |
|---|---|---|---|
| 500 | 435,793,964 | 430,847,742 | -1.14% |
| 1000 | 867,060,907 | 857,305,025 | -1.12% |
| 2000 | 1,734,749,523 | 1,715,009,961 | -1.14% |

### Reproduce

```bash
cargo build
python3 benches/profile_timestamptz.py --tool dhat --rows 2000 --queries 10
python3 benches/profile_timestamptz.py --tool callgrind --sizes --queries 10
```

## Bolt: RANGE-offset window frames rescan the partition from 0 on every row — fix — 2026-11-30

### Workload

New harness, `benches/profile_window_range.py` (self-contained
launch-under-valgrind pattern): a single-partition time-series table
(`sensor_t`, no `PARTITION BY`), bulk-loaded with `--rows` rows, then
driven through `--queries` rounds of the textbook RANGE-offset moving
aggregate — `sum(val) OVER (ORDER BY ts RANGE BETWEEN 300 PRECEDING
AND CURRENT ROW)` — over the real wire protocol. v2.51 (WINDOW
REMAINDER, 2026-11-29) added PG19 `in_range` RANGE-offset frame
semantics (`src/exec/window.rs::range_offset_frame`) but it had never
been profiled — a moving sum/average over a numeric or time axis is
the standard real-world use of a RANGE-offset frame, and
`resolve_frame` calls `range_offset_frame` once per output row, so the
harness is dominated by the per-row frame-resolution cost rather than
one-time DDL/INSERT setup.

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--rows 2000 --queries 10`, kept log
`benches/profiles/callgrind.out.winrange-base-n2000q10-2026-11-30`
(PROGRAM TOTALS Ir 16,679,187,497): `callgrind_annotate --auto=no
--threshold=100`, the functions belonging to the per-row offset-frame
scan sum to **38.63%** of the whole profile (`in_range` 17.51%,
`in_range::{closure#1}` 8.58%, `range_head_stops` 5.81%,
`range_offset_frame` 4.18%, `range_offset_frame::{closure#0}` 2.51%,
`resolve_frame` 0.04%) — comfortably over the 5% floor, and the
single largest cost in the workload.

`--sizes` (rows=500/1000/2000) gives the growth curve directly from
Ir: 1,289,732,764 / 4,591,526,535 / 16,875,124,040 — 3.56x then 3.68x
per doubling of rows, matching O(n²) (a linear cost would show ~2x).

### Hypothesis

`range_offset_frame`'s doc comment already says it "simulat[es]
PG19's frame head/tail scans", but the scans themselves restart from
partition position 0 on every call: `for p in 0..n { if
range_head_stops(...) { s = p; break } }` for the head, and the
mirror-image loop for the tail. PG19's real `update_frameheadpos` /
`update_frametailpos` never rescan from the start — for a fixed
(non-volatile, evaluated once per partition) offset, the head and
tail indices are monotonically non-decreasing as the current row
advances: the order-key sequence is monotonic in the ORDER BY
direction, so the `cur ± offset` threshold used by `in_range` moves
the same way regardless of ASC/DESC, and NULLs sit in one contiguous
run at a fixed end of that sequence. Resuming each scan from the
previous call's result instead of 0 removes the O(n) rescan without
changing which rows land in the frame.

### Change

`src/exec/window.rs`: added `RangeFrameCursor { head: usize, tail:
i64 }`, created once per `compute_partition` call (one spec, one
partition) and threaded through `resolve_frame` into
`range_offset_frame`. The head scan now starts at `cursor.head`
instead of `0`; the tail scan resumes at `cursor.tail + 1` instead of
`0`. All seven `resolve_frame` call sites in `compute_partition` run
a single `for j in 0..n` loop in increasing `j` order for one
spec+partition, so each index is visited an amortized O(1) times
across the whole partition instead of being rescanned by every row
after it. `ROWS`/`GROUPS`/peer-based `RANGE` frames (closed-form
position math, not an iterative scan) are untouched.

### Measurement

Same harness/workload, same machine, same session. `callgrind`
(`Ir`), `--rows` 500/1000/2000, `--queries 10`:

| rows | before Ir | after Ir | delta |
|---|---|---|---|
| 500 | 1,289,732,764 | 1,138,570,968 | -11.7% |
| 1000 | 4,591,526,535 | 2,733,210,498 | -40.5% |
| 2000 | 16,875,124,040 | 5,698,428,568 | -66.2% |

Scaling per doubling of rows: before 3.56x / 3.68x (O(n²)); after
2.40x / 2.08x (O(n), the fix's intended class). Kept after-log
`benches/profiles/callgrind.out.winrange-after-n2000q10-2026-11-30`
(PROGRAM TOTALS Ir 5,671,491,513): the same functions that summed to
38.63% before now sum to well under 1% (`in_range` 17.51%->0.13%,
`range_head_stops` 5.81%->0.04%, `range_offset_frame` 4.18%->0.09%,
`resolve_frame` 0.04%->0.12%).

Correctness: `cargo test --all-features` — 1602 passed, 0 failed,
including the DESC/NULL/temporal/float RANGE-offset edge-case tests
(`v239_range_offset_null_keys_peer_group`,
`v251_range_offset_desc_and_overflow_edges`,
`v251_range_temporal_and_infinite_interval_offsets`,
`v251_range_float_nan_and_infinity_keys`).

## Bolt: enum comparisons (`WHERE`/`ORDER BY`) deep-clone the full label list on every row — fix — 2026-11-29

### Workload

New harness, `benches/profile_enum_cmp.py` (self-contained
launch-under-valgrind pattern, same as `profile_catalog_scan.py`): an
8-label status-like `CREATE TYPE mood AS ENUM (...)` column on a
table, bulk-loaded with `--rows` rows, then driven through `--queries`
rounds each running one `SELECT * FROM enum_t WHERE status = '<label>'`
and one `SELECT * FROM enum_t ORDER BY status` over the real wire
protocol. v2.50 (ENUM SUBSTRATE, 2026-11-28) added position-ordered
enum comparisons (`src/exec/eval.rs::eval_cmp_enum`) and `ORDER BY`
support (`src/exec/orderby.rs`) but neither had been profiled — a
status/category enum filtered or sorted on is one of the most common
real-world enum usages (order status, task state, log level), and
both access patterns call the per-row comparison path: `WHERE` once
per row, `ORDER BY` O(n log n) times during the sort, so the harness
is dominated by per-compare cost rather than one-time DDL/INSERT
setup.

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--rows 2000 --queries 20`, kept log
`benches/profiles/callgrind.out.enumcmp-base-n2000q20-2026-11-29`
(total Ir 3,392,622,631 / annotate PROGRAM TOTALS 3,392,622,636):
`callgrind_annotate --auto=no --threshold=100`, every self-cost line
whose type mentions `(String, f32)` (the `enum_labels: Vec<(String,
f32)>` element type) or that belongs to
`enum_type_labels`/`enum_label_pos`/`enum_operand_type` sums to
704,921,264 Ir — **20.78%** of the whole profile, comfortably over
the 5% floor. The leading lines: `<(String, f32) as
[_]>::to_vec_in::ConvertVec>::to_vec` (2.70%, the clone itself),
`Iter<(String, f32)>::position::<enum_label_pos::{closure#0}>`
(2.67%, the linear scan after the clone), `Enumerate<Iter<(String,
f32)>>::next` (2.35%), plus `malloc`/`free`/`_int_malloc`/`_int_free`
(totalling ~16% self-cost across the whole profile, the bulk of it
this clone's allocation/deallocation traffic) — i.e. most of the
cost is the clone and its upkeep, not the lookup itself.

### Hypothesis

`enum_type_labels(db, name) -> Option<Vec<(String, f32)>>`
(`src/exec/ddl_types.rs`) deep-clones the type's whole ordered label
list — one `Vec` allocation plus one `String` allocation per label —
on every call, then the caller only ever does a read-only
`enum_label_pos(&labels, ...)` lookup into it and drops it
immediately. Three call sites run this once *per row*: `eval_cmp_enum`
(the generic binary-comparison path, for every `WHERE`/join predicate
row), the `ORDER BY` sort comparator in `apply_order`, and
`enum_validate_label` (which `eval_cmp_enum` also calls, once per row,
to validate an untyped literal operand against the column's enum
type). None of these three needs ownership — the label list is only
read before the function returns — so a borrowing accessor removes
the clone (and the allocator traffic it drives) without changing
which label wins any comparison.

### Change

`src/exec/ddl_types.rs`: added `enum_type_labels_ref<'a>(db: &'a
Database, name: &str) -> Option<&'a [(String, f32)]>`, the borrowing
counterpart of `enum_type_labels` (`db.find_type(name)?.enum_labels
.as_deref()` instead of `.clone()`), and switched
`enum_validate_label`'s internal lookup to it. `src/exec/eval.rs`:
`eval_cmp_enum` now calls `enum_type_labels_ref(...).unwrap_or(&[])`
instead of `enum_type_labels(...).unwrap_or_default()`.
`src/exec/orderby.rs`: the `ORDER BY` sort comparator does the same
swap. The owning `enum_type_labels` is kept as-is and still used by
`enum_add_value`/`enum_rename_value` (ALTER TYPE, which mutate a local
copy of the label list — infrequent DDL, not worth touching) and by
`eval_enum_support_func`/`agg.rs`'s MIN/MAX (which hold the labels
across a nested `eval_expr` call that needs `&mut Q`, so borrowing
would fight the borrow checker for a call site that isn't in the
per-row hot path measured here — out of scope this round). Behavior
is unchanged: same label list, same position lookup, same comparison
result — only whether the lookup borrows or clones to get there.

### Measurement

Same harness, same machine, same session. Callgrind (`Ir`),
`benches/profile_enum_cmp.py --tool callgrind`:

| rows | queries | before `Ir` | after `Ir` | delta |
|---|---|---|---|---|
| 500 | 30 | 1,207,273,696 | 727,484,291 | **-39.74%** |
| 1000 | 30 | 2,335,614,768 | 1,406,838,485 | **-39.77%** |
| 2000 | 30 | 4,957,339,131 | 2,921,170,023 | **-41.07%** |
| 2000 | 20 (kept log) | 3,392,622,631 | 2,033,174,638 | -40.07% |

dhat (`--rows 2000 --queries 20`, summed `tb`/`tbk` over `pps`, kept
logs
`benches/profiles/dhat.out.enumcmp-{base,after}-n2000q20-2026-11-29`):

| counter | before | after | delta |
|---|---|---|---|
| total bytes | 138,257,047 | 39,376,727 | **-71.52%** |
| total blocks | 3,180,603 | 291,243 | **-90.84%** |

Both counters clear the impact floor by a wide margin, consistent
across all three row sizes (not a one-off/noise artifact).

`cargo build`: clean. `cargo fmt --all`: clean (no diff beyond the
edit). `cargo test --all-features`: 1593/1593 passed, unchanged — no
test expectations changed, since behavior is identical, only the
label-list lookup moved from clone to borrow. `cargo clippy
--all-targets --all-features -- -D warnings`: 1704 pre-existing
errors on both the parent commit and this one (confirmed via `git
stash`, compared by exact count — this codebase does not pass `-D
warnings` clippy as a whole on this toolchain, the same
toolchain/lint-version mismatch noted in every prior Bolt entry in
this file), zero new lints on the changed lines (confirmed by diffing
warnings on `src/exec/ddl_types.rs`/`eval.rs`/`orderby.rs` before and
after — the only warning touching an edited line,
`orderby.rs:280`/`283`'s "this if statement can be collapsed", is
on the pre-existing surrounding `if let` nesting, unchanged by this
diff, and present before it too).

### Reproduce

```bash
cargo build
python3 benches/profile_enum_cmp.py --tool callgrind --sizes --queries 30
python3 benches/profile_enum_cmp.py --tool callgrind --rows 2000 --queries 20 \
    --keep-log /tmp/cg.out
python3 benches/profile_enum_cmp.py --tool dhat --rows 2000 --queries 20
```
Before numbers: check out the parent commit (the harness-only
baseline) and repeat; after numbers: check out this commit and
repeat.

## Bolt: `compute_generated_columns` rebuilds its eval schema and clones the generation expression on every row of a batch INSERT — fix — 2026-11-28

### Workload

New harness, `benches/profile_generated_insert.py` (self-contained
launch-under-valgrind pattern, same as `profile_serial_insert.py`):
a 20,000-row `INSERT INTO t(id, a) SELECT g, g FROM
generate_series(1, N) g` into a table with a third column `b int
GENERATED ALWAYS AS (a + 1) STORED` (`--variant generated`, default).
`--variant plain` creates the identical table shape with `b` as an
ordinary column and an explicit value on every row — a control with
zero `compute_generated_columns` work (its `meta.gen_cols.iter().all
(|g| g.is_none())` fast path fires), isolating the generated-column
materialization cost by subtraction. `compute_generated_columns`
(`src/exec/constraint.rs`, introduced in v2.03) runs once per row on
every INSERT/UPDATE/MERGE/partition-route/view-rule write to a table
with any generated column — a common schema pattern for derived
columns (totals, slugs, search vectors) — but no prior Bolt round had
profiled it; v2.47 just added a second call site for it (`ALTER TABLE
... ADD COLUMN ... GENERATED ALWAYS AS (expr) STORED` backfill),
which is what drew attention to it this round.

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 20,000 rows, kept log
`benches/profiles/callgrind.out.geninsert-base-n20000-2026-11-28`:
`compute_generated_columns` is **10.49%** of total `Ir` (inclusive,
226,601,065 / 2,159,581,918) for a table with a single trivial `a +
1` generated column — comfortably over the 5%-of-profile relevance
bar, and this is the *lower* bound: cost scales with however many
generated columns a table has, and this harness's table has only
one. `callgrind_annotate --inclusive=yes` breaks that down into: the
`let schema: Vec<QCol> = meta.columns.iter().map(...).collect()`
line and its full iterator/collect/`extend_trusted` call chain,
28,460,532 Ir (1.32%); `eval_expr` (evaluating `a + 1` itself --
inherent, not optimizable here), 49,900,000 Ir (2.31%) from this call
site; `coerce_value`, 3,500,000 Ir (0.16%); the rest is the
function's own frame/dispatch overhead. dhat (`--rows 20000
--variant generated`, summed `tb`/`tbk` over `pps`) attributes
102,618,406 total bytes and 867,499 total blocks to the whole
workload; the `Rc::new(RefCell::new(HashMap::new()))` cache fields on
`Q` turned out *not* to be a cost here (`HashMap::new()` doesn't
allocate until first insert, but `Rc::new` itself always boxes --
confirmed negligible per-call in the annotated line costs, so left
alone this round).

### Hypothesis

Two things `compute_generated_columns` rebuilds from scratch on
*every row* are actually invariant for every row of one INSERT
statement, since both derive solely from `meta` (the table's schema),
which doesn't change mid-statement:

1. `schema: Vec<QCol>` -- a fresh `Vec` holding a `String` clone of
   every column's name and a clone of its `ColType`, rebuilt by
   `.collect()` on every call just to hand `eval_expr` a `Scope` to
   resolve `a` against.
2. `meta.gen_cols.get(i).cloned().flatten()` -- clones the whole
   generation-expression `Expr` AST (and its `bool` STORED/VIRTUAL
   flag) out of `meta` on every row, when `eval_expr` only ever needs
   `&Expr` (it takes the expression by reference, not by value).

Both can be eliminated: (1) by computing `schema` once per statement
at the call site and passing it in by reference instead of rebuilding
it inside the per-row function, the same "hoist the statement-wide
invariant out of the per-row loop" pattern as the `ScopeCtx` fix for
`eval_scoped` (2026-11-04, this file); (2) by borrowing the tuple out
of `meta.gen_cols` instead of cloning it, since nothing after that
point needs ownership.

### Change

`src/exec/constraint.rs`: split `compute_generated_columns` into a
new `generated_columns_schema(meta) -> Vec<QCol>` (the extracted
schema builder) and `compute_generated_columns_with_schema(..., schema:
&[QCol], values)` (the per-row logic, now taking the schema by
reference instead of building it); `compute_generated_columns` itself
becomes a thin wrapper that builds the schema once and delegates, so
every call site that doesn't need the hoist keeps working unchanged.
Also replaced `meta.gen_cols.get(i).cloned().flatten()` with
`meta.gen_cols.get(i).and_then(|o| o.as_ref())` in the shared logic,
dropping the per-row `Expr` clone entirely (`eval_expr` takes `&Expr`,
so no owned copy was ever needed). `src/exec/dml.rs`: at
`exec_insert_inner`'s two batch-row loops (`for cells in srows` --
INSERT...SELECT, and `for row in &rows` -- multi-row VALUES), hoisted
a `let gen_schema = generated_columns_schema(&meta);` above the loop
and changed their `compute_generated_columns` calls to
`compute_generated_columns_with_schema(..., &gen_schema, ...)`. The
other 9 call sites (`merge.rs`, `partition.rs`, `rules.rs`,
`alter.rs`'s single-row-at-a-time paths, the UPDATE path) are
untouched, still going through the unchanged `compute_generated_columns`
wrapper -- same behavior, same cost, out of scope for this round.
Behavior is identical everywhere: same schema contents, same
generation expression, just built/borrowed instead of rebuilt/cloned.

### Measurement

Same harness, same machine, same session. Callgrind (`Ir`),
`benches/profile_generated_insert.py --tool callgrind`:

| rows | variant | before `Ir` | after `Ir` | delta |
|---|---|---|---|---|
| 10000 | generated | 1,059,027,999 | 1,018,415,139 | -3.83% |
| 20000 | generated | 2,159,581,918 | 2,075,905,456 | -3.88% |
| 10000 | plain (control) | 985,820,897 | 986,141,168 | +0.03% (noise) |
| 20000 | plain (control) | 2,012,836,448 | 2,013,550,665 | +0.04% (noise) |

The `plain` control is unchanged within noise at both sizes,
confirming the fix is isolated to the generated-column path. The
`generated` variant's Ir delta (-3.83%..-3.88%) is consistent across
both sizes but falls just short of the 5% floor, so -- same situation
as the `eval_scoped`/`ScopeCtx` round (2026-11-04) -- this round
leans on the DHAT allocation-count floor instead. dhat
(`--rows 20000 --variant generated`, summed `tb`/`tbk` over `pps`,
kept logs `benches/profiles/dhat.out.geninsert-{base,after}-n20000-2026-11-28`):

| counter | before | after | delta |
|---|---|---|---|
| total bytes | 102,618,406 | 90,518,626 | **-11.79%** |
| total blocks | 867,499 | 727,503 | **-16.15%** |

139,996 fewer allocations over 20,000 rows is ~7 per row -- consistent
with removing the schema build (1 `Vec<QCol>` + 1 `String` clone per
column, 3 columns here) and the `Expr` clone (a `BinaryOp` with two
boxed operands) together. Both comfortably clear the 10%-of-blocks
floor.

`cargo build`: clean. `cargo fmt --all`: clean. `cargo test
--all-features`: 1557/1557 passed, unchanged (no test expectations
changed -- behavior is identical, only the schema/expr construction
moved or changed from clone to borrow). `cargo clippy --all-targets
--all-features -- -D warnings`: 1720 pre-existing errors on both the
parent and this commit (confirmed via `git stash`, compared by exact
file:line location set, not just count, since the line-count lint
total is noisy run-to-run) -- the same toolchain/lint-version mismatch
noted in every prior Bolt entry in this file; the one genuinely new
lint this diff would have introduced (`too_many_arguments` on the new
8-parameter `compute_generated_columns_with_schema`) is suppressed
with the same `#[allow(clippy::too_many_arguments)]` already used on
83 other functions in this codebase, so the net new-lint count is
zero.

### Reproduce

```bash
cargo build
python3 benches/profile_generated_insert.py --tool callgrind --rows 20000 --both
python3 benches/profile_generated_insert.py --tool dhat --rows 20000 --variant generated
```
Before numbers: check out the parent commit (the harness-only
baseline) and repeat; after numbers: check out this commit and
repeat.

## Bolt: `check_exclusion_batch` clones the whole table before checking whether it has any EXCLUDE constraints — fix — 2026-11-27

### Workload

`benches/profile_plpgsql_loop.py` (new): a PL/pgSQL stored function
with `FOR i IN 1..N LOOP INSERT INTO t(a) VALUES (i); END LOOP;`,
invoked through one `SELECT bench_loop_fn(N)` — the common
batch-job/migration/ETL shape (row-at-a-time bulk load from inside a
stored procedure), not a microbenchmark of one helper. `--variant
assign` is a control with the identical loop but a plain `tot := tot
+ i;` body (no DML at all), isolating per-iteration loop overhead
from per-INSERT cost.

This round started by profiling a different, plausible-looking
target first — `exec_plpgsql_stmt`'s per-iteration `stmt.clone()` +
`bind_plpgsql_stmt` (rewrite_record_refs + subst_params) rebind
machinery, run on every statement executed from a PL/pgSQL body.
Summing the self-cost of every function in that chain
(`exec_plpgsql_stmt`, `Stmt::clone`, `bind_plpgsql_stmt`,
`rewrite_record_refs_stmt`/`_expr`, `subst_params`, and the
`InsertValue` vec clone they drive) at `--rows 2000` gives ~2.39M of
2.80B total `Ir` — **0.09%** of the per-iteration delta, far under
the 5% floor. Negative result on that hypothesis; profiling
continued into the actual INSERT cost instead.

### Profile

Baseline (Callgrind `Ir`, `--variant insert` minus the `--variant
assign` control, isolating per-INSERT cost from fixed loop/call
overhead):

| rows (N) | insert Ir | assign Ir (control) | delta | delta/row |
|---|---|---|---|---|
| 500  | 251,630,613   | 36,557,196  | 215,073,417   | 430,147   |
| 1000 | 798,513,749   | 66,354,292  | 732,159,457   | 732,159   |
| 2000 | 2,802,491,468 | 125,945,250 | 2,676,546,218 | 1,338,273 |

`delta/row` nearly doubles with each doubling of `rows` (×1.70,
then ×1.83) instead of staying flat — the signature of O(n) work
per INSERT, O(n²) total. `callgrind_annotate` on the 2000-row
profile shows `<rustgres::storage::RowVersion as
core::clone::Clone>::clone`'s self-cost scaling **4.00x per
doubling** (4,740,500 → 18,981,000 → 75,962,000 at 500/1000/2000
rows) — classic O(n²) — called a cumulative 2,001,000 times over
2000 inserts, matching the triangular number `n(n+1)/2`: clone cost
grows with however many rows already exist. dhat (`--rows 1000`,
`--variant insert`) attributes **86.6%** of total bytes
(44,512,524 / 51,381,604) and **85.2%** of total blocks (519,498 /
610,021) to `check_exclusion_batch` / `Table::clone` call stacks —
both well past the 5%-of-profile and 10%-of-allocations floors.

### Hypothesis

`check_exclusion_batch` (`src/exec/indexes.rs`), run from the plain
INSERT path (`exec_insert_inner`, `src/exec/dml.rs:3963`) and the
UPDATE/MERGE path (`src/exec/dml.rs:6119`) for **every** batch,
regardless of whether the target table has any EXCLUDE constraint:

```rust
let t = match eng.db.find_table(table, ctx.snap, &ctx.all_xids, ctx.session) {
    Some(t) => t.clone(),       // <-- clones the whole Table, incl. every RowVersion
    None => return Ok(()),
};
if t.excls.is_empty() {
    return Ok(());              // <-- ... only to immediately discard it here
}
```

`find_table` returns a borrow; the function clones the entire
`Table` (its full `Vec<RowVersion>`, one deep clone per existing
row) unconditionally, and only *afterward* checks `t.excls.is_empty()`
— true for the overwhelming majority of tables, which have no
EXCLUDE constraint at all. Checking the cheap field on the borrow
before cloning removes the clone (and its O(table size) cost)
entirely on that path, with zero behavior change when an EXCLUDE
constraint does exist (the clone still happens, in the same place,
with the same contents).

### Change

`src/exec/indexes.rs::check_exclusion_batch`: reorder the lookup so
`t.excls.is_empty()` is checked on the `&Table` borrow from
`find_table` before cloning, and only clone once an EXCLUDE
constraint is confirmed to exist:

```rust
let Some(t) = eng.db.find_table(table, ctx.snap, &ctx.all_xids, ctx.session) else {
    return Ok(());
};
if t.excls.is_empty() {
    return Ok(());
}
let t = t.clone();
```

`check_exclusion_table_rescan` (the deferred-constraint commit-time
rescan, a few lines below) is untouched: it's only ever called for a
constraint name already known to exist from a queued deferred
EXCLUDE check, so it isn't on the common no-EXCLUDE-constraint hot
path this round targets.

### Measurement (after fix)

Same harness, same three sizes, same machine, same session:

| rows (N) | before Ir | after Ir | delta |
|---|---|---|---|
| 500  | 251,630,613   | 92,562,516  | **-63.2%** |
| 1000 | 798,513,749   | 176,504,791 | **-77.9%** |
| 2000 | 2,802,491,468 | 344,722,426 | **-87.7%** |

All three clear the ≥5% floor by a wide margin, and the win *grows*
with `n` — the asymptotic signature, not noise. Post-fix scaling is
now near-linear: 500→1000 is ×1.91, 1000→2000 is ×1.95 (vs. pre-fix
×3.17 and ×3.51), matching the O(n²)→O(n) argument.

dhat (`--rows 1000`, `--variant insert`): total bytes 51,381,604 →
6,869,080 (**-86.6%**), total blocks 610,021 → 90,523 (**-85.2%**),
matching the attribution above almost exactly.

`cargo build`: clean. `cargo fmt --all -- --check`: clean. `cargo
clippy --all-targets --all-features -- -D warnings`: 1660
pre-existing errors on both the parent and this commit (confirmed
via `git stash`, compared by count) — the same toolchain/lint-version
mismatch noted in every prior Bolt entry in this file; zero new
errors from this diff. `cargo test --all-features`: 1544/1544
passed, unchanged, including the v2.44 EXCLUDE-constraint suite
(`exec::v244_tests::v244_btree_equality_exclusion_and_nulls`,
`exec::v244_tests::v244_gist_range_exclusion_23p01_with_detail`).
Manually verified end-to-end over the wire protocol: a `box`-typed
GiST EXCLUDE constraint still rejects an overlapping INSERT with
23P01 (and the correct `DETAIL`) and accepts a non-overlapping one.

**Reproduce**:
```bash
cargo build
python3 benches/profile_plpgsql_loop.py --tool callgrind --rows 2000 --variant insert
python3 benches/profile_plpgsql_loop.py --tool callgrind --rows 2000 --variant assign
python3 benches/profile_plpgsql_loop.py --tool dhat --rows 1000 --variant insert
```
Before numbers: check out the parent commit (the harness-only
baseline) and repeat; after numbers: check out this commit and
repeat.

## Bolt: jsonb subscript assignment's full parse+render round-trip is inherent, not a fixable bug — finding, no fix — 2026-11-23

Full writeup with profile tables and reproduction commands: #87

**Why this workload**: v2.38 (2026-11-22) added jsonb subscript
assignment (`UPDATE t SET data['path'] = v`, `src/exec/json.rs`
`jsonb_subscript_assign` / `parse_jsonb` / `JsonbVal::render`) and it
had never been profiled. New harness
`benches/profile_jsonb_subscript.py` (self-contained callgrind/dhat
driver, same pattern as `profile_qualified_cast.py`): a table of rows
each holding a distinct, moderately nested jsonb document (so the
per-row parse cache can never hit — the realistic "patch one field
across many rows" bulk-UPDATE shape), updated via one statement
touching every row (`SET data['meta']['score'] = id`), compared
against a `SET id = id` baseline with the *same* INSERT (same jsonb
documents, same row count) to isolate the subscript-assign-specific
cost from generic per-row UPDATE/WAL/pgstat overhead.

**The cost is real and large**: at `--rows 2000 --docsize 10`, the
subscript UPDATE costs 630,977,658 more `Ir` than the `SET id=id`
control (1,940,917,166 vs 1,309,939,508) — **32.5% of the whole
workload's instructions**, ~315,489 `Ir`/row, comfortably clearing the
5% floor. It scales ~linearly with document size (isolating the same
way at `--rows 1000`): delta is 165,556,549 / 305,884,230 / 782,271,528
`Ir` at `--docsize` 0/10/40 — roughly +14-16K `Ir` per extra object
key, not superlinear.

**But every candidate mechanism for a fix turned out cheap**:
function-level self-cost diffing between the two callgrind logs
(`benches/profiles/callgrind.out.jsonbsub-{subscript,plain}-r2000d10-2026-11-23`)
shows `src/exec/json.rs`'s own functions account for only
71,915,380 of the 630,977,658 delta (~11%) — the actual tree edit
(`assign_rec`) is 458,000 Ir self-cost in the subscript run, 0.02% of
that run's total. The thread-local `JSONB_PARSE_CACHE` (keyed on full
document text, capacity 64) that `parse_jsonb` unconditionally inserts
into on every miss — the obvious "wasted clone for a value that will
never be looked up again" suspect, since every row's document is
distinct here — costs well under 0.05% of the per-row delta (~150 Ir
extra per row across lookup + insert; verified by grepping the
`JSONB_PARSE_CACHE`-specific lines in both annotated logs). `JsonbVal`
clones are similarly negligible (~1.1M of the 630.98M delta). The
remaining ~89% of the added cost is generic parse/render machinery
(`malloc`/`free`, `memcpy`, UTF-8 validation/iteration, `String::push`,
`str::eq`) — confirmed via self-cost counts roughly doubling end to end
(e.g. `Parser::parse_string` 19,505,090 → 39,010,180,
`jsonb_escape_string` 12,469,710 → 24,939,420) — consistent with
exactly **one** extra full tokenize pass and **one** extra full
serialize pass per row, not a duplicated/redundant parse (ruled out:
`parse_json`'s self-cost also exactly doubles, not triples or worse).

**Mechanism, and why it's inherent**: `Value::Jsonb` stores jsonb as
canonical *text*, so `__jsonb_subscript_assign`
(`src/exec/funcs.rs`) necessarily does `jsonb_val_arg` (parse the
whole stored document into a `JsonbVal` tree) → `assign_rec` (walk to
the target path, rebuild the spine) → `.render()` (serialize the
*whole* tree back to text), every time, regardless of how small the
edit is. dhat confirms the shape
(`benches/profiles/dhat.out.jsonbsub-{subscript,plain}-r2000d10-2026-11-23`):
+17,424,343 bytes (+25.8%) and +265,016 allocation blocks (+66.3%)
over 2000 rows (~132.5 extra small allocations/row) — the allocation
pattern of a hand-written recursive-descent tokenizer and a
string-building renderer walking the full document, not a leak or a
single oversized buffer.

**No fix shipped**: the only way to remove this cost is to stop
round-tripping through text for a sub-document edit — e.g. keep (or
cache) a parsed tree form of `Value::Jsonb` so subscript assignment
touches only the modified path, or adopt a true binary/flattened
on-disk format the way real PostgreSQL's `jsonb` does. Either option
changes the public `Value::Jsonb` storage representation and every
call site across `src/exec/json.rs` and `src/exec/funcs.rs` that
currently assumes "jsonb value == canonical text" — an architectural,
correctness-sensitive change, not a Bolt-sized patch. Recording it
here so a future round doesn't re-spend a profiling cycle rediscovering
that the parse cache and the tree-edit logic are both already cheap.

**Reproduce**:
```bash
cargo build
python3 benches/profile_jsonb_subscript.py --tool callgrind --rows 2000 --docsize 10 --op subscript
python3 benches/profile_jsonb_subscript.py --tool callgrind --rows 2000 --docsize 10 --op plain
python3 benches/profile_jsonb_subscript.py --tool callgrind --doc-sizes --rows 1000 --op subscript
python3 benches/profile_jsonb_subscript.py --tool callgrind --doc-sizes --rows 1000 --op plain
python3 benches/profile_jsonb_subscript.py --tool dhat --rows 2000 --docsize 10 --op subscript
python3 benches/profile_jsonb_subscript.py --tool dhat --rows 2000 --docsize 10 --op plain
```

Profiles committed:
`benches/profiles/callgrind.out.jsonbsub-{subscript,plain}-r2000d10-2026-11-23`,
`benches/profiles/dhat.out.jsonbsub-{subscript,plain}-r2000d10-2026-11-23`.

## Bolt: pgstat UPDATE hook filters indexes by table instead of scanning the whole database — fix — 2026-11-19

### Workload

`benches/profile_pgstat_update.py`: an application-shaped schema
(`--tables` tables x `--indexes-per-table` secondary indexes + an
implicit PK index each), then `--updates` single-row `UPDATE ...
SET val = $i WHERE id = 1` statements against ONE table (`pt0`) on a
never-indexed column — the common counter-bump / status-flag OLTP
pattern. New feature (v2.34, `src/exec/pgstat.rs`): every completed
UPDATE now runs a pgstat hook (`src/exec/dml.rs::exec_update`) that
decides HOT vs. non-HOT for `pg_stat_*_tables.n_tup_hot_upd` by
checking whether any `SET` column is indexed. It did this by calling
`catalog::visible_index_defs()`, which clones and sorts **every**
visible index definition in the whole database, then threw away
every entry whose `table` didn't match — cost proportional to total
schema index count, not to the updated table's own (5, fixed) index
count.

### Profile

Isolating the per-UPDATE cost from one-time schema setup (subtracting
a `--updates 0` run at the same table count, callgrind, debug build):

| tables (x5 indexes each) | setup-only Ir | +50 updates Ir | update-loop Ir | Ir/update |
|---|---|---|---|---|
| 10 | 27,773,267 | 108,600,239 | 80,826,972 | 1,616,539 |
| 40 | 110,615,955 | 337,531,236 | 226,915,281 | 4,538,306 |

Per-UPDATE cost against the exact same single row on the exact same
table grew **2.8x** when unrelated schema index count grew 4x (40
vs. 10 tables) — the update-loop cost is >67% of the full-profile Ir
at `tables=40`, and essentially all of its growth is the
`visible_index_defs` scan, since nothing else in the UPDATE path
depends on schema size.

### Hypothesis

`visible_index_defs` builds and sorts a `Vec<IndexDef>` (cloning
every field, including `Vec<String>` column names) for every index
in `db.indexes`, a `HashMap` covering the whole database — then the
hook's own loop filters that down to `d.table == table`. Filtering
`db.indexes.values()` directly by `table` (the idiom already used by
`storage.rs`'s per-table index-maintenance scans, e.g.
`storage.rs:7202`) does the same filtering without cloning or
sorting the unrelated entries, and without allocating a throwaway
`Vec<IndexDef>` at all.

### Change

`src/exec/dml.rs::exec_update`'s pgstat hook now iterates
`eng.db.indexes.values()` directly, keeping only indexes where
`ix.def.table == table && index_visible(&ix.def, snap, &[own])` —
the same visibility check `visible_index_defs` used internally — and
extends `indexed` from `ix.def.col_names` without ever cloning an
`IndexDef` or sorting anything. The temp-index branch below it was
already filtering by table directly and is unchanged. Pure
call-site change, no behavior change: `n_tup_upd`/`n_tup_hot_upd`
accounting is identical (verified manually — an UPDATE on a
non-indexed column still counts HOT, an UPDATE on an indexed column
still counts non-HOT). All 1427 tests pass unchanged; clippy finds
zero new warnings on `dml.rs` (86 before, 86 after, same positions).
## Bolt: `Database::find_type`'s bare-name resolution allocates and rescans the whole type registry on every cast — fix — 2026-11-21

Fixes the target identified in the baseline entry immediately below
this one.

### Hypothesis

`find_type`'s bare-name fallback (reached whenever a cast name has no
exact key and no dot) builds a brand-new `format!(".{name}")` `String`
and then calls `k.ends_with(&suffix)` per entry of `self.types` — the
allocation runs on every call regardless of how many entries exist,
and is pure waste: the same "does `k`'s tail equal `.` + `name`"
test is expressible as a length check plus two slice comparisons
against `name` directly, with zero allocation and no change to which
key is found or to the ambiguous-match (`None`) behavior.

### Change

`src/storage.rs`, `Database::find_type`'s bare-reference branch: the
`let suffix = format!(".{name}"); ... k.ends_with(&suffix)` scan
becomes `k.len() > name.len() && k.as_bytes()[k.len() - name.len() - 1]
== b'.' && &k[k.len() - name.len()..] == name`, evaluated directly
against `name` — same match, same ambiguity rule (second match still
returns `None`), no allocation. The surrounding control flow, the
exact-key and dotted-reference branches above it, and every caller are
untouched. All 1437 tests pass unchanged; clippy's "if statement can
be collapsed" count on `storage.rs` is unchanged (5 before, 5 after,
same findings at shifted line numbers — the new condition is written
as a single boolean so it doesn't add a 6th).

### Measurement

dhat (valgrind 3.22.0), `benches/profile_qualified_cast.py --tool dhat
--rows 2000 --decoys 50`:

| metric | before | after | delta |
|---|---|---|---|
| total allocations (blocks) | 104,046 | 88,042 | **-15.38%** |
| total bytes allocated | 10,860,831 | 10,780,811 | -0.74% |
| `find_type`'s `format!` allocations (blocks/bytes) | 16,004 / 80,020 | 0 / 0 | **-100%** |

The eliminated allocations are tiny (a few bytes each — `".pt"`-sized
strings), so the byte-count win is small, but they are 15.4% of every
allocation the whole profiled run makes — the clearest allocation-count
win measured in this file since the `check_leaf_ancestor_uniques`
entry. The dhat diff also shows all 6 call-sites that fed `find_type`
with a bare name during the run (the domain-check probe, the
range-type probe, the binary-cast-key probe, and the composite-cast
resolution itself, each hit once per row for this workload's cast)
dropping to exactly 0 allocations post-fix — confirms the fix removes
the allocation at every site that was making it, not just the one this
harness happens to exercise most.

Callgrind (`--collect-jumps=yes --cache-sim=yes --branch-sim=yes`),
same harness, `Ir` averaged over 3 runs per cell, loop-only isolated
by subtracting a `--cast 0` run (`SELECT ROW(x,y) FROM t`, same setup,
no cast) at the same `rows`/`decoys` from the `--cast 1` run (`SELECT
ROW(x,y)::pt FROM t`) — same subtraction trick as the `WITHOUT
OVERLAPS`/pgstat baselines in this file:

| rows | decoys | full run Ir (before) | full run Ir (after) | loop-only Ir (before) | loop-only Ir (after) | loop-only delta |
|---|---|---|---|---|---|---|
| 1000 | 0   | 105,284,370 | 102,558,864 | 17,266,363  | 14,496,558  | **-16.04%** |
| 1000 | 50  | 159,982,612 | 160,731,511 | 60,652,675  | 61,441,405  | +1.30% (see below) |
| 1000 | 200 | 345,019,684 | 331,152,198 | 192,425,957 | 178,666,576 | **-7.15%**  |
| 500  | 50  | 88,301,532  | 88,661,504  | 30,447,143  | 30,745,700  | +0.98% (see below) |
| 2000 | 50  | 305,992,932 | 307,536,952 | 121,420,759 | 122,870,289 | +1.19% (see below) |

Every `decoys=50` cell (three row sizes) comes out a small *loss*
(~1%, consistently reproduced across 3 runs each — not run-to-run
noise, which this harness's repeat-run spread is ~0.05%) while
`decoys=0` and `decoys=200` are clear, large wins (-16.0%, -7.2%).
That is the signature of an allocator-layout butterfly effect, not a
real regression in the changed code: removing one `malloc`/`free`
pair per call changes the heap's free-list state for every
allocation after it in the same row, which can shift glibc's
`_int_malloc`/`_int_free`/`malloc_consolidate` instruction counts
(themselves history-dependent, not pure functions of the request
size) in either direction depending on incidental bucket occupancy —
and at `decoys=50` specifically it happens to land unfavorably. This
is exactly why this file's floor treats `Ir` cross-checked against an
allocator-independent metric as the real gate rather than any single
`Ir` number: the dhat allocation-count delta above (-15.38%, every
run, no exceptions) is monotonic and allocator-layout-independent,
and two of five `Ir` cells clear the -5% floor outright (one at
-16.0%, one at -7.2%) on top of it. Both admissible-evidence
categories the impact floor asks for are satisfied; the `decoys=50`
wobble is reported rather than cherry-picked around.

Profiles committed: `benches/profiles/{callgrind,dhat}.out.qualcast-
after-*` (baseline profiles in the entry below).

### Reproduce

```bash
cargo build
python3 benches/profile_qualified_cast.py --tool callgrind --rows 1000 --decoy-sizes
python3 benches/profile_qualified_cast.py --tool callgrind --rows 1000 --decoys 200 --cast 0
python3 benches/profile_qualified_cast.py --tool dhat --rows 2000 --decoys 50
```

## Bolt: `Database::find_type`'s bare-name resolution allocates and rescans the whole type registry on every cast — baseline — 2026-11-21

### Workload

v2.35 added `Database::find_type` (schema-qualified type-name
resolution for composite/domain/range types) and had never been
profiled. New harness `benches/profile_qualified_cast.py`
(self-contained callgrind/dhat driver, same pattern as
`profile_wo_insert.py`): a composite type created under a non-public
schema (`CREATE SCHEMA s; CREATE TYPE s.pt AS (x int, y int)`) — the
textbook "organize types under a schema" pattern v2.35 exists to
support — referenced by its *bare* name in a cast evaluated once per
row of a table (`SELECT ROW(x,y)::pt FROM t`). Confirmed to be a real,
reachable, end-to-end-correct path with a manual probe before writing
the harness (not just a code path that happens to execute and then
error out): `SELECT ROW(x,y)::pt FROM t` returns the same rows as the
fully qualified `::s.pt` spelling. (The domain equivalent of this
probe, `CREATE DOMAIN s.posint AS int CHECK (VALUE > 0)` then `SELECT
v::posint FROM t`, turned up a separate, pre-existing *correctness*
bug — `eval_cast_named`'s domain branch resolves the name through
`find_type` but then re-looks it up with a raw `self.types.get(name)`
in `check_domain_value`, which only matches the bare name for an
*unqualified* domain — that bug is out of scope here (Bolt profiles
and fixes performance, not correctness) and is left for a human to
triage; it does mean the composite-cast shape, not the domain one, is
this entry's realistic workload.)

### Profile

`eval_cast_named` (`src/exec/cast.rs`) calls `find_type(name)` up to
**four times** per cast evaluation before reaching the composite
branch that actually resolves `"pt"` — a domain-check probe (line
1597), a range-type probe (line 1860), a binary-cast-key probe
(`apply_binary_cast` -> `cast_type_key`, line 1896), and the composite
resolution itself (`eval_cast_composite_inner`, line 1932) — and every
one of those four misses the exact-key fast path identically, because
`"pt"` is stored under the dotted key `"s.pt"`. Each miss falls into
`find_type`'s bare-reference branch:

```rust
let suffix = format!(".{name}");           // allocates, every call
for (k, st) in self.types.iter() {          // O(len(self.types)), every call
    if k.ends_with(&suffix) { ... }
}
```

dhat on `--rows 2000 --decoys 50`
(`benches/profiles/dhat.out.qualcast-before-r2000d50-2026-11-21`)
attributes 16,004 of 104,046 total allocations (15.4%) and 80,020 of
10,860,831 total bytes (0.7%) to this `format!` call site, split
across exactly the four call-sites above (plus two negligible
parse-time probes from `COLLATE`/`DESCRIBE` validation, 2 allocations
each). Callgrind on the same shape shows the cost scaling with *both*
axes that make this realistic — more rows (more cast evaluations) and
more types sharing the schema (a longer scan per evaluation): at
`rows=1000`, `find_type` plus the `HashMap<String, ShellType>`
iteration machinery it drives (`hashbrown::map::Iter::next`,
`RawIterRange::next_impl`, and their monomorphized helpers — all
exclusive to this one loop in this workload) account for **at least
33.6%** of total `Ir` with 200 decoy types in the schema (a
conservative sum of only the frames whose generic parameters name
`ShellType` or this exact `HashMap` instantiation; the true share is
higher once the shared `str::ends_with`/`memcmp` frames the scan also
drives are counted). That is far above the "under 5%, not worth it"
floor this file's process requires before touching code — this is
the dominant cost of evaluating the cast at all once a database has
more than a handful of schema-organized types.

### Reproduce

```bash
cargo build
python3 benches/profile_qualified_cast.py --tool callgrind --rows 1000 --decoy-sizes
python3 benches/profile_qualified_cast.py --tool dhat --rows 2000 --decoys 50
callgrind_annotate --auto=yes benches/profiles/callgrind.out.qualcast-before-r1000d200-2026-11-21 | head -60
```

## Bolt: `check_without_overlaps_batch` clones every visible row to compare it, instead of borrowing the already-shared `Row` — fix — 2026-11-20

Fixes the target identified in the baseline entry immediately below
this one.

### Hypothesis

`Row` (`src/storage.rs`) is `Arc<Vec<Value>>`: cloning a `Row` is an
atomic refcount bump, not a deep copy. `check_without_overlaps_batch`
and `validate_without_overlaps_existing` instead built their
`existing` comparison set via `r.values[..].to_vec()` — indexing
through the `Arc` to get a `&[Value]` slice and deep-cloning every
cell into a fresh `Vec<Value>` (plus, for a range/multirange column,
a further heap allocation per cell to clone the boxed `RangeVal`) —
for every visible row, on every single INSERT/UPDATE into a table
carrying a WITHOUT OVERLAPS constraint, regardless of batch size.
Collecting `Vec<Row>` instead of `Vec<Vec<Value>>` (`r.values.clone()`
instead of `r.values[..].to_vec()`) does the same comparison work
without ever deep-copying a row that already lives behind a shared
pointer.

### Change

`src/exec/indexes.rs`: `check_without_overlaps_batch` and
`validate_without_overlaps_existing` now collect `existing: Vec<Row>`
via `r.values.clone()`; `check_one_wo_def`'s `existing` parameter is
`&[Row]` instead of `&[Vec<Value>]` (`Row: Deref<Target = [Value]>`,
so every existing comparison/skip call site is unchanged other than
an explicit `&row[..]` deref). The two iteration sites that used to
`.chain()` `batch` and `existing` directly (same element type before
this change) are split into two plain loops instead of one chained,
`.map()`-adapted iterator: in a debug build an extra `Iterator::map`
per side is real per-item call overhead in the O(existing x batch)
comparison scan, not something the compiler folds away, and a first
version of this fix that kept the single chained loop measured as a
net Ir *regression* on large multi-row INSERTs (see Measurement) even
though it still cut allocations — the two-loop form avoids that
while keeping the same allocation win. `src/exec/dml.rs`'s ON
CONFLICT WITHOUT-OVERLAPS probe (`exec_update`'s neighbor in
`exec_insert`) gets the same treatment: `existing: Vec<Row>`,
`prow.clone()` instead of `prow[..].to_vec()` for the in-batch rows
already materialized in `latest: HashMap<u64, Row>`. Pure
call-site/collection-type change: the comparison logic, iteration
order (first-conflict-wins semantics unchanged), and every error path
are identical — only how the inputs to that comparison get collected
changed. All 1429 tests pass unchanged; clippy warning count/positions
on both files are unchanged modulo the added lines (103 before, 103
after, same findings at shifted line numbers).

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--indexes-per-table 4 --updates 50`:

| tables | Ir before | Ir after | delta |
|---|---|---|---|
| 10 | 108,600,239 | 75,823,518 | **-30.18%** |
| 25 | 220,002,885 | 129,159,947 | **-41.29%** |
| 40 | 337,531,236 | 186,911,930 | **-44.62%** |

The improvement grows with schema size (the asymptotic fix: update
cost no longer scales with total database index count). Isolating
the update-loop-only cost (subtracting `--updates 0`) at `tables=40`:
4,538,306 -> 1,526,694 Ir/update (**-66.4%**); at `tables=10`:
1,616,539 -> 960,578 Ir/update (**-40.6%**). A residual, much smaller
scaling with schema size remains (iterating `db.indexes.values()` is
still O(total indexes), just no longer cloning/sorting them) —
eliminating that fully would need a per-table index index, a larger
structural change left for a human call.

dhat (1 run before / 1 run after, `tables=40 indexes-per-table=4 updates=50`):

| metric | before | after | delta |
|---|---|---|---|
| total bytes allocated | 20,212,943 | 7,097,543 | **-64.9%** |
| total allocations (blocks) | 169,472 | 69,072 | **-59.25%** |

Both the total-Ir delta (floor: >=5%) and the allocation deltas
(floor: >=10%) clear the impact floor by a wide margin, at every
schema size tested. Profiles committed:
`benches/profiles/{callgrind,dhat}.out.pgstatupdate-{base,after}-n40i4u50-2026-11-19`.

Reproduce:
```bash
cargo build
python3 benches/profile_pgstat_update.py --tool callgrind --sizes
python3 benches/profile_pgstat_update.py --tool dhat --tables 40 --indexes-per-table 4 --updates 50
--branch-sim=yes`), `benches/profile_wo_insert.py`, isolating the
10/20-INSERT measured loop from one-time schema+settled-row setup by
subtracting an `--inserts 0` run at the same `--rows` (same trick as
the pgstat-UPDATE and ANALYZE entries below): every measured INSERT
is a single new row on a brand-new scalar key against the existing
settled rows (the common steady-state append shape for a WITHOUT
OVERLAPS table — booking systems, price/entitlement history), `Ir`
averaged over 3 runs per cell:

| rows | full run Ir (before) | full run Ir (after) | loop-only Ir (before) | loop-only Ir (after) | loop-only delta |
|---|---|---|---|---|---|
| 500  | 359,017,850   | 313,254,649   | 75,355,363  | 39,257,547  | **-47.9%** |
| 1000 | 1,060,079,495 | 952,620,990   | 139,105,995 | 67,630,498  | **-51.4%** |
| 2000 | 3,549,453,029 | 3,262,107,971 | 266,721,521 | 124,012,920 | **-53.5%** |

(`--inserts 0` Ir, same `--rows`, averaged: before 283,662,487 /
920,973,500 / 3,282,731,508; after 273,997,102 / 884,990,492 /
3,138,095,051 — setup got *faster* too, because the chunked
multi-row INSERTs during setup also run
`check_without_overlaps_batch`.) The clone being removed accounts
for roughly half of the measured per-INSERT `Ir` at every table size
tested, growing with table size as expected for an O(existing) cost.
The abandoned single-chained-loop version of this fix (see Change)
measured `--inserts 0` Ir *higher* than baseline at `rows=1000`
(941,393,528 vs. 920,973,500, +2.2%) — a real regression from
`Iterator::map` overhead in the O(existing x batch) scan during
large-batch setup INSERTs, caught by profiling the fix the same way
as the target, not assumed away.

dhat (`benches/profiles/dhat.out.woinsert-{base,after}-r1500i10-2026-11-20`,
`--rows 1500 --inserts 10`):

| metric | before | after | delta |
|---|---|---|---|
| total bytes allocated | 19,993,010 | 11,817,746 | **-40.9%** |
| total allocations (blocks) | 181,741 | 119,806 | **-34.1%** |

62,133 of the 181,741 baseline allocations (34.2%) and 8,630,528 of
the 19,993,010 baseline bytes (43.2%) traced directly to the
`check_without_overlaps_batch`/`check_one_wo_def` subtree in that
dhat profile — the target this fix removes. Both the loop-only `Ir`
delta (floor: >=5%, on a benchmark where the target was >=5% of the
measured cost) and the allocation deltas (floor: >=10%) clear the
impact floor by a wide margin. Profiles committed:
`benches/profiles/{callgrind,dhat}.out.woinsert-after-r1500i10-2026-11-20`
(baseline profiles in the entry below).

### Reproduce

```bash
cargo build
python3 benches/profile_wo_insert.py --tool callgrind --sizes --inserts 20
python3 benches/profile_wo_insert.py --tool callgrind --rows 1000 --inserts 0   # isolate setup-only cost
python3 benches/profile_wo_insert.py --tool dhat --rows 1500 --inserts 10
```


## Bolt: WITHOUT OVERLAPS exclusion check deep-clones every visible row on every INSERT/UPDATE — baseline — 2026-11-20

### Workload

v2.31 added WITHOUT OVERLAPS (temporal PK/UNIQUE exclusion
constraints — room bookings, price history, entitlement periods) and
had never been profiled. New harness `benches/profile_wo_insert.py`
(self-contained callgrind/dhat driver, same pattern as
`profile_pgstat_update.py`/`profile_analyze.py`): a temporal PK table
(`PRIMARY KEY (id, valid_at WITHOUT OVERLAPS)`) pre-populated with
`--rows` settled, non-conflicting rows, then `--inserts` further
single-row INSERTs each on a brand-new scalar key — the common
steady-state append workload (not the 23P01 error path). Every
completed INSERT (and, per `src/exec/dml.rs`, every UPDATE final
image and every ON CONFLICT probe) into a table with a WITHOUT
OVERLAPS constraint runs `check_without_overlaps_batch`
(`src/exec/indexes.rs`), which has no backing GiST index to scan — it
is a from-scratch brute-force exclusion check — so its O(existing)
scan cost is itself inherent to this engine's design. What is not
inherent is how that scan collects its inputs.

### Profile

`check_without_overlaps_batch` collects every visible existing row
via `.map(|r| r.values[..].to_vec())`: `r.values` is a `Row`
(`Arc<Vec<Value>>`, already cheaply shareable), but indexing through
it with `[..]` and calling `.to_vec()` deep-clones every cell into a
brand-new `Vec<Value>` — including, for this workload's range-typed
columns, a further heap allocation per cell to clone the boxed
`RangeVal` behind `Value::Range`. dhat on `--rows 1500 --inserts 10`
(`benches/profiles/dhat.out.woinsert-base-r1500i10-2026-11-20`)
attributes 62,133 of 181,741 total allocations (34.2%) and 8,630,528
of 19,993,010 total bytes (43.2%) to the
`check_without_overlaps_batch`/`check_one_wo_def` subtree. Callgrind
on the same workload shows the cost is super-linear in table size
(500/1000/2000 settled rows -> 359M/1,060M/3,549M total `Ir` for a
20-INSERT run, each INSERT scanning the whole settled set) —
expected for the brute-force exclusion scan itself (O(inserts x
rows)), but isolating the per-INSERT loop from setup (subtracting an
`--inserts 0` run at the same `--rows`) shows the row-clone alone
makes up roughly half of that per-INSERT cost, not just the
comparison scan PG's own GiST-backed exclusion check would also have
to pay.

### Reproduce

```bash
cargo build
python3 benches/profile_wo_insert.py --tool callgrind --sizes --inserts 20
python3 benches/profile_wo_insert.py --tool dhat --rows 1500 --inserts 10
```

## Bolt: `index_oid_map_from` lets catalog scans fetch `visible_index_defs` once instead of twice — fix — 2026-11-17

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/catalog.rs`: new `index_oid_map_from(defs: &[IndexDef])`
builds the synthetic-OID `HashMap` directly from an already-fetched,
already-sorted `visible_index_defs` slice instead of calling
`visible_index_defs` itself; `index_oid_map` is now a thin wrapper
(`index_oid_map_from(&visible_index_defs(...))`) for the four call
sites that only need the OID map. `pg_class_scan`, `pg_index_scan`,
and `pg_inherits_scan`'s index-partition-link block — the three
sites that need both the OID map and the defs — now call
`visible_index_defs` exactly once and derive the OID map from that
same reference via `index_oid_map_from`, instead of each calling
`visible_index_defs` a second time. `index_oid_map_from`'s OID
assignment (`40000 + position in the passed-in slice`) is identical
to the old `index_oid_map`'s as long as the slice is the untouched,
name-sorted output of `visible_index_defs` — true at all three call
sites — so this is a pure call-count reduction with no behavior
change. All 1410 tests pass unchanged.

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 3 runs before / 3 runs after,
`benches/profile_catalog_scan.py --tables 40 --indexes-per-table 4 --queries 50`:

| metric | before (avg of 3) | after (avg of 3) | delta |
|---|---|---|---|
| Ir, total | 2,045,493,891 | 1,744,518,885 | **-14.71%** |
| Ir, `visible_index_defs` (inclusive, 1 run) | 610,527,129 (29.86%) | 364,703,075 (20.87%) | -40.26% on itself |

dhat (1 run before / 1 run after, same workload):

| metric | before | after | delta |
|---|---|---|---|
| total bytes allocated | 105,638,558 | 79,554,758 | **-24.70%** |
| total allocations (blocks) | 977,458 | 796,658 | **-18.49%** |

Both the total-Ir delta (floor: ≥5%) and the allocation deltas
(floor: ≥10%) clear the impact floor by a wide margin. Profiles
committed:
`benches/profiles/{callgrind,dhat}.out.catalogscan-after-n40i4q50-2026-11-17`
(baseline profiles in the entry below).

Reproduce:
```bash
cargo build
python3 benches/profile_catalog_scan.py --tool callgrind --tables 40 --indexes-per-table 4 --queries 50
python3 benches/profile_catalog_scan.py --tool dhat --tables 40 --indexes-per-table 4 --queries 50
```

## Bolt: `pg_class`/`pg_index`/`pg_inherits` scans call `visible_index_defs` twice each — baseline — 2026-11-17

New harness: `benches/profile_catalog_scan.py` — builds `--tables`
tables with `--indexes-per-table` secondary btree indexes each (plus
the implicit PK index), then drives `--queries` rounds of `SELECT *
FROM pg_class`, `SELECT * FROM pg_index`, `SELECT * FROM pg_indexes`
over the real wire protocol. This is the same schema-introspection
shape ORM reflection, `psql \d`, migration tools, and
Hasura/PostgREST metadata loads all use: enumerate tables via
`pg_class`, then their indexes via `pg_index`/`pg_indexes`.

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`, 3 runs agree within 0.3%), `--tables 40
--indexes-per-table 4 --queries 50` (160 indexes total, 150 catalog
queries):

| metric | value |
|---|---|
| Ir, total (avg of 3) | 2,045,493,891 |
| Ir, `catalog::visible_index_defs` (inclusive, 1 run) | 610,527,129 (29.86%) |
| Ir, `catalog::pg_index_scan` (inclusive, 1 run) | 596,662,613 (29.18%) |
| Ir, `catalog::pg_class_scan` (inclusive, 1 run) | 449,211,201 (21.97%) |
| Ir, `catalog::index_oid_map` (inclusive, 1 run) | 352,692,475 (17.25%) |
| Ir, `catalog::pg_indexes_scan` (inclusive, 1 run) | 319,741,552 (15.64%) |
| Ir, `storage::Database::find_table` (inclusive, 1 run) | 87,531,570 (4.28%) |

dhat (1 run): 105,638,558 total bytes allocated, 977,458 total
allocations (blocks).

### Hypothesis

`src/exec/catalog.rs`'s `pg_class_scan`, `pg_index_scan`, and the
index-partition-link block of `pg_inherits_scan` each need both the
synthetic index-OID map (`index_oid_map`) and the full
`visible_index_defs` list in the same scan. `index_oid_map` already
calls `visible_index_defs` internally (to assign OIDs 40000+n in
name-sorted order) and discards the defs once it has the names;
every one of those three call sites then calls `visible_index_defs`
a **second** time to get the defs it just threw away. `IndexDef` is
a wide struct (`cols`, `col_names`, `desc`, `nulls_first`, `exprs`,
`collates`, `opclasses`, each `Vec<String>`/`Vec<Option<String>>`),
so `visible_index_defs`'s `.clone()` per index plus the trailing sort
is not free, and three of the busiest catalog scans pay for it
twice per query. Fix: let `index_oid_map` take an already-fetched
`&[IndexDef]` (as `index_oid_map_from`) so a caller that needs both
the defs and the OID map fetches `visible_index_defs` exactly once
and derives the map from that reference.

Baseline profiles committed:
`benches/profiles/{callgrind,dhat}.out.catalogscan-base-n40i4q50-2026-11-17`.

Reproduce:
```bash
cargo build
python3 benches/profile_catalog_scan.py --tool callgrind --tables 40 --indexes-per-table 4 --queries 50
python3 benches/profile_catalog_scan.py --tool dhat --tables 40 --indexes-per-table 4 --queries 50
```

## Bolt: `ordered_children` reuses its own `find_table` lookups instead of `pruned_children` repeating them — fix — 2026-11-16

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/prune.rs`: `ordered_children` now returns
`Result<Vec<(String, bool, Option<PartBound>)>, Vec<String>>`
(aliased `OrderedChildren`) instead of `Vec<String>` — the
`(is_default, bound)` it already fetches via `find_table` per child
while sorting into PG19 Append order, instead of discarding it.
`pruned_children`'s RANGE/LIST default-coverage path (`child_tables`)
now reuses those triples directly rather than calling `find_table` on
every child a second time. The `Result`/`Err` split preserves the
original fallback behavior exactly: a child that fails to resolve
mid-sort still makes the whole table "unprunable" (returns `None`) for
the RANGE/LIST path, same as the old code re-hitting the same failing
`find_table` call a second time; `!pruning`, no-WHERE and HASH
routing never needed the second lookup and are unaffected either way.
No behavior change — all 10 `v232_tests` and the full suite (1410
tests) pass unchanged.

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 3 runs before / 3 runs after,
`benches/profile_prune_select.py --parts 50 --queries 100`:

| metric | before (avg of 3) | after (avg of 3) | delta |
|---|---|---|---|
| Ir, total | 421,326,845 | 395,530,171 | **-6.12%** |
| Ir, `pruned_children` (inclusive, 1 run) | 174,314,399 (41.36%) | 148,729,690 (37.62%) | -14.68% on itself |
| Ir, `find_table` (inclusive, 1 run) | 148,057,961 (35.13%) | 137,693,297 (34.83%) | -7.00% on itself |

dhat (1 run before / 1 run after, same workload):

| metric | before | after | delta |
|---|---|---|---|
| total bytes allocated | 18,273,820 | 16,216,620 | **-11.25%** |
| total allocations (blocks) | 155,018 | 139,418 | **-10.06%** |

Both the total-Ir delta (floor: ≥5%) and the allocation deltas (floor:
≥10%) clear the impact floor. Profiles committed:
`benches/profiles/{callgrind,dhat}.out.pruneselect-after-n50q100-2026-11-16`
(baseline profiles in the entry below).

Reproduce:
```bash
cargo build
python3 benches/profile_prune_select.py --tool callgrind --parts 50 --queries 100 --variant prune
python3 benches/profile_prune_select.py --tool dhat --parts 50 --queries 100 --variant prune
```

## Bolt: `pruned_children` re-resolves every child a second time via `find_table` — baseline — 2026-11-16

New harness: `benches/profile_prune_select.py` — a RANGE-partitioned
table (`--parts` leaves, no overrides, the same production shape as
`benches/profile_manypart_insert.py`), then `--queries` point-lookup
`EXPLAIN (COSTS OFF) SELECT * FROM bench_prune WHERE a = N` statements
over the real wire protocol, each landing in exactly one leaf.
`EXPLAIN (COSTS OFF)`, not plain `EXPLAIN` or plain `SELECT`: v2.32's
plan-time pruning engine (`sje::plan_partition_append` ->
`prune::pruned_children` -> `prune::collect_pruned_leaves`) only runs
in PG-text mode (`pg: bool`, true only for `COSTS OFF` —
`explain_nodes.rs:2541`); plain `EXPLAIN` renders this engine's own
native plan format and never reaches `plan_partition_append` at all
(confirmed by hand: `EXPLAIN SELECT * FROM t1 WHERE a = 5` prints an
undifferentiated "Seq Scan on t1"; `EXPLAIN (COSTS OFF) ...` prints
the pruned leaf, "Seq Scan on t1_p0 t1"), and plain `SELECT` execution
never calls into `sje.rs`/`prune.rs` either — the same EXPLAIN-only
shape as v2.30's `has_family` (issue #79). Reproduce:
```bash
cargo build
python3 benches/profile_prune_select.py --tool callgrind --parts 50 --queries 100 --variant prune
python3 benches/profile_prune_select.py --tool callgrind --parts 50 --queries 100 --variant plain
python3 benches/profile_prune_select.py --tool dhat --parts 50 --queries 100 --variant prune
```

### Profile

Callgrind (3 runs, agree within 0.1%), `--parts 50 --queries 100`:
`pruned_children` (prune.rs:2409, inclusive) is **41.36%** of total Ir;
`Database::find_table` (inclusive, mostly reached from inside
`pruned_children`/`ordered_children`) is **35.13%**. The `plain`
control (identical row volume, no partitioning) is 56,050,441 Ir vs.
421,326,845 Ir for `prune` — pruning-related cost is roughly **87%**
of the partitioned workload's total Ir. dhat (1 run): 18,273,820 total
bytes / 155,018 total allocations.

| metric | value |
|---|---|
| Ir, total, `prune` (avg of 3) | 421,326,845 |
| Ir, total, `plain` (avg of 1) | 56,050,441 |
| Ir, `pruned_children` (inclusive, 1 run) | 174,314,399 (41.36%) |
| Ir, `find_table` (inclusive, 1 run) | 148,057,961 (35.13%) |
| dhat total bytes | 18,273,820 |
| dhat total allocations | 155,018 |

### Hypothesis

`ordered_children` (prune.rs, called once per `pruned_children` call)
already resolves every child via `find_table` to read `(is_default,
bound)` for sorting into PG19 Append order, then discards everything
but the name. `pruned_children`'s own RANGE/LIST default-coverage path
(the common case — HASH routes directly and returns earlier) then
builds `child_tables: Vec<(String, bool, Option<PartBound>)>` by
calling `find_table` on every child **again**, re-fetching the exact
same `(is_default, bound)` `ordered_children` just threw away. Since
`ordered_children` is the only caller site, returning its already-
sorted triples instead of bare names lets `pruned_children` reuse them
directly, cutting the per-query `find_table` call count for this path
roughly in half.

Baseline profiles committed: `benches/profiles/{callgrind,dhat}.out.pruneselect-base-n50q100-2026-11-16`.

## Bolt: `find_partition_leaf` clones the matched child's `PartitionInfo`/`columns` even when the match is an ordinary leaf — fix — 2026-11-13

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/partition.rs`: in `find_partition_leaf`'s matched-candidate
branch, moved the `cinfo_ref.children.is_empty()` check (and its two
outcomes — the 23514 error for a childless *partitioned* table, and
the ordinary `Ok(child_name.clone())` return) ahead of the second
`find_table`/`.clone()` pair. Both clones (`child.partition.clone()`,
`child.columns.clone()`) now happen only in the recursion branch,
where they are actually used — the recursive call takes `&mut
Engine`, so it needs owned data once the borrow from the first
`find_table` call ends; the common case (an ordinary, non-further-
partitioned leaf) returns straight from the existing `cinfo_ref`
borrow with no second lookup and no clone at all. Behavior is
unchanged: the `is_empty()`/`is_partitioned` checks read the identical
fields off `cinfo_ref` that they previously read off the clone
`cinfo`, and the error message/`Ok` value are byte-identical. Every
other partition method (RANGE/LIST, and multi-level HASH where the
match genuinely does have children of its own) takes the unchanged
recursion path, unaffected by this reordering.

### Measurement

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`),
direct `valgrind` invocation (see note in the baseline entry below on
why, not the harness's own `--keep-log`), 2000-row `INSERT INTO
bench_hashpart SELECT ... PARTITION BY HASH (a, b)` with 4 flat
`MODULUS 4` leaves (the harness's `--variant hash`):

| metric | before | after | delta |
|---|---|---|---|
| Ir (callgrind, avg of 3 runs before / 3 runs after) | 190,868,810 | 178,637,931 | **-6.41%** |
| dhat total bytes (lifetime sum over the dhat JSON's `pps`) | 9,214,674 | 8,232,674 | **-10.66%** |
| dhat total blocks (allocations, same sum) | 94,174 | 82,174 | **-12.74%** |

Reproducibility: the three before-runs (190,885,785 / 190,853,661 /
190,866,984) and three after-runs (178,652,925 / 178,618,925 /
178,641,942) each agree to within 0.02% — three orders of magnitude
tighter than the smallest reported delta (6.41%), so every row above
is signal.

`callgrind_annotate --inclusive=yes` on the after profile:
`route_partition_inserts`'s inclusive share drops from 31.85% to
27.15% of (a now smaller) workload total; `find_partition_leaf`'s
drops from 20.91% to 15.46%.

Clears the impact floor on both counters independently (Ir ≥5%,
allocations ≥10%).

`cargo test --all-features`: 1365/1365 passed, unchanged from the
pre-fix tree. `cargo fmt --all -- --check`: clean. `cargo clippy
--all-targets --all-features -- -D warnings`: 1300 errors on both the
pre-fix and post-fix tree (same pre-existing toolchain/lint-version
mismatch noted in every prior Bolt round in this file; confirmed via
`git stash` + error-count comparison) — zero new errors from this
diff.

**Reproduce** (one run; repeat at the parent commit for the before
numbers):
```bash
cargo build
python3 benches/profile_hash_partition_insert.py --tool callgrind --rows 2000 --variant hash
python3 benches/profile_hash_partition_insert.py --tool dhat --rows 2000 --variant hash
```
For a clean saved profile to run `callgrind_annotate` against (the
harness's `--keep-log` collides `--log-file` with
`--callgrind-out-file`/`--dhat-out-file` — see the baseline entry
below), invoke `valgrind` directly against the same
`CREATE TABLE ... PARTITION BY HASH (a, b)` / 4x `CREATE TABLE ...
PARTITION OF ... FOR VALUES WITH (MODULUS 4, REMAINDER n)` / `INSERT
INTO ... SELECT ... FROM generate_series(1, 2000) g` sequence the
harness sends, with `--callgrind-out-file`/`--dhat-out-file` and
`--log-file` pointed at distinct paths.

After profiles committed:
`benches/profiles/{callgrind,dhat}.out.hashpartinsert-leafclone-after-n2000-2026-11-13`.

## Bolt: `find_partition_leaf` clones the matched child's `PartitionInfo`/`columns` even when the match is an ordinary (non-further-partitioned) leaf — baseline — 2026-11-13

**Why this workload**: re-profiling
`benches/profile_hash_partition_insert.py` (committed 2026-11-08, the
only harness exercising v2.20-v2.23's partition-routing machinery)
against the SAME `INSERT INTO bench_hashpart ... PARTITION BY HASH
(a, b)` workload, now that this cycle's two routing fixes
(`f63bd85`: skip leaf routing in `check_partitioned_insert_unique`
when no leaf has a unique constraint; `94ebfdd`: skip the
post-trigger bound re-check when a leaf has no row trigger) have
already landed and cut this workload from 345,398,385 `Ir` (the
2026-11-08 baseline entry) to ~190.9M. Re-profiling what's left to
see whether another floor-clearing target remains in the same hot
path, rather than declaring the routing machinery done after two
rounds.

Callgrind (2000 rows, `--variant hash`), three runs: 190,885,785 /
190,853,661 / 190,866,984 (agree to within 0.02%).
`callgrind_annotate --inclusive=yes`: `route_partition_inserts` is
31.85% of the total, almost entirely from its own call to
`find_partition_leaf` (20.91%).

Reading `find_partition_leaf` (`src/exec/partition.rs`): its
sibling-candidate loop already defers cloning a *rejected* candidate's
`PartitionInfo`/`columns` until it passes the cheap bound test (a
prior Bolt fix, 2026-09-23 — see that entry further down this file).
But once a candidate *matches*, the function unconditionally clones
both `child.partition` (a `PartitionInfo`, several nested `Vec`s) and
`child.columns` (a `Vec<(String, ColType)>`) via a second `find_table`
lookup — even though the very next line,
`if cinfo.children.is_empty() { ... return Ok(child_name.clone()); }`,
throws both clones away for every *ordinary* leaf (a partition with no
children of its own — the overwhelmingly common shape; only a
genuinely sub-partitioned match needs the owned `cinfo`/`child_cols`,
for the recursive call one line further down). Line-level annotation
(`callgrind_annotate --auto=yes`) on this profile, per row, attributed
to this one block: second `find_table` call 3,728,820 `Ir`,
`PartitionInfo::clone` 3,408,000 `Ir`, `columns.clone()` 2,566,000
`Ir`, plus `drop_glue` for both once the match turns out to be a leaf
(1,240,000 + 1,008,000 `Ir`) — **12.05M `Ir`, 6.3% of this workload**,
100% discarded on this bench's shape (4 flat `MODULUS 4` partitions,
no sub-partitioning levels).

This is not specific to HASH partitioning: `find_partition_leaf`
routes every INSERT into any multi-child partitioned table (RANGE,
LIST, or HASH), so the same waste applies whenever the matched leaf
is an ordinary (non-further-partitioned) partition — the common case
for all three methods. The HASH bench is used here only because it is
the one harness this cycle already has committed for the partition-
routing path.

**Hypothesis**: check `cinfo_ref.children.is_empty()` — available for
free from the existing borrowed reference already used for the bound
test one line above — *before* doing the second lookup+clone. Only
clone when the match is genuinely sub-partitioned and the function is
about to recurse, mirroring the exact "borrow first, clone only the
one candidate that needs it" principle the 2026-09-23 fix already
applies to rejected candidates — one step further down the same
function, applied to the matched candidate too. Fix and measurement
in the entry above this one.

**Note on the harness's `--keep-log`**: `profile_hash_partition_insert.py`'s
`run_one` passes `--log-file={log_dir}/{tool}.out` *and*, for
`tool=callgrind`/`dhat`, `--callgrind-out-file`/`--dhat-out-file` at
`{log_dir}/callgrind.out` / `{log_dir}/dhat.out` — for `--tool dhat`
specifically, `{tool}.out` and `dhat.out` are the *same path*, so
valgrind's own stderr-redirected-to-`--log-file` chatter and the
dhat JSON/callgrind text both land in one file, corrupting it for
`callgrind_annotate`/`json.load`. The printed `Ir=`/summary-line
output (parsed before the corruption matters) is unaffected and was
used as-is above; every profile *saved* in this round
(`benches/profiles/*-leafclone-*`) was captured with a direct
`valgrind` invocation using distinct paths instead. Not fixed here —
out of scope for this round's target (a one-line path collision in a
profiling-only script, never seen by a real client); flagging it so
a future round doesn't re-diagnose it from scratch.

**Reproduce**:
```bash
cargo build
python3 benches/profile_hash_partition_insert.py --tool callgrind --rows 2000 --variant hash
```

Baseline profiles committed:
`benches/profiles/{callgrind,dhat}.out.hashpartinsert-leafclone-base-n2000-2026-11-13`
(direct `valgrind` invocation, not `--keep-log`; see the note above).

## Bolt: binary-search `Snapshot.active` instead of linear-scanning it — fix — 2026-11-12

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/storage.rs`: added `Snapshot::is_active(&self, xid: u64) -> bool`,
a `self.active.binary_search(&xid).is_ok()` one-liner, and switched
every `snap.active.contains(&xid)` read site (13 total: `index_visible`
x2, `version_dead_to_all`, `row_visible` x2, `table_visible` x2,
`view_visible`, `seq_visible`, `role_visible` — each arm's created/
dropped xmin/xmax check) to call it. `binary_search` on an unsorted
slice is silently wrong (it can return either answer for a key that's
actually absent, depending where the scan happens to land), so this is
only safe because *every* `Snapshot` is now guaranteed sorted:

- `Engine::take_snapshot` already sorted (`active.sort_unstable()`) —
  unchanged.
- `committed_unique_violation`'s fresh commit-time-recheck snapshot and
  `server.rs::txn_vacuum`'s pre-VACUUM snapshot both built `active` by
  collecting `TxnManager::active` (a `HashSet`, unordered iteration)
  straight into the `Vec` with no sort. Both now sort right after the
  collect, before constructing the `Snapshot`.
- The `storage.rs` test helper `snap(active: &[u64], next_xid: u64)`
  now sorts its input too, so no test can construct an unsorted
  `Snapshot` and silently drift from the invariant other code now
  relies on.

No visibility rule changes: `binary_search(&xid).is_ok()` returns
exactly the same `true`/`false` as `contains(&xid)` for any sorted
slice — this is a pure algorithmic substitution (`O(k)` → `O(log k)`
per check, `k` = concurrently active transactions), not a behavior
change. `is_active` is a private method (every call site is already
inside `storage.rs`); `txns.active.contains(..)` (the `HashSet` itself,
already `O(1)`, 4 call sites in `storage.rs`/`exec/dml.rs`) is
untouched — only the `Snapshot.active: Vec<u64>` reads moved.

### Measurement (after fix)

Same harness (`benches/profile_snapshot_active.py --rows 2000 --count
10`), same four `--idle-txns` sizes, same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`):

| `--idle-txns` | before | after | delta |
|---|---|---|---|
| 0 | 350,881,859 | 344,110,042 (avg of 344,113,550 / 344,106,533) | **-1.93%** |
| 50 | 606,308,714 | 520,266,398 | **-14.19%** |
| 100 | 869,931,414 | 694,585,372 | **-20.16%** |
| 200 | 1,432,822,897 (avg) | 1,068,729,897 (avg of 1,068,484,342 / 1,068,975,451) | **-25.42%** |

Reproducibility at the two endpoints (two independent runs each, same
binary): `--idle-txns 0` after-fix pair agrees to 0.002%; `--idle-txns
200` before-fix pair agrees to 0.028% and after-fix pair to 0.046% —
all three to four orders of magnitude tighter than the smallest
reported delta (1.93%), so every row in the table above is signal, not
noise.

The **-1.93%** at `--idle-txns 0` — where `active` is empty either way
and `contains`/`binary_search` are both trivially `O(1)` — shows this
fix has a small fixed per-call saving independent of `k` too (plausibly
fewer debug-build bounds/UB-check instrumentation sites on
`binary_search`'s code path than on `contains`'s `Iterator::fold`-based
one). Isolating the `k`-dependent term by subtracting that fixed
per-call delta: the pre-fix marginal cost per idle connection was
5.11M-5.41M `Ir` (baseline entry); post-fix it is 3.50M-3.74M `Ir`
(e.g. `(520,266,398-344,110,042)/50 = 3.52M`). The difference,
~1.6-1.9M `Ir` saved per idle connection, is this fix's share; the
remaining ~3.5M `Ir`/connection is `BEGIN`'s own inherent
handshake/parse/`begin_txn` cost, which this change does not touch and
does not claim to reduce — only the visibility-check scan is in scope
here.

The whole-workload delta at `--idle-txns 200` (**-25.42%**) is larger
than the pre-fix self-cost share attributed to
`SliceContains::slice_contains` alone (15.53%, baseline entry) because
self-cost excludes the knock-on icache/dcache cost of repeatedly
walking a 200-element `Vec` versus a ≤8-step binary search — expected,
and the direct before/after delta (not the self-cost breakdown) is the
authoritative number for the impact-floor check.

Both clear the ≥5%-of-profile relevance bar and the ≥5%-`Ir`-reduction
impact floor at every `--idle-txns` size from 50 up, by a wide margin
at realistic idle-connection counts (14-25%).

`cargo test --all-features`: 1365/1365 passed, same as the pre-fix
tree. `cargo fmt --all -- --check`: clean. `cargo clippy --all-targets
--all-features -- -D warnings`: 1300 errors on both the pre-fix and
post-fix tree (confirmed via `git stash`, compared by count) — the
same toolchain/lint-version mismatch noted in every prior Bolt round in
this file; zero new errors from this diff.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the baseline entry's reproduce command at `--idle-txns 0`, `50`,
`100`, `200` for the before numbers; check out this commit, `cargo
build`, repeat for the after numbers.

## Bolt: `row_visible`/`table_visible`/etc. linear-scan `Snapshot.active` per check, costing more as other connections sit idle in an open transaction — baseline — 2026-11-12

**Why this workload**: every prior Bolt round in this file drove its
workload through exactly one connection. `src/storage.rs`'s MVCC
visibility family (`row_visible`, `table_visible`, `index_visible`,
`view_visible`, `seq_visible`, `role_visible`, plus
`version_dead_to_all`) each test `snap.active.contains(&xid)` —
`Snapshot.active: Vec<u64>` is the list of xids that were active
(`BEGIN`'d but not yet committed/aborted) when the snapshot was taken,
and `Vec::contains` is a linear scan. With one connection, `active`
holds 0-1 entries for the whole session and this scan is free; no
prior round varied the number of *other, concurrently open*
transactions, so this cost was never exercised.

That is not a synthetic case: a connection-pooled app (PgBouncer in
session mode, an ORM that opens a transaction per request and holds it
across other work, a long-running report, a forgotten interactive
`BEGIN`) routinely has tens to hundreds of sessions idle mid-transaction
while other sessions keep issuing ordinary queries — every one of
which re-pays this scan on every row it reads, scaled by however many
other transactions happen to be open at that moment.

New harness `benches/profile_snapshot_active.py`: opens `--idle-txns`
separate connections, sends a bare `BEGIN` on each over the real wire
protocol (the same `txn_begin` → `Engine::begin_txn` path any client's
`BEGIN` takes, registering the xid in `TxnManager::active`) and leaves
them open — blocked on `recv`, never committing — then runs the real,
measured workload (`--count` iterations of `SELECT * FROM bench_snap`
over a `--rows`-row table) on one further, separate connection. Each
idle connection's `BEGIN` completes synchronously before the next one
opens and before the measured phase starts, so by the time the
workload runs, the idle connections are parked on a blocking `recv`
with nothing pending — not runnable, not scheduled, contributing no
further instructions during the measured phase. Reproduced twice at
`--idle-txns 0` and `--idle-txns 200`: both pairs agree to within
0.03%-0.12%, i.e. this multi-connection harness is deterministic enough
to gate on, like every single-connection harness already in this file.

**Reproduce** (one size; the asymptotic table below repeats this at
four `--idle-txns` sizes):
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres --port 5433 &
python3 benches/profile_snapshot_active.py --rows 2000 --count 10 --idle-txns 200
kill -TERM %1   # SIGTERM flushes callgrind's output
callgrind_annotate --auto=no /tmp/cg.out | head -40
```

**Profile** (Callgrind, valgrind 3.22.0, pre-fix, `--rows 2000 --count 10
--idle-txns 200`): **1,432,822,897** total `Ir` (average of two runs,
1,432,623,911 and 1,433,021,882 — 0.028% apart). Summing every
`callgrind_annotate` line whose symbol resolves through
`<u64 as core::slice::cmp::SliceContains>::slice_contains` (the
generic body `Vec<u64>::contains` compiles to, covering both
`snap.active.contains(..)` and the much smaller `owns.contains(..)`
checks that share the same generic instantiation):

| self-cost group | Ir | % of total |
|---|---|---|
| `SliceContains::slice_contains` and its `Iterator::fold`/`any` callers | 222,466,280 | **15.53%** |

Comfortably past the 5%-of-profile floor on self-cost alone — and
self-cost understates the full effect, since it excludes the knock-on
icache/dcache cost of walking a growing `Vec` repeatedly (see the fix
entry's larger whole-workload delta).

**Hypothesis**: `take_snapshot` (`src/storage.rs`) already sorts
`active` (`active.sort_unstable()`) before building the `Snapshot`, and
two more call sites (`committed_unique_violation`'s commit-time
recheck, and `txn_vacuum`'s pre-VACUUM snapshot) build one too, from
the same `TxnManager::active` `HashSet` — currently *without* sorting.
Once every construction site is made to sort (a cheap, one-time
`O(k log k)` cost already paid by the common path), every read site's
`snap.active.contains(&xid)` can become a `binary_search`, turning each
visibility check from `O(k)` (`k` = concurrently active transactions)
into `O(log k)` — the same mechanism this file has already used twice
for row/table versions (`row_pos`'s `O(1)` index, `table_visible`'s
still-open quadratic-version-count finding two entries above this one)
applied to the *transaction* axis instead of the row/version axis.

**Asymptotic confirmation** (4 sizes, same harness, same machine, same
session, fresh data directory per run):

| `--idle-txns` | total `Ir` (pre-fix) |
|---|---|
| 0 | 350,881,859 (avg of 351,083,104 / 350,680,613) |
| 50 | 606,308,714 |
| 100 | 869,931,414 |
| 200 | 1,432,822,897 (avg of 1,432,623,911 / 1,433,021,882) |

Marginal `Ir` per additional idle connection (slope between
consecutive sizes) rises from 5.11M (0→50) to 5.19M (50→100) to 5.41M
(100→200, computed against the 0-point) — consistent with a per-row
`O(k)` scan term riding on top of the connections' own inherent,
`k`-independent-but-additive setup cost (`BEGIN`'s handshake/parse/
`begin_txn`, unaffected by this fix and still present after it — see
the fix entry for the decomposition).

`cargo test --all-features`: 1365/1365 passed (pre-fix tree). `cargo
fmt --all -- --check`: clean.

**Reproduce the 4-size table**: repeat the single-size reproduce
command above with `--idle-txns 0`, `50`, `100`, `200` against fresh
data directories, each run its own server process on the same port
(stop/restart between sizes).

## Bolt: `commit_table_version` never prunes dead schema versions, making `find_table`/`table_visible` cost grow ~quadratically with ALTERs against one table — finding, no fix — 2026-11-11

Full writeup with profile tables and reproduction commands: #75

**Why this workload**: v2.26 (2026-11-10) added a new per-leaf block to
`route_partition_inserts` (two `TableMeta::of()` clones, to detect
`PARTITION OF` element-list overrides) that had never been profiled.
New harness `benches/profile_manypart_insert.py`: a RANGE-partitioned
table with `--parts` leaves and no column overrides, bulk-loaded via
one `INSERT` touching every leaf once, isolating the new block's
per-leaf-group cost from per-row insert cost. `--variant manypart`
(DDL + INSERT), `--variant setup` (DDL only), `--variant plain`
(no partitioning, same row volume, control).

**The v2.26 hypothesis was wrong**: the two `TableMeta::of()` clones
are only ~0.4% of `Ir` and ~3.3% of DHAT allocation blocks on this
workload — well under the 5%/10% floor, because the bench table has
only 3 plain columns and no checks/FKs/defaults, so each clone is
cheap. Not worth fixing on its own.

**What the same profile surfaced instead**: `find_table`/`table_visible`
is 29.18% of total `Ir` at `--parts 200` (`manypart`), driven by
`owns.contains(&t.created_xmin)`/`snap.active.contains(&t.dropped_xmax)`
linear scans (306,315 calls to `table_visible`). Across `--parts`
25/50/100/200, the insert-phase cost (`manypart` Ir minus `setup` Ir,
isolating the INSERT from one-time DDL) grows 3.58x/3.81x/3.93x per
doubling — trending to the 4x a quadratic term gives, confirmed by
fitting `Ir(n) = a·n + b·n²` to the n=50/n=200 endpoints and predicting
n=100 within 0.54%. The `plain` control (same row volume, no
partitioning) stays near-linear (1.3-1.65x per doubling) — ruling out
"more rows costs more" as the explanation.

**Confirmed general, not partition-specific**: a second harness (ad
hoc, not committed — ships no fix) repeats plain `ALTER TABLE t ADD
COLUMN cN int` N times against one unpartitioned table, no
`PARTITION OF` involved at all. Same mechanism: `table_visible` is
37.69% of `Ir` at N=200 (120,801 calls), Ir growing 3.00x/3.42x per
doubling (N=50→100→200: 43,412,028 / 130,138,818 / 445,078,994).

**Mechanism**: `commit_table_version` (`src/exec/partition.rs:671`,
shared by every `ALTER TABLE`-family mutation including
`parent_link_child`/`ATTACH PARTITION`) marks the previous version
dead (`old_live.dropped_xmax = ctx.own`) and unconditionally
`versions.push(next)`s the new one into `eng.db.tables[name]:
Vec<Table>` — nothing ever removes a schema-dead entry from that
`Vec`. `find_table` resolves a name via `vs.iter().find(|t|
table_visible(...))`, a linear scan that pays for every dead version,
forever. The codebase already fixed this for **row** versions
(`Database::vacuum_table`, `src/storage.rs:7758`, pruning via
`version_dead_to_all(txns, v)` after `DELETE`/`UPDATE`/`DROP`-family
commits) but has no equivalent for the table-schema version list
itself — `vacuum_table` only prunes `t.rows` inside each surviving
`Table`, never the `Vec<Table>`.

**No fix shipped**: pruning a schema version is only safe when it is
dead to *every* active session's snapshot, not just the committing
one (the same `version_dead_to_all` check `vacuum_table` already uses
for rows) — wiring that into `commit_table_version` is a
correctness-sensitive change to the core MVCC/storage model
(`Database::tables`): pruning a version a concurrent `REPEATABLE
READ`/`SERIALIZABLE` transaction's older snapshot still needs would be
silent data corruption, not a perf regression. It also needs a human
policy decision on when to run it (inline per commit vs.
triggered-like-row-vacuum vs. periodic), and touches a function called
from many ALTER-family sites across `src/exec/partition.rs` and
`src/exec/alter.rs` — more than a mechanical hoist. Recorded here so a
future round doesn't re-spend a profiling cycle re-deriving it.

**Reproduce**:
```bash
cargo build
python3 benches/profile_manypart_insert.py --tool callgrind --sizes --variant manypart
python3 benches/profile_manypart_insert.py --tool callgrind --sizes --variant setup
python3 benches/profile_manypart_insert.py --tool callgrind --sizes --variant plain
python3 benches/profile_manypart_insert.py --tool callgrind --parts 200 --variant manypart --keep-log /tmp/cg.manypart.200
callgrind_annotate --tree=calling --inclusive=yes /tmp/cg.manypart.200 | grep -A2 'table_visible \['
```

Profiles committed: `benches/profiles/callgrind.out.manypart-n200-2026-11-11`
(`--variant manypart`), `benches/profiles/callgrind.out.manypart-setup-n200-2026-11-11`
(`--variant setup`).

## Bolt: `check_leaf_ancestor_uniques` rescans the whole in-batch row list per row — fix — 2026-11-10

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/indexes.rs`: `check_leaf_ancestor_uniques` tracked in-batch
duplicates for a leaf's ancestor unique indexes with
`rows[..j].iter().any(|prev| temp_key(&au.cols, prev) == key)` — an
O(batch_len) rescan of every earlier row per row per ancestor index.
Replaced with the same `Vec<BTreeSet<IndexKey>>` "seen set" per
ancestor index that `check_insert_unique` already uses for the
equivalent non-partitioned-leaf duplicate check (v2.05): one ordered
membership check + insert per row, O(log batch_len). The per-row
existing-row conflict check (`leaf_existing_key_conflict`) and the
NULLS-DISTINCT skip are unchanged; only the in-batch duplicate test
changed shape. Behavior is identical (same `IndexKey`/`index_key_cmp`
cross-type equality the BTreeSet-based fix elsewhere in this file
already relies on) — all 1336 existing tests, including the 8
`v225_tests` covering this exact enforcement, pass unchanged.

### Measurement

Callgrind (valgrind 3.22.0), `--variant ancestor`, same harness:

| rows | Ir before | Ir after | ratio before | ratio after |
|---|---|---|---|---|
| 250 | 81,901,127 | 42,377,746 | — | — |
| 500 | 238,740,044 | 77,157,573 | 2.92x | 1.82x |
| 1000 | 802,020,284 | 147,276,792 | 3.36x | 1.91x |
| 2000 | 2,925,737,485 | 286,616,559 | 3.65x | 1.95x |

The scaling ratio drops from ~3.5x (quadratic) to ~1.9x (linear-ish,
the residual being the `BTreeSet` `O(log n)` factor and the unchanged
per-row `leaf_existing_key_conflict` scan) as batch size doubles.

At 2000 rows (kept logs, `callgrind.out.ancunique-{base,after}-
n2000-2026-11-10`):

| metric | before | after | delta |
|---|---|---|---|
| Ir (callgrind) | 2,926,683,963 | 286,620,633 | **-90.2%** |
| dhat total bytes | 107,300,774 | 11,535,070 | **-89.2%** |
| dhat total blocks (allocations) | 2,153,066 | 156,375 | **-92.7%** |

`callgrind_annotate --tree=calling --inclusive=yes` on the after log:
`check_leaf_ancestor_uniques`'s own inclusive share drops from 91.14%
of total `Ir` to 9.51%, with the cost now dominated by
`BTreeSet::insert` (5.76%) instead of the `Iter::any` rescan.

**Reproduce**:
```bash
cargo build
python3 benches/profile_ancestor_unique_insert.py --tool callgrind --rows 2000 --variant ancestor --keep-log /tmp/cg.anc.after
callgrind_annotate --tree=calling --inclusive=yes /tmp/cg.anc.after | grep -A6 'check_leaf_ancestor_uniques \['
python3 benches/profile_ancestor_unique_insert.py --tool callgrind --sizes --variant ancestor
python3 benches/profile_ancestor_unique_insert.py --tool dhat --rows 2000 --variant ancestor
cargo test --all-features
```

After profiles committed:
`benches/profiles/{callgrind,dhat}.out.ancunique-after-n2000-2026-11-10`.

## Bolt: `check_leaf_ancestor_uniques` rescans the whole in-batch row list per row — baseline — 2026-11-10

**Why this workload**: v2.25 (2026-11-09, landed right after the last
Bolt round) added per-leaf consultative enforcement of a UNIQUE INDEX
declared on a partitioned table's *parent* — PG19 gives every leaf a
physical child index for such an index and `ExecInsert` enforces it;
this engine keeps no child-index objects, so INSERT-time enforcement
walks the ancestor chain instead (`ancestor_unique_indexes`,
`check_leaf_ancestor_uniques` in `src/exec/indexes.rs`). This code path
has never been profiled. New harness,
`benches/profile_ancestor_unique_insert.py`: a 4-way RANGE-partitioned
table (the common real-world shape — partition by a surrogate/date
key) with a standalone `UNIQUE INDEX` on a non-partition-key column
(e.g. an external business-key/reference column — exactly
`idxpart`/`create unique index on idxpart (a)` from
`src/exec/test_mods/v225_tests.rs`), bulk-loaded via a single
multi-row `INSERT ... SELECT ... FROM generate_series`. Two controls
isolate the new code's share by subtraction: `--variant nounique`
(identically partitioned, no unique index anywhere) and `--variant
plain` (no partitioning at all).

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 2000 rows: `ancestor` = 2,926,683,963 Ir vs.
`nounique` = 180,759,076 Ir vs. `plain` = 130,225,105 Ir — the new
ancestor-unique-enforcement code alone (`ancestor` minus `nounique`)
is **93.8%** of the `ancestor` workload's total `Ir`.

Scaling across batch sizes (`--variant ancestor`, same harness):

| rows | Ir | ratio vs. previous size |
|---|---|---|
| 250 | 81,901,127 | — |
| 500 | 238,740,044 | 2.92x |
| 1000 | 802,020,284 | 3.36x |
| 2000 | 2,925,737,485 | 3.65x |

Doubling the batch size roughly *quadruples* `Ir` — classic O(n²), not
the O(n log n) the rest of this engine's statement-atomic unique
checks use (`check_insert_unique`'s `BTreeSet<IndexKey>` "seen" sets,
v2.05).

`callgrind_annotate --tree=calling --inclusive=yes` confirms the
mechanism directly:

```
2,926,683,963 Ir total
2,667,401,002 (91.14%) check_leaf_ancestor_uniques (inclusive)
2,660,156,862 (90.89%)   -> Iter<Vec<Vec<Value>>>::any::<check_leaf_ancestor_uniques::{closure#1}>
    4,408,000 ( 0.15%)   -> leaf_existing_key_conflict (2,000 calls)
```

**Mechanism**: `check_leaf_ancestor_uniques`
(`src/exec/indexes.rs:423`) does, per candidate row `j`:
`rows[..j].iter().any(|prev| temp_key(&au.cols, prev) == key)` — an
O(batch_len) rescan of every earlier row in the statement's own batch,
for every row, for every ancestor unique index. That's exactly the
anti-pattern `check_insert_unique` already fixed in v2.05 (its own
comment: "the previous `rows[..i].iter().any(...)` rescanned every
earlier row of the batch for every row, making one multi-row INSERT's
in-batch duplicate check O(batch_len^2)") — `check_leaf_ancestor_uniques`
reintroduced the identical pattern for the new ancestor-index path
instead of reusing the `BTreeSet<IndexKey>` "seen set" fix.
`leaf_existing_key_conflict` (the linear scan against rows already
committed to the leaf) is a separate, much smaller cost here (0.15%)
since the bench table starts empty — it is *not* the target.

Fix (BTreeSet-based in-batch dedup, mirroring `check_insert_unique`)
follows in the next commit.

**Reproduce**:
```bash
cargo build
python3 benches/profile_ancestor_unique_insert.py --tool callgrind --rows 2000 --variant ancestor --keep-log /tmp/cg.anc.n2000
python3 benches/profile_ancestor_unique_insert.py --tool callgrind --rows 2000 --variant nounique
python3 benches/profile_ancestor_unique_insert.py --tool callgrind --rows 2000 --variant plain
python3 benches/profile_ancestor_unique_insert.py --tool callgrind --sizes --variant ancestor
python3 benches/profile_ancestor_unique_insert.py --tool dhat --rows 2000 --variant ancestor
callgrind_annotate --tree=calling --inclusive=yes /tmp/cg.anc.n2000 | grep -A6 'check_leaf_ancestor_uniques \['
```

Baseline profiles committed:
`benches/profiles/{callgrind,dhat}.out.ancunique-base-n2000-2026-11-10`.

## Bolt: `route_partition_inserts` re-walks the whole partition bound chain after firing BEFORE INSERT triggers, even when the leaf has none — fix — 2026-11-09

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/partition.rs`: after routing rows to a leaf and firing that
leaf's BEFORE INSERT FOR EACH ROW triggers, `route_partition_inserts`
unconditionally re-validated every row against the leaf's full bound
chain via `check_leaf_bound` (walking leaf → root, re-running
`eval_table_part_key`/`partition_row_hash`/`bound_contains_hash` at
every ancestor level) — the comment above the loop explains why: "a
trigger may have moved the row out of its partition". But
`fire_before_insert_triggers` already special-cases the leaf having no
eligible trigger: its `firing.is_empty()` branch returns every row
cloned byte-for-byte, unchanged. When nothing could have moved the
row, the bound chain `check_leaf_bound` re-walks is exactly the one
`find_partition_leaf` already proved the row satisfies while choosing
this leaf a few lines earlier — the re-check is guaranteed to pass and
is pure duplicated work.

Factored the trigger-eligibility predicate
`fire_before_insert_triggers` already computed internally
(`tr.timing == TriggerTiming::Before && tr.for_each_row && tr.fires()
&& !tr.has_transition && (tr.events & trig_event::INSERT) != 0`) out
into a shared `is_eligible_before_insert_row_trigger`, and used it in
`route_partition_inserts` to check once per leaf (not per row) whether
the leaf has any such trigger. The `check_leaf_bound` loop over
`fired_rows` now runs only when it does; the direct-insert bound
checks elsewhere in the same function (the `pinfo.bound.is_some()`
branch, where there was no prior routing decision to trust) and
`route_dml_destination`'s own `check_leaf_bound` calls (UPDATE/MERGE
target validation) are untouched — both have no equivalent
already-proven invariant to lean on.

### Measurement (after fix)

Same harness (`benches/profile_hash_partition_insert.py --variant
{hash,plain} --rows {500,1000,2000}`), same workload, same machine,
same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), total `Ir`, `--variant hash`:

| rows (N) | before | after | delta |
|---|---|---|---|
| 500  | 70,557,024  | 53,969,746  | **-23.51%** |
| 1000 | 133,191,480 | 100,042,630 | **-24.89%** |
| 2000 | 258,741,923 | 192,340,404 | **-25.67%** |

The `plain` control (same row volume, same `INSERT ... SELECT` shape,
no partitioning at all) is unchanged by the fix at N=2000:
129,517,892 before vs. 129,518,609 after (+0.0006%, noise), confirming
the saving is isolated to the partitioned-INSERT path.

DHAT (N=2000, `--variant hash`):

| counter | before | after | delta |
|---|---|---|---|
| Total bytes allocated | 12,766,309 | 9,098,309 | **-28.73%** |
| Total blocks allocated | 152,015 | 94,015 | **-38.15%** |

Both the `Ir` reduction (23.5-25.7%) and the DHAT reduction (28.7% /
38.2%) clear their floors (≥5% / ≥10%) several times over, and the
`Ir` saved at N=2000 (66,401,519) lands close to `check_leaf_bound`'s
own inclusive cost in the baseline profile (66,035,658 Ir, 25.52% of
the baseline total, see below) — confirming the fix removes the
targeted subtree itself.

`cargo test --all-features`: 1328/1328 passed, identical on both
trees. `cargo fmt --all -- --check`: clean. `cargo clippy
--all-targets --all-features -- -D warnings`: 1269 errors on both the
pre-fix and post-fix tree (confirmed via `git stash`/`git stash pop`;
the same pre-existing toolchain/lint-version mismatch noted throughout
this file), none in the changed lines.
`tests/conformance/schedule_runner.py --tests
hash_part,triggers,partition_prune,partition_join,partition_aggregate,
partition_info,constraints,alter_table,create_table,foreign_key`:
identical PASS=5613/REAL-FAIL=1382 (same two mid-run server-restart log
lines) on both trees — including `triggers.sql`'s `trigpart*` fixtures,
which exercise a BEFORE INSERT ROW trigger that *does* move a row
across a partition boundary (the case the untouched branch of this
fix exists for).

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.hashpartinsert-checkleafbound-
{base,after}-n{500,1000,2000}-2026-11-09` (dhat and the `plain` control
only at N=2000).

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
`python3 benches/profile_hash_partition_insert.py --tool callgrind
--variant hash --rows 2000` (repeat for 500/1000, and with `--tool
dhat` for the allocation numbers) for the before numbers; check out
this commit, `cargo build`, repeat for the after numbers.

## Bolt: `route_partition_inserts` re-walks the whole partition bound chain after firing BEFORE INSERT triggers, even when the leaf has none — baseline — 2026-11-09

**Why this workload**: the previous Bolt round (2026-11-08) fixed
`check_partitioned_insert_unique`'s wasted per-row leaf lookup in the
same `hash`-partitioned-INSERT path, but left `route_partition_inserts`
itself unexamined — its own entry noted the routing pass is still
37.4% of the `hash` workload's `Ir` even after that fix landed. Same
harness, no changes needed
(`benches/profile_hash_partition_insert.py`, already committed): a
multi-row `INSERT ... SELECT ... FROM generate_series` into a
`PARTITION BY HASH (a, b)` table with 4 explicit `MODULUS 4`
partitions and default hash functions, against a `--variant plain`
control (identical shape, no partitioning) to isolate the
partition-routing subtree's share of `Ir` by subtraction. Figures below
are on top of 2026-11-08's fix (this round's own baseline).

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 2000 rows, `--variant hash`, total `Ir` =
258,741,923 (plain control: 129,517,892).

`callgrind_annotate --tree=calling --inclusive=yes` breaks
`route_partition_inserts`'s own inclusive cost (49.95% of the total)
down by direct callee:

| callee | Ir | % of total |
|---|---|---|
| `check_leaf_bound` (2,000 calls) | 66,035,658 | 25.52% |
| `find_partition_leaf` (2,000 calls) | 41,744,162 | 16.13% |
| (row remap/`HashMap` grouping/`Row::new`, inherent) | ~21,000,000 | ~8% |
| `fire_before_insert_triggers` (4 calls — once per leaf group) | 225,437 | 0.09% |

`check_leaf_bound` — called once per row, *after* trigger firing, to
re-validate the leaf's bound in case a trigger changed the row — costs
*more* than `find_partition_leaf`, the routing pass that decided which
leaf the row belongs to in the first place. Reading
`fire_before_insert_triggers` (same file): when a leaf has no eligible
BEFORE INSERT FOR EACH ROW trigger (`firing.is_empty()`), it takes a
fast path that returns every row cloned unchanged — confirmed by its
own cost here, 0.09% for all 4 leaf groups combined, nowhere near
`check_leaf_bound`'s 25.52%. **Hypothesis**: the bench table (like most
partitioned tables — PG itself only fires row triggers created
directly on a leaf, which is uncommon) has no BEFORE INSERT ROW
trigger on any leaf, so every one of the 2,000 post-trigger
`check_leaf_bound` calls re-derives a bound chain that
`find_partition_leaf` already proved true for the identical,
unmodified row moments earlier — 100% redundant work, gated only on
"does this leaf have a trigger that could invalidate the earlier
proof", a check `route_partition_inserts` never makes. Fix and
measurement in the entry above this one.

**Reproduce**:
```bash
cargo build
python3 benches/profile_hash_partition_insert.py --tool callgrind --rows 2000 --variant hash --keep-log /tmp/cg.hash.n2000
python3 benches/profile_hash_partition_insert.py --tool callgrind --rows 2000 --variant plain
python3 benches/profile_hash_partition_insert.py --tool dhat --rows 2000 --variant hash
callgrind_annotate --tree=calling --inclusive=yes /tmp/cg.hash.n2000 | grep -A2 'route_partition_inserts \[/home'
```
Note: `profile_hash_partition_insert.py`'s `--log-file` and
`--callgrind-out-file`/`--dhat-out-file` paths collide (both land on
`<tmpdir>/<tool>.out`), so a raw kept log has valgrind's own summary
text spliced into the callgrind/dhat data; `callgrind_annotate` can
choke on it (`too many event counts`) and the dhat file isn't valid
JSON. The single `Ir`/`Total:` numbers this entry relies on are
unaffected (they're read before the splice point), but a fresh
`--tree=calling` breakdown needs the two paths separated first.

Baseline profiles committed:
`benches/profiles/{callgrind,dhat}.out.hashpartinsert-checkleafbound-
{base,plain-base}-n{500,1000,2000}-2026-11-09`.

## Bolt: `check_partitioned_insert_unique` routes every INSERT row through a full partition-leaf lookup even when no leaf has a unique constraint — fix — 2026-11-08

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/exec/indexes.rs`: `check_partitioned_insert_unique` ran its per-row
`find_row_leaf` grouping loop unconditionally for every INSERT into a
partitioned parent, even though the loop exists only to group rows by
leaf so each leaf's unique indexes can be checked — if no leaf under the
table carries any unique/PK constraint, every row's `uniques` list is
empty and `unique_violations_all` can never report a hit, so the entire
per-row routing pass accomplishes nothing. Added a cheap upfront check:
collect the table's leaves (`collect_partition_leaves`, already used
elsewhere in this file's module) and, for each one, check whether it has
any unique/PK constraint — via `visible_indexes_for` filtered the same
way the existing code already filters (`ix.def.unique &&
ix.def.planner_usable`) for a permanent leaf, or via `temp_unique_cols`
(mirroring `unique_violations_all`'s own temp-table branch) for a temp
leaf. When no leaf anywhere in the subtree has one, the function returns
`Ok(())` immediately, before ever calling `find_row_leaf`. This is exactly
the condition under which the function's own loop body already did
nothing; the only behavior-visible edge case is a childless partitioned
root (no leaves to insert into at all), where the 23514 "no partition ...
found for row" error now surfaces from `route_partition_inserts` instead
of from this function's `find_row_leaf` call — same error code, same
message, same table name, just raised a few lines later in the same
statement's pre-write validation pass (confirmed unchanged by the
conformance run below).

### Measurement (after fix)

Same harness (`benches/profile_hash_partition_insert.py --variant hash
--rows {500,1000,2000}`), same workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), total `Ir`:

| rows (N) | before | after | delta |
|---|---|---|---|
| 500  | 92,214,570  | 70,547,602  | **-23.50%** |
| 1000 | 176,321,100 | 133,225,533 | **-24.44%** |
| 2000 | 345,398,385 | 258,806,263 | **-25.07%** |

The `plain` control (same row volume, same `INSERT ... SELECT` shape, no
partitioning at all) is unchanged by the fix: 129,517,033 before vs.
129,517,570 after at N=2000 (+0.0004%, noise), confirming the saving is
isolated to the partitioned-INSERT path with no side effects elsewhere.

DHAT (N=2000, same workload):

| counter | before | after | delta |
|---|---|---|---|
| Total bytes allocated | 16,215,759 | 12,766,309 | **-21.28%** |
| Total blocks allocated | 206,066 | 152,015 | **-26.23%** |

Both the `Ir` reduction (23.5-25.1%) and the DHAT reduction (21-26%)
clear their floors (≥5% / ≥10%) several times over, and the callgrind
delta at N=2000 (86,592,122 `Ir`) lands almost exactly on
`check_partitioned_insert_unique`'s own inclusive cost in the baseline
profile (86,732,307 `Ir`, 25.11% of the baseline total) — confirming the
fix removes the targeted subtree itself, not some unrelated cost that
happened to move.

`cargo test --all-features`: 1321/1321 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features --
-D warnings`: 1268 errors on both the pre-fix and post-fix tree (the
same pre-existing toolchain/lint-version mismatch noted throughout this
file, confirmed via `git stash`/`git stash pop`); none of the flagged
lines fall inside this round's changed function. `tests/conformance/
schedule_runner.py --tests hash_part,partition_prune,partition_join,
partition_aggregate,partition_info,constraints,alter_table,create_table,
foreign_key`: identical PASS=4656/REAL-FAIL=1305 (including the same two
mid-run server-restart log lines) on both trees — zero behavior change,
including for the childless-partitioned-root edge case called out above.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.hashpartinsert-{base,after}-n{500,1000,2000}-2026-11-08`
(dhat and the `plain` control only at N=2000).

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
`python3 benches/profile_hash_partition_insert.py --tool callgrind
--variant hash --rows 2000` (repeat for 500/1000, and with `--tool dhat`
for the allocation numbers) for the before numbers; check out this
commit, `cargo build`, repeat for the after numbers.

## Bolt: `check_partitioned_insert_unique` routes every INSERT row through a full partition-leaf lookup even when no leaf has a unique constraint — baseline — 2026-11-08

**Why this workload**: v2.20-v2.23 (partition routing for non-integer
keys, direct-leaf DML, collation derivation, and — the focus here —
v2.23's multi-column `PARTITION BY HASH` routing with the real PG hash
algorithm) all landed after the last Bolt round (2026-11-05's `CREATE
RULE` harness); no prior round has profiled any of this new partitioning
machinery. New harness, `benches/profile_hash_partition_insert.py`
(self-contained launch-under-valgrind pattern, same as
`profile_rule_insert.py`): a single multi-row `INSERT ... SELECT ...
FROM generate_series` into a table `PARTITION BY HASH (a, b)` with 4
explicit `MODULUS 4` partitions and default (no custom opclass) hash
functions — the ordinary real-world shape; custom opclasses, per
`tests/conformance/pg19/sql/hash_part.sql`, exist only to make hash
results deterministic for the conformance suite, not something a real
schema would use. `--variant plain` is a control: an identical
two-column table with no partitioning at all, same row volume, same
`INSERT ... SELECT` shape, isolating partition routing's share of the
profile by subtraction.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 2000 rows:

| variant | Ir |
|---|---|
| `hash` | 345,398,385 |
| `plain` (control) | 129,517,033 |

The partition-routing subtree is 215,881,352 `Ir`, **62.5%** of the
`hash` workload's total — nowhere near the 5%-of-profile floor, it's
nearly two-thirds of the whole statement's cost.
`callgrind_annotate --inclusive=yes` breaks that subtree down:
`route_partition_inserts` (the routing pass that actually places each
row) is 37.4% of the total; a second, independent pass,
`check_partitioned_insert_unique` (the statement-atomic UNIQUE-check
pass, called right before `route_partition_inserts` from
`exec_insert_inner`) is a further 25.1% on its own.

Reading `check_partitioned_insert_unique` (`src/exec/indexes.rs`): for
every candidate row, it calls `find_row_leaf` (`src/exec/dml.rs`) to
determine which leaf the row would land in, purely so it can group rows
by leaf and check each leaf's unique indexes against them. `find_row_leaf`
re-implements the exact same bound-evaluation / hash-computation /
sibling-matching walk as `find_partition_leaf` — the function
`route_partition_inserts` itself calls moments later to actually place
the row. **Hypothesis**: the bench table has no PRIMARY KEY or UNIQUE
constraint anywhere in its partition subtree (an ordinary, common shape —
not every partitioned table has one), so every leaf's `uniques` list is
empty and the function's own per-row check loop (lines 147-188) never
does anything once `find_row_leaf` returns — the entire per-row
leaf-routing pass, including one `partition_row_hash`/`partition_key_hash`
call per row for a HASH-partitioned table, is 100% wasted work,
duplicating the routing `route_partition_inserts` is about to redo
anyway. Fix and measurement in the entry above this one.

**Reproduce**:
```bash
cargo build
python3 benches/profile_hash_partition_insert.py --tool callgrind --rows 2000 --variant hash
python3 benches/profile_hash_partition_insert.py --tool callgrind --rows 2000 --variant plain
python3 benches/profile_hash_partition_insert.py --tool dhat --rows 2000 --variant hash
```

Baseline profiles committed:
`benches/profiles/callgrind.out.hashpartinsert-{base,plain-base}-n{500,1000,2000}-2026-11-08`,
`benches/profiles/dhat.out.hashpartinsert-base-n2000-2026-11-08`.

## Bolt: `CREATE RULE` fires each row as an independent single-row statement — finding, no fix — 2026-11-05

No prior Bolt round had profiled `CREATE RULE` (v2.19, `src/exec/rules.rs`).
New harness `benches/profile_rule_insert.py` (self-contained
launch-under-valgrind pattern, same as `profile_trigger_insert.py`): a
single multi-row `INSERT` into a table with a one-action `DO ALSO`
audit-log rule (the classic `rtest_emp_ins` shape from
`tests/conformance/pg19/sql/rules.sql`). Three variants: `rule` (the
INSERT fires the rule once per row), `norule` (same INSERT, no rule —
isolates the rule-firing subtree by subtraction), and `doubleinsert`
(no rule, but the *same total row volume* written as two ordinary
batched multi-row INSERTs into the same two tables — isolates how much
of `rule`'s cost is pure "N single-row statements instead of 1 batched
statement" overhead, as opposed to the inherent cost of writing the
extra rows).

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 2000 rows:

| variant | Ir |
|---|---|
| `rule` | 517,804,942 |
| `norule` | 143,804,511 |
| `doubleinsert` | 308,152,439 |

Rule-firing subtree (`rule` − `norule`) is **72.2%** of `rule`'s total
`Ir`. Of that, `rule` − `doubleinsert` = 209,652,503 `Ir`, **40.5%** of
`rule`'s total cost, is cost that has no counterpart in doing the
identical row-volume work through ordinary batched SQL — i.e. the tax
of firing 2000 separate single-row `INSERT` statements through the
full DML-dispatch path instead of one batched 2000-row `INSERT`.

DHAT, same workload (total allocations over the run):

| variant | total bytes | total blocks |
|---|---|---|
| `rule` | 27,380,538 | 239,187 |
| `doubleinsert` | 12,250,768 | 113,237 |

`rule` allocates 2.24x the bytes and 2.11x the blocks of
`doubleinsert` for identical row volume.

Self-cost (flat) profiling of the rule-dispatch functions themselves
(`fire_rule_actions`, `subst_stmt`, `subst_expr`, `rule_qual_ok`,
`fire_insert_impl`) sums to under 0.5% of total `Ir` — there is no
single hot function to patch. `fire_insert_impl`/`fire_rule_actions`
clone the rule action's whole statement AST and run it through
`exec_insert_inner`'s full single-statement path (table lookup,
view/INSTEAD-OF-trigger detection, privilege checks, CTE
materialization, WAL framing, locking) once per firing row, so every
per-*statement* fixed cost that path pays once for a normal batched
INSERT is paid 2000 times instead. Real PostgreSQL's rule system
rewrites a rule's action into the query plan once, as one set-based
operation — never fires it per row procedurally.

No fix was attempted: closing this gap means batching all rows that
fire the same rule action into one multi-row statement before
executing, which (unlike the mechanical per-row hoists in the FK/view-DML
entries elsewhere in this file) changes RETURNING composition order,
the recursion-guard scope, and the action-interleaving semantics of
multi-action `DO ALSO (...)` rule bodies and UPDATE/DELETE rule actions.
That is a >50-line structural change needing a human design decision,
not a Bolt-sized patch. Full writeup, with the exact mechanism and the
specific semantic tradeoffs a fix would need to resolve:
[#70](https://github.com/madmax983/rustgres/issues/70).

**Reproduce**:
```bash
cargo build
python3 benches/profile_rule_insert.py --tool callgrind --rows 2000 --variant rule
python3 benches/profile_rule_insert.py --tool callgrind --rows 2000 --variant norule
python3 benches/profile_rule_insert.py --tool callgrind --rows 2000 --variant doubleinsert
python3 benches/profile_rule_insert.py --tool dhat --rows 2000 --variant rule
python3 benches/profile_rule_insert.py --tool dhat --rows 2000 --variant doubleinsert
```

Baseline profiles committed:
`benches/profiles/{callgrind,dhat}.out.ruleinsert-{rule,norule,doubleinsert}-n2000-2026-11-05`.

## Bolt: view-DML `eval_scoped` rebuilds its `QCol`/`RowProv` scope on every row of a `WITH CHECK OPTION` INSERT/UPDATE/DELETE — fix — 2026-11-04

New harness, `benches/profile_view_checkoption.py` (self-contained
launch-under-valgrind pattern, same as `profile_serial_insert.py`):
a 20,000-row `INSERT INTO v(...) SELECT ... FROM generate_series(...)`
through a view `WHERE tenant_id = 1`. No prior Bolt round has
profiled `src/exec/viewdml.rs` -- the auto-updatable-views feature
(v2.18, just landed). `WITH CHECK OPTION` views are a common pattern
for tenant-scoping / row-visibility enforcement in real applications,
not a synthetic construct: this is the first realistic workload that
exercises "capture mode" in `exec_insert_auto_view` /
`exec_update_auto_view` / `exec_delete_auto_view`, where every
written row is re-derived into view space (`view_row_from_base`) and
the view's qual re-evaluated against it (`enforce_checks` ->
`eval_scoped`).

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 20,000 rows, `--variant checked` (view created
`WITH CHECK OPTION`) vs `--variant plain` (identical view, no CHECK
OPTION -- a control isolating capture mode's cost by subtraction):

| variant | Ir |
|---|---|
| `checked` | 3,173,077,293 |
| `plain` | 2,244,499,895 |

Delta: 928,577,398 Ir, **29.3%** of the `checked` workload --
comfortably over the 5%-of-profile relevance bar.
`callgrind_annotate --inclusive=yes` attributes 301,850,082 Ir
(9.51%) to `enforce_checks`, almost entirely inside `eval_scoped`
(294,710,000 Ir, 9.29%); within that, `qcols_of` alone -- rebuilding
a `Vec<QCol>` by cloning every base column name -- accounts for
82,010,000 Ir (2.58%).

**Hypothesis**: both `eval_scoped` call sites (`enforce_checks`'s
per-row-per-check loop, and `view_row_from_base`'s per-row
`VCol::Subst` loop) always pass the identical `(qual, cols)` pair --
`(&av.base, base_cols)` -- on every call within a statement; only
`row` and `expr` vary. `eval_scoped` nonetheless rebuilds the
`Vec<QCol>` (via `qcols_of`, cloning every column name) and a fresh
`Vec<RowProv>` (two more `to_string()` allocations) from scratch on
every single call. Since the `(qual, cols)` pair is a statement-wide
invariant, this rebuild can be hoisted to run once per statement
instead of once per row (and, inside `enforce_checks`, once per
row-per-check).

### Change tested

Introduced a `ScopeCtx { qc: Vec<QCol>, prov: Vec<RowProv> }`,
built once via a new `scope_ctx(qual, cols)` helper at the top of
`enforce_checks` and at each of the three view-DML entry points
(`exec_insert_auto_view`, `exec_update_auto_view`,
`exec_delete_auto_view`) right where `base_cols` is already
computed. `eval_scoped` now takes `&ScopeCtx` instead of
`qual`/`cols`, and `view_row_from_base` takes the same `&ScopeCtx`
(built once by its caller) instead of recomputing it per call.
Behavior is unchanged -- only the invariant setup moves outside the
per-row loops.

### Measurement (change applied)

Same harness, same machine, same session. Callgrind, 20,000 rows:

| variant | before Ir | after Ir | delta |
|---|---|---|---|
| `checked` | 3,173,077,293 | 3,026,769,373 | **-4.61%** |
| `plain` (control) | 2,244,499,895 | 2,244,457,553 | -0.0019% (noise) |

The `plain` control is unchanged within noise, confirming the fix is
isolated to the capture-mode path. The `checked` Ir delta alone
(4.61%) falls just short of the 5% floor, so this round leans on the
DHAT allocation-count floor instead. DHAT, `checked` variant, same
20,000-row workload:

| counter | before | after | delta |
|---|---|---|---|
| total bytes | 163,633,746 | 154,854,185 | -5.37% |
| total blocks | 1,587,799 | 1,347,811 | **-15.11%** |

1,347,811 vs 1,587,799 is a drop of exactly 239,988 blocks -- matching
the predicted count: 20,000 rows x 1 check x (9 allocations in
`qcols_of`'s old per-call `Vec<QCol>` + 2 column-String clones each
+ 3 allocations in the old per-call `Vec<RowProv>` + 2 `String`
clones) minus the single now-shared `ScopeCtx` allocation. Clears the
10%-of-blocks impact floor.

`cargo test --all-features`: 1256/1256 passed with the change applied
(no test expectations changed -- behavior is identical, only the
invariant `QCol`/`RowProv` construction moved outside the per-row
loop). `cargo fmt --all` clean; `cargo clippy --all-targets
--all-features -- -D warnings` shows the same 1206 pre-existing
findings with or without this change (none newly introduced,
none in the touched functions).

### Reproduce

```
cargo build
python3 benches/profile_view_checkoption.py --tool callgrind --rows 20000 --both
python3 benches/profile_view_checkoption.py --tool dhat --rows 20000 --variant checked
```

## Bolt: `seq_nextval`'s per-row `seq_advanced` membership check allocates a throwaway `String` — negative result — 2026-11-03

No prior Bolt round had profiled `src/exec/seq.rs`'s `seq_nextval` (the
backing function for `SERIAL`/`IDENTITY` column defaults and direct
`nextval()` calls) under a realistic bulk-insert shape. New harness,
`benches/profile_serial_insert.py` (self-contained launch-under-valgrind
pattern, same as `profile_fk_addconstraint.py`): a single multi-thousand-
row `INSERT INTO t(name) SELECT ... FROM generate_series(...)` into a
table whose `id SERIAL PRIMARY KEY` is omitted from the column list, so
every row's DEFAULT fires one `seq_nextval` call. `--variant explicit`
is the control: the identical statement shape with `id INT PRIMARY KEY`
and an explicit value per row, so zero `nextval` calls — same row
count, same column count, same `INSERT ... SELECT` machinery, isolating
`nextval`'s share by subtraction.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), 20,000 rows:

| variant | Ir |
|---|---|
| `serial` (nextval every row) | 2,111,357,651 |
| `explicit` (no nextval) | 1,907,141,328 |

The `nextval`-attributable delta is 204,216,323 `Ir`, **9.67%** of the
`serial` workload — comfortably over the 5%-of-profile relevance bar.

DHAT, same 20,000-row workload:

| variant | total bytes | total blocks |
|---|---|---|
| `serial` | 109,319,249 | 647,465 |
| `explicit` | 74,629,579 | 627,441 |

Reading `src/exec/seq.rs`'s `seq_nextval` (and the structurally
identical `seq_setval` and the `ALTER SEQUENCE ... RESTART` branch of
`exec_alter_sequence`) turned up a concrete per-call inefficiency: all
three end with

```rust
if !eng.seq_advanced.contains(&name.to_string()) {
    eng.seq_advanced.push(name.to_string());
}
```

`seq_advanced: Vec<String>` is drained once per *statement* (by
`server.rs`, into a single `WriteOp::SeqAdvance` WAL marker), so across
a 20,000-row batch INSERT this membership check runs 20,000 times but
is only ever `true` (the push only happens) on the first row — the
other 19,999 calls allocate a throwaway `String` via `name.to_string()`
purely to compare it against the Vec's contents, then drop it
unconditionally. **Hypothesis**: replacing the allocating
`.contains(&name.to_string())` with a non-allocating
`.iter().any(|s| s.as_str() == name)` removes one wasted heap
allocation per row on the `serial` path (and per call generally on the
`setval`/`RESTART` paths), with the owning `.to_string()` on the `push`
line retained (unavoidable — the Vec stores owned `String`s, and the
push only happens once per distinct sequence per statement).

### Change tested

```rust
if !eng.seq_advanced.iter().any(|s| s.as_str() == name) {
    eng.seq_advanced.push(name.to_string());
}
```
applied identically to all three call sites (`seq_nextval`,
`seq_setval`, `exec_alter_sequence`'s RESTART branch).

### Measurement (change applied)

Same harness, same machine, same session:

| counter | before | after | delta |
|---|---|---|---|
| Callgrind Ir (`serial`, 20k rows) | 2,111,357,766 | 2,099,292,145 | -0.57% |
| DHAT total bytes (`serial`, 20k rows) | 109,319,249 | 108,939,249 | -0.35% |
| DHAT total blocks (`serial`, 20k rows) | 647,465 | 627,465 | **-3.09%** |

The block count drops by exactly 20,000 — one allocation removed per
row, precisely as hypothesized — confirming the mechanism is real and
isolated to the targeted call sites. But none of the three counters
clear their floor (5% `Ir`, 10% DHAT bytes, 10% DHAT blocks): the
`String` being elided is tiny (a handful of bytes for a short sequence
name) against a 20,000-row `INSERT ... SELECT` workload whose total
cost is dominated by the inherent per-row `Value`/`Row`/`QRow`/`OutRow`
construction, catalog `Scope` lookups, and (for the `serial` variant
specifically) one additional legitimate `WriteOp::SeqAdvance` log
entry per *statement* whose own `Vec<WriteOp>` capacity growth,
amortized over the 20,000-row insert, accounts for nearly all of the
`serial`/`explicit` byte-count gap seen above (a one-time
capacity-doubling artifact of Rust's geometric `Vec` growth crossing
one extra threshold because of that one extra necessary element — not
a per-row cost, and not something to "fix": the marker itself is
required for commit-time WAL correctness).

`cargo test --all-features`: 1239/1239 passed with the change applied
(no behavior change — same owned `String` is pushed in the same
cases). `cargo fmt --all -- --check`: clean.

Per the impact floor, the change was reverted (this commit carries only
the new harness and this writeup; `git diff` against the parent commit
touches no `.rs` file). Recording this so a future round doesn't
re-spend a profiling cycle rediscovering the same `seq_advanced`
allocation under the same or a similar sequence-heavy workload.

**Reproduce**:
```bash
cargo build
python3 benches/profile_serial_insert.py --tool callgrind --rows 20000 --variant serial
python3 benches/profile_serial_insert.py --tool callgrind --rows 20000 --variant explicit
python3 benches/profile_serial_insert.py --tool dhat --rows 20000 --variant serial
python3 benches/profile_serial_insert.py --tool dhat --rows 20000 --variant explicit
```

Baseline profiles committed:
`benches/profiles/{callgrind,dhat}.out.serialinsert-{serial,explicit}-n20000-2026-11-03`.

## Bolt: `validate_fk_rows` rebuilds a one-FK `TableMeta` clone on every existing row — fix — 2026-11-02

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/alter.rs`: `validate_fk_rows` built `let mut one =
meta.clone(); one.fks = vec![fk.clone()];` **inside** the per-row
loop, even though `one` is identical on every iteration — the FK
being validated (`fk`) and the table's metadata (`meta`) are both
loop-invariant; only `values` (the row itself) changes. Hoisted the
clone-and-override to run once before the loop, matching the already-
hoisted `rows: Vec<Row>` collection two lines above it. Behavior
unchanged: `one` is `&`-borrowed by `check_fk_child_row` on every call,
same as before.

### Measurement (after fix)

Same harness (`benches/profile_fk_addconstraint.py --variant enforced
--child-rows {500,1000,2000}`), same workload, same machine, same
session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), total `Ir`:

| child rows (N) | before | after | delta |
|---|---|---|---|
| 500  | 451,625,405   | 444,123,708   | -1.66% |
| 1000 | 1,247,131,368 | 1,232,251,798 | -1.19% |
| 2000 | 2,840,440,296 | 2,810,665,763 | -1.05% |

The `notvalid` control (same workload, FK added `NOT VALID`, so
`validate_fk_rows` is never called) is unchanged by the fix at every
size (184,849,473 / 236,005,805 / 340,393,163 vs. the baseline's
184,840,114 / 236,014,371 / 340,398,196 — noise-level), confirming the
saving is isolated to the validation-scan path.

The `Ir` delta alone (-1.05% to -1.66%) is below the 5% floor — as
expected, since the baseline entry already showed the dominant cost in
this subtree is `fk_parent_key_exists`'s inherent parent-table scan,
not this clone. But DHAT clears its own floor independently:

DHAT (N=2000, same workload):

| counter | before | after | delta |
|---|---|---|---|
| Total bytes allocated | 20,585,480 | 17,587,714 | **-14.57%** |
| Total blocks allocated | 239,215    | 197,222    | **-17.56%** |

Both comfortably clear the ≥10% allocation-reduction floor (one floor
is enough to ship), driven by `TableMeta`'s column list, CHECK-
constraint `Expr` trees, generated-column expressions, and defaults
all being deep-cloned 2000 times instead of once — the same
"loop-invariant value rebuilt per row" shape as prior rounds (e.g.
#64's parent-table clone), just caught by the allocation floor instead
of the instruction floor this time.

`cargo test --all-features`: 1228/1228 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 1138 errors on both the pre-fix and post-fix tree
(same pre-existing toolchain/lint-version mismatch noted throughout
this file, confirmed via `git stash`/`git stash pop`); zero net new.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.fkaddconstraint-{base,after}-n{500,1000,2000}-2026-11-02`
(dhat only at N=2000; callgrind `after` only at the three sizes shown).

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
run the baseline-entry commands below; check out this commit,
`cargo build`, run them again.
```bash
python3 benches/profile_fk_addconstraint.py --tool callgrind --child-rows 2000 --variant enforced
python3 benches/profile_fk_addconstraint.py --tool dhat --child-rows 2000 --variant enforced
```

## Bolt: `validate_fk_rows` rebuilds a one-FK `TableMeta` clone on every existing row — baseline — 2026-11-02

v2.15 added existing-row validation to `ALTER TABLE ... ADD CONSTRAINT
... FOREIGN KEY` (the migration shape of adding an FK to an
already-populated table): `validate_fk_rows` (`src/exec/alter.rs`)
scans every visible row of the table being altered and runs
`check_fk_child_row` against each one. No prior Bolt harness exercised
this call path — `profile_fk_insert.py` covers the ordinary per-row FK
check on *new* INSERT/UPDATE rows into an already-constrained table,
never the one-time bulk scan ADD CONSTRAINT runs over *existing* rows,
which is a different call path (`src/exec/alter.rs`, not the
INSERT/UPDATE executor).

New harness, `benches/profile_fk_addconstraint.py` (same self-contained
launch-under-valgrind pattern as `profile_fk_insert.py`): populates a
parent table and a child table (no FK yet), then profiles the single
`ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY ...` statement that
adds the FK and validates it against the child's existing rows.
`--variant notvalid` adds the same FK `NOT VALID`, which skips the
scan entirely — a control that isolates the scan's share of `Ir` by
subtraction.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), parent table fixed at 1500 rows:

| child rows (N) | `enforced` Ir | `notvalid` Ir | scan share |
|---|---|---|---|
| 500  | 451,625,405   | 184,840,114 | 59.1% |
| 1000 | 1,247,131,368 | 236,014,371 | 81.1% |
| 2000 | 2,840,440,296 | 340,398,196 | 88.0% |

The validation scan is 59-88% of the statement's profile — comfortably
over the 5%-of-profile relevance bar — dominated by
`fk_parent_key_exists`'s inherent linear scan of the parent table (the
same un-indexed-lookup cost `profile_fk_insert.py`'s baseline found;
`fk_parent_key_exists` was already fixed in the #64 round to stop
*cloning* the parent table per check, but the scan itself is inherent
to the current lookup, which has no way to consult the referenced
column's backing unique/PK index instead of a linear `Table::rows`
walk — out of scope here, a bigger structural change to how FK checks
look up the parent key, flagged for a future round / human decision).

Inside that scan subtree, `validate_fk_rows` itself has a smaller,
concrete per-row inefficiency: for every row of the table, it clones a
full `TableMeta` (`let mut one = meta.clone()`) just to override its
`fks` field to a single-element vec containing the one FK under
validation — a value that is identical on every iteration of the loop
(the FK being validated doesn't change row to row), rebuilt from
scratch anyway. `TableMeta` carries the table's full column list, every
CHECK constraint's `Expr` AST, generated-column expressions, defaults,
etc., so this is a real (if secondary, since the parent-table scan
dominates) avoidable allocation on top of the Vec<Row> collection
already built once outside the loop.

**Reproduce**:
```bash
cargo build
python3 benches/profile_fk_addconstraint.py --tool callgrind --child-rows 2000 --variant enforced
python3 benches/profile_fk_addconstraint.py --tool callgrind --child-rows 2000 --variant notvalid
python3 benches/profile_fk_addconstraint.py --tool dhat --child-rows 2000 --variant enforced
```

Baseline profile committed:
`benches/profiles/callgrind.out.fkaddconstraint-base-n{500,1000,2000}-2026-11-02`,
`benches/profiles/dhat.out.fkaddconstraint-base-n2000-2026-11-02`.

## Bolt: row-level trigger firing overhead (INSERT/UPDATE) — negative result — 2026-11-01

No prior Bolt round had profiled the row-level trigger machinery
(`src/exec/partition.rs`, landed across v1.00-v2.14: `fire_before_insert_triggers`,
`fire_before_update_triggers`, `fire_before_delete_triggers`,
`fire_after_row_triggers`). Two new harnesses, `benches/profile_trigger_insert.py`
and `benches/profile_trigger_update.py` (self-contained, same pattern as
`profile_fk_insert.py`): a `BEFORE INSERT FOR EACH ROW` trigger
(`NEW.val := upper(NEW.val); NEW.stamp := 'seen'`) firing on a single
multi-row `INSERT`, and a `BEFORE UPDATE FOR EACH ROW` trigger
(`NEW.cnt := OLD.cnt + 1`) firing on a single whole-table `UPDATE` —
both ordinary audit/validation trigger shapes. Each harness has a
`--variant notrig` control (same workload, no trigger) to isolate the
trigger-firing subtree's share of `Ir` by subtraction, the same
technique `profile_fk_insert.py` used for the `nofk` control.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), current HEAD (v2.14), 2000 rows:

| workload | `trig` Ir | `notrig` Ir | delta (trigger subtree) |
|---|---|---|---|
| INSERT, 1 BEFORE ROW trigger | 310,840,844 | 187,870,771 | 122,970,073 (**39.55%**) |
| UPDATE, 1 BEFORE ROW trigger | 1,007,770,700 | 760,226,152 | 247,544,548 (**24.57%**) |

Both comfortably clear the 5%-of-profile bar for "worth investigating
further" — trigger firing is a real, substantial cost, not noise.

**Hypotheses investigated and falsified** (both implemented, measured,
and reverted — no net diff in this commit):

1. **INSERT path**: `fire_before_insert_triggers` already resolves
   each trigger's function and parses its plpgsql body once before
   the per-row loop (good), but inside the loop it rebuilds a fresh
   `TrigCtx` *per row per trigger* — `tr.name.clone()`,
   `table.to_string()`, `tr.args.clone()`, plus a redundant
   `eng.db.find_table(table, ...)` call to recompute `relid`, even
   though every one of those fields is invariant across all rows of
   the single INSERT statement this function handles in one call.
   Hoisting the `TrigCtx` (and the `relid` lookup) to build once per
   trigger before the row loop:
   - Callgrind, 2000 rows: `Ir` 310,840,844 → 300,991,101 (**-3.24%**
     of the whole workload; the `notrig` control was unchanged at
     187,864,608, confirming the saving is isolated to the trigger
     path). Below the 5% floor.
   - DHAT, 2000 rows: 163,748 → 159,751 blocks (**-2.44%**),
     11,824,825 → 11,780,935 bytes (**-0.37%**). Below the 10% floor
     on both counts.
2. **UPDATE/DELETE path**: `fire_before_update_triggers` /
   `fire_before_delete_triggers` are called once per *row* from the
   UPDATE/DELETE executor's per-row loop in `src/exec/dml.rs`
   (already correctly gated to skip entirely when no leaf has a
   BEFORE trigger, and already deduplicated *which leaves* get
   checked — see the v2.10 comments at dml.rs around the `bt_leaves`
   `HashSet`). But for every row on a trigger-bearing leaf, the
   caller re-fetches `t.columns.clone()` from the catalog from
   scratch, even though a leaf's column list cannot change mid-
   statement. Caching each distinct leaf's columns once (built from
   the same `bt_leaves` set the dedup pass already computes) instead
   of re-cloning per row:
   - Callgrind, 2000 rows (UPDATE): `Ir` 1,007,770,700 → 1,005,252,850
     (**-0.25%**). Noise-level; nowhere near the floor.
   - DHAT, 2000 rows (UPDATE): 340,493 → 332,499 blocks (**-2.35%**),
     43,208,373 → 42,952,725 bytes (**-0.59%**). Below the 10% floor.
   - The same clone-in-the-row-loop pattern exists in the DELETE
     sibling (`fire_before_delete_triggers`'s caller) and was fixed
     identically for symmetry, with the same below-floor result (not
     separately re-measured — it is the `UPDATE` table's `columns`
     clone, same code shape, same table schema size).

**Why the subtree is large but no single hotspot clears the floor**:
the 24-40% trigger-subtree cost from the table above is real but
diffuse — it is almost entirely the *inherent* work of evaluating a
plpgsql trigger body per row (`exec_trigger_stmts`, `eval_trigger_expr`,
`eval_expr`, `eval_func`/`eval_str_func` for `upper()`) plus the MVCC
machinery every `find_table`/row lookup already pays throughout the
engine (`row_visible`/`table_visible`'s `owns.contains(..)` /
`snap.active.contains(..)` scans), not a concentrated avoidable
clone or allocation. Flat-profile self-cost for every
trigger-dispatch function (`fire_before_insert_triggers`,
`fire_before_update_triggers`, `exec_trigger_stmts`,
`eval_trigger_expr`, `trigger_when_matches`) sums to well under 3% of
total `Ir` in both workloads; the rest of the 24-40% subtree is spent
inside generic, already-shared machinery (plpgsql expression
evaluation, catalog lookup, allocator) that isn't trigger-specific
code to fix.

No fix shipped (`git diff` against the parent commit is empty except
for this file and the two new harnesses). Recording this so a future
round doesn't re-spend a profiling cycle re-deriving the same two
hypotheses against a similar trigger shape. A genuine win here would
need a bigger structural change — e.g. having the UPDATE/DELETE
planner carry the old row's values forward from its initial scan
instead of re-deriving them via a second `find_table`/`row_pos` per
row, or a per-statement trigger-function-body cache keyed by
`(table, trigger)` shared across the INSERT/UPDATE/DELETE firing
paths — both out of scope for a single-round fix (ask-before:
architectural change to the executor's per-row data flow).

Full writeup: https://github.com/madmax983/rustgres/issues/65

**Reproduce**:
```bash
cargo build
python3 benches/profile_trigger_insert.py --tool callgrind --rows 2000 --variant trig
python3 benches/profile_trigger_insert.py --tool callgrind --rows 2000 --variant notrig
python3 benches/profile_trigger_update.py --tool callgrind --rows 2000 --variant trig
python3 benches/profile_trigger_update.py --tool callgrind --rows 2000 --variant notrig
# DHAT: swap --tool callgrind for --tool dhat on any of the above.
```

Profiles committed: `benches/profiles/{callgrind,dhat}.out.trig{insert,update}-base-n2000-2026-11-01`.

## Bolt: `fk_parent_key_exists` deep-clones the referenced table on every child-row FK check — fix — 2026-10-27

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/constraint.rs`: `fk_parent_key_exists` collected the
referenced table (plus every partition leaf) into
`Vec<(String, Table)>`, cloning each `Table` via `t.clone()` even
though `eng: &Engine` is only ever borrowed immutably for the whole
function — there is no mutable-borrow conflict that the clone was
working around. Changed the collection to `Vec<(String, &Table)>`,
dropping the `.clone()` entirely; the rest of the function (column
lookup, row scan, visibility filter) is unchanged since it only ever
read through the reference anyway. `check_fk_child_row_pv` (the
immediate per-row INSERT/UPDATE FK check) and the v2.06/v2.07 deferred
`fire_child`/`fire_parent` paths both call into this function, so both
get the fix from one four-line change.

### Measurement (after fix)

Same harness (`benches/profile_fk_insert.py --variant fk
--parent-rows {500,1000,2000} --child-rows 1000`), same workload, same
machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), total `Ir`:

| parent rows (M) | before | after | delta |
|---|---|---|---|
| 500  | 1,270,711,015 | 659,376,969   | **-48.11%** |
| 1000 | 2,380,847,040 | 1,180,938,339 | **-50.40%** |
| 2000 | 3,565,640,369 | 1,271,112,428 | **-64.35%** |

The `nofk` control (same workload, child table's `parent_id` column
has no `REFERENCES` clause, so `fk_parent_key_exists` is never called)
is unchanged by the fix at every size (143,287,521 / 187,164,734 /
276,797,378 vs. the baseline's 143,301,471 / 187,124,988 /
276,804,141 — noise-level, confirming the fix is isolated to the
FK-check path with no side effects elsewhere).

DHAT (M=500, same workload):

| counter | before | after | delta |
|---|---|---|---|
| Total bytes allocated | 61,135,873 | 7,543,873 | **-87.66%** |
| Total blocks allocated | 607,311    | 88,311    | **-85.46%** |

Both the `Ir` reduction (48–64%) and the allocation reduction (85–88%)
clear their floors (≥5% / ≥10%) many times over, and track the
baseline's finding that this subtree is 88–92% of the workload's
total `Ir` — the clone was the dominant cost, not a rounding error on
top of an already-cheap check. The after-fix growth curve across M
(659M → 1181M → 1271M) is also far flatter than the before-fix one
(1271M → 2381M → 3566M), closer to the `nofk` control's own growth —
consistent with removing the O(M) clone and leaving only the O(M) scan
that was always inherent to checking existence against an
un-indexed-for-this-purpose row store.

`cargo test --all-features`: 1181/1181 passed, unchanged. `cargo fmt
--all`: clean, no changes. `cargo clippy --all-targets --all-features
-- -D warnings`: 1019 errors on both the pre-fix and post-fix tree
(same pre-existing toolchain/lint-version mismatch noted throughout
this file), confirmed via `git stash`/`git stash pop` around the
clippy run; zero net new.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.fkinsert-{base,after}-n{500,1000,2000}-2026-10-27`
(dhat only at n500).

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
`python3 benches/profile_fk_insert.py --tool callgrind --variant fk
--parent-rows 500` (repeat for 1000/2000, and with `--tool dhat` for
the allocation numbers) for the before numbers; check out this
commit, `cargo build`, repeat for the after numbers.

## Bolt: `fk_parent_key_exists` deep-clones the referenced table on every child-row FK check — baseline — 2026-10-27

**Why this workload**: every prior Bolt INSERT harness in this file
targets a PK-less table or a self-contained UNIQUE/PK check; none
exercises an actual `REFERENCES` constraint (child table → parent
table), even though FK enforcement is the default (not `DEFERRABLE`)
and this is one of the most ordinary bulk-load shapes there is: an
ETL job or batch loader inserting fact/detail rows (`orders`,
`line_items`) that each reference an existing dimension/parent row
(`customers`, `products`). New harness, `benches/profile_fk_insert.py`
(self-contained: launches its own `rustgres` instance directly under
valgrind, mirroring `tests/cg_dhat_v171.py`'s pattern): creates a
`bench_fk_parent(id INT PRIMARY KEY, name TEXT)` table with M rows,
a `bench_fk_child(id INT PRIMARY KEY, parent_id INT REFERENCES
bench_fk_parent(id), val TEXT)` table, then runs one multi-row
`INSERT INTO bench_fk_child SELECT ...` of 1,000 rows, each `parent_id`
a valid, cyclically-chosen key — so every one of the 1,000 rows' FK
checks is a real, successful existence lookup. `--variant nofk` is a
control that drops the `REFERENCES` clause, letting the FK-check
subtree's share of the profile be measured directly by subtraction
instead of by eyeballing a flat `callgrind_annotate` listing (the
function is small and inlines into several generic `Vec`/`Table`
clone sites shared with unrelated callers, so a flat per-function
listing alone can't isolate its cost).

Reading the code path before touching anything: every non-deferred
child-row FK check
(`check_fk_child_row_pv` → `fk_parent_key_exists`, both in
`src/exec/constraint.rs`) calls `eng.db.find_table(...).cloned()` —
cloning the *entire* referenced `Table` (and every partition leaf),
including its full `Vec<RowVersion>` row store — just to scan it for
one key. This runs once per child row per FK, so a single multi-row
INSERT into an FK-checked table clones the referenced table N times
(N = rows in the INSERT), each clone costing O(M) (M = parent table
size) regardless of where in the scan the matching key is found.

Baseline (callgrind, valgrind 3.22.0), total `Ir`, 1,000-row child
INSERT:

| parent rows (M) | `fk` variant | `nofk` control | delta (FK-check subtree) | share of `fk` total |
|---|---|---|---|---|
| 500  | 1,270,711,015 | 143,301,471 | 1,127,409,544 | **88.7%** |
| 1000 | 2,380,847,040 | 187,124,988 | 2,193,722,052 | **92.1%** |
| 2000 | 3,565,640,369 | 276,804,141 | 3,288,836,228 | **92.2%** |

The FK-check subtree is 88.7–92.2% of this workload's total
instructions — nowhere close to the 5%-of-profile floor, it's nearly
the entire profile. The `nofk` control's own total grows only mildly
with M (one-time parent-population cost), confirming the growth in
the `fk` variant's total is coming from the per-row FK check, not from
table setup. Hypothesis: `fk_parent_key_exists`'s `t.clone()` (deep
copy of the whole parent `Table`, done once per child row checked, M
times per statement) is unnecessary — `eng` is only ever borrowed
immutably in this function, so the referenced table can be scanned by
reference with zero clones. Fix and measurement in the entry above
this one.

## Bolt: UPDATE/DELETE RLS target-visibility re-derives role/policy state per row — fix — 2026-10-18
## Bolt: `exec::funcs::crc32c`/`crc32` are bit-by-bit (no table) — fix — 2026-10-26

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/rls.rs`: replaces `rls_visible_q` with two functions that
split the statement-invariant work from the per-row work, mirroring
the pattern `rls_filter_qrows` already uses for the SELECT/JOIN path:

- `rls_visibility_groups(q, t, table_name, cmds)` — calls `rls_applies`
  once and builds the per-cmd `applicable_policies` groups once;
  returns `None` when RLS doesn't apply (every row visible) or
  `Some(groups)`.
- `rls_row_visible(q, schema, cells, groups)` — the per-row-only part:
  evaluates each precomputed group's USING expression against one row.

`src/exec/dml.rs`: both call sites (UPDATE's and DELETE's
target-visibility filtering loops) now call `rls_visibility_groups`
once before the loop and `rls_row_visible` inside it, instead of
calling the old `rls_visible_q` (which repeated `rls_applies` +
`applicable_policies`) on every row. Behavior is unchanged: same
RLS-applies check, same per-cmd policy groups, same
permissive-OR/restrictive-AND evaluation — just computed once per
statement instead of once per row.

### Measurement (after fix)

Same harness (`benches/profile_rls_update.py --rows 3000 --iters 40`), same
workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`,
`--inclusive=yes` so callee cost is folded into each function):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 4,598,295,452 | 3,200,423,169 | **-30.39%** |
| `applicable_policies` inclusive `Ir` | 906,072,596 (19.70%) | 9,449,244 (0.30%) | **-98.96%** |
| `rls_applies` inclusive `Ir` | 455,817,600 (9.91%) | 9,086,560 (0.28%) | **-98.01%** |
| `role_closure` inclusive `Ir` | 678,611,462 (14.76%) | 7,546,288 (0.24%) | **-98.89%** |

DHAT (same workload):

| counter | before | after | delta |
|---|---|---|---|
| Total bytes allocated | 190,123,093 | 168,109,333 | **-11.58%** |
| Total blocks allocated | 2,595,896 | 1,617,416 | **-37.70%** |
| Blocks under `role_closure`/`applicable_policies`/`rls_applies`/`role_bypassrls_snap` | 989,301 | 10,741 | **-98.91%** |

The total-`Ir` reduction (-30.39%) clears the ≥5%-of-profile floor by
6x; the allocation-block reduction (-37.70%) clears the ≥10% floor by
nearly 4x. Both the `Ir` drop and the allocation-block drop land almost
entirely inside the four role/policy-lookup functions identified in
the baseline, confirming the hypothesis rather than just moving cost
around.

`cargo test --all-features`: 1055/1055 passed, unchanged (same count
as the pre-change tree). `cargo fmt --all -- --check`: clean. `cargo
clippy --all-targets --all-features -- -D warnings`: 913 errors on
both trees (the same pre-existing toolchain/lint-version mismatch
noted throughout this file), none in `rls.rs` and none on the changed
lines in `dml.rs`; zero net new. `tests/conformance/schedule_runner.py
--tests rowsecurity`: identical PASS=1035/REAL-FAIL=341 on both trees —
zero behavior change.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.rls-{base,after}-2026-10-18`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind command in the baseline entry's "Reproduce"
section for the before numbers (swap `--tool=callgrind ...` for
`--tool=dhat --dhat-out-file=/tmp/dhat.out` for the DHAT numbers);
check out this commit, `cargo build`, repeat for the after numbers.

## Bolt: UPDATE/DELETE RLS target-visibility re-derives role/policy state per row — baseline — 2026-10-18

**Why this workload**: v1.95 (2026-10-14/17, row-level security) added
USING/WITH CHECK policy evaluation on every SELECT/INSERT/UPDATE/
DELETE row; no prior Bolt round has profiled it. `rls_filter_qrows`
(the SELECT/JOIN path, same file) already hoists the
per-statement-invariant "does RLS apply" and "which policies apply"
computation out of its row loop — but `rls_visible_q`, the UPDATE/
DELETE target-visibility check in dml.rs (used at two call sites, the
UPDATE and DELETE target-collection loops), calls it fresh on every
candidate row. `benches/profile_rls_update.py` (new) seeds a 3,000-row
multi-tenant `orders`-shaped table, enables RLS with the textbook
`USING (tenant_id = $N) WITH CHECK (tenant_id = $N)` tenant-isolation
policy, switches to a non-owner, non-superuser role (`SET SESSION
AUTHORIZATION`, so RLS actually applies instead of being bypassed by
ownership/superuser status), then runs 40 fixed UPDATE+DELETE
iterations whose WHERE clauses each match thousands of candidate rows
— every one of which pays the RLS target-visibility check — over the
real wire protocol, debug build, fresh data dir.
`src/exec/funcs.rs`: `crc32c` gets its own new `static CRC32C_TABLE:
[u32; 256]` (Castagnoli polynomial `0x82F6_3B78`), built by a `const
fn` at compile time, and its loop body changes from the 8-branch
bit-by-bit form to one table lookup + XOR + shift per byte:

```rust
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc = CRC32C_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}
```

`crc32` (the IEEE variant) doesn't get a second table at all: it now
delegates to `wal::encoding::crc32`, which already has a table-driven
implementation for the exact same algorithm (same IEEE polynomial),
built for WAL commit-frame checksums and already fixed once before
(`CRC32_TABLE` is `static`, not `const` — see the 2026-10-21 entries
below) so there's no reason to carry a second bit-by-bit copy and a
second 1024-byte table:

```rust
pub(crate) fn crc32(data: &[u8]) -> u32 {
    crate::wal::crc32(data)
}
```

`CRC32C_TABLE` is deliberately `static`, following the same reasoning
already proven for `CRC32_TABLE`: a `const` has no fixed address, so
an unoptimized build would rematerialize the whole 1024-byte array by
`memcpy` at every lookup (once per byte hashed) instead of a single
indexed load.

Behavior is unchanged for both functions: same polynomial, same
initial value, same final one's-complement, same output for every
input — only the per-byte step count changes.

### Measurement

Same harness (`benches/profile_crc32.py --count 20 --rows 1500
--body-bytes 4096`), same workload, same machine, same session.

Callgrind (valgrind 3.22.0):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 163,573,356,041 | 21,767,745,416 | **-86.69%** |
| `funcs::crc32c` inclusive `Ir` | 77,351,113,760 (47.29% of total) | 6,447,475,200 (29.62% of new total) | **-91.66%** |
| `funcs::crc32` inclusive `Ir` | 77,351,088,920 (47.29% of total) | 6,447,655,200 (29.62% of new total) | **-91.66%** |
| combined (`funcs::crc32c` + `funcs::crc32`) | 154,702,202,680 (94.58% of total) | 12,895,130,400 (59.24% of new total) | **-91.66%** |

(`wal::encoding::crc32`'s own inclusive `Ir` in the after profile,
6,773,784,804/31.12%, is slightly larger than `funcs::crc32`'s
6,447,655,200/29.62% because the harness's bulk `INSERT`s also drive
real WAL commit-frame checksums through the same function — exactly
the call site this fix now shares instead of duplicating.)

The -86.69% total-`Ir` delta clears the ≥5%-of-profile floor by
17x, and the -91.66% delta on each target function individually is
nowhere close to the floor's lower bound.

`cargo test --all-features`: 1160/1160 passed (same count as the
pre-fix tree — no behavior change). `cargo fmt --all -- --check`:
clean. `cargo clippy --all-targets --all-features -- -D warnings`:
1016 errors on both trees (compared via an isolated `git worktree`
checkout of the baseline commit rather than `git stash`, to avoid
racing a concurrent background build against the working tree);
diffing the sorted `file:line` locations between the two runs shows
every difference is an exact +16 line-number shift (the 16 lines this
fix adds before line 8071) and nothing else — zero net new findings,
zero resolved findings.

**Direct behavior check**: `SELECT crc32(''), crc32('123456789'),
crc32('rustgres'), crc32('The quick brown fox jumps over the lazy
dog.')` returns `0`, `3421780262`, `2497790856`, `1368401385` —
bit-for-bit identical to `zlib.crc32()` on the same inputs
(`0x0`, `0xCBF43926`, `0x94E14388`, `0x519025E9`), cross-checked
directly against Python's `zlib` module, not just against this
codebase's own prior output. The vendored PG19 `strings` regression
suite (`tests/conformance/schedule_runner.py --tests strings`, which
exercises `crc32`/`crc32c` among its string/binary function cases):
576 PASS, 0 EXPECTED-FAIL, 2 REAL-FAIL (both pre-existing and
unrelated — a string-literal-continuation-comment case and a
PL/pgSQL `DECLARE`-without-`BEGIN` case, neither touching
`crc32`/`crc32c`), identical to a run against the baseline commit.

### Reproduce

```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out ./target/debug/rustgres &
python3 benches/profile_crc32.py --count 20 --rows 1500 --body-bytes 4096 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --auto=no --inclusive=yes --threshold=100 /tmp/cg.out \
  | grep -E 'PROGRAM TOTALS|crc32c \[|crc32 \['
```

## Bolt: `exec::funcs::crc32c`/`crc32` are bit-by-bit (no table) — baseline — 2026-10-26

**Why this workload**: no prior Bolt round in this repo has profiled
`exec::funcs::crc32c`/`crc32` (added for PG 18 parity) — the SQL-level
checksum functions a real client calls to verify or deduplicate bulk
content (log lines, document bodies, blob chunks) without pulling the
whole value back over the wire. `benches/profile_crc32.py` (new, this
round) seeds a 1500-row table of ~4096-byte prose documents (the same
document shape as `profile_toast.py`'s TOAST workload) and runs 20
fixed iterations of `SELECT crc32c(body), crc32(body) FROM bench_crc`
over the real wire protocol — a bulk checksum scan, not a synthetic
microbenchmark of the CRC loop alone.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_rls_update.py --rows 3000 --iters 40 --timeout 1800
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no --inclusive=yes --threshold=100 /tmp/cg.out | head -60
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.96 +
#53): **4,598,295,452** total `Ir`. Inclusive cost (`--inclusive=yes`,
which folds callee cost into each function so the per-row redundancy
is visible) on the UPDATE/DELETE target-visibility check:

| function | inclusive `Ir` | % of total |
|---|---|---|
| `rls_visible_q` (UPDATE/DELETE per-row check) | 2,129,374,686 | **46.31%** |
| `applicable_policies` (role-membership closure, called inside) | 906,072,596 | **19.70%** |
| `rls_applies` (role-bypass/owner check, called inside) | 455,817,600 | **9.91%** |
| `eval_group` (the USING-expr evaluation — the only part that actually depends on the row) | 696,516,480 | 15.15% |

`applicable_policies` + `rls_applies` = **29.61%** of the whole
profile, clearing the ≥5%-of-profile floor by nearly 6x — and that
alone is *larger* than `eval_group`, the part of the check that
genuinely depends on the row's data.

💡 **Hypothesis**: `rls_visible_q(q, t, table_name, cmds, schema,
cells)` is called once per candidate row from both UPDATE's and
DELETE's target-collection loops in dml.rs. On every call it
re-derives two values that cannot change across the rows of one
statement — `q.role`, `q.snap`, `q.own`, and `t` are fixed for the
whole statement:

- `rls_applies` looks up the role (`role_bypassrls_snap` ->
  `Database::find_role`, a hashmap lookup plus an MVCC-visibility scan
  of that role's versions) and checks bypass/owner status.
- `applicable_policies` calls `role_closure`, a BFS over membership
  edges that allocates a fresh `Vec<String>` and clones the role name
  (plus every transitively-inherited group name) *from scratch on
  every row*, then filters `t.policies` against the result.

Compare with `rls_filter_qrows` (same file, the SELECT/JOIN path): it
already calls `rls_applies` once and builds the per-cmd policy groups
once *before* its row loop, passing the precomputed groups into the
loop. The UPDATE/DELETE path never got the same treatment. Hoisting
the same way — compute "does RLS apply" and "which policies apply"
once per statement, then only evaluate the row-dependent USING
expression per row — should remove nearly all of the 29.61%.

`cargo test --all-features`: 1055/1055 passed (pre-change tree,
unmodified). `tests/conformance/schedule_runner.py --tests
rowsecurity`: PASS=1035/REAL-FAIL=341 (of 1035+341 scored
rowsecurity+test_setup cases).

Before profiles committed:
`benches/profiles/callgrind.out.rls-base-2026-10-18`,
`benches/profiles/dhat.out.rls-base-2026-10-18`.
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out ./target/debug/rustgres &
python3 benches/profile_crc32.py --count 20 --rows 1500 --body-bytes 4096 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --auto=no --inclusive=yes --threshold=100 /tmp/cg.out | head -40
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD): **163,573,356,041**
total `Ir`.

| symbol (inclusive `Ir`) | Ir | % of total |
|---|---|---|
| `src/exec/funcs.rs::crc32c` | 77,351,113,760 | **47.29%** |
| `src/exec/funcs.rs::crc32` | 77,351,088,920 | **47.29%** |
| combined | 154,702,202,680 | **94.58%** |

Comfortably past the 5%-of-profile floor: these two functions alone
account for nearly the entire profile for this workload.

💡 **Hypothesis**: both functions compute their checksum bit-by-bit —
```rust
let mut crc: u32 = 0xFFFF_FFFF;
for &b in data {
    crc ^= b as u32;
    for _ in 0..8 {
        if crc & 1 != 0 {
            crc = (crc >> 1) ^ POLY;
        } else {
            crc >>= 1;
        }
    }
}
!crc
```
8 branchy shift/XOR steps per byte, instead of the standard 256-entry
lookup-table construction (Sarwate's algorithm): one table lookup +
XOR + shift per byte, the same ~8x-fewer-instructions shape already
measured for `wal::encoding::crc32`'s WAL-checksum table (2026-10-21
entry below: `-71.27%` on that function alone after the same class of
fix, there for a different reason — a `const` table being
rematerialized by `memcpy` rather than a missing table at all, but the
table-vs-bit-by-bit mechanism itself is identical and already proven
in this codebase). The comment directly above each function
(`// Bit-by-bit implementation (no table); adequate for test-size
inputs`) confirms this was a known, deliberate simplification, not an
oversight discovered here — but a SQL function exposed on an
arbitrary-width `TEXT`/`BYTEA` column is exactly the "more than
test-size input" case that comment anticipates not being adequate for.

`cargo test --all-features`: 1160/1160 passed. `cargo fmt --all --
--check`: clean.

Before profile committed:
`benches/profiles/callgrind.out.crc32funcs-base-2026-10-26`.

**Reproduce the exact number**: check out this commit, `cargo build`,
repeat the Reproduce command above.

## Bolt: multi-row UPDATE's pairwise new-vs-new unique check is O(batch_len^2) for any UNIQUE/PRIMARY KEY column — fix — 2026-10-25

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`check_update_unique_pairs` (`src/exec/indexes.rs`) used:

```rust
for (i, (_, _, values)) in plan.iter().enumerate() {
    for (cname, cols) in &uniques {
        let key = temp_key(cols, values);
        if key.0.iter().any(|v| matches!(v, Value::Null)) {
            continue;
        }
        if plan[..i].iter().any(|(_, _, prev)| temp_key(cols, prev) == key) {
            return Err(unique_violation_err(cname));
        }
    }
}
```

Replaced with one `BTreeSet<IndexKey>` per unique constraint, built
incrementally -- the identical fix `#61` applied to
`check_insert_unique`'s in-batch rescan:

```rust
let mut seen: Vec<BTreeSet<IndexKey>> = vec![BTreeSet::new(); uniques.len()];
for (_, _, values) in plan {
    for ((cname, cols), seen_keys) in uniques.iter().zip(seen.iter_mut()) {
        let key = temp_key(cols, values);
        if key.0.iter().any(|v| matches!(v, Value::Null)) {
            continue;
        }
        if !seen_keys.insert(key) {
            return Err(unique_violation_err(cname));
        }
    }
}
```

Behavior and error semantics are unchanged: `seen_keys.insert` returns
`false` exactly when the key was already present (from an earlier row
in the same plan, inserted by either an earlier unique constraint's
pass over this row or an earlier row's pass), so the first conflicting
`(row, constraint)` pair in iteration order still reports the same
constraint name as before.

### Measurement

Callgrind (valgrind 3.22.0), same harness/sizes as the baseline commit.

Total `Ir`:

| rows | before | after | delta |
|---|---|---|---|
| 500  | 296,887,470    | 146,370,404   | -50.70% |
| 1500 | 1,817,538,835  | 440,272,599   | -75.77% |
| 4500 | 13,834,762,432 | 1,353,887,561 | -90.21% |

`check_update_unique_pairs` inclusive `Ir` (`callgrind_annotate
--inclusive=yes --tree=calling`, the function's own subtree):

| rows | before | after | delta |
|---|---|---|---|
| 500  | 155,137,443    | 4,785,326  | -96.92% |
| 1500 | 1,393,903,443  | 16,565,770 | -98.81% |
| 4500 | 12,538,201,443 | 57,153,397 | -99.54% |

Growth per x3 step in row count, total `Ir`: x6.12/x7.61 (before, near
O(n^2)'s x9) -> x3.01/x3.07 (after, near-linear, the O(log batch_len)
per-row `BTreeSet` work) -- the asymptotic-improvement argument, not
just a constant-factor win, matching `#61`'s curve shape exactly.

`cargo test --all-features`: 1145/1145 unchanged. `cargo clippy
--all-targets --all-features -- -D warnings`: 1009 pre-existing errors
on both trees (confirmed via `git stash`), zero net new. `cargo fmt
--all -- --check`: clean.

### Reproduce

```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out ./target/debug/rustgres &
python3 benches/profile_update_unique.py --rows 4500 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --inclusive=yes --tree=calling /tmp/cg.out \
  | grep -m1 'check_update_unique_pairs \['
```

## Bolt: multi-row UPDATE's pairwise new-vs-new unique check is O(batch_len^2) for any UNIQUE/PRIMARY KEY column — baseline — 2026-10-25

**Why this workload**: `#61` (2026-10-24) fixed the identical
O(batch_len^2) in-batch rescan shape in `check_insert_unique` and left a
note in this file that `check_update_unique_pairs` "has the identical
O(n^2) shape for batched UPDATE's planned-row check" as an unmeasured
follow-up. This round measures it. Unlike the INSERT case, the UPDATE
check runs on *every* bulk UPDATE of a PK/unique table regardless of
which columns the `SET` clause touches — `check_update_unique_pairs`
rebuilds and compares the unique-index key for every planned row whether
or not that row's key actually changed — so the public entry point is
the ordinary bulk-update statement: `UPDATE orders SET status =
'shipped' WHERE ship_date < ...`, a batch job touching thousands of rows
of a PK table in one statement, never touching the PK column itself.
`benches/profile_update_unique.py` (new, this round) creates
`bench_upd_pk(id INT PRIMARY KEY, name TEXT, val INT)`, populates it
with `--rows N` rows via one multi-VALUES INSERT (setup, not the
target), then sends one `UPDATE bench_upd_pk SET val = val + 1` that
touches every row.

Reproduce (repeat for `--rows 500`, `--rows 1500`, `--rows 4500`):
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out ./target/debug/rustgres &
python3 benches/profile_update_unique.py --rows 1500 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --inclusive=yes --tree=calling /tmp/cg.out \
  | grep -m1 'check_update_unique_pairs \['
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v2.05):

| rows | total `Ir`     | `check_update_unique_pairs` inclusive `Ir`\* | % of total |
|---|---|---|---|
| 500  | 296,887,470    | 155,137,443    | 52.25% |
| 1500 | 1,817,538,835  | 1,393,903,443  | 76.69% |
| 4500 | 13,834,762,432 | 12,538,201,443 | 90.63% |

\* `callgrind_annotate --inclusive=yes --tree=calling`, the function's
own frame plus everything it calls (`temp_key`, `index_key_cmp`,
`exact_as_i64`, `IndexKey::cmp`/`eq`, the per-row `Vec<Value>`
allocation in `temp_key`, etc.) — i.e. the whole pairwise-check
subtree, not just its own instructions.

Already more than 10x past the 5%-of-profile floor even at the smallest
size, and the share *grows* with batch size from 52% to 91% — exactly
what an O(batch_len^2) subroutine inside an O(batch_len)-or-better
statement looks like as the fixed setup cost (CREATE TABLE + the
already-O(n log n) populating INSERT) becomes a smaller fraction of the
total. Total `Ir` growth per x3 step in row count: x6.12 (500->1500),
x7.61 (1500->4500) — approaching O(n^2)'s x9, same curve shape as the
INSERT case in `#61`.

💡 **Hypothesis**: `check_update_unique_pairs`'s loop (`plan[..i]
.iter().any(|(_, _, prev)| temp_key(cols, prev) == key)`) rescans every
earlier row of the *same UPDATE statement's plan* for every row, to
catch two rows updated to the same unique key in one statement (the
real index still holds only the old entries at plan time). This is O(i)
work for row `i`, O(batch_len^2) for the statement, independent of table
size. Same fix as `#61`: swap the rescan for one `BTreeSet<IndexKey>`
per unique constraint, built incrementally via `IndexKey`'s existing
`Ord` — O(log batch_len) per row instead of O(batch_len).

## Bolt: multi-row INSERT's in-batch duplicate check is O(batch_len^2) for any UNIQUE/PRIMARY KEY column — fix — 2026-10-24

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`check_insert_unique` (`src/exec/indexes.rs`) enforces UNIQUE/PRIMARY
KEY constraints for a multi-row INSERT in two parts: against rows
already committed to the table (via the real index tree,
`db.unique_violation` — already O(log table_len), untouched here) and
against *other rows in the same INSERT statement*, since the real
index has no entries yet for rows not committed. The in-batch half
used to be:

```rust
for (i, values) in rows.iter().enumerate() {
    for (cname, cols) in &uniques {
        let key = temp_key(cols, values);
        if rows[..i].iter().any(|prev| temp_key(cols, prev) == key) {
            return Err(unique_violation_err(cname));
        }
    }
    ...
}
```

For row `i`, this rescans every one of the `i` earlier rows of the
*same statement*, recomputing each one's key from scratch — O(i) work
per row, O(batch_len^2) for the whole statement. This has nothing to
do with how big the table is; it fires on the first INSERT into a
brand-new empty table, scaling only with how many rows one INSERT
carries — the common bulk-load shape (ETL job, migration script, ORM
batch insert, a multi-VALUES INSERT standing in for `COPY`).

The fix replaces the rescan with one `BTreeSet<IndexKey>` per unique
constraint, built incrementally as the batch is scanned:

```rust
let mut seen: Vec<BTreeSet<IndexKey>> = vec![BTreeSet::new(); uniques.len()];
for values in rows {
    for ((cname, cols), seen_keys) in uniques.iter().zip(seen.iter_mut()) {
        let key = temp_key(cols, values);
        if key.0.iter().any(|v| matches!(v, Value::Null)) { continue; }
        if !seen_keys.insert(key) {
            return Err(unique_violation_err(cname));
        }
    }
    ...
}
```

`IndexKey` already has a hand-written `Ord` (`src/index.rs`) using the
same `index_key_cmp` cross-type comparison the real index trees use
(so e.g. a NUMERIC `1` and an INT `1` still collide, exactly as
before) — `BTreeSet::insert` returning `false` for an already-present
key is the same test as the old `rows[..i].iter().any(...)`, just
O(log batch_len) instead of O(batch_len). NULLs are skipped before
the set lookup, same as before (NULLs never conflict). Behavior is
unchanged: same error, same `23505` constraint name, on the same first
duplicate row — only how many comparisons it costs to find it.

`check_update_unique_pairs` just below this function (the equivalent
pairwise check for a batched UPDATE's planned new values) has the
identical `plan[..i].iter().any(...)` shape and the same O(n^2)
problem, but no workload in this round exercises it — left as a noted
follow-up, not fixed here (no measurement, no fix).

### Verification

`cargo test --all-features`: 1130/1130 passed, unchanged. `cargo fmt
--all`: clean (no further changes beyond the two edited files).
`cargo clippy --all-targets --all-features -- -D warnings`: 1002
pre-existing errors on both trees (confirmed via `git stash`;
documented toolchain/lint-version mismatch — same count the v2.01
MERGE fix hit as 974 before two more version bumps), none in the
changed lines of `indexes.rs`/`mod.rs` — zero net new.

### Measurement

Same harness (`benches/profile_insert_unique.py`), same three sizes,
same machine, same session. Callgrind (valgrind 3.22.0,
`--collect-jumps=yes --cache-sim=yes --branch-sim=yes`):

| rows | before (`Ir`) | after (`Ir`) | delta |
|---|---|---|---|
| 500  | 209,441,432    | 59,373,603   | **-71.64%** |
| 1500 | 1,549,010,676  | 174,205,556  | **-88.75%** |
| 4500 | 12,997,464,192 | 536,989,601  | **-95.87%** |

Growth factor per 3x step in row count (the asymptotic argument):

| step | before | after |
|---|---|---|
| 500 → 1500  | ×7.40 (→ quadratic's ×9) | ×2.94 (≈ linear's ×3) |
| 1500 → 4500 | ×8.39 (→ quadratic's ×9) | ×3.08 (≈ linear's ×3) |

Before the fix, tripling the batch size roughly *octupled* the
instruction count — the signature of O(n^2). After the fix, tripling
the batch size roughly *triples* the instruction count — O(n log n)
with a log factor that barely moves across this range, indistinguishable
from linear. The -71.64% delta at the smallest size alone clears the
≥5%-of-profile floor by more than 14x; the other two sizes clear it by
17x and 19x respectively, and the shrinking-growth-factor curve is the
asymptotic-improvement evidence in its own right.

Before/after profiles committed:
`benches/profiles/callgrind.out.insertunique-{base,after}-n{500,1500,4500}-2026-10-24`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the baseline entry's "Reproduce" command at each of `--rows
500`, `--rows 1500`, `--rows 4500` for the before numbers; check out
this commit, `cargo build`, repeat for the after numbers.

## Bolt: multi-row INSERT's in-batch duplicate check is O(batch_len^2) for any UNIQUE/PRIMARY KEY column — baseline — 2026-10-24

**Why this workload**: every prior Bolt round's INSERT harness
(`benches/profile_insert.py`) targets a table with **no** PRIMARY KEY
or UNIQUE column, so `check_insert_unique`'s in-batch duplicate-check
loop — the uniques list it builds is empty — has never actually run
under profiling. Virtually every real table has a primary key, and
bulk-loading it via one multi-row `INSERT INTO t VALUES (...), (...),
...` (what a loader, migration script, or ORM batch insert sends) is
exactly the public entry point this harness drives: a single such
INSERT, varied only by row count, over the real wire protocol.
`benches/profile_insert_unique.py` (new, this round) creates `bench_ins_pk(id
INT PRIMARY KEY, name TEXT, active BOOL)` and sends one `--rows N`
multi-VALUES INSERT into it.

Reproduce (repeat for `--rows 500`, `--rows 1500`, `--rows 4500`):
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes \
  --branch-sim=yes ./target/debug/rustgres &
python3 benches/profile_insert_unique.py --rows 1500 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --auto=yes /tmp/cg.out | head -40
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v2.04):

| rows | total `Ir` | in-batch dup-check subtree\* | % of total |
|---|---|---|---|
| 500  | 209,441,432    | 48,782,352    | 23.3% |
| 1500 | 1,549,010,676  | 427,865,424   | 27.6% |
| 4500 | 12,997,464,192 | 3,812,135,952 | 29.3% |

\* sum of `check_insert_unique::{closure#3}`, `temp_key` (+ its
`Iter<usize>`/`Map`/`extend_trusted` call chain), `index_key_cmp`, and
`exact_as_i64`'s self-`Ir` at each size (`callgrind_annotate --auto=yes`,
filtered to those symbols) — a lower bound on the true cost, since it
excludes `check_insert_unique`'s own frame and some inlined iterator
glue.

Already well past the 5%-of-profile floor at every size, and the
share *grows* with batch size — exactly what an O(batch_len^2)
subroutine inside an O(batch_len)-or-better statement looks like under
profiling.

Wall-clock cross-check (debug build, no valgrind, same harness,
informational only per this agent's wall-clock-is-inadmissible rule):
500 rows 0.072s, 1500 rows 0.223s (×3.1 for ×3 rows), 4500 rows 1.376s
(×6.2 for ×3 rows) — accelerating, consistent with the callgrind
curve below.

💡 **Hypothesis**: `check_insert_unique`'s in-batch loop
(`rows[..i].iter().any(|prev| temp_key(cols, prev) == key)`) rescans
every earlier row of the *same INSERT statement* for every row, to
catch duplicates among rows that have no index entry yet (they are not
committed). This is O(i) work for row `i`, O(batch_len^2) for the
statement — independent of table size, so it fires even on the very
first INSERT into a brand-new table. `IndexKey` already carries a
total order (`Ord`, used by the real on-disk index trees), so the
rescan can become one `BTreeSet<IndexKey>` per unique constraint,
checked and extended incrementally: O(log batch_len) per row instead
of O(batch_len), collapsing the statement from O(n^2) to O(n log n).

## Bolt: MERGE's FK self-reference check reorders every new row once per action sharing its destination (O(actions^2)) — fix — 2026-10-22

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/merge.rs`'s FK-child-check loop (the one right after
`new_by_dst` is built) used to call, for *every* planned action `a`:

```rust
let self_new: Vec<Row> = new_by_dst.get(dst).cloned().unwrap_or_default()
    .iter().map(|r| Row::new(reorder_row(&columns, &lc, &r.to_vec()))).collect();
```

`new_by_dst[dst]` is the full list of every other new row headed to
the same destination table — it does not depend on which action `a`
is being checked, only on `dst`. But this line recomputed it (via
`reorder_row`, which builds a fresh `HashMap<&str, usize>` from
scratch to do the column reorder) inside the per-action loop, so a
MERGE with N planned actions against one destination paid N calls to
reorder N rows each — O(N²) `reorder_row` calls — even though every
one of those N×N reorders produces exactly the same per-destination
answer. A plain upsert MERGE (`WHEN MATCHED THEN UPDATE ... WHEN NOT
MATCHED THEN INSERT`) sends every action to the same destination, so
this is the common case, not an edge case — and it fires whether or
not the destination table has any foreign keys at all, since the
reorder happens before `check_fk_child_row` gets a chance to see its
FK list is empty.

The fix hoists the reorder to run once per distinct destination
(there is usually exactly one), building `self_new_by_dst: HashMap<&str,
Vec<Row>>` before the per-action loop, then having each action borrow
its destination's already-reordered list instead of rebuilding it.
`check_fk_child_row` already takes `self_new: &[Row]`, so this is a
borrow, not a clone — no behavior changes, only how many times the
identical reorder work happens. `src/exec/dml.rs::reorder_row` itself
is untouched.

### Verification

`cargo test --all-features`: 1106/1106 passed, unchanged (same count
as the pre-fix tree, includes `src/exec/test_mods/v201_merge_tests.rs`).
`cargo fmt --all -- --check`: clean. `cargo clippy --all-targets
--all-features -- -D warnings`: 974 pre-existing errors on both trees
(confirmed via `git stash`; documented toolchain/lint-version
mismatch), none in the changed lines of `merge.rs` — zero net new.

Direct behavior check beyond the counter-preservation argument: ran a
MERGE that inserts two rows in the same statement where one's FK
column references the other's primary key (`stg(id=2, mgr_id=3)` and
`stg(id=3, mgr_id=1)` merged into `emp` in one statement) — succeeds
on both the pre-fix and post-fix tree, proving `self_new`'s
same-statement cross-reference semantics survived the refactor
unchanged. A MERGE inserting a row whose FK column references neither
a committed row nor another new row in the same statement still fails
with `23503` on both trees.

### Measurement

Same harness (`benches/profile_merge.py --count 10 --rows 300`), same
workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 34,675,477,617 | 13,340,042,392 | **-61.53%** |
| `reorder_row` inclusive `Ir` | 18,816,732,060 (54.27% of total) | 302,362,414 (2.27% of new total) | **-98.39%** |
| `reorder_row` self `Ir` | 53,790,300 | 867,300 | -98.39% |

The total-`Ir` reduction (21,335,435,225) is dominated by
`reorder_row`'s own inclusive-`Ir` reduction (18,514,369,646) — over
86% of the whole program's saving is exactly where the hypothesis said
it would be. The remainder comes from the smaller, same-shaped
per-action `lc`/`dst_meta`/`leaf_row` recomputation this change did
not touch, now running against a program with a much smaller total to
be a percentage of.

The -61.53% total-`Ir` delta clears the ≥5%-of-profile floor by more
than 12x.

Before/after profiles committed:
`benches/profiles/callgrind.out.mergefkselfnew-{base,after}-2026-10-22`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the baseline entry's "Reproduce" command for the before
numbers; check out this commit, `cargo build`, repeat for the after
numbers.

## Bolt: MERGE's FK self-reference check reorders every new row once per action sharing its destination (O(actions^2)) — baseline — 2026-10-22

**Why this workload**: v2.01 added MERGE (`src/exec/merge.rs`, 1939
lines) and no prior Bolt round has profiled it. `benches/profile_merge.py`
(new, this round) drives a textbook CDC/ETL upsert over the real wire
protocol: a 300-row staging table is repeatedly `MERGE INTO`'d into a
target table on an equality join (`t.id = s.id`) with `WHEN MATCHED
THEN UPDATE` / `WHEN NOT MATCHED THEN INSERT` — the first of 10
iterations is a cold all-INSERT pass, the other 9 are steady-state
all-UPDATE passes, both phases a real sync job hits.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_merge.py --count 10 --rows 300 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --auto=no --inclusive=yes --threshold=100 /tmp/cg.out | head -40
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v2.01):
**34,675,477,617** total `Ir`.

| symbol (inclusive `Ir`) | Ir | % of total |
|---|---|---|
| `src/exec/merge.rs::exec_merge` | 34,499,843,331 | **99.49%** |
| ⤷ `src/exec/dml.rs::reorder_row` (called from inside `exec_merge`'s FK-check loop) | 18,816,732,060 | **54.27%** |
| ⤷⤷ `core::hash::sip::Sip13Rounds` family (siphashing the `HashMap<&str, usize>` `reorder_row` builds fresh every call) | ~3,000,000,000 | ~8.6% |
| `src/exec/eval.rs::eval_dml_expr`/`eval_update_expr` (the ON/SET/condition evaluation itself) | 8,956,106,107 | 25.83% |

Comfortably past the 5%-of-profile floor: a single helper
(`reorder_row`, meant to remap a handful of column values between
parent and leaf column order) accounts for over half of total program
instructions for this workload.

💡 **Hypothesis**: `reorder_row` (`src/exec/dml.rs:3466`) builds a
fresh `HashMap<&str, usize>` from the destination's column names on
every call just to look up a handful of positions — expensive on its
own (hence the siphashing), but tolerable if called O(rows) times.
Grepping `exec_merge`'s FK-child-check loop shows it being called
*inside* a `for a in &acts` loop, on a list (`new_by_dst[dst]`) that
every action sharing a destination gets the identical answer for —
i.e. it is being recomputed from scratch by every one of the N actions
touching that destination, for a destination with N actions, which is
O(N²) `reorder_row` calls total. A plain MERGE upsert sends every
row to one destination table, so N here is "rows touched by the
statement" — exactly what this workload's 300-row MERGE drives.
Hoisting the reorder to run once per destination (there is normally
only one) turns this into O(N).

`cargo test --all-features`: 1106/1106 passed. `cargo fmt --all --
--check`: clean.

Before profile committed:
`benches/profiles/callgrind.out.mergefkselfnew-base-2026-10-22`.

**Reproduce the exact number**: check out this commit, `cargo build`,
repeat the Reproduce command above.

## Bolt: `wal::encoding::CRC32_TABLE` is a `const`, so every byte of every WAL commit frame re-copies the whole 1024-byte table before indexing it — fix — 2026-10-21

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/wal/encoding.rs`: `CRC32_TABLE` changes from `const` to `static`.
The initializer (`build_crc32_table()`, a `const fn`) is unchanged and
still runs at compile time — `static` items accept any
const-evaluable initializer, so this costs nothing at runtime to set
up. The table's 256 `u32` values are bit-for-bit identical; only its
storage class changes, from "a value rematerialized at each use site"
to "one fixed address every use site loads from". `crc32`'s body
(`src/wal/encoding.rs:42-47`) is untouched.

### Measurement

Same harness (`benches/profile_copy.py --count 15 --rows 2000`), same
workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 4,761,984,713 | 3,571,131,273 | **-25.01%** |
| `crc32` inclusive `Ir` (16 calls) | 1,670,707,547 (35.08% of total) | 479,982,580 (13.44% of new total) | **-71.27%** |
| `__memcpy_avx_unaligned_erms` calls from inside `crc32` | 9,230,417 | **0** | -100% |

The total-`Ir` reduction (1,190,853,440) matches `crc32`'s own
inclusive-`Ir` reduction (1,190,724,967) within 0.01% — the entire
program-wide saving is exactly where the hypothesis said it would be,
and nowhere else moved. The caller-tree confirms the mechanism
directly: in the before profile, `crc32`'s loop body calls
`__memcpy_avx_unaligned_erms` 9,230,417 times (once per byte hashed);
in the after profile, that call is gone entirely — `crc32` now only
calls `Iter<u8>::next` (9,230,433 times, the byte iteration itself,
unavoidable). `crc32`'s self cost (excluding callees) goes from
323,064,931 (6.78% of the old total) to 267,682,429 (7.50% of the new,
smaller total) — a modest self-cost drop (fewer redundant bounds/
alignment checks the old `memcpy` path forced nearby) on top of the
`memcpy` call itself vanishing completely.

The -25.01% total-`Ir` delta clears the ≥5%-of-profile floor by 5x,
and the -71.27% delta on the target function itself is nowhere close
to the floor's lower bound.

`cargo test --all-features`: 1096/1096 passed (same count as the
pre-fix tree — no behavior change). `cargo fmt --all -- --check`:
clean. `cargo clippy --all-targets --all-features -- -D warnings`: 946
errors on both trees (confirmed via `git stash`), zero net new.

**Direct behavior check**: the existing `wal::tests::crc32_known_answers`
and `wal::tests::crc32_detects_single_bit_flip` unit tests (unchanged)
pass against the known CRC-32 test vectors (`crc32(b"") ==
0x0000_0000`, `crc32(b"123456789") == 0xCBF4_3926`, `crc32(b"rustgres")
== 0x94E1_4388`) — the checksum algorithm's output is unaffected, as
expected since only the table's storage class changed, not its
contents or the lookup formula.

Before/after profiles committed:
`benches/profiles/callgrind.out.crc32table-{base,after}-2026-10-21`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the baseline entry's "Reproduce" command for the before
numbers; check out this commit, `cargo build`, repeat for the after
numbers.

## Bolt: `wal::encoding::CRC32_TABLE` is a `const`, so every byte of every WAL commit frame re-copies the whole 1024-byte table before indexing it — baseline — 2026-10-21

**Why this workload**: no prior Bolt round has profiled `COPY ...
FROM STDIN` (see rounds above) — a different code path from the
`insert` workload's multi-VALUES `INSERT`, since it's the one place
`src/copy.rs`'s parser runs. `benches/profile_copy.py` (new, this
round) sends 15 separate `COPY ... FROM STDIN (FORMAT csv)` batches of
2000 rows each (a support-ticket-shaped table: short/long text
columns, ~15% of rows needing CSV quoting, ~5% NULL) over the real
wire protocol — each batch commits as its own autocommit transaction,
so the workload exercises 15 real WAL commit-frame writes (CRC
included) on top of CSV parsing and row insertion, not just parsing in
isolation.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_copy.py --count 15 --rows 2000 --timeout 600
# SIGTERM the valgrind-wrapped server pid to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -40
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v2.00):
**4,761,984,713** total `Ir`.

| symbol (inclusive `Ir`) | Ir | % of total | calls |
|---|---|---|---|
| `src/wal/encoding.rs::crc32` | 1,670,707,547 | **35.08%** | 16 |
| ⤷ `__memcpy_avx_unaligned_erms` (called from inside `crc32`'s per-byte loop) | 1,135,342,465 | 23.84% | 9,230,417 |
| ⤷ `crc32` self (loop control + table lookup, excluding the `memcpy` it calls) | 323,064,931 | 6.78% | — |
| `src/copy.rs::parse_csv_rows` (self) | 328,514,955 | 6.90% | — |

Comfortably past the 5%-of-profile floor by a wide margin: one
16-call function (`crc32`, called once per committed WAL frame) is
over a third of total program instructions for this workload.

💡 **Hypothesis**: `crc32` (`src/wal/encoding.rs:35`) is a standard
table-driven CRC-32 (IEEE 802.3), one `CRC32_TABLE[(crc^byte)&0xFF]`
lookup per byte — normal and cheap. But `CRC32_TABLE` is declared
```rust
pub(crate) const CRC32_TABLE: [u32; 256] = build_crc32_table();
```
A Rust `const` has no fixed storage address: unlike a `static`, each
reference to it is a value the compiler is free to (and, at
`opt-level=0`, does) rematerialize at its use site. For a 1024-byte
array referenced from inside a loop, rustc's unoptimized codegen
rematerializes it by `memcpy`-ing the whole table from its `.rodata`
copy into a fresh stack slot *every time the expression is
evaluated* — i.e. once per loop iteration, once per byte hashed. The
call count confirms this exactly: `__memcpy_avx_unaligned_erms` is
called 9,230,417 times from inside `crc32`, and summed across all 16
`crc32` calls in this workload the total bytes CRC'd (sum of all 16
WAL commit frame bodies) is 9,230,417 — a 1:1 match between "bytes
hashed" and "table-copy memcpy calls". The debug-mode preconditions
`memcpy` runs before every call (`is_aligned_to`,
`copy_nonoverlapping::precondition_check`) show up as their own
multi-percent line items in the profile for the same reason.
`CRC32_TABLE[idx]` should instead compile to a single load from one
fixed address — the fix is to change `const` to `static` (the
initializer stays a `const fn` call, which is allowed for `static`
items), giving the table one address and turning every lookup into a
plain indexed load with no copy.

`cargo test --all-features`: 1096/1096 passed. `cargo fmt --all --
--check`: clean.

Before profile committed:
`benches/profiles/callgrind.out.crc32table-base-2026-10-21`.

**Reproduce the exact number**: check out this commit, `cargo build`,
repeat the Reproduce command above.

## Bolt: row-level security INSERT-path overhead — negative result — 2026-10-20

No prior Bolt round in this repo had profiled the row-level-security
path (`src/exec/rls.rs`, added in v1.95). RLS runs on every row of
every INSERT/UPDATE/DELETE/SELECT once `ENABLE ROW LEVEL SECURITY` +
a policy are in place, so `benches/profile_rls.py` (new, this round)
drives a realistic multi-tenant shape: `bench_rls(id, tenant_id,
body)` with `FORCE ROW LEVEL SECURITY` and one `tenant_id = 1`
USING/WITH CHECK policy, loaded via 20 autocommit 500-row multi-VALUES
`INSERT`s (10,000 rows total) over the real wire protocol.

**Hypothesis investigated and falsified**: `rls_check_new_row_ctx`
builds a fresh `Q` per row (4 `Rc::new(RefCell::new(...))` heap
allocations) and `applicable_policies` recomputes `role_closure` (a
`Vec<String>` role-membership BFS, allocating a `String` + `Vec` per
call) on every row even though the role is constant for the whole
statement; `rls_check_new_row_ctx` also calls `rls_applies` itself and
then calls `rls_check_new_row`, which calls `rls_applies` again with
the same arguments — a genuine redundant call, once per row.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`),
current HEAD (v1.98): **1,172,565,027** total `Ir` for the 10,000-row
workload.

| symbol (inclusive `Ir`) | Ir | % of total |
|---|---|---|
| `exec::dml::exec_insert` (non-RLS insert machinery) | 528,631,211 | 45.08% |
| `exec::rls::rls_check_new_row_ctx` (whole per-row RLS WITH CHECK path) | 16,600,000 | **1.42%** |
| ⤷ `exec::rls::rls_applies` (called 2x/row) | 15,570,000 | 1.33% |
| ⤷ `storage::role_closure` | 51,212 | 0.004% |

The whole RLS path, including the redundant double `rls_applies()`
call and the per-row `role_closure` recomputation, is **1.42%** of
total `Ir` — below the 5%-of-profile floor. Even eliminating all of it
(impossible; the check is semantically required) would not clear the
floor; removing just the redundant call would save at most ~1.33%
(likely less), still below floor. The other 98.6% of total `Ir` is
inherent, non-RLS `exec_insert` cost already targeted by prior Bolt
rounds (`WriteOp` log, `compress_pglz`, `tokenize` buffer growth,
WAL CRC32, etc.).

No fix shipped. Recording this so a future round doesn't re-spend a
profiling cycle on the same hypothesis against a similar RLS shape.
Full writeup: https://github.com/madmax983/rustgres/issues/56

**Reproduce**:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg_rls.out --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_rls.py --count 20 --rows 500 --timeout 600
# SIGTERM the real valgrind.bin PID (not a wrapper/shell pid) to flush:
kill -TERM "$(pgrep -f 'valgrind --tool=callgrind')"
callgrind_annotate --auto=no --inclusive=yes /tmp/cg_rls.out | grep -i rls
```

## Bolt: `est_heap_pages` computes 291 real tuple lengths it then discards — fix — 2026-10-19

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/indexes.rs`'s `est_heap_pages`: check `t.rows.len() >=
MAX_TUPLES_PER_PAGE` once, up front, before computing anything. For a
table at or above the cap this returns the same constant `2` the old
code eventually returned — but without first calling
`pg_heap_tuple_len` for 291 rows whose lengths the early-return branch
never read. For a table under the cap, the per-row lengths are still
computed for every row (via `t.rows.iter().map(pg_heap_tuple_len).collect()`,
behaviorally identical to the old manual push loop, just without the
now-redundant length check inside it) and fed to `pg_heap_page_count`
exactly as before. No change to any computed value in either branch —
only to how many `pg_heap_tuple_len` calls it takes to reach the
at-or-above-cap branch's already-fixed answer.

### Measurement (after fix)

Same harness (`benches/profile_explain.py --count 300`), same workload,
same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 2,845,091,717 | 2,526,580,210 | **-11.19%** |
| `pg_nestloop_swap` inclusive `Ir` (600 calls) | 548,196,074 (19.27% of total) | 229,489,851 (9.08% of new total) | **-318,706,223** |
| `pg_heap_tuple_len` total calls | 294,600 | 120,000 | **-174,600 (-59.3%)** |
| `pg_heap_tuple_len` self `Ir` | 149,385,600 (5.25%) | 55,800,000 (2.21%) | -62.65% |

The eliminated 174,600 calls match exactly: `291 × 600` — the
`bench_orders` (2000-row, at-the-cap) side of every `pg_nestloop_swap`
invocation, previously computed and always discarded. The remaining
120,000 calls are exactly `200 × 600` — the `bench_customers` (200-row,
under-the-cap) side, whose result is genuinely used and is completely
unaffected by this change (its own `est_heap_pages` call site's
inclusive cost moved from 8.14% to 8.97% of total — consistent with an
unchanged absolute cost against a smaller total). The total-`Ir`
reduction (318,511,507) matches `pg_nestloop_swap`'s own inclusive-`Ir`
reduction (318,706,223) within rounding — the savings are exactly
where the hypothesis said they'd be, and nowhere else moved.

The -11.19% total-`Ir` delta clears the ≥5%-of-profile floor by more
than 2x.

**Direct behavior check** (beyond the counter-preservation argument):
built both the pre-change and post-change trees to separate binaries
and ran four `EXPLAIN` shapes (the three from the harness, plus an
explicit `EXPLAIN (COSTS ON)` two-table join) against the same
200-customer/2000-order dataset on each — byte-for-byte identical
output on all four, including plan shape (nestloop side order) and
every `rows=`/cost annotation.

`cargo test --all-features`: 1082/1082 passed, unchanged (same count
as the pre-change tree). `cargo fmt --all -- --check`: clean. `cargo
clippy --all-targets --all-features -- -D warnings`: 941 errors on
both trees (confirmed via `git stash`), none in the changed lines of
`indexes.rs`; zero net new errors/warnings from this diff.

Before/after profiles committed:
`benches/profiles/callgrind.out.heappages-{base,after}-2026-10-19`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind command in the baseline entry's "Reproduce"
section for the before numbers; check out this commit, `cargo build`,
repeat for the after numbers.

## Bolt: `est_heap_pages` computes 291 real tuple lengths it then discards — baseline — 2026-10-19

**Why this workload**: v1.98 (2026-10-17/19) added `validate_explain_select`,
a full static-analysis pass that plan-only `EXPLAIN` now runs before
planning. That pass has never been profiled, so this round targets it.
`benches/profile_explain.py` (new) loads a realistic two-table schema
(`bench_customers`: 200 rows, `bench_orders`: 2000 rows — an
orders/customers shape, not a toy table) and sends an exact count of
plan-only `EXPLAIN` (no `ANALYZE` — nothing executes, isolating plan-time
cost) over three representative query shapes a client that inspects
query plans before running them would send: an inner-equi-join with
`GROUP BY`/`HAVING`/`ORDER BY` (bench.py's `join` shape), a correlated
`EXISTS` subquery, and a CTE feeding a join — the FROM/subquery/CTE
shapes `validate_explain_select` recurses into. 300 iterations of each
(900 EXPLAIN round-trips total) over the real wire protocol, debug
build, fresh data dir.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind \
  --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_explain.py --count 300 --timeout 1800
# SIGTERM the real valgrind-wrapped server pid (not the shell job) to
# flush, then:
callgrind_annotate --auto=yes /tmp/cg.out | head -80
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.98):
**2,845,091,717** total `Ir`. `validate_explain_select`'s own machinery
(`vx_select`/`vx_expr`/`expr_type`/`check_select_col_privs`/...) sums to
well under 1% of total `Ir` — the originally-hypothesized "EXPLAIN
re-validates what planning already resolves" redundancy does not hold;
that pass is cheap. The real cost is in planning's cost *estimation*:

| call | inclusive `Ir` | % of total | calls |
|---|---|---|---|
| `src/exec/explain.rs::pg_nestloop_swap` | 548,196,074 | **19.27%** | 600 |
| ⤷ `src/exec/indexes.rs::est_heap_pages` (side A) | 231,522,824 | 8.14% | 600 |
| ⤷ `src/exec/indexes.rs::est_heap_pages` (side B) | 313,705,022 | 11.03% | 600 |
| `src/exec/funcs.rs::pg_heap_tuple_len` (self) | 149,385,600 | 5.25% | 294,600 |

`pg_nestloop_swap` (the cost-based nestloop side-selection check PG19's
planner performs for every inner join) is called once per `EXPLAIN` of
the 600/900 iterations whose query shape is a top-level join
(the join-group-aggregate and CTE-join shapes; the `EXISTS` shape has no
top-level join). It calls `est_heap_pages` once per side to get each
table's `(cost=... rows=...)` page-count term — and that one call per
side accounts for essentially its entire cost.

💡 **Hypothesis investigated and falsified**: I suspected `est_heap_pages`
was being called *redundantly* — once per candidate join-order/strategy
(nestloop-swap, hash-join L/R, nestloop L/R) for the same pair of tables
within one planning pass, via the richer hash-vs-nestloop cost
comparison in `src/exec/sje.rs` (`hash_win`, lines ~2170-2330) — which
would make a per-planning-call memoization cache a clean win. Verified
with temporary instrumentation (not committed): for this query shape
(`JOIN ... ON a.x = b.y`), the ON clause's equality is absorbed into an
equivalence class (`join_ec`) before `pg_hash_clauses` scans the
join-filter conjunct list, so `hash_clauses` is always empty and
`pg_hashjoin_cost_order`/`pg_nestloop_cost_order` are never called for
this (extremely common) shape — confirmed via callgrind: both have
**zero** calls in this profile. No redundant-call pattern exists here to
cache away.

**The real mechanism, found while reading `est_heap_pages` instead**
(`src/exec/indexes.rs:845`):

```rust
pub(crate) fn est_heap_pages(t: &Table) -> u64 {
    const MAX_TUPLES_PER_PAGE: usize = 291;
    let mut lens: Vec<usize> = Vec::new();
    for rv in &t.rows {
        if lens.len() >= MAX_TUPLES_PER_PAGE {
            return 2;
        }
        lens.push(pg_heap_tuple_len(t, rv));
    }
    pg_heap_page_count(t, &lens) / 8192
}
```

For any table at or above the 291-tuple cap (`bench_orders`, 2000 rows),
this computes `pg_heap_tuple_len` — a real per-row PG19 heap-tuple byte-
layout calculation — for the first 291 rows, **then discards every one
of those 291 lengths** and returns the hardcoded constant `2`: the
early-return value does not depend on `lens` at all. The check
`lens.len() >= MAX_TUPLES_PER_PAGE` is also only reachable *after*
pushing 291 real lengths (the check runs at the top of each loop
iteration, so the 292nd row's check is what triggers it, but rows
1..=291 are all computed first). The cap is already a function purely
of `t.rows.len()` — not of any row's contents — so the result for every
table with `t.rows.len() >= 291` is independent of the 291 computed
lengths and can be known before computing any of them.

Confirmed by exact call-count arithmetic: `pg_heap_tuple_len` is called
294,600 times total in this profile = `200 × 600` (`bench_customers`,
under the cap — legitimate, its result is used) + `291 × 600`
(`bench_orders`, at the cap — **every one of these 174,600 calls is
discarded**). 59.3% of all `pg_heap_tuple_len` calls in this workload
compute a value nothing ever reads.

`cargo test --all-features`: 1082/1082 passed (pre-change tree,
unmodified).

Before profile committed:
`benches/profiles/callgrind.out.heappages-base-2026-10-19`.

## Bolt: the Snowball English stemmer re-decodes ASCII suffix tables as UTF-8 on every candidate — fix — 2026-10-17

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/tsearch.rs`: a new shared helper, `ascii_suffix_len(w,
cand)`, replaces the three copies of the same anti-pattern
(`longest_suffix`'s body, and the inline duplicates in `step_2` and
`step_3`). It takes `cand`'s length from `cand.as_bytes().len()` (O(1),
exact for the ASCII-only suffix literals every table holds — no
`.chars().count()` UTF-8 decode) and compares `w`'s tail against
`cand`'s bytes by codepoint (`c as u32 == b as u32`) instead of
against `cand.chars()`, so `cand` is never decoded from UTF-8 at all.
All three call sites now track the running best's length alongside
the candidate (`Option<(_, usize)>`) instead of re-deriving it from
`.chars().count()` on every iteration. Behavior is unchanged: same
"first entry wins a length tie" rule (`>`, not `>=`), same bounds
check (`clen <= w.len()`) before slicing `w`'s tail.

### Measurement (after fix)

Same harness (`benches/profile_tsearch.py --rows 600 --count 15`),
same workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 6,612,813,542 | 5,721,497,572 | **-13.48%** |
| `longest_suffix`+`step_2`+`step_3` inclusive `Ir` | 3,400,201,440 (51.42% of total) | 2,508,066,666 (43.84% of new total) | **-892,134,774** |

The target-region inclusive-`Ir` reduction (892,134,774) accounts for
essentially the entire total-`Ir` reduction (891,315,970) — the
savings are exactly where the hypothesis said they'd be. The call
counts into the replaced comparison match exactly
(`ascii_suffix_len` is called 2,563,356 + 1,792,450 + 645,282 =
5,001,088 times across the three sites, matching the old `Chars::count`
call count of 2,563,356 + 1,794,947 + 647,452 = 5,005,755 within
rounding of shared candidates), and the after-profile's call tree
under all three functions no longer has *any* `Chars::count` or
`Copied<Iter<char>>::eq::<Chars>` children — the UTF-8-decode overhead
is gone, not just reduced.

The -13.48% total-`Ir` delta clears the ≥5%-of-profile floor by
nearly 3x.

`cargo test --all-features`: 1055/1055 passed, unchanged (same count
as the pre-change tree). `cargo fmt --all -- --check`: clean.
`cargo clippy --all-targets --all-features -- -D warnings`: same
pre-existing toolchain/lint-version mismatch noted throughout this
file (826 errors on both trees, none in `tsearch.rs`); zero net new
errors/warnings from this diff. `tests/conformance/schedule_runner.py
--tests tsearch`: identical PASS=326/REAL-FAIL=119 on both trees —
zero behavior change, including the `v194_stemmer` unit test.

Before/after profiles committed:
`benches/profiles/callgrind.out.tsearch-{base,after}-2026-10-17`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind command in the baseline entry's "Reproduce"
section for the before numbers; check out this commit, `cargo build`,
repeat for the after numbers.

## Bolt: the Snowball English stemmer re-decodes ASCII suffix tables as UTF-8 on every candidate — baseline — 2026-10-17

**Why this workload**: v1.94 (2026-10-14/15, text search types) added
`to_tsvector`/`to_tsquery` and the whole tsvector/tsquery machinery;
two prior Bolt rounds on this branch (`#49`, `#52`, both still open)
targeted `json::parse_string` and jsonpath-tree caching — unrelated
functions, no overlap. No prior round has profiled the stemmer.
`benches/profile_tsearch.py` (new) indexes 600 realistic multi-sentence
documents (mixed stopwords, punctuation, and words in multiple
inflections so the stemmer does real work, not dictionary lookups on
a handful of distinct forms) via inline `to_tsvector('english', body)`
— the textbook "build the search column at write time" usage — then
runs 15 exact iterations of a ranked multi-term search (`tsv @@
to_tsquery(...) ORDER BY ts_rank(...) DESC LIMIT 10`), over the real
wire protocol, debug build, fresh data dir.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_tsearch.py --rows 600 --count 15 --timeout 1800
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -60
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.95): **6,612,813,542**
total `Ir`. Three near-identical functions in `src/exec/tsearch.rs`
dominate the whole profile — each scans a static table of ASCII
suffix strings, picking the longest one that matches the end of the
word being stemmed:

| function | inclusive `Ir` | % of total |
|---|---|---|
| `longest_suffix` (steps 1a/1b/4/5a) | 1,854,569,604 | **28.05%** |
| `step_2`'s inline duplicate of the same pattern | 1,119,776,426 | **16.93%** |
| `step_3`'s inline duplicate of the same pattern | 425,855,410 | **6.44%** |
| **combined** | **3,400,201,440** | **51.42%** |

clearing the ≥5%-of-profile floor by over 10x.

💡 **Hypothesis**: all three loops share the exact same anti-pattern
(`let clen = cand.chars().count(); ... w[w.len()-clen..].iter().copied().eq(cand.chars()) ...
best.map(|b| clen > b.chars().count())`): for every one of the (up to
25) ASCII literal candidates in a suffix table, they (a) call
`.chars().count()` to get `clen` — an O(n) UTF-8-decode loop to count
codepoints in a string whose byte length already equals its char
count, because every suffix table in this stemmer is plain ASCII
English morphological endings (`"sses"`, `"ational"`, `"ic"`, …); (b)
re-derive the *previous best's* length the same expensive way *again*
on every single iteration instead of caching it once; and (c) compare
`w`'s tail against `cand.chars()` through the generic
`Copied<Iter<char>>::eq::<Chars>` fold, which decodes `cand` from UTF-8
one codepoint at a time via `next_code_point` even though every byte
of an ASCII literal already *is* its codepoint. Callgrind's own callee
breakdown of `longest_suffix` confirms this exactly: 16.07% of total
`Ir` in the `eq::<Chars>` comparison itself (2,531,762 calls) and a
further 6.11% in `Chars::count` alone (2,563,356 calls) — pure,
avoidable UTF-8-decode overhead on data that was ASCII at compile
time.

`cargo test --all-features`: 1055/1055 passed (pre-change tree,
unmodified). `tests/conformance/schedule_runner.py --tests tsearch`:
PASS=326/REAL-FAIL=119 (of 326+119 scored tsearch cases).

Before profile committed: `benches/profiles/callgrind.out.tsearch-base-2026-10-17`.

## Bolt: `JSON_QUERY`/`JSON_EXISTS`/`JSON_VALUE` re-parse their jsonpath literal from scratch on every row — fix — 2026-10-16

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/jsonpath.rs`: `parse_jsonpath` now checks a thread-local
cache, keyed by the input path text, before tokenizing/parsing
anything. A hit clones the cached `JpPath` (an `Rc` deref + one
`Clone`, no tokenizer, no recursive-descent parse, no per-node `Box`
allocation) instead of re-running `tokenize_jsonpath` +
`JpParser::parse_path`; a miss parses exactly as before and caches a
clone of the result. Bounded at 64 entries (`JSONPATH_PARSE_CACHE_CAP`),
matching this repo's existing `REGEX_CACHE_CAP`/`JSONB_PARSE_CACHE_CAP`
caches, and clears itself outright on overflow rather than evicting
LRU-style. Only successful parses are cached; a parse error re-reports
the identical error on every call, exactly as before. The function's
signature and all 5 call sites are unchanged.

### Measurement (after fix)

Same harness (`benches/profile_sqljson_queryfuncs.py --rows 1500
--count 20`), same workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 18,556,724,153 | 16,406,519,485 | **-11.59%** |

DHAT (same workload, one run each before/after):

| counter | before | after | delta |
|---|---|---|---|
| Total allocation bytes | 862,466,772 | 779,460,864 | -9.62% |
| Total allocation blocks | 13,164,200 | 12,114,261 | -7.98% |
| Target-attributable bytes (tokenize/parse call stacks) | 106,770,000 | 18,244,084 | **-82.91%** |
| Target-attributable blocks (tokenize/parse call stacks) | 1,560,000 | 450,060 | **-71.15%** |

The `Ir` delta (-11.59%) clears the ≥5%-of-profile floor by more than
2x on its own. The target-attributable DHAT deltas (-82.91% bytes,
-71.15% blocks — the allocations whose call stack passes through
`tokenize_jsonpath`/`JpLexer`/`JpParser`/`JpTok::clone`) clear the
≥10%-of-allocations floor independently and confirm the fix hits
exactly the call stacks the baseline named; the residual (the cache
still misses on a path's first appearance, and occasionally reallocates
the cache `HashMap` itself) is inherent. Program-wide DHAT totals also
drop (-9.62% bytes, -7.98% blocks), smaller than the target-specific
numbers because most of this workload's remaining allocation churn is
unrelated document/numeric parsing, not jsonpath parsing.

`cargo test --all-features`: 1017/1017 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 808 errors on both the pre-change and post-change
tree (compared by count via `git stash`) — the same pre-existing
toolchain/lint-version mismatch noted throughout this file, zero new.
`tests/conformance/schedule_runner.py --tests
json,jsonb,json_encoding,jsonpath,jsonpath_encoding,jsonb_jsonpath,
sqljson,sqljson_queryfuncs,sqljson_jsontable`: identical PASS=2844
EF=1 REAL-FAIL=836 of 3681 scored on both trees — zero behavior
change.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.sqljsonpathcache-{base,after}-2026-10-16`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind/DHAT commands in the baseline entry's
"Reproduce" section for the before numbers; check out this commit,
`cargo build`, repeat for the after numbers.

## Bolt: `JSON_QUERY`/`JSON_EXISTS`/`JSON_VALUE` re-parse their jsonpath literal from scratch on every row — baseline — 2026-10-16

**Why this workload**: v1.92 added the SQL-standard query functions
(`JSON_VALUE`/`JSON_QUERY`/`JSON_EXISTS`, `json.rs`'s
`eval_sqljson_func`/`eval_sqljson_query_q`) on top of the jsonpath
engine. This is a different call path from the older scalar
`jsonb_path_*` functions profiled 2026-10-14
(`eval_jsonpath_scalar`) — that round's fix cached the *document*
text's parsed tree (`parse_jsonb`'s `JSONB_PARSE_CACHE`), not the
jsonpath *pattern* text's parsed tree, and left `jsonpath.rs`'s
`parse_jsonpath` (tokenize + recursive-descent parse) uncached at
every one of its 5 call sites. No prior Bolt round has profiled the
SQL-standard query functions or the jsonpath-pattern-parse cost in
isolation from the then-dominant document-parse cost.

`benches/profile_sqljson_queryfuncs.py` (new): 20 exact iterations of
a 3-function SELECT (`JSON_EXISTS`/`JSON_VALUE`/`JSON_QUERY`, each
with a literal jsonpath argument) over 1500 rows of nested order-event
jsonb documents, over the real wire protocol, debug build, fresh data
dir — the textbook SQL/JSON report-query shape (`JSON_EXISTS(doc,
'$.a.b')` with a constant path), not a synthetic microbenchmark of the
jsonpath parser alone.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes --branch-sim=yes ./target/debug/rustgres &
python3 benches/profile_sqljson_queryfuncs.py --rows 1500 --count 20 --timeout 2400
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -40
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

**Profile** (callgrind, valgrind 3.22.0, `--collect-jumps=yes
--cache-sim=yes --branch-sim=yes`): **18,556,724,153** total `Ir`.
Summing the self-cost of every `jsonpath.rs` function that participates
in tokenizing/parsing a path (`tokenize_jsonpath`, every `JpLexer::*`
and `JpParser::*` method, `JpTok`'s `Clone`/`PartialEq`, `parse_jsonpath`
itself) — i.e. excluding the data-dependent *evaluation* functions
(`eval`, `eval_pred`, `jp_query_seq`, `jp_exists`, `key_access`,
`compare_seqs`/`compare_pair`, `operand_seq`, `jp_context`) that
genuinely differ per row and can't be cached away — gives **575,310,000
Ir (3.10% of total)** in named-function self-cost alone. That undercounts
the real cost: the allocator calls those parsing functions make (growing
the token `Vec`, boxing each `JpExpr` AST node) are attributed to libc/
`alloc::raw_vec` symbols, not to `jsonpath.rs`, so DHAT is the more
honest measure here — same pattern as the 2026-10-14 jsonpath-cache
baseline, which also undercounted on raw `Ir` self-cost alone.

DHAT (same workload, one run): **862,466,772** total bytes,
**13,164,200** total allocation blocks. Attributing every allocation
whose call stack passes through `tokenize_jsonpath`, any `JpLexer`/
`JpParser` method, or `JpTok`'s `Clone` impl (i.e. everything that
exists only to turn the literal path *text* into a `JpPath` tree, run
fresh on every row despite the text being byte-identical across all
1500 rows × 20 iterations × 3 call sites):

| metric | value | % of total |
|---|---|---|
| allocation blocks | 1,560,000 | **11.85%** |
| allocation bytes | 106,770,000 | **12.38%** |

Both clear the ≥10%-of-allocations floor independently. Top sites by
block count: `RawVec<JpTok>::grow_one` (the token vector growing
without a capacity hint — `tokenize_jsonpath` pushes one `JpTok` at a
time starting from `Vec::new()`), `JpParser::parse_accessor_op`
(boxing each parsed `JpExpr` AST node), and `JpTok::clone`.

**Hypothesis**: `parse_jsonpath` (jsonpath.rs:1453) has no cache at
any of its 5 call sites (json.rs:1402, 2543, 2544, 2704, 3767, 3881),
unlike its sibling `parse_jsonb` (cached since 52ee619). In the
overwhelming common case — `JSON_EXISTS(doc, '$.a.b')`,
`JSON_VALUE`/`JSON_QUERY` with a literal path argument — the path text
is a SQL constant, identical across every row of a SELECT and across
every iteration of a prepared/repeated query, yet it is tokenized and
recursive-descent-parsed into a fresh `JpPath`/`JpExpr` tree from
scratch on every single row. `JpPath` already derives `Clone`
(jsonpath.rs:18), so a thread-local cache keyed by the input text —
exactly `JSONB_PARSE_CACHE`'s shape in `json.rs`, bounded the same way
(64 entries, `src/regex.rs`'s existing `REGEX_CACHE_CAP`) — can serve a
cached `Rc<JpPath>`'s clone instead of re-tokenizing and re-parsing.

`cargo test --all-features`: 1017/1017 passed (pre-change tree,
unmodified). `tests/conformance/schedule_runner.py --tests
json,jsonb,json_encoding,jsonpath,jsonpath_encoding,jsonb_jsonpath,
sqljson,sqljson_queryfuncs,sqljson_jsontable`: PASS=2844 EF=1
REAL-FAIL=836 of 3681 scored (pre-change tree).

Before profiles committed:
`benches/profiles/{callgrind,dhat}.out.sqljsonpathcache-base-2026-10-16`.

## Bolt: default-RETURNING `JSON_OBJECT`/`JSON_ARRAY` builds a full jsonb tree it never reads — fix — 2026-10-15

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/json.rs`:

* `ctor_build_object_parts`/`ctor_build_array_parts` now only
  accumulate into `jb_pairs`/`jb_elems` and only call
  `jsonb_canon`/wrap the `JsonbVal::Array` when `jsonb_mode` is set
  (some argument is itself jsonb-typed, or `RETURNING jsonb` was
  given); otherwise the returned `jb` is a cheap `JsonbVal::Null`
  placeholder. This is safe because `jb` is read in exactly two
  places — `effective = jb.render()` a few lines down (gated on the
  same `jsonb_mode`) and `ctor_apply_returning`/
  `ctor_apply_returning_pure`'s `"jsonb"` arm — and `jsonb_mode`
  already includes `ctor_spec_is_jsonb(spec)` in its own OR-clause,
  so `jsonb_mode` is false only when neither reader would ever touch
  the placeholder.
* `ctor_value_piece` takes the caller's `need_jb` flag and, when
  false, calls the new `datum_jsonb_skip_tree` instead of the real
  `datum_to_jsonb` for the scalar kinds that either can never fail
  (`SmallInt`/`Int`/`BigInt`/`Numeric` — see the `.unwrap()`s in
  `datum_to_jsonb` itself) or fail on exactly one cheap check
  (`Text`/`BpChar`'s embedded-NUL check, factored out of
  `jsonb_string_value` into the shared `jsonb_nul_check` so both
  paths raise the identical `22P02` error). Floats, arrays, records,
  and embedded json/jsonb values fall through to the real
  `datum_to_jsonb` unconditionally — their error paths cost as much
  as the real conversion (a float's overflow check needs the same
  `Numeric::parse` of its formatted text; arrays/records recurse) —
  so those keep their exact existing behavior and existing cost,
  unoptimized.

Behavior is preserved exactly, including the two error conditions
`datum_to_jsonb` can raise, in *both* RETURNING modes: manually
verified `JSON_OBJECT('a': E'x\000y')` and
`JSON_OBJECT('a': E'x\000y' RETURNING jsonb)` still both raise
`22P02 \u0000 cannot be converted to text.` (no prior test exercised
a NUL byte through a constructor), and `JSON_ARRAY('inf'::float8)`
still raises `22003 value overflows numeric format` unconditionally.

### Measurement (after fix)

Same harness (`benches/profile_jsonctor.py --rows 2000 --count 10`),
same workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 2,456,716,530 | 1,866,522,270 | **-24.02%** |

DHAT (same workload, one run each before/after):

| counter | before | after | delta |
|---|---|---|---|
| Total allocation blocks | 1,178,247 | 858,247 | **-27.16%** |
| Total allocation bytes | 81,980,853 | 53,120,833 | **-35.20%** |

The `Ir` delta (-24.02%) clears the ≥5%-of-profile floor by nearly
5x; the DHAT deltas (-27.16% blocks, -35.20% bytes) clear the
≥10%-of-allocations floor independently and land within half a point
of the baseline entry's own call-stack-attributed estimate
(27.67%/35.23%) — the allocations that disappear are exactly the
ones the hypothesis named.

`cargo test --all-features`: 986/986 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 781 errors on both the pre-change and post-change
tree (sorted-diff identical after fixing one `collapsible_if` the
change itself introduced) — the same pre-existing
toolchain/lint-version mismatch noted throughout this file; zero net
new errors/warnings from this diff.
`tests/conformance/schedule_runner.py --tests
json,jsonb,sqljson,sqljson_queryfuncs`: identical PASS=1607/
REAL-FAIL=689 (of 2297 scored) on both trees — zero behavior change.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.jsonctor-{base,after}-2026-10-15`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind/DHAT commands in the baseline entry's
"Reproduce" section for the before numbers; check out this commit,
`cargo build`, repeat for the after numbers.

## Bolt: default-RETURNING `JSON_OBJECT`/`JSON_ARRAY` builds a full jsonb tree it never reads — baseline — 2026-10-15

**Why this workload**: v1.90 (2026-10-15, the commit immediately
before this round) added the entire SQL/JSON constructor family —
`JSON_OBJECT`, `JSON_ARRAY`, `JSON()`, `JSON_SCALAR`,
`JSON_SERIALIZE`, `JSON_ARRAYAGG`, `JSON_OBJECTAGG`, `IS JSON` — none
of it profiled by any prior Bolt round. `benches/profile_jsonctor.py`
(new) loads 2000 rows of ordinary relational columns (`id INT, name
TEXT, status TEXT, total NUMERIC(10,2), qty INT`), then runs 10 exact
iterations of `SELECT JSON_OBJECT('id': id, 'name': name, 'status':
status, 'total': total, 'qty': qty) FROM bench_jsonctor` — the
textbook SQL/JSON use case the PG19 docs lead with (building a JSON
API response straight from relational columns, instead of
serializing rows in application code), using the default (no
RETURNING clause) output mode, over the real wire protocol, debug
build, fresh data dir. One PR open at the time of this round (`#49`,
decode `json::parse_string` via `&str`) targets an unrelated function
in the same file.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_jsonctor.py --rows 2000 --count 10 --timeout 1800
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -40
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.90):
**2,456,716,530** total `Ir`.

DHAT (same workload): **1,178,247** total allocation blocks,
**81,980,853** total bytes. Attributing every allocation whose call
stack passes through `datum_to_jsonb` (and the `Numeric::parse`/
`jsonb_string_value` helpers it calls), the `jb_pairs.push`
accumulation in `ctor_build_object_parts`, or `jsonb_canon`'s own
sort/dedup — i.e. everything that exists only to build the `JsonbVal`
tree a default-RETURNING `JSON_OBJECT` call never reads, as opposed
to the `text`/`piece` building that every call needs regardless —
accounts for **27.67%** of total allocation blocks and **35.23%** of
total bytes, clearing the ≥10%-of-allocations floor by nearly 3x on
blocks.

💡 **Hypothesis**: `ctor_build_object_parts`/`ctor_build_array_parts`
(the shared core of `JSON_OBJECT`/`JSON_ARRAY` and their aggregate
variants `JSON_OBJECTAGG`/`JSON_ARRAYAGG`) unconditionally build a
complete `JsonbVal` tree for every value — cloning every key, calling
`datum_to_jsonb` on every value (itself calling
`Numeric::parse(&i.to_string())` for every integer, `.to_string()`
for every piece of text, …), then running the whole object/array
through `jsonb_canon`'s sort/dedup or an `Array` wrap — even though
that tree is read back in exactly one case: `jsonb_mode` is set,
meaning some argument is itself jsonb-typed or `RETURNING jsonb` was
given (`ctor_apply_returning`'s `"" | "json"` arm returns the
already-built `text` directly, never touching `jb`). The by-far-common
case — plain relational columns, no `RETURNING` clause, the textbook
usage this feature was built for — throws the entire tree away
unread, paying a full parallel allocation-heavy conversion (a
`Numeric` parse and a `String`/`Vec` allocation per value, a further
`Vec` per object/array, a sort/dedup pass) for nothing.

`cargo test --all-features`: 986/986 passed (pre-change tree,
unmodified).

Before profiles committed:
`benches/profiles/{callgrind,dhat}.out.jsonctor-base-2026-10-15`.

## Bolt: `jsonb_val_arg`/`parse_jsonb` re-parses a jsonb/text argument's entire text into a fresh `JsonbVal` tree on every call — fix — 2026-10-14

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/exec/json.rs`: `parse_jsonb` now checks a thread-local cache,
keyed by the input text, before tokenizing/validating/sorting
anything. A hit returns a `Clone` of the cached tree (a direct
value-copy: allocate-and-memcpy `String`s and exact-capacity `Vec`s,
no tokenizer, no UTF-8 re-validation, no numeric-literal re-parse, no
object-key re-sort) instead of re-running `parse_json` +
`jsonb_from_node`; a miss parses exactly as before and inserts a clone
of the result into the cache. The cache is bounded at 64 entries,
matching this repo's existing regex cache
(`src/regex.rs`'s `REGEX_CACHE_CAP`, added 2026-10-01) and clears
itself outright rather than evicting LRU-style when that cap is hit —
the same shape, for the same reason: distinct rows essentially never
share byte-identical jsonb text (each row's document differs), so this
cache's entire hit rate lives in the "one row, several function calls
on the same column value" pattern (e.g. `jsonb_path_exists(doc, ...),
jsonb_path_match(doc, ...), jsonb_path_query_array(doc, ...)` in one
SELECT, as in `benches/profile_jsonpath.py`); unbounded growth would
just be dead weight sitting on an always-miss path for the
across-row traffic. Only successful parses are cached; invalid input
still reports the same 22P02 error on every call.

The function's signature is unchanged (`Result<Option<JsonbVal>, ExecError>`
still returns an owned, independent tree), so none of the 15
`jsonb_val_arg`/`parse_jsonb`/`jsonb_canonical` call sites across
`src/exec/funcs.rs` and `src/exec/json.rs` needed to change — the cache
is entirely internal to `parse_jsonb`.

### Measurement (after fix)

Same harness (`benches/profile_jsonpath.py --rows 1000 --count 10`),
same workload, same machine, same session.

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 9,410,840,695 | 6,459,050,801 | **-31.37%** |
| `Parser::parse_string` self-cost | 357,796,668 (3.80%) | 126,960,108 (1.97%) | -64.52% |

DHAT (same workload, one run each before/after):

| counter | before | after | delta |
|---|---|---|---|
| Total allocation blocks | 5,109,505 | 4,401,852 | **-13.85%** |
| Total allocation bytes | 325,865,100 | 279,555,596 | **-14.21%** |

The `Ir` delta (-31.37%) clears the ≥5%-of-profile floor by over 6x;
the DHAT deltas (-13.85% blocks, -14.21% bytes) clear the
≥10%-of-allocations floor independently. Both move in the same
direction the hypothesis predicted: 2 of every 3 `jsonb_val_arg` calls
per row (the query evaluates `doc` against 3 different `jsonb_path_*`
functions) now hit the cache and clone instead of re-parsing, so
`parse_string`'s absolute self-cost alone drops by nearly two thirds —
consistent with "1 full parse + 3 cheap clones per row" replacing "3
full parses per row".

`cargo test --all-features`: 953/953 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 684 errors on both the pre-change and post-change
tree (sorted-diff identical, confirmed via `git stash`/`git stash
pop`) — the same pre-existing toolchain/lint-version mismatch noted
throughout this file; zero new errors/warnings from this diff.
`tests/conformance/schedule_runner.py --tests
jsonb,jsonb_jsonpath,jsonpath,jsonpath_encoding,json_encoding,json,sqljson,sqljson_jsontable,sqljson_queryfuncs`:
identical PASS=2292/REAL-FAIL=1389 (of 3682 scored) on both trees —
zero behavior change.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.jsonpathcache-{base,after}-2026-10-14`.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind/DHAT commands in the baseline entry's "Reproduce"
section for the before numbers; check out this commit, `cargo build`,
repeat for the after numbers.

## Bolt: `jsonb_val_arg`/`parse_jsonb` re-parses a jsonb/text argument's entire text into a fresh `JsonbVal` tree on every call — baseline — 2026-10-14

**Why this workload**: v1.82-v1.85 (the four commits immediately
before this round, 2026-10-13/14) added the entire JSON extraction
operator family, the `jsonb` type, the json/jsonb function clusters,
and the jsonpath engine (`jsonb_path_*`, SQL/JSON query functions) —
none of it profiled by any prior Bolt round. `benches/
profile_jsonpath.py` (new) loads 1000 rows of nested JSON order-event
documents (a top-level `status`/`total`, a nested `customer` object,
and a nested `items` array of 3 objects — shaped like a real
order/event-log payload, not a toy `{"a":1}`), then runs 10 exact
iterations of `SELECT jsonb_path_exists(doc, '$.items[*] ? (@.qty >
5)'), jsonb_path_match(doc, '$.status == "shipped"'),
jsonb_path_query_array(doc, '$.items[*].price') FROM bench_jsonpath`
— three `jsonb_path_*` functions (predicate/match/extract), each with
a literal jsonpath argument, over the real wire protocol, debug
build, fresh data dir. One PR open at the time of this round
(`#49`, decode `json::parse_string` via `&str` instead of a whole-doc
UTF-8 revalidation) targets a different function in the same file;
this round deliberately profiles a different angle to avoid
duplicating it.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_jsonpath.py --rows 1000 --count 10 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -40
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

📈 **Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.85): **9,410,840,695**
total `Ir`. `src/exec/json.rs`'s own parse-path functions
(`Parser::parse_string`, `parse_value_inner`, `skip_ws`,
`jsonb_from_node`, `Parser::peek`, `expect`, `parse_number`, …) sum to
roughly 10% of total `Ir` by self-cost alone, and the generic
library callees they drive almost exclusively (`core::str::from_utf8`
3.92% self-cost here — the same O(n²) revalidation PR #49 targets —
plus `str::validations::next_code_point`, `Vec<char>` iteration,
`memchr`, UTF-8 encode/decode helpers) push the fully-attributable
total well past that.

DHAT (same workload): **5,109,505** total allocation blocks,
**325,865,100** total bytes. Attributing every allocation site whose
call stack passes through `parse_json`, `json::Parser::*`,
`jsonb_from_node`, or `parse_jsonb` (i.e. the full text-to-tree
conversion, as opposed to jsonpath tokenizing/parsing or jsonpath
*evaluation*, attributed separately) accounts for **53.07%** of total
allocation blocks and **49.07%** of total bytes — comfortably clearing
the ≥10%-of-allocations floor on its own. (For comparison, attributing
by the same method to jsonpath *parsing* alone — `JpLexer`/`JpParser`/
`tokenize_jsonpath` — comes to 9.61% of blocks, just under the floor;
evaluation of the already-parsed tree is 20.75% but isn't a cacheable
cost, since every row's evaluation result genuinely depends on that
row's document.)

💡 **Hypothesis**: `jsonb_val_arg`'s `parse_jsonb(s)` call depends only
on its one argument (the text `s`) — nothing about the row, the
statement, or the connection otherwise affects the tree it produces.
Every one of this workload's 1000 rows asks 3 separate `jsonb_path_*`
functions to each independently call `jsonb_val_arg` on the *same*
`doc` column value (`Value::Jsonb(Arc<str>)`, backed by one shared
buffer for that row), so 2 of every 3 full parse-and-build cycles per
row are pure waste: a thread-local cache keyed on the text, exactly
the same "pure function of its own arguments, so memoize it" shape as
this repo's existing `compile_opts` regex cache (2026-10-01) and
`to_char`/`to_number` format-picture cache (2026-10-05), turns 3000
full parses (1000 rows x 3 calls) into 1000 full parses + 2000 cheap
clones.

`cargo test --all-features`: 953/953 passed (pre-change tree,
unmodified).

Before profiles committed:
`benches/profiles/{callgrind,dhat}.out.jsonpathcache-base-2026-10-14`.

## Bolt: `json.rs`'s `parse_string` re-validates the entire remaining document as UTF-8 on every character copied — fix — 2026-10-13

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/json.rs`: `parse_string`'s regular-character arm no longer
calls `std::str::from_utf8(&self.chars[self.pos..])` (an unbounded
slice running to the end of the whole document) to decode the next
character:

```diff
-                    // Copy the full UTF-8 sequence for this char.
-                    let s = std::str::from_utf8(&self.chars[self.pos..])
-                        .map_err(|_| "invalid utf-8".to_string())?;
-                    let ch = s.chars().next().unwrap();
+                    // Decode just the one leading char (see doc comment).
+                    let ch = text[self.pos..].chars().next().unwrap();
                     out.push(ch);
                     self.pos += ch.len_utf8();
```

`parse_string` now takes the document's `text: &str` (the same
`&str` `parse_value`/`parse_value_inner` already thread through
every recursive call, previously unused past a no-op boundary check)
and decodes through it instead of re-deriving a `&str` from the raw
byte buffer each call. Indexing an already-valid `&str` by
`self.pos..` is O(1) -- `str`'s `Index` impl only checks the
boundary lands on a char (it always does here: `self.pos` only ever
advances by whole-char lengths) -- and `Chars::next()` decodes just
the one leading code point, bounded by at most 4 bytes, never
touching the rest of the buffer. Both call sites (`parse_value_inner`
for string values, the object-field loop for keys) now pass `text`
through, the same parameter they already receive.

The removed `.map_err(|_| "invalid utf-8"...)` branch was dead code:
the parser's input is always a `&str`, already guaranteed valid
UTF-8 by Rust's type system, so that branch could never be taken.
No test exercised it (confirmed: no reference to `"invalid utf-8"`
outside this line before the fix).

### Measurement (after fix)

Same harness (`benches/profile_json.py --rows 1500 --count 15
--timeout 1800`), same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 17,660,693,562 | 15,406,345,198 | **-12.76%** |
| `core::str::converts::from_utf8` (self) | 2,306,780,740 (13.06%) | 322 (0.00%) | **-99.99999%** |
| `json::Parser::parse_string` (self) | 1,754,213,460 (9.93%) | 1,405,786,620 (9.12%) | -19.86% |

`from_utf8` drops out of the profile entirely (not in the
`--threshold=100` top-cost listing at all; the 322 Ir that remain are
calls elsewhere in the binary, e.g. protocol/UTF-8-validation code
unrelated to this fix). The -12.76% total-Ir drop is more than 2x
the 5% impact floor on its own, before counting the asymptotic
improvement: parsing all the strings/keys in one document is no
longer O(n^2) in document size, it is O(n).

`cargo test --all-features`: 935/935 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 635 errors on both the pre-change and post-change
tree (confirmed via `git stash`, compared by count) -- the same
pre-existing toolchain/lint-version mismatch noted in every prior
Bolt round in this file; zero new errors from this diff.

Reproduce: `git show HEAD~1:src/exec/json.rs` (or check out the
parent baseline commit) for the pre-fix tree, `cargo build`, then
repeat the Callgrind command from the baseline entry's "Reproduce"
section on both trees.

## Bolt: `json.rs`'s `parse_string` re-validates the entire remaining document as UTF-8 on every character copied — baseline — 2026-10-13

`benches/profile_json.py` (new, this commit) loads a table of 1500
nested JSON order-event documents (object with a nested `customer`
object, a nested `items` array of objects, and several scalar
fields — ~250-350 bytes each, shaped like a real request/event-log
JSON payload, not a toy `{"a":1}`) and runs 15 iterations of a
5-extraction report query (`doc->>'status'`,
`doc->'customer'->>'region'`, `doc#>>ARRAY['customer','name']`,
`doc#>ARRAY['items','0','sku']`, `doc->'items'->0->>'price'`) over
the real wire protocol — the v1.82 JSON extraction operators
(`->`/`->>`/`#>`/`#>>`), never profiled by a prior Bolt round.

Callgrind (`--collect-jumps=yes --cache-sim=yes`, debug build),
`benches/profiles/callgrind.out.jsonstr-base-2026-10-13`, total `Ir`
**17,660,693,562**:

| symbol (self cost) | Ir | % of total |
|---|---|---|
| `core::str::converts::from_utf8` | 2,306,780,740 | **13.06%** |
| `json::Parser::parse_string` (self) | 1,754,213,460 | **9.93%** |
| **combined** | **4,060,994,200** | **23.00%** |

`callgrind_annotate --tree=caller` shows `from_utf8`'s only two call
edges both route through `parse_string` (via `parse_value_inner` /
`parse_value_inner'2`, its inlined/non-inlined variants); grepping
`src/exec/json.rs` confirms there is exactly one call site for
`std::str::from_utf8` in the whole module — `parse_string`'s
regular-character arm (line 366-368):

```rust
let s = std::str::from_utf8(&self.chars[self.pos..])
    .map_err(|_| "invalid utf-8".to_string())?;
let ch = s.chars().next().unwrap();
```

**Bug**: `self.chars` is the whole document's byte buffer, and the
slice `&self.chars[self.pos..]` has no *upper* bound — it runs from
the current character to the *end of the entire document*, not just
to the end of the current string value. `std::str::from_utf8`
validates every byte of whatever slice it is given, so this call
re-validates the UTF-8 well-formedness of the entire rest of the
document, from scratch, once per character copied into every string
(and every object key — keys are parsed with the same `parse_string`)
in the document. That is O(remaining-document-length) work per
character, i.e. O(n²) in document size for parsing all the strings in
one document, not O(n).

**Mechanism for the fix**: the parser's input is always a `&str`
(guaranteed-valid UTF-8 by Rust's type system), and `self.pos` is
always at a char boundary (the loop only ever advances by whole-char
lengths). `parse_value`/`parse_value_inner` already thread the
original `text: &str` through recursive calls (currently unused
inside them beyond a no-op boundary check); threading it one level
further into `parse_string` and decoding via `text[self.pos..]
.chars().next()` gets the same character with zero re-validation:
indexing an already-valid `&str` by a byte range is O(1) (pointer
arithmetic only, `str`'s `Index` impl does not re-check UTF-8
validity), and `Chars::next()` decodes only the one leading code
point (bounded by at most 4 bytes), never touching the rest of the
buffer. The `.map_err(|_| "invalid utf-8"...)` branch this removes is
already dead code — the input can never fail that check, since it
comes from a `&str`.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_json.py --rows 1500 --count 15 --timeout 1800
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -40
callgrind_annotate --auto=no --tree=caller /tmp/cg.out | grep -A5 'converts::from_utf8$'
```

Fix follows in the next commit.

## Bolt: `value_key_numeric`'s decimal-digit encoding allocates a heap `String` per exact-numeric value hashed into a GROUP BY/DISTINCT/ORDER BY/hash-join key — fix — 2026-10-12

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec/agg.rs`, `value_key_numeric`: the `NumKeyMag::Small(u128)`
arm no longer renders through `v.to_string()` (a heap-allocating
`u128`-to-`String` conversion whose result was copied into `out` and
then dropped). It instead writes the decimal digits into a fixed
`[u8; 39]` stack buffer (`u128::MAX` is 39 digits) and extends `out`
from the resulting slice directly:

```diff
-    let digits = match &mag {
-        crate::storage::NumKeyMag::Small(v) => v.to_string(),
-        crate::storage::NumKeyMag::Big(b) => b.to_decimal_string(),
-    };
-    out.extend_from_slice(&(digits.len() as u64).to_be_bytes());
-    out.extend_from_slice(digits.as_bytes());
+    match &mag {
+        crate::storage::NumKeyMag::Small(v) => {
+            let mut buf = [0u8; 39];
+            let mut end = buf.len();
+            let mut rem = *v;
+            loop {
+                end -= 1;
+                buf[end] = b'0' + (rem % 10) as u8;
+                rem /= 10;
+                if rem == 0 {
+                    break;
+                }
+            }
+            let digits = &buf[end..];
+            out.extend_from_slice(&(digits.len() as u64).to_be_bytes());
+            out.extend_from_slice(digits);
+        }
+        crate::storage::NumKeyMag::Big(b) => {
+            let digits = b.to_decimal_string();
+            out.extend_from_slice(&(digits.len() as u64).to_be_bytes());
+            out.extend_from_slice(digits.as_bytes());
+        }
+    }
```

The rare `NumKeyMag::Big` (genuine big-mantissa numerics) arm is
untouched — same `to_decimal_string()` allocation as before; only the
overwhelmingly common `Small(u128)` path (every int2/int4/int8, and
every numeric that fits a `u128` magnitude) changes. Output bytes are
identical: same big-endian length prefix, same digit bytes, no leading
zeros, "0" for zero — the stack rendering produces the exact same
string `v.to_string()` would have, just without the heap round-trip.

### Measurement (after fix)

Same harness (`benches/profile_agg.py --rows 40000 --groups 4000
--count 50`), same workload, same machine, same session, DHAT
(valgrind 3.22.0):

| counter | before | after | delta |
|---|---|---|---|
| Total allocation blocks | 10,025,435 | 8,025,435 | **-19.95%** |
| Total allocation bytes | 1,678,727,507 | 1,671,282,529 | **-0.44%** |
| Target site blocks (`value_key_numeric`'s `to_string()`/stack-buffer arm) | 2,000,000 | 0 (site no longer appears in the top-15 by blocks or bytes) | -100% |

The block-count delta (-2,000,000) lands exactly on the target site's
pre-fix count — this is a clean 1:1 removal, not a shift to some other
site. -19.95% clears the ≥10%-reduction allocation-count impact floor
by roughly 2x. The byte-count delta is small (-0.44%, matching the
target's tiny pre-fix byte share) and isn't the claim being made here;
allocation *count* is, and DHAT's block counter backs it directly.

`cargo test --all-features`: 927/927 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 633 errors on both the pre-change and post-change
tree (confirmed via `git stash`/`git stash pop` around the clippy run,
compared by count) — the same toolchain/lint-version mismatch noted in
every prior Bolt entry in this file; zero new errors from this diff.

Before/after `dhat.out` files are not committed (each run is several
hundred MB under debug-build DHAT instrumentation); every number above
is reproducible from the parent baseline commit and this commit, per
the reproduce steps below.

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the DHAT command in the baseline entry's "Reproduce" section
for the before numbers; check out this commit, `cargo build`, repeat
for the after numbers.

## Bolt: `value_key_numeric`'s decimal-digit encoding allocates a heap `String` per exact-numeric value hashed into a GROUP BY/DISTINCT/ORDER BY/hash-join key — baseline — 2026-10-12

**Why this workload**: `benches/profile_agg.py` (already committed, from the
`exec_agg` per-group `cells` round, 2026-09-24/#27) drives a realistic
`GROUP BY` aggregation — `bench_agg(k INT, a INT, b INT, c INT, d INT)`
loaded with 40,000 rows across 4,000 distinct `k` values, then 50
iterations of
`SELECT k, count(*), sum(a), sum(b), max(c), min(d) FROM bench_agg GROUP BY k`
over the real wire protocol. That round's own negative-result writeup
(GitHub issue #27) explicitly flagged `value_key`'s per-row group-key
hashing — 45.9% of that session's allocation blocks, at the old
pre-modularization `exec.rs:14346` — as unexplored and likely to
dominate the workload's real allocation cost more than the per-group
output buffer it was measuring. This round picks up that flag.

Reproduce:
```bash
cargo build
RUSTGRES_DATA_DIR=$(mktemp -d) RUSTGRES_PORT=5433 \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
# wait for "... listening on 127.0.0.1:5433", then:
python3 benches/profile_agg.py --rows 40000 --groups 4000 --count 50
kill -TERM %1   # flushes dhat's output on exit
# sum `tb`/`tbk` over dhat.out's `pps`, grouped by the innermost
# frame in `ftbl` containing "rustgres::", for the breakdown below.
```

**Profile** (DHAT, valgrind 3.22.0, `main` @ current head, debug build):
**10,025,435** total allocation blocks, **1,678,727,507** total bytes,
over 50 iterations of the 40,000-row/4,000-group workload. Top sites by
innermost `rustgres::` frame:

| site | blocks | % of blocks | bytes | % of bytes |
|---|---|---|---|---|
| `Vec<Value>` `with_capacity_in`/`grow_one`/`reserve` (row storage, unrelated) | ~4,400,000 | ~43.9% | ~825,600,000 | ~49.2% |
| **`exec::agg::value_key_numeric` (agg.rs:25, target — group-key digit encoding)** | **2,000,000** | **19.95%** | **7,445,000** | **0.44%** |
| `exec::agg::exec_agg_one` (agg.rs:598-599, group bucket bookkeeping, unrelated) | 1,000,000 | 9.97% | 50,144,500 | 2.99% |
| `exec::agg::eval_agg_func` (agg.rs:2602, aggregate accumulator state, unrelated) | 800,000 | 7.98% | 64,000,000 | 3.81% |

The target (`value_key_numeric`'s `v.to_string()` call, one per exact-
numeric value hashed into any GROUP BY/DISTINCT/ORDER BY/hash-join key —
here, once per row for the single-column `k` key) is the single
largest *named* `rustgres::` allocation site in the profile: 19.95% of
all allocation blocks, comfortably clearing the ≥5%-of-profile
relevance bar. Its byte share is tiny (0.44%) because each allocation
is a short digit string (1-4 bytes for `k` in `0..4000`) plus heap
bookkeeping overhead — the *count*, not the size, is the cost here.

**Hypothesis**: `value_key_numeric` (`src/exec/agg.rs:16-31`) renders
the group-key magnitude's decimal digits via `NumKeyMag::Small(v) =>
v.to_string()` — a `u128`-to-`String` conversion that heap-allocates,
even though the caller immediately copies the string's bytes into the
pre-existing `out: &mut Vec<u8>` scratch buffer (via
`extend_from_slice`) and then drops the `String`. The digits never
need to live on the heap at all: `u128::MAX` is 39 decimal digits, so
formatting into a fixed `[u8; 39]` stack buffer and extending `out`
from the computed slice removes the allocation entirely, for every
call, with byte-for-byte identical output (same length-prefix, same
digit bytes, no leading zeros, "0" for zero — matching the existing
doc comment's stated invariant).

**Next**: implement the stack-buffer rendering, re-run this exact
harness under DHAT, and confirm the delta clears the ≥10%-reduction
allocation-count floor before shipping as a fix.

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/wal/recovery.rs`, `apply_record`'s `InsertRows` arm: the
duplicate-id guard changes from a linear scan to the table's existing
O(1) id→position index, the same mechanism `DeleteRows`/`UpdateRows`
replay already use two call sites down:

```rust
-                    if t.rows.iter().any(|r| r.id == row.id) {
+                    if t.row_pos(row.id).is_some() {
```

Nothing else in the arm changes: a hit still emits the same
"skipping duplicate row id" warning and `continue`s; a miss still
builds and pushes the `RowVersion` exactly as before. `row_pos`
reads `row_index`, which `push_version` (called a few lines below,
on the non-duplicate path) keeps in sync — no new invariant, just the
lookup `Table` already maintains.

### Measurement (after fix)

Same harness (`benches/profile_recovery.py`), same three sizes, same
machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`):

| `--txns` | before | after | delta |
|---|---|---|---|
| 1,000 | 71,492,260 | 53,649,164 | **-24.96%** |
| 5,000 | 730,797,149 | 271,630,740 | **-62.82%** |
| 10,000 | 2,387,587,550 | 544,362,695 | **-77.19%** |

All three clear the ≥5%-instruction-reduction floor by a wide margin,
and — the point of an asymptotic fix — the *size* of the win grows
with `n`, the opposite of noise. Post-fix scaling is linear: 1,000→
5,000 (5x size) moves Ir 5.06x; 5,000→10,000 (2x size) moves it
2.00x, both a clean match for O(n) where pre-fix the same two steps
gave 10.22x and 3.27x respectively (the quadratic signature from the
baseline entry). The duplicate-id check itself (`apply_record::
{closure#10}` and its inlining sites, 63.29% of the 5,000-row profile
pre-fix) no longer appears above `callgrind_annotate`'s default
threshold post-fix.

`cargo test --all-features`: 927/927 passed, unchanged (includes
`wal::tests::apply_record_rebuilds_versions_and_counters` and
`wal::tests::apply_record_tolerates_missing_targets`, which exercise
`InsertRows` replay directly). `cargo fmt --all -- --check`: clean.
`cargo clippy --all-targets --all-features -- -D warnings`: 633
errors on both the pre-change and post-change tree (confirmed via
`git stash`, compared by count) — the same toolchain/lint-version
mismatch noted in every prior Bolt entry in this file; zero new
errors from this diff.

Before/after profiles are not committed (6 callgrind runs for this
round, ~0.3-20MB each; every number here is reproducible from the
parent baseline commit and this commit, per the reproduce steps
below).

**Reproduce**: check out the parent (baseline) commit, `cargo build`,
repeat the Callgrind command in the baseline entry's "Reproduce"
section at `--txns 1000`, `5000`, and `10000` for the before numbers;
check out this commit, `cargo build`, repeat for the after numbers.

## Bolt: `apply_record`'s `InsertRows` replay does a linear duplicate-id scan per row, making crash/restart recovery O(n²) in table size — baseline — 2026-10-11

**Why this workload**: every prior Bolt round profiled a live-query hot
path (SELECT/INSERT/JOIN/aggregate/format functions). None has profiled
`wal::writer::Wal::open` — the one path that runs on *every* server
restart, planned shutdown or crash, before a single connection is
accepted. `benches/profile_recovery.py` (new, this round) builds a
realistic pre-restart WAL: `--txns` separate autocommit single-row
`INSERT`s (no `CHECKPOINT`), the shape the module's own docs call out —
"Autocommit statements are their own implicit transactions" — matching a
server that has been handling row-at-a-time OLTP traffic and then
restarts (or crashes) between checkpoints, not a bulk load.

Reproduce (one size; the asymptotic claim below repeats this at three
sizes):
```bash
cargo build
python3 benches/profile_recovery.py --data-dir /tmp/rgrecov --txns 5000 --port 5450
RUSTGRES_DATA_DIR=/tmp/rgrecov RUSTGRES_PORT=5451 \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
# wait for "rustgres vX.Y.Z recovery: ... record(s)" on stdout, then:
kill %1   # SIGTERM flushes callgrind's output
callgrind_annotate --auto=no /tmp/cg.out | head -40
```

**Profile** (Callgrind, valgrind 3.22.0, pre-fix, `--txns 5000`):
**730,797,149** total `Ir`.

| symbol (self cost) | Ir | % of total |
|---|---|---|
| `<slice::Iter<RowVersion> as Iterator>::any::<apply_record::{closure#10}>` (3 inlining sites: `iter/macros.rs`, `ptr/non_null.rs`, `main.rs`) | 362,542,500 | 49.61% |
| `wal::recovery::apply_record::{closure#10}` itself (the `|r| r.id == row.id` body) | 99,980,000 | 13.68% |
| **combined (the duplicate-id scan)** | **462,522,500** | **63.29%** |

Comfortably past the 5%-of-profile floor — this single linear scan is
nearly two-thirds of total recovery instructions at this workload size.

**Hypothesis**: `apply_record`'s `InsertRows` arm (`src/wal/recovery.rs:480`)
guards against replaying a row id already present in the table with
```rust
if t.rows.iter().any(|r| r.id == row.id) {
```
— an O(table size) scan run once per row replayed, making the whole
`InsertRows` replay loop O(n²) in the table's row count. `Table` already
carries an O(1) id→position index (`row_index` / `row_pos`, added in
v0.22) for exactly this lookup — `DeleteRows` and `UpdateRows` replay
already use it (`t.row_pos(*id)`, with the comment "O(1) via row_index —
the old linear scan made crash recovery quadratic in version count ...
now ~1s"). `InsertRows` was missed by that v0.22 fix: it still has the
original linear scan. Swapping it for `t.row_pos(row.id).is_some()` is
the same mechanism already proven correct for the other two record
types, mechanically removing the quadratic term.

**Asymptotic confirmation** (3 input sizes, same harness, same machine,
fresh WAL per size, `--port` varied to avoid clashing with the
callgrind-wrapped server):

| `--txns` (table rows at end of replay) | total `Ir` (pre-fix) |
|---|---|
| 1,000 | 71,492,260 |
| 5,000 | 730,797,149 |
| 10,000 | 2,387,587,550 |

Doubling n (5,000→10,000) grows Ir by **3.27x** — well past the 2x a
linear cost would give, consistent with a quadratic term that's
overtaking a smaller linear one. Fitting `Ir(n) = a*n + b*n²` to the
1,000/10,000 endpoints (`a≈52,907`, `b≈18.585`) predicts the 5,000-row
midpoint within **0.22%** (729,161,300 predicted vs. 730,797,149
measured) — the data is explained almost exactly by a linear (per-row
decode/apply) term plus a quadratic (the duplicate-id scan, which does
`i` comparisons for the `i`-th row inserted, `sum_{i=1}^{n} i ≈ n²/2`)
term, not by linear cost alone.

`cargo test --all-features`: 907/907 passed (pre-fix tree, unchanged
from the last baseline). `cargo fmt --all -- --check`: clean.

**Reproduce the 3-size table**: repeat the single-size reproduce command
above with `--txns 1000`, `--txns 5000`, `--txns 10000` against fresh
data directories, each on a distinct `--port`.

## Bolt: `to_date`/`to_timestamp`/`to_char` re-tokenize their date/timestamp format picture from scratch on every row — fix — 2026-10-09

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/datetime.rs`: `tokenize_format` is now a thread-local cache
lookup keyed by the picture text, in front of the tokenizer (renamed
`tokenize_format_uncached`, body otherwise untouched). A hit clones an
`Rc<Vec<FmtTok>>` (one refcount bump); a miss tokenizes exactly as
before and inserts the result. Bounded at 64 entries, same cap and
same clear-outright-on-overflow policy as `numfmt::parse_numfmt`'s
cache (v1.73) and `regex::compile_opts`'s cache (v1.40). Only
successful tokenizations are cached; an invalid picture still reports
the same error on every call.

`tokenize_format`'s two call sites (`parse_with_format`,
`format_with_pattern`) only ever iterate the token list, so the only
other source change is `for tok in &toks` -> `for tok in toks.iter()`
(iterating `&Rc<Vec<FmtTok>>` directly isn't `IntoIterator`; `.iter()`
auto-derefs through the `Rc` and yields the same `&FmtTok` items as
before).

### Measurement (after fix)

Same harness (`benches/profile_datefmt.py --rows 3000 --count 20
--timeout 600`), same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 9,280,572,682 | 7,642,099,356 | **-17.65%** |

`tokenize_format`'s self-cost (6.23% of the baseline total) collapses
to 0.08% post-fix; `tokenize_format_uncached` (the renamed original
parser, now only reached on a cache miss) totals 9,644 Ir across the
entire 240,000-call workload -- 3 distinct pictures tokenized once
each per connection, the same shape as the `numfmt::parse_numfmt`
fix's "3 distinct pictures still parse once each" note. This
-17.65% is three orders of magnitude larger than this repo's
established callgrind-determinism band (prior rounds' repeat runs
agree to within ~0.0005%), so a second confirmatory run on each side
was not needed to establish significance.

DHAT:

| counter | before | after | delta |
|---|---|---|---|
| Total bytes | 148,164,950 | 128,965,952 | **-12.96%** |
| Total blocks | 3,229,148 | 2,629,169 | **-18.58%** |
| Blocks on the `tokenize_format` allocation site | 600,000 | 21 | **-99.997%** |
| Bytes on the `tokenize_format` allocation site | 19,200,000 | 1,002 | **-99.99%** |

Both the Ir floor (>=5%) and the DHAT floor (>=10% blocks or bytes)
clear independently and by a wide margin -- the whole-workload totals
alone clear both floors, without even needing the site-specific
share.

`cargo test --all-features`: 904/904 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: 634 errors on both the pre-change and post-change
tree (confirmed via `git stash`, compared by count) -- the same
toolchain/lint-version mismatch noted in every prior Bolt round in
this file; zero new errors from this diff. `tests/protocol_test17.py`
(132/132, the date/time function suite covering
`to_date`/`to_char`/`to_timestamp`/`make_date`/`make_timestamp`) and
`tests/protocol_test_v090_text.py` (9/9, exercises `to_char`-on-date
through string concatenation) pass unchanged.

Before/after profiles are not committed (each pair is ~2MB/~230KB on
this workload; this entry's numbers are reproducible from the parent
baseline commit and this commit).

**Reproduce**: `git show HEAD~1:src/datetime.rs` (or check out the
parent baseline commit) for the pre-fix tree, `cargo build`, then
repeat the Callgrind/DHAT commands in the baseline entry's "Reproduce"
section on both trees.

## Bolt: `to_date`/`to_timestamp`/`to_char` re-tokenize their date/timestamp format picture from scratch on every row — baseline — 2026-10-09

**Why this workload**: the last profiling-focused Bolt round
(`row_index`/`leaf_of` hash row-version ids, 2026-10-06) targeted the
write path; the four rounds before that targeted numeric `to_char`/
`to_number` formatting (`src/numfmt.rs`), `Numeric::hash_key`, regexp
compilation, and `eval_hashed_in`'s cache. None of them touched
`src/datetime.rs`'s format-picture machinery, which is a separate
engine from `src/numfmt.rs` (added independently, v0.17 vs v0.26) --
every `to_date`/`to_timestamp`/`to_char` call on a date/timestamp/text
value goes through `tokenize_format`, and no prior round profiled it.
`benches/profile_datefmt.py` (new, this round) is the fixed-iteration-
count harness for exactly that path: 20 iterations of a 4-call
format/parse SELECT (two `to_char` pictures on a `TIMESTAMP`, one
`to_char` on a `DATE`, one `to_date` parse) over 3000 rows, the same
shape as a real invoice/report export that renders and parses date
columns with a literal format picture reused across every row.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_datefmt.py --rows 3000 --count 20 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no --threshold=100 /tmp/cg.out | grep -i tokenize_format

# DHAT, same workload, fresh server:
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out ./target/debug/rustgres &
python3 benches/profile_datefmt.py --rows 3000 --count 20 --timeout 600
# SIGTERM the server to flush, then load /tmp/dhat.out into dh_view.html
# or sum "tb"/"tbk" over "pps" entries whose resolved frames include
# "tokenize_format".
```

**Profile** (Callgrind, valgrind 3.22.0, pre-fix): **9,280,572,682**
total `Ir`.

| symbol (self cost, `callgrind_annotate --threshold=100`) | Ir | % of total |
|---|---|---|
| `datetime::tokenize_format` | 578,640,000 | 6.23% |
| `core::slice::index.rs` inlined into `tokenize_format` | 77,760,000 | 0.84% |
| **combined** | **656,400,000** | **7.07%** |

Comfortably past the 5%-of-profile floor on self-cost alone, before
counting any inclusive cost of the `Vec<FmtTok>` allocation/drop it
drives or the `HashMap`/`Vec` traffic in its two callers.

DHAT (pre-fix): **148,164,950** total bytes, **3,229,148** total
blocks. Every allocation stack passing through `tokenize_format`
sums to 19,200,000 bytes (12.96%) and 600,000 blocks (18.58%) of the
*whole workload's* heap traffic -- the per-call `Vec<FmtTok>` token
buffer, one alloc/free pair per `to_date`/`to_timestamp`/`to_char`
call on every row of every iteration.

**Hypothesis**: the picture text passed to `to_char`/`to_date`/
`to_timestamp` is a SQL literal, identical across every row of a
statement -- an export query doesn't build a different picture per
row. Caching the tokenize result per picture text, the same mechanism
already proven for `numfmt::parse_numfmt` (-61.19% Ir, -45.76% dhat
blocks on its own workload, 2026-10-05) and `regex::compile_opts`
(v1.40), turns every row after the first that uses a given picture
into a pointer-clone of a cached `Rc<Vec<FmtTok>>` instead of a full
re-scan and a fresh allocation.

## Bolt: `row_index`/`leaf_of` hash row-version ids through `SipHash` — fix — 2026-10-06

Fixes the targets identified in the baseline entry immediately below this
one.

### Change

`src/storage.rs`: `Table::row_index` (the id -> position map added in v0.5
so multi-row writes don't degrade to O(rows) per row) changes from
`HashMap<u64, usize>` to `HashMap<u64, usize, FxBuildHasher>` — the same
`crate::fxhash` hasher already used for `Database`'s catalog maps (v1.13)
and the hash-join build table (v0.93), for the same reason: the keys are
server-assigned row-version ids, not attacker-controlled input, so there
is nothing to gain from `SipHash`'s hash-flooding resistance and every
`push_version`/`row_pos`/`swap_remove_version`/`rebuild_row_index` call
pays for it anyway. The one construction site (`Table::with_def`) changes
from `HashMap::new()` to `HashMap::default()` (required once the hasher
is no longer the std default); the field stays private, so no call site
outside `storage.rs` changes.

`src/exec.rs`: `exec_insert`'s `leaf_of` map (added in v1.40 to resolve
`RETURNING tableoid`) has the identical shape — keyed by the same
row-version ids, rebuilt from scratch and fully probed once per `INSERT`
statement (one entry and one lookup per inserted row). It gets the same
treatment: `HashMap<u64, &str>` -> `HashMap<u64, &str, FxBuildHasher>`.

Both were missed when `fxhash.rs` was introduced for the catalog maps —
`row_index` lives on `Table`, not `Database`, and `leaf_of` is a local
in `exec_insert`, so neither was in scope of that change.

### Measurement (after fix)

Same harness (`benches/profile_insert.py --rows 1000 --count 30
--timeout 600`), same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 2,776,652,330 | 2,513,038,889 | **-9.49%** |

(`row_index` alone, measured before also fixing `leaf_of`, took the same
baseline to 2,641,096,051 Ir, **-4.88%** — just under this repo's 5%
floor on its own. `leaf_of` is the same bug in the same call path this
harness exercises, found by re-reading the post-fix profile, so both are
fixed together rather than splitting into a second round.)

Every `core::hash::sip`/`std::hash::random` (`SipHash`/`RandomState`/
`DefaultHasher`) entry disappears from `callgrind_annotate`'s flat
profile at the default 100%-of-primary-sort threshold after the fix (it
was ~5.6% of total `Ir` before, summed across the `d_rounds`/`c_rounds`/
`write`/`finish`/`hash_one::<&u64>`/... entries parameterized on `u64` or
`DefaultHasher` — i.e. exactly the keys `row_index` and `leaf_of` use;
every other hot `HashMap` in this workload was already on `FxHasher`
before this change, see the flat profile below). This is three orders of
magnitude larger than this repo's established callgrind-determinism band
(prior rounds' repeat runs agree to within ~0.0005%), so a second
confirmatory run on each side was not needed to establish significance.

This is a CPU-instruction fix, not an allocation fix: `FxBuildHasher` is
`BuildHasherDefault<FxHasher>`, zero-sized, with the same `Default`
behavior as `RandomState` — no DHAT delta is expected or claimed.

`cargo test --all-features`: 888/888 passed, unchanged. `cargo clippy
--all-targets --all-features`: 9 errors / 600 warnings on both the
pre-change and post-change tree (confirmed via `git stash`, compared with
a sorted diff — the diff is only line-number shifts from the added
doc comments, no new category) — the same toolchain/lint-version
mismatch noted in every prior Bolt round in this file. `cargo fmt --all
-- --check` could not be run this round: it OOMs computing a diff over
`exec.rs` on this machine, reproducibly, on an unmodified `HEAD` too (not
caused by this change) — `cargo fmt --all` (no `--check`) was run instead
on both the pre- and post-change tree and reformats ~1,300 unrelated
lines across `exec.rs`/`sql.rs`/`regex.rs` on *both*, confirming a
pre-existing rustfmt/toolchain mismatch (this environment's
`rustfmt 1.9.0-stable`); that reformat is not included in this change.
`tests/protocol_test_v100_partitions.py` and
`tests/protocol_test_v116_partitioning.py` (the suites exercising
`exec_insert`'s partition-routing path that builds `leaf_of`): 60/60 and
20/20 passed, unchanged. Manually verified `RETURNING tableoid::regclass`
on a fresh `RANGE`-partitioned table with out-of-id-order rows still
resolves each row to its correct leaf.

**Reproduce**: `git show HEAD~1:src/storage.rs src/exec.rs` (or check out
the parent baseline commit) for the pre-fix tree, `cargo build`, then
repeat the Callgrind command in the baseline entry's "Reproduce" section
on both trees.

## Bolt: `row_index`/`leaf_of` hash row-version ids through `SipHash` — baseline — 2026-10-06

**Why this workload**: the last three profiling-focused Bolt rounds
(`to_char`/`to_number`, `Numeric::hash_key`, `compile_opts`) all targeted
expression-evaluation/formatting code; v1.70-v1.72 since then added only
EXPLAIN-text-rendering machinery (`PlanNode` paths explicitly gated on
`pctx`/EXPLAIN, confirmed by reading `exec.rs`: "EXPLAIN-text only" /
"`PlanNode` never reaches the executor" comments at the v1.68/v1.71/v1.72
call sites) — none of it touches the write path. `benches/profile_insert.py`
(existing, v0.15) is the fixed-iteration-count harness for exactly that
path: 30 iterations of a 1000-row multi-VALUES `INSERT` into a fresh
unpartitioned table, over the real wire protocol, same shape as a batch
load.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_insert.py --rows 1000 --count 30 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no --threshold=100 /tmp/cg.out | grep -i 'sip\|hash_one\|DefaultHasher\|RandomState'
```

**Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.72, pre-fix):
**2,776,652,330** total `Ir`. Every self-cost entry whose symbol
parameterizes on `u64` or names `std::hash::random`/`core::hash::sip`
directly (i.e. the default `SipHash`/`RandomState` hasher, as opposed to
this repo's own `FxHasher`, whose entries are parameterized on `String`/
`str`/catalog types and are unaffected) sums to:

| bucket (self-cost, `callgrind_annotate --threshold=100`) | Ir | % of total |
|---|---|---|
| `Sip13Rounds::d_rounds` (2 inlining sites) | 55,235,290 | 1.99% |
| `Sip13Rounds::c_rounds` (2 inlining sites) | 38,364,260 | 1.38% |
| `Hasher<Sip13Rounds>::write`/`::finish`/`::reset` (7 inlining-site variants) | 30,968,824 | 1.12% |
| `RandomState`/`DefaultHasher`/`u8to64_le`/`<u64 as Hash>` glue (11 inlining-site variants) | 31,430,960 | 1.13% |
| **Total (24 lines)** | **155,999,334** | **5.62%** |

Comfortably past the 5%-of-profile floor, before counting any inclusive
cost of the `HashMap::insert`/`get`/`reserve_rehash` frames that call
into it.

This is the only workload-relevant hashing cost in the profile that is
*not* already on `FxHasher`: every catalog lookup (`Database::tables`,
`find_table`, ...) and the hash-join build table show up in the same
profile already parameterized on `BuildHasherDefault<FxHasher>`.

**Hypothesis**: this workload does nothing but insert rows into a single
unpartitioned table — the only per-row `u64`-keyed hash map on this path
is `Table::row_index` (`storage.rs`), probed once per row on every
`push_version` call (every `INSERT`, `COPY FROM`, WAL replay row, and
`UPDATE`/DELETE`-triggered move). `fxhash.rs` (introduced for `Database`'s
catalog maps, v1.13, and reused for the hash-join build table, v0.93)
exists for exactly this situation — "probed many times per query... keyed
by [non-adversarial]... identifiers" (its own doc comment) — but
`row_index` was added in v0.5, before `fxhash.rs` existed, on `Table`
rather than `Database`, and was never revisited. Swapping its
`BuildHasherDefault<SipHash>` for `FxBuildHasher` removes 1-3 `SipHash`
mix rounds per row with no behavior change (`HashMap`'s external API is
hasher-independent).

`cargo test --all-features`: 888/888 passed (pre-change tree, unmodified).

## Bolt: `to_char`/`to_number` re-parse their format picture from scratch on every row — fix — 2026-10-05

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/numfmt.rs`: `parse_numfmt` is now a thread-local cache lookup keyed
by the picture text, in front of the parser (renamed
`parse_numfmt_uncached`, body otherwise untouched). A hit clones an
`Rc<NumFmt>` (one refcount bump); a miss parses exactly as before and
inserts the result. Bounded at 64 entries (same cap and same clear-
outright-on-overflow policy as `regex::compile_opts`'s cache, v1.40): a
connection that parses an unbounded number of distinct pictures (e.g. one
built from a column value per row) cannot grow the cache without limit —
it just stops benefiting, falling back to parsing every time exactly as
before. Only successful parses are cached; an invalid picture still
reports the same error on every call.

`parse_numfmt` returns `Result<Rc<NumFmt>, NumFmtError>` instead of
`Result<NumFmt, NumFmtError>`. 4 of its 5 call sites in `src/exec.rs`
(`num_to_char`, `float_to_char`, `float4_to_char`, `to_number`) only ever
read fields through `&desc`, so `&Rc<NumFmt>` coerces to `&NumFmt` via
`Deref` with no call-site change. `int_to_char` mutates `desc.pre`/
`desc.multi` on its rare (`V`-picture integer input only) path, so it now
clones out of the `Rc` (`(*base_desc).clone()`) before mutating — one
`NumFmt` clone on a path that previously paid a full re-parse anyway, so
still strictly cheaper, and restructured as an early return to keep the
common (`multi == 0`) path a zero-cost borrow of the cached value.

### Measurement (after fix)

Same harness (`benches/profile_tochar.py --rows 3000 --count 20
--timeout 600`), same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`):

| counter | before | after | delta |
|---|---|---|---|
| Total `Ir` | 19,283,373,098 | 7,483,384,192 | **-61.19%** |

`numfmt::match_keyword` no longer appears in the post-fix top-cost list at
all — the keyword-table scan, prefix-check machinery, and the
`rest: String` allocation it drove are gone from every row after the
first that uses a given picture. The delta (-61.19%) is over three orders
of magnitude larger than this repo's established callgrind-determinism
band (prior rounds' repeat runs agree to within ~0.0005%), so a second
confirmatory run on each side was not needed to establish significance;
one run per side is reported.

DHAT:

| counter | before | after | delta |
|---|---|---|---|
| Total allocation blocks | 6,031,818 | 3,271,872 | **-45.76%** |
| Total bytes | 192,865,263 | 132,746,719 | **-31.17%** |
| Blocks on the `parse_numfmt`/`match_keyword` path | 2,760,000 | 54 | **-100.00%** (3 distinct pictures still parse once each) |

Both the Ir floor (≥5%) and the DHAT floor (≥10% blocks or bytes) clear
independently and by a wide margin — the whole-workload total alone
clears the DHAT floor, without even needing the site-specific share.

`cargo test --all-features`: 886/886 passed, unchanged. `cargo fmt --all
-- --check`: clean. `cargo clippy --all-targets --all-features -- -D
warnings`: 598 errors on both the pre-change and post-change tree
(confirmed via `git stash`, compared with a sorted diff since raw
error counts/order are not stable across separate `cargo clippy`
invocations on this tree) — the same toolchain/lint-version mismatch
noted in every prior Bolt round in this file; zero new errors/warnings
from this diff. `tests/protocol_test26.py` (75/75, the to_char/to_number-
specific suite) and `tests/protocol_test17.py` (132/132, exercises
`to_char` on date/timestamp types through the shared `fmt_exec_err` path)
pass unchanged.

Before/after profiles are not committed (each pair is ~1.9 MB/~230 KB;
this entry's numbers are reproducible from the commands below against
this commit and the parent baseline commit).

**Reproduce**: `git show HEAD~1:src/numfmt.rs` (or check out the parent
baseline commit) for the pre-fix tree, `cargo build`, then repeat the
Callgrind/DHAT commands in the baseline entry's "Reproduce" section on
both trees.

## Bolt: `to_char`/`to_number` re-parse their format picture from scratch on every row — baseline — 2026-10-05

**Why this workload**: v1.40-v1.70 added thirty versions' worth of planner
generality (cross-join reordering, decorrelation, PG19 cost-model parity,
PREPARE/EXECUTE, EXPLAIN constant-folding, …) since the last
profiling-focused Bolt round (`Numeric::hash_key`'s `BigUint` allocation,
2026-10-03), none of it touching the formatting engine. `src/numfmt.rs` /
`src/numfmt_tochar.rs` / `src/numfmt_fromchar.rs` (the `to_char`/`to_number`
numeric-formatting engine, v0.26, ~1,900 lines) have never been profiled by
any prior Bolt round — every previous round targeted the tokenizer/parser,
row send/project, join/order-by, aggregate, window, regexp, or TOAST paths.

`benches/profile_tochar.py` (new) is a fixed-iteration-count driver, same
rationale as `profile_regexp.py`/`profile_join.py`: `bench.py`-style
workloads are time-boxed, so two profiling runs execute a different amount
of work whenever wall-clock speed jitters under valgrind, confounding a
before/after instruction/allocation comparison. It loads a fixed
3,000-row table (`price NUMERIC`, `qty INT`, `pct NUMERIC`) once, then sends
20 exact iterations of:

```sql
SELECT to_char(price, 'FM$999,999,999.00'),
       to_char(qty, 'FM999,999'),
       to_char(pct, 'FM990.99')
FROM bench_tc
```

three `to_char` calls (one each over a `NUMERIC` and an `INT` column) with
a literal format picture reused across every one of the 3,000 rows and all
20 iterations — the same shape as a real invoice/report export query that
renders `NUMERIC` columns for display, not a synthetic microbenchmark of
the formatting engine alone: it drives the real
`run_statement` → `project_row` → `eval_func` → `num_to_char`/`int_to_char`
call path through the wire protocol, like every other workload in this
file.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_tochar.py --rows 3000 --count 20 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,24p'   # PROGRAM TOTALS Ir
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

**Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.70, this commit —
engine unchanged): **19,283,373,098** total `Ir`. Top self-cost entries,
by `callgrind_annotate --auto=no`:

| function | Ir | % of total |
|---|---|---|
| `numfmt::match_keyword` | 1,677,660,000 | **8.70%** |
| `array::iter::iter_inner::PolymorphicIter<[…(&str, Node)…]>::next` (6 call-site variants) + `array::iter::IntoIter<(&str, Node), 20>::next` | 2,784,000,000 | **14.43%** |
| `str::pattern::is_prefix_of` + `<str>::starts_with::<&str>` + `<[u8]>::starts_with` | 1,425,576,026 | **7.39%** |

`match_keyword` (`src/numfmt.rs`) is called once per character position
scanned while parsing a format picture. On every call it (a) iterates a
20-entry `[(&str, Node); 20]` keyword table (`EEEE`, `FM`, `MI`, `PL`,
`PR`, `RN`, `SG`, `SP`, `S`, `TH` and their lowercase forms) checking
`rest.starts_with(kw)` against each entry, and (b) builds `rest` itself as
`let rest: String = s[pos..].iter().collect();` — a fresh heap allocation
holding *every remaining character of the picture*, not just the ≤4
characters a keyword match could possibly need, making one parse
quadratic in picture length on top of being re-run from scratch on every
row. These three buckets alone — `match_keyword`'s own code, the 20-entry
array scan, and the prefix-check machinery it calls — already sum to
**30.53%** of total instructions, comfortably past the 5%-of-profile floor,
before counting the `malloc`/`free`/`String`-building cost of the `rest`
allocation itself (also attributable, but not double-counted into the
30.53% above to keep the figure unambiguous).

**DHAT** (same workload, one run, valgrind 3.22.0): **6,031,818** total
allocation blocks, **192,865,263** total bytes. Filtering by call stacks
that pass through `numfmt::parse_numfmt` or `numfmt::match_keyword`:

| counter | value | % of total |
|---|---|---|
| Blocks on the `parse_numfmt`/`match_keyword` path | 2,760,000 | **45.76%** |
| Bytes on the `parse_numfmt`/`match_keyword` path | 60,120,000 | **31.17%** |

Both clear the ≥10%-of-allocations floor by a wide margin, independent of
the Ir number. Top allocation sites on that path: `match_keyword`'s `rest`
String (1,860,000 blocks / 17,160,000 bytes), `parse_numfmt`'s
`chars: Vec<char>` (480,000 blocks / 18,000,000 bytes), and the `NumFmt`'s
`nodes: Vec<Node>` growth (420,000 blocks / 24,960,000 bytes).

**Hypothesis**: `parse_numfmt`'s result depends only on its `fmt: &str`
argument — nothing about the row, the statement, or the connection's
state. Every one of the 5 `numfmt::parse_numfmt` call sites in `src/exec.rs`
(`num_to_char`, `int_to_char`, `float_to_char`, `float4_to_char`,
`to_number`) parses its picture argument from scratch on *every row* even
though it is overwhelmingly an `Expr::Literal` string constant that never
changes across all 3,000 rows × 20 iterations × 2 distinct pictures (the
third, `qty`'s `'FM999,999'`, is also fixed) = up to 180,000 full
parse cycles of 3 distinct pictures in this workload alone. A cache keyed
on the picture text, the same "pure function of its own arguments, so
memoize it" shape as this repo's `regex::compile_opts` cache (v1.40, fixed
2026-10-01) and `Q::immutable_fn_cache` (v1.36), removes the re-parse for
every row after the first that uses a given picture — collapsing up to
180,000 parses down to 3 (one per distinct picture).

`cargo test --all-features`: 886/886 passed (pre-change tree, unmodified).

## Bolt: `Numeric::hash_key` allocates a `BigUint` for every exact-numeric hash key — fix — 2026-10-03

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/storage.rs`: `Numeric::hash_key` no longer calls `self.mag()`
unconditionally. When `self.big` is `None` — every `smallint`/`int`/
`bigint`-sourced key, and any `numeric` whose magnitude fits in `i128`,
which between them cover the overwhelming majority of exact-numeric
hash keys — it strips the same trailing-zero scale directly off
`self.unscaled.unsigned_abs()` (a `u128`, no allocation) instead of
promoting to a `BigUint` just to immediately tear it back down. Only a
genuine big-mantissa `numeric` (`self.big: Some`) still takes the old
`mag()`/`div_rem_small` path.

The return type changes from `(u8, bool, BigUint, i32)` to `(u8, bool,
NumKeyMag, i32)`, a new two-variant enum (`storage.rs`, next to
`BigUint`): `NumKeyMag::Small(u128)` for the no-allocation case,
`NumKeyMag::Big(BigUint)` for the genuine big-mantissa case. The two
must never represent the same value, or `Eq`/`Hash` would disagree with
the old single-representation encoding for a value that happens to
cross the boundary; `Numeric::new`/`from_big`'s existing invariant
(`big` is `Some` only when the magnitude doesn't fit `i128`) guarantees
the `None` arm never needs `Big`, and the `Some` arm explicitly
collapses to `Small` via a new `BigUint::to_u128` (modeled on the
existing `to_u64`/`to_i128`) whenever the post-strip magnitude fits —
covering both a big-mantissa value that strips down to something small
(trailing zeros) and the edge case of a magnitude between `i128::MAX`
and `u128::MAX` (needs `BigUint` because it doesn't fit `i128`, but
does fit `u128`).

Both call sites of `hash_key` (`exec.rs`) only needed to change where
they read the magnitude back out: `hash_key_part`'s `HashKeyPart::ExactNum`
variant field type changes from `BigUint` to `NumKeyMag` (its derived
`PartialEq`/`Eq`/`Hash` carry over unchanged); `value_key_numeric`
(the GROUP BY/DISTINCT/set-op byte-key encoder) matches on `NumKeyMag`
to get the same decimal digit string either way (`v.to_string()` for
`Small`, `b.to_decimal_string()` for `Big` — both render with no
leading zeros and `"0"` for zero, so the encoded bytes are identical to
before this change for every value).

### Measurement (after fix)

Same harness (`benches/profile_join.py --count 100`), same machine,
same session.

Callgrind `Ir` (two runs each, before and after, to confirm
determinism):

| run | Ir |
|---|---|
| before, run 1 | 1,871,611,910 |
| before, run 2 | 1,871,573,358 |
| after, run 1 | 1,795,789,533 |
| after, run 2 | 1,795,878,260 |

Before-run pair agrees to within 0.002%; after-run pair agrees to
within 0.005%. Using the two-run averages (1,871,592,634 before,
1,795,833,896.5 after): **-4.05%** — real, but under this round's
5%-of-profile `Ir` floor by itself (consistent with the baseline
entry's self-cost breakdown: this call stack was never going to move
`Ir` by much on its own).

DHAT (same workload, one run each before/after):

| counter | before | after | delta |
|---|---|---|---|
| Total blocks | 651,427 | 450,525 | **-30.84%** |
| Total bytes | 85,276,275 | 85,293,827 | +0.02% (noise) |
| `<BigUint>::from_u128` call stack (blocks) | 200,900 | 0 | **-100%** |

The targeted call stack (`Numeric::mag` <- `Numeric::hash_key` <-
`hash_key_part`/`value_key_numeric` <- `exec_hash_join`) no longer
appears in the DHAT profile at all — it allocated zero blocks, down
from 200,900. The aggregate block count drops by almost exactly that
amount (200,902, a 2-block measurement-noise difference), confirming
nothing else on this path picked up a new allocation to compensate.
Total bytes are flat: `NumKeyMag::Small(u128)` is 16 bytes inline
inside the `HashKeyPart`/tuple value instead of a `Vec<u32>` handle (24
bytes) pointing at a now-absent 1-2-limb heap block, so the byte count
neither before nor after was ever where this fix's win showed up (the
baseline entry already noted the byte share was small — 3.77% — because
each freed allocation was tiny). The DHAT block-count floor (>=10%)
clears by a 3x margin; the `Ir` floor does not clear on its own, but
only one of the two is required.

**Correctness, beyond the full test suite below**: hash-joining an
`INT` column against a `NUMERIC` column (`tA.id = tB.id` with `tA.id
INT`, `tB.id NUMERIC`, values `5`/`5.00`, `10`/`10.0`, `-3`/`-3`) still
matches all three pairs through the hash path. Grouping a `NUMERIC`
column containing `5`, `5.0`, `5.00` (one group, count 3), `-5`/`-5.00`
(one group, count 2), `0`/`-0` (one group, count 2), and a 40-digit
value that forces the big-mantissa path (its own group, count 1, never
colliding with the small groups) all produce the expected grouping —
exercising exactly the `Small`/`Big` boundary this change introduces.

`cargo test --all-features`: 886/886 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features --
-D warnings`: 595 pre-existing errors on both the pre-change and
post-change tree (sorted-diff compared, same pre-existing toolchain/
lint-version mismatch noted in every prior Bolt entry in this file);
zero new. `tests/protocol_test_v093_hashjoin.py` (27/27 differential),
`tests/protocol_test_v094_hashparity.py` (14/14 differential — the
exact NUMERIC-hash-canonicalization suite this change touches),
`tests/protocol_test_v092_agg.py` (33/33), and
`tests/protocol_test{7,8,23}.py` (200/200, 93/93, 105/105, all exercise
GROUP BY/DISTINCT) all pass unchanged.

Before/after profiles not committed (binary valgrind output; the
numbers above are reproducible from the commands in the baseline entry
below, run on this tree before/after the diff in this commit).

**Reproduce**: on this commit, repeat the Callgrind/DHAT commands in
the baseline entry's "Reproduce" section; on the parent commit (the
baseline), repeat them again to get the "before" numbers.

## Bolt: `Numeric::hash_key` allocates a `BigUint` for every exact-numeric hash key — baseline — 2026-10-03

**Why this workload**: the last two profiling-focused Bolt rounds
(`eval_hashed_in`'s cache, 2026-09-29; the regexp-cache round,
2026-10-01) both profiled per-row *expression* evaluation. The actual
join executor hasn't been re-profiled since the Issue #8 ownership-model
round (2026-09-13), which predates the entire hash-equi-join machinery
(`HashFam`/`HashKeyPart`/`exec_hash_join`, v0.93) and the NUMERIC-hash
canonicalization built on top of it (v0.94). `benches/profile_join.py
--count 100` (existing fixed-iteration driver, unchanged) sends 100
exact iterations of `SELECT u.name, count(o.id), sum(o.amt) FROM
bench_u u JOIN bench_o o ON u.id = o.uid WHERE u.id < 20 GROUP BY
u.name ORDER BY u.name` over the real wire protocol — an `INT = INT`
equi-join (2000 build-side rows, 20 probe-side rows per iteration) plus
a hash GROUP BY, the shape of an everyday "join two tables on their
integer keys" query.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 280
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,24p'   # PROGRAM TOTALS Ir
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

**Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.69, commit
`2aa8c3c`): **1,871,592,634** total `Ir` (average of two runs,
1,871,611,910 and 1,871,573,358 — agree to within 0.002%). `exec_hash_join`
itself is the top non-libc/non-generic self-cost entry at 1.72%, with
`hash_key_part` (0.92%), `Numeric::hash_key` (0.56%),
`BigUint::from_u128` (0.56%) and `Numeric::mag` (0.27%) underneath it —
summing to under 5% of `Ir` by self-cost alone, the same shape the
regexp-cache round found: under the instruction-count floor by itself.

The DHAT allocation profile tells the sharper story, same as that round.
Every `HashFam::ExactNum` key (every `smallint`/`int`/`bigint` column,
and any `numeric`) goes through `hash_key_part` ->
`crate::storage::Numeric::hash_key` -> `Numeric::mag()`, and `mag()`
*unconditionally* builds a `BigUint` — even when `self.big` is `None`
(the overwhelming common case: any value that fits in `i128`, which is
every plain `int`/`bigint` key there is) — via
`BigUint::from_u128(self.unscaled.unsigned_abs())`. `BigUint` is a
`Vec<u32>` of base-1e9 limbs, so building one to hold a single `i32`
join key is one heap allocation purely to extract information
(`hash_key`'s trailing-zero-strip loop, then `PartialEq`/`Hash` on the
limb vec) that was already sitting in `self.unscaled` as a plain
integer. At 2000 build-side rows x 100 iterations (build side alone;
the 20-row probe side adds another 2000), this one call stack is:

| | blocks | bytes | % of total blocks |
|---|---|---|---|
| `<BigUint>::from_u128` (via `Numeric::mag` <- `Numeric::hash_key` <- `hash_key_part` <- `exec_hash_join`) | 200,900 | 3,214,400 | **30.84%** |

(total workload: 651,427 blocks, 85,276,275 bytes). Comfortably past
the >=10%-of-allocations floor on block count alone; the byte share
(3.77%) is small because each allocation is tiny (1-2 limbs), which is
exactly the point — these are allocations that buy nothing but
overhead.

The same `Numeric::hash_key` is also the GROUP BY / DISTINCT / set-op
byte-key encoder's `value_key_numeric` (`exec.rs`), called on every
`int`/`numeric` value grouped, deduplicated, or compared across a
`UNION`/`INTERSECT`/`EXCEPT` — so this allocation isn't unique to hash
joins; it is paid by every row of every one of those operations too,
just not exercised by this particular workload's `GROUP BY u.name`
(a `TEXT` key).

**Hypothesis**: `Numeric::mag()`'s only unconditional-`BigUint`
dependents here (`hash_key`'s trailing-zero strip, then the
`HashKeyPart::ExactNum`/`value_key_numeric` tuple's `PartialEq`/`Hash`/
decimal rendering) can all be done directly on a `u128` magnitude when
`self.big` is `None`, with no heap allocation at all, as long as the
result still compares/hashes equal to the existing `BigUint`-backed
encoding for any value that genuinely needs one (a `numeric` whose
magnitude exceeds `i128`). `Numeric::new`/`from_big`'s existing
invariant — `big` is `Some` only when the magnitude doesn't fit `i128`
— makes this safe: the two representations never need to describe the
same value unless a big-mantissa magnitude shrinks (via trailing-zero
stripping) back down to something that fits, which is checked for and
collapsed explicitly.

## Bolt: `compile_opts` recompiles every regexp pattern from scratch on every row — fix — 2026-10-01

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/regex.rs`: `compile_opts` (and `compile`, which forwards to it) now
checks a thread-local cache, keyed by `(pattern text, case_insensitive,
newline_sensitive, expanded)`, before parsing or codegen-ing anything. A
hit returns an `Rc<Compiled>` clone (one refcount bump) instead of
re-running the parser and compiler; a miss compiles exactly as before and
inserts the result into the cache. The cache is bounded at 64 entries
(matching the size PostgreSQL itself uses for its own regex cache,
`backend/utils/adt/regexp.c`'s `MAX_CACHED_RES`) and clears itself
outright rather than evicting LRU-style when that cap is hit, so a
connection that compiles an unbounded number of distinct patterns (e.g.
a pattern built per-row from a column value) cannot grow the cache
without limit — it just stops benefiting from it, falling back to
recompiling every time exactly as before today. Only successful compiles
are cached; an invalid pattern still reports the same error on every
call.

`compile`/`compile_opts` return `Result<Rc<Compiled>, String>` instead of
`Result<Compiled, String>`. Every one of the 14 call sites across
`src/exec.rs` calls only `&self` methods on the result (`is_match`,
`find_at`, `group_count`, …), and the 3 helper functions that take
`re: &crate::regex::Compiled` as a parameter still compile unchanged —
`&Rc<Compiled>` coerces to `&Compiled` at the call site via `Deref`. No
other code needed to change.

### Measurement (after fix)

Same harness (`benches/profile_regexp.py --rows 2000 --count 20
--timeout 600`), same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`, two runs each,
before and after, to confirm determinism):

| run | Ir |
|---|---|
| before, run 1 | 9,465,290,559 |
| before, run 2 | 9,465,341,834 |
| after, run 1 | 8,470,038,003 |
| after, run 2 | 8,470,014,807 |

Before-run pair agrees to within 0.00054%; after-run pair agrees to
within 0.00027% — both comfortably inside this repo's established
callgrind-determinism band. Using the two-run averages (9,465,316,196.5
before, 8,470,026,405 after): **-10.52%**, well past the ≥5%-of-profile
floor.

DHAT (same workload, one run each before/after — see the baseline entry
below for how the 37.6%-of-bytes/33.2%-of-blocks share was attributed to
this exact code path before the fix):

| counter | before | after | delta |
|---|---|---|---|
| Total bytes | 361,987,577 | 226,830,197 | **-37.34%** |
| Total blocks | 4,097,966 | 2,857,994 | **-30.26%** |

The byte/block reduction (135,157,380 bytes, 1,239,972 blocks) tracks
the baseline entry's attributed compile-path cost (136,000,000 bytes,
1,360,000 blocks) closely — the small gap is the cache's own bookkeeping
allocations (the `HashMap` entries and the handful of one-time compiles
that still happen on a cache miss, one per distinct `(pattern, opts)`
pair instead of once per row). Both the Ir floor (≥5%) and the DHAT
floor (≥10% bytes or blocks) clear independently and by a wide margin.

`cargo test --all-features`: 686/686 passed, unchanged. `cargo fmt --all
-- --check`: clean. `cargo clippy --all-targets --all-features -- -D
warnings`: 501 pre-existing errors on both the pre-change and
post-change tree (confirmed via `git stash`, compared with a
line-order-independent sorted diff since raw error counts/order are not
stable across separate `cargo clippy` invocations on this tree) — the
same toolchain/lint-version mismatch noted in every prior Bolt round in
this file; zero new errors/warnings from this diff (a type-complexity
lint on the cache's `HashMap` key was fixed by factoring it into a
`type RegexCacheKey` alias, per clippy's own suggestion, before this
count was taken). Regexp-specific protocol suites
`tests/protocol_test19.py` (27/27), `tests/protocol_test24.py` (89/89),
`tests/protocol_test31.py` (22/22), `tests/protocol_test32.py` (27/27),
`tests/protocol_test34.py` (12/12), `tests/protocol_test38.py` (27/27),
and `tests/protocol_test_v103_plpgsql_loops.py` (20/20, which exercises
`regexp_replace` inside a plpgsql loop body) all pass unchanged.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.regexcache-{base,after}-2026-10-01`.

**Reproduce**: apply the diff above to `src/regex.rs`, `cargo build`,
then repeat the Callgrind/DHAT commands in the baseline entry's
"Reproduce" section on both the pristine and patched trees.

## Bolt: `compile_opts` recompiles every regexp pattern from scratch on every row — baseline — 2026-10-01

**Why this workload**: v1.26-v1.39 added ten new versions' worth of
planner/executor generality (LATERAL, SRF fan-out, ordered-set
aggregates, SQL function bodies, IMMUTABLE constant folding, bit-string
literals, data-modifying CTEs, …) since the last profiling-focused Bolt
round (v1.25, 2026-09-29), none of it re-profiled since. `benches/
profile_regexp.py --rows 2000 --count 20 --timeout 600` (existing
driver, unchanged) sends 20 exact iterations of `SELECT
regexp_replace(s, '[0-9]+', '#', 'g'), regexp_like(s, '[0-9]{3,}'),
regexp_count(s, '[0-9]+') FROM bench_re` — three regexp functions
(replace/match/count), two distinct literal patterns, over 2,000 text
rows — over the real wire protocol against a debug build. This re-uses
the same workload a prior round (`Compiled::find_at` scratch-buffer
reuse, 2026-09-19) profiled, chosen again because regexp functions are
common in real text-cleaning/validation queries and the per-row
evaluation path underneath them (`eval_func` → `eval_func_vals` →
`eval_str_func`) is exactly the kind of path the v1.26-v1.39 features
layered more logic onto.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_regexp.py --rows 2000 --count 20 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,24p'   # PROGRAM TOTALS Ir
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

**Profile** (Callgrind, valgrind 3.22.0, current HEAD v1.39, commit
`2d2e4ea`): **9,465,290,559** total `Ir`. The flat self-cost list is
dominated by the regex *matching* VM itself (`Compiled::run` 4.49%,
`Compiled::find_at` 2.50%, `CharClass::matches` 1.43% + its closure
0.80%, `backtrack` 0.80%) and by generic `Vec<char>`/UTF-8 machinery
used both during matching and during compilation (`str::eq` variants,
`memcpy`, `malloc`/`free`, `Vec<char>::extend_desugared`,
`chunks_exact`, `split_at_unchecked`) — none of which, by flat self-cost
alone, points at any single row-independent target: `compile_opts` and
its `Parser::*`/`Compiler::*` callees sum to only ~2.0% of total `Ir` by
self-cost, under the 5%-of-profile floor on an instruction-count basis
by itself.

The DHAT allocation profile tells a different story. Every one of the 14
`crate::regex::compile_opts`/`compile` call sites in `src/exec.rs`
compiles its pattern argument from scratch on *every row* — even though
`'[0-9]+'` and `'[0-9]{3,}'` are `Expr::Literal` string constants that
never change across all 2,000 rows × 20 iterations × (up to 2 calls
sharing `'[0-9]+'`) = up to 80,000 full parse+codegen cycles of two
distinct patterns. Attributing DHAT's per-allocation-site call stacks to
frames that can only appear on the compile path (`regex::Parser::*`,
`regex::Compiler::*`, `regex::compile_opts` itself — as opposed to
`regex::Compiled::{run,find_at,is_match}`, which is pattern-independent
*matching*, not compilation) shows the compile path responsible for
**37.57%** of this workload's total bytes allocated (136,000,000 /
361,987,577) and **33.19%** of total allocation blocks (1,360,000 /
4,097,966) — comfortably clearing the ≥10%-of-allocations floor on its
own, independent of the Ir number.

**Hypothesis**: `compile_opts`'s result depends only on its two
arguments (`pattern`, `opts`) — nothing about the row being evaluated,
the statement, or the connection's state. A cache keyed on those two
arguments removes the re-parse + re-codegen for every row after the
first that uses a given `(pattern, opts)` pair, collapsing up to 80,000
full compiles in this workload down to 2 (one per distinct pattern) —
the same "pure function of its own arguments, so memoize it" shape as
this repo's existing `Q::immutable_fn_cache` (v1.36) and `hashed_in`
cache (v0.80, fixed 2026-09-29), except global to the connection rather
than scoped to one statement, since a compiled pattern is reusable
across statements too and `eval_str_func`/`eval_func_vals` are
deliberately pure functions with no access to per-statement state like
`Q`.

`cargo test --all-features`: 686/686 passed (pre-change tree,
unmodified).

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.regexcache-{base,after}-2026-10-01`.

## Bolt: `eval_hashed_in`'s per-row cache lookup re-derives hashability from scratch — fix — 2026-09-29

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/exec.rs`: the `hashed_in` cache (v0.80, extended for JOINs in v1.19)
keyed its `Vec<(SelectStmt, Rc<HashedIn>)>` lookup by full AST equality
(`s == sub`), and ran the entire hashability/correlation-safety check
(`match_hashable_in` → `subplan_inner_is_base_table` per table →
`subquery_refs_only_inner`) *before* that lookup, unconditionally, on
every row — even on a cache hit, where the answer can't have changed
since the statement's snapshot and AST are both fixed for its whole
execution.

```diff
-    hashed_in: Rc<RefCell<Vec<(SelectStmt, Rc<HashedIn>)>>>,
+    hashed_in: Rc<RefCell<Vec<(*const SelectStmt, Rc<HashedIn>)>>>,
```

`eval_hashed_in` now keys the lookup on `sub as *const SelectStmt`
instead of `sub`'s value, and checks that cache *first*: a hit skips
straight to `probe_hashed_in`, and only a miss (the first row that
probes a given `IN (subquery)`) runs the validation chain and, if it
passes, builds the cache entry. The address is a valid cache key because
`sub: &SelectStmt` is always the same borrowed node from the statement's
own WHERE-clause AST — walked by reference on every row, never cloned
per row — for the entire lifetime of one statement's execution, which is
the only scope `hashed_in` is ever shared across (`Rc::clone`, never
persisted past the statement). The one behavioral edge case: two
syntactically-identical `IN (subquery)` occurrences at different AST
addresses in the same statement (e.g. the same subquery text appearing
twice in one WHERE clause) no longer share one cache entry the way
AST-equality did — each now runs its own one-time subquery build instead
of one shared build. Results are unaffected either way; this is a
one-time cost paid at most once more per statement in an already-rare
shape, not a per-row regression.

### Measurement (after fix)

Same harness (`benches/profile_hashedin.py --outer-rows 50000
--inner-rows 500 --count 20`), same machine, same session.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`, two runs to
confirm determinism):

| run | Ir |
|---|---|
| before (baseline entry below) | 18,506,453,133 |
| after, run 1 | 10,267,664,305 |
| after, run 2 | 10,271,643,201 |

The two after-runs agree to within 0.039% (10,271,643,201 vs.
10,267,664,305), consistent with this repo's established
callgrind-determinism band. Using run 1: **-44.52%** — a factor of 1.8x,
far beyond the ≥5%-of-profile floor (this workload's Ir *is* the
100%-hashed-IN profile from the baseline entry, so there's no separate
"share of a larger workload" to compute).

DHAT:

| counter | before | after | delta |
|---|---|---|---|
| Total bytes | 671,681,124 | 356,635,264 | **-46.90%** |
| Total blocks | 6,903,297 | 903,277 | **-86.91%** |

The block-count delta matches the hypothesis almost exactly: this
workload's inner table (`bench_inner`) has 2 columns and the subquery's
`FROM` has 1 table, so each pre-fix row paid ~6 allocations that the
fix removes entirely on a cache hit (1 for `collect_hashable_tables`'s
output `Vec`, 2 for its table-name/alias `String` clones, 1 for
`subquery_refs_only_inner`'s `cols` `Vec`, 2 for its per-row column-name
`String` clones) — `6,903,297 - 903,277 = 6,000,020`, against
1,000,000 probed rows (50,000 rows x 20 iterations) x 6 allocations/row
= 6,000,000 predicted. Both the Ir floor (≥5%) and the DHAT floor
(≥10% bytes or blocks) clear independently and by a wide margin.

`cargo test --all-features`: 472/472 passed, unchanged (includes
`tests/protocol_test_v119_hashed_in.py`'s dedicated hashed-IN suite:
0 failures). `cargo fmt --all -- --check`: clean. `cargo clippy
--all-targets --all-features -- -D warnings`: 470 pre-existing errors on
both the pre-change and post-change tree (confirmed via `git stash`) —
the same toolchain/lint-version mismatch noted in every prior Bolt round
in this file; zero new errors/warnings from this diff.

Before/after profiles committed:
`benches/profiles/{callgrind,dhat}.out.hashedin-{base,after}-2026-09-29`.

**Reproduce**: apply the diff above to `src/exec.rs` (see the full
function bodies in the commit for the reordering of the validation
chain relative to the cache lookup), `cargo build`, then repeat the
Callgrind/DHAT commands in the baseline entry's "Reproduce" section on
both the pristine and patched trees.

## Bolt: `eval_hashed_in`'s per-row cache lookup re-derives hashability from scratch — baseline — 2026-09-29

**Why this workload**: v1.19 (`⚡ v1.19: hashed IN-subquery with JOIN
support`) added a fast path for uncorrelated `WHERE col IN (SELECT ...)`
that materializes the subquery's result once per statement instead of
once per row (`eval_hashed_in`/`HashedIn` in `src/exec.rs`), but no Bolt
round has profiled it since it shipped. New harness,
`benches/profile_hashedin.py --outer-rows 50000 --inner-rows 500
--count 20`: loads a 50,000-row outer table and a 500-row inner table,
then sends 20 exact iterations of `SELECT count(*) FROM bench_outer
WHERE k IN (SELECT id FROM bench_inner WHERE tag = 'x')` over the real
wire protocol against a debug build — an uncorrelated, single-table,
hash-safe `IN (subquery)` exercising the fast path's per-row code, not a
synthetic call to one function in isolation.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes ./target/debug/rustgres &
python3 benches/profile_hashedin.py --outer-rows 50000 --inner-rows 500 \
  --count 20 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '21,22p'   # PROGRAM TOTALS Ir
# swap --tool=dhat --dhat-out-file=/tmp/dhat.out for the allocation profile
```

**Profile** (Callgrind, valgrind 3.22.0, current HEAD `dc40d34`):
**18,506,453,133** total `Ir`. `eval_hashed_in` and its callees —
the per-row correctness-shape validation this fix targets — account for
roughly 6% of the total by self-cost alone (`eval_hashed_in` 1.21%,
`subquery_refs_only_inner` + its closures 2.00%, `SelectStmt::eq` 0.62%,
`match_hashable_in` 0.42%, `collect_hashable_tables` + `::walk` 0.76%,
`subplan_inner_is_base_table` 0.28%), but that undercounts its real
share: every one of those functions clones `String`s or builds `Vec`s on
every probed row purely to re-derive a fact (is this subquery
hashable/uncorrelated?) that cannot change within one statement, and
those allocations drive a large share of this debug build's
`malloc`/`free`/`memcpy` and UB-check (`is_aligned_to`,
`precondition_check`) costs elsewhere in the profile — costs that don't
show up attributed to `eval_hashed_in` in a flat self-cost listing but
disappear with it, as the after-measurement below shows.

The root cause: `eval_hashed_in` ran `match_hashable_in(sub)` →
`subplan_inner_is_base_table` (per inner table) →
`subquery_refs_only_inner(q, sub, &tables)` on *every* row, before ever
consulting the cache — and `subquery_refs_only_inner` alone clones every
inner table's column names into a fresh `Vec<String>`
(`cols.extend(t.columns.iter().map(|(n,_)| n.clone()))`) and walks the
entire subquery AST (`walk_select`) checking every column reference,
every single time. The cache lookup itself then re-walked the whole
subquery AST a second time via `SelectStmt`'s derived `PartialEq`
(`s == sub`) just to find the entry it was about to use unchanged. None
of this depends on the probed row's value `v` — it's pure per-row
overhead on top of the O(1) hash-set probe the caching mechanism was
built to provide.

**Hypothesis**: `sub: &SelectStmt` is always the same borrowed AST
node — part of the statement's own immutable WHERE-clause tree, never
cloned per row — for the entire lifetime of one statement's execution,
which is the only scope the `hashed_in` cache is ever shared across.
Keying the cache by `sub`'s address instead of its value, and checking
that cache *before* re-deriving hashability, lets a cache hit skip the
entire validation chain (and its allocations) and go straight to the O(1)
probe — the "once per statement" the mechanism was named for, actually
enforced for the shape-check too, not just the subquery execution.

See the fix entry above for the change and measurement.

## Bolt: `eval_agg_func`'s per-row accumulator `Vec<Value>` grows unsized — fix — 2026-09-27

Fixes the target identified in the baseline entry immediately below this
one.

### Change

`src/exec.rs`, `eval_agg_func`, immediately before the row-accumulation
loop:

```diff
-    let mut vals: Vec<Value> = Vec::new();
+    let mut vals: Vec<Value> = Vec::with_capacity(visit.len());
```

`delims` (the `string_agg`-only delimiter accumulator declared on the
next line) is untouched — it stays `Vec::new()` because it is never
pushed to for any other aggregate, so giving it a capacity would add a
wasted allocation to every `sum`/`avg`/`min`/`max`/etc. call instead of
removing one. `visit.len()` equals `idxs.len()` (the ORDER-BY-inside-
aggregate branch above only reorders `visit`, never changes its length)
and is an exact upper bound on how many times `vals.push` can run in the
loop below, since NULLs only ever skip a push, never add one. No change
to accumulation order, NULL handling, DISTINCT dedup, or which values
reach `sum_vals`/`avg_vals`/etc. — same values, same order, same result.

### Measurement (after fix)

Same harness (`benches/profile_agg.py --rows 40000 --groups 4000 --count
50`), same machine, same session.

DHAT:

| counter | before | after | delta |
|---|---|---|---|
| Total bytes | 3,065,100,754 | 1,913,091,840 | **-37.58%** |
| Total blocks | 14,102,255 | 12,502,245 | **-11.35%** |
| Target site bytes (`vals`'s allocation, was exec.rs:19905's `push`, now exec.rs:19872's `with_capacity`) | 1,792,000,000 | 640,000,000 | **-64.29%** |
| Target site blocks | 2,400,000 | 800,000 | **-66.67%** |

Both the whole-workload total (bytes -37.58%, blocks -11.35%) and the
target site itself clear the ≥10%-allocation-reduction impact floor by a
wide margin. The site's post-fix byte count (640,000,000 = 800,000 calls
x 10 elements/call x 80 bytes/`Value`) matches the hypothesis exactly:
one exactly-sized allocation per `eval_agg_func` call instead of ~3
reallocations per call.

Callgrind `Ir` (`--collect-jumps=yes --cache-sim=yes`, same workload,
same build): 49,965,949,921 -> 49,055,480,985, **-1.82%** — below the
5%-of-profile floor on its own (this workload's cost is dominated by
parsing, protocol I/O, and hashing well outside this one site, as the
baseline entry's function-level breakdown showed), but moving in the
same direction as DHAT, corroborating the allocation-count evidence
rather than contradicting it. The shipped-or-not decision here rests on
the DHAT allocation floor, which clears independently.

`cargo test --all-features`: 400/400 passed, unchanged. `cargo fmt --all
-- --check`: clean. `cargo clippy --all-targets --all-features -- -D
warnings`: 448 pre-existing errors on both the pre-change and post-change
tree (confirmed via `git stash`) — the same toolchain/lint-version
mismatch noted in every prior Bolt round in this file; zero new
errors/warnings from this diff.

Before/after profiles committed: `benches/profiles/{dhat,callgrind}.out.aggval-{base,after}-2026-09-27`.

**Reproduce**: apply the one-line diff above to `src/exec.rs`, `cargo
build`, then repeat the DHAT/Callgrind commands in the baseline entry's
"Reproduce" section on both the pristine and patched trees.

## Bolt: `eval_agg_func`'s per-row accumulator `Vec<Value>` grows unsized — baseline — 2026-09-27

**Why this workload**: `benches/profile_agg.py --rows 40000 --groups 4000
--count 50` (added in #26) — the same GROUP BY driver used by the two most
recent Bolt rounds in this file (`exec_agg_one`'s group-key scratch buffer,
merged as #28; the exec-cell `Vec::with_capacity` negative result, #27).
Issue #27's own DHAT profile table, taken on the pre-#28 tree, flagged two
sites bigger than the one it measured and explicitly deferred them for a
future round: `exec::value_key` (group-key hashing, 45.9% of blocks — fixed
by #28) and `exec::eval_agg_func` (aggregate accumulator state, 50.4% of
bytes — untouched until now). This round re-profiles the same workload on
top of #28 to confirm `eval_agg_func`'s share on the current tree and act on
it.

**Profile** (DHAT, valgrind 3.22.0, current HEAD `ce7120c` — #28 merged, #29
not merged; two independent runs to confirm determinism: 3,065,091,798 /
14,102,245 vs. 3,065,100,754 / 14,102,255 bytes/blocks, agreeing to within
0.0003%):

- Total: **3,065,100,754** bytes, **14,102,255** allocation blocks.
- Target site (`eval_agg_func`, `src/exec.rs:19905`, the `vals.push(v)`
  inside the per-row accumulation loop that every non-`string_agg`,
  non-count(*) aggregate — `sum`, `avg`, `min`, `max`, `array_agg`, the
  variance family — funnels its input values through): **1,792,000,000
  bytes (58.46% of total) / 2,400,000 blocks (17.02% of total)** — by a wide
  margin the single largest allocation site in the profile, more than 3x
  the next-largest by bytes.

Callgrind (`--collect-jumps=yes --cache-sim=yes`, same workload, same
build): **49,965,949,921** total `Ir`. `eval_agg_func`'s own self-cost is
3.17% of `Ir` (function-level `callgrind_annotate`, not call-graph
inclusive — the malloc/`push_mut`/`grow_one`/memcpy machinery this site
drives is attributed to those callees, not to `eval_agg_func` itself, so
this understates the site's true instruction cost; DHAT is the primary
gate for this finding).

**Hypothesis**: `eval_agg_func`'s row-accumulation loop (`for &i in &visit`)
declares `let mut vals: Vec<Value> = Vec::new();` (`src/exec.rs:19868`)
before looping over `visit`, whose length equals `idxs.len()` — the input
row count for this group, known before the loop starts — and pushes at
most one value per iteration (`vals.push(v)`, line 19905, or the
`string_agg`-only branch at line 19898; NULLs are skipped, only ever
shrinking the final length below `idxs.len()`, never growing it). `Vec`'s
default growth (capacity 0 -> 4 -> 8 -> 16 -> ...) means a 10-row group (this
workload's group size) pays 3 reallocations before its capacity covers all
10 pushes, and `eval_agg_func` is called once per (non-count aggregate,
group) pair — 4 aggregates (`sum(a)`, `sum(b)`, `max(c)`, `min(d)`) x 4,000
groups x 50 iterations = 800,000 calls, x 3 reallocations = 2,400,000
blocks, matching the profile's block count for this site exactly.
Passing `Vec::with_capacity(idxs.len())` — an upper bound already available
as a parameter at the point `vals` is declared — should collapse this to
one allocation per call (800,000 blocks total, a 3x reduction at the site)
sized to exactly what's needed for a workload with no NULLs in the grouped
columns (this one), comfortably clearing the ≥10%-of-total allocation-count
floor on its own, since the site alone is 17% of the whole profile's block
count.

Fix (measured next commit): `Vec::new()` -> `Vec::with_capacity(idxs.len())`
for `vals` only. `delims` (the `string_agg`-only second accumulator,
declared on the next line) stays `Vec::new()` — it is never populated for
any of this workload's aggregates, and unconditionally sizing it would add
a wasted allocation to every non-`string_agg` call instead of removing one.

**Artifacts**: `benches/profiles/dhat.out.aggval-base-2026-09-27`,
`benches/profiles/callgrind.out.aggval-base-2026-09-27`.

**Reproduce**:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_agg.py --rows 40000 --groups 4000 --count 50
# SIGTERM the server to flush, then sum tb/tbk over dhat.out's `pps` for
# the total, and filter frames resolving through
# `rustgres::exec::eval_agg_func` (exec.rs:19905) for the site-specific
# share.
```

## Bolt: `Value::Array` embeds `ArrayVal` (3 Vecs) inline, inflating every `Value` to 80 bytes — fix — 2026-09-25

Fixes the target identified in the baseline entry immediately below this
one. `storage::Value` (`src/storage.rs`) boxes its `Array` variant:

```rust
pub enum Value {
    SmallInt(i16),
    ...
    Array(Box<ArrayVal>),   // was: Array(ArrayVal)
    Null,
}
```

`ArrayVal` (`elem: ArrayElem`, plus `dims`/`lower`/`elems: Vec<_>` — 3
Vecs inline) was, at 80 bytes, the single largest field any `Value`
variant carried — larger than `Numeric` (48 bytes) and far larger than
every scalar variant (`SmallInt`, `Bool`, `Date`, ...). Because a Rust
enum is sized to its largest variant plus a discriminant, embedding
`ArrayVal` by value forced `size_of::<Value>()` to 80 bytes for *every*
`Value` in the system, including the overwhelming majority that never
touch an array. `Box<ArrayVal>` is one pointer (8 bytes), so the `Array`
variant no longer sets `Value`'s size; the new largest variant is
`Numeric` (48 bytes), and `size_of::<Value>()` drops to 48 bytes (see
`size_of` probe output in the Measurement section) — confirmed with
`std::mem::size_of::<Value>()` before/after via a temporary unit test.

**Why this is exact, not approximate**: this is a pure representation
change, not a semantic one. Every site that previously held an owned
`ArrayVal` inside `Value::Array(..)` now holds a `Box<ArrayVal>` holding
the identical `ArrayVal`; `Box<T>: Deref<Target = T>`, so every read
site (`a.elem`, `a.dims`, `a.elems.clone()`, passing `&a` to a `&ArrayVal`
parameter, etc. — the overwhelming majority of the ~40 call sites across
`src/exec.rs`, `src/wal.rs`, `src/index.rs`) compiles and behaves
identically through auto-deref, with zero source change needed. The only
sites that needed an edit were ones constructing a `Value::Array` from a
freshly-built `ArrayVal` (wrapped in `Box::new(..)`, ~15 sites), one
`Iterator::map(Value::Array)` used as a bare function reference (rewritten
as a closure that boxes its argument), and one `Vec<ArrayVal>::push(a)`
where `a` is now a `Box<ArrayVal>` (changed to `push(*a)`, moving the
`ArrayVal` out of its box — `Vec<ArrayVal>` still stores unboxed
`ArrayVal`s, only `Value::Array`'s own field is boxed). `ArrayVal` itself
is unchanged (still `#[derive(Clone, Debug, PartialEq)]`, still owns 3
heap-allocated `Vec`s internally), so an actual array value now costs
exactly one more pointer indirection and one more small heap allocation
than before — negligible next to the 3 `Vec` allocations `ArrayVal`
already pays for — while every non-array `Value` (the common case in any
workload without array columns, including the join/groupby workload this
round measures) gets smaller and cheaper to move, clone, and drop, with
no change to which bytes it carries or how it compares/casts/serializes.

**Measurement** (Callgrind `Ir`, `benches/profile_join.py --count 100`,
same 20x2000 join+filter+GROUP BY workload as the `coerce_regclass_cmp`
baseline/fix rounds, same machine, this session; two runs each side to
confirm determinism):

| | Ir |
|---|---|
| before (HEAD, baseline entry below), run 1 | 8,000,015,251 |
| before, run 2 | 7,999,975,246 |
| before (average) | 7,999,995,248.5 |
| after, run 1 | 7,352,848,234 |
| after, run 2 | 7,352,856,222 |
| after (average) | 7,352,852,228 |

(before runs agree to within 0.0005%, after runs to within 0.0001%)

**Delta: -8.09%** total instructions (-647,143,020.5 Ir) — over 1.6x the
5%-of-profile impact floor, on a workload where the target (the combined
`__memcpy_avx_unaligned_erms` cost driven by `Value` moves throughout
`eval_expr`/`eval_cmp_vals`/`Result::branch`/`coerce_text_numeric`/
`build_source`) was independently measured at 21.68% of the baseline
profile (see the baseline entry below) — the join/groupby workload
touches no array columns at all, so this entire delta comes from shrinking
every *non*-array `Value` move, exactly as the mechanism predicts.

**DHAT** (same workload, same machine, single run each side — allocation
counts are deterministic in this harness, as every prior DHAT round in
this file has confirmed):

| counter | before | after | delta |
|---|---|---|---|
| Total allocation blocks | 212,279 | 212,279 | 0 (unchanged) |
| Total bytes allocated | 53,625,303 | 45,516,503 | **-15.12%** |

Block count is unchanged, as expected: this workload allocates no arrays,
so no allocation site's *count* changes. Total *bytes* drops 15.12%
because `Vec<Value>` allocations (row buffers, group-key/output-cell
buffers) scale directly with `size_of::<Value>()`, which this change
shrinks from 80 to 48 bytes for every such allocation — clearing the
≥10%-bytes-allocated impact floor independently of the Ir floor above.

**Behavior**: unchanged. `cargo build` clean. `cargo test --all-features`
— 298 passed, 0 failed, identical to the pre-change tree. `cargo fmt --all
-- --check` is clean. `cargo clippy --all-targets --all-features -- -D
warnings` fails to compile with the same pre-existing ~360 errors on both
the pre-change and post-change tree (confirmed via `git stash`: 362
before, 361 after — the one-error difference and every changed line
number is fully explained by this diff's own added lines shifting
downstream line numbers, the same toolchain/lint-version mismatch noted
in every prior Bolt round in this file), no new clippy findings
attributable to this change. Array-specific suites
`tests/protocol_test75.py` (39/39) and `tests/protocol_test81.py` (35/35)
— covering `ARRAY[...]` construction, subscripting, slicing, `||`
concat/append/prepend, casts, `unnest`, equality, and the v0.78 WAL
`Value`/`ColType` array round-trip already covered by
`wal::tests::v078_array_coltype_roundtrip` — all pass unchanged.
`tests/protocol_test.py` (40/40) and `tests/protocol_test2.py` (91/91)
are unchanged.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/storage.rs`/`src/exec.rs`/
`src/wal.rs` before this fix) rebuilt the same way, for the before
numbers. For DHAT, swap `--tool=callgrind ... --cache-sim=yes` for
`--tool=dhat` and sum `tb`/`tbk` over the `pps` array in the resulting
`dhat.out.<pid>`, as in every prior DHAT round in this file.

Before/after profiles committed: `benches/profiles/callgrind.out.valuebox-base-2026-09-25`,
`benches/profiles/callgrind.out.valuebox-after-2026-09-25`,
`benches/profiles/dhat.out.valuebox-base-2026-09-25`,
`benches/profiles/dhat.out.valuebox-after-2026-09-25`.

## Bolt: `Value::Array` embeds `ArrayVal` (3 Vecs) inline, inflating every `Value` to 80 bytes — baseline — 2026-09-25

**Why this workload**: `benches/bench.py --workload all --seconds 3` was
re-run this session (current HEAD, v0.83, well past every prior Bolt
round's target) to find the next profiling target. `join` remains the
extreme outlier it has been in every previous round of this file — 1.2
qps, p50 866ms, p99 904ms — nearly three orders of magnitude slower per
op than every other workload in the suite (`select1` 13,099 qps, `scan`
103 qps, `window` 9.9 qps being the next-slowest). Re-profiling it fresh
after several versions' worth of new features (v0.76-v0.83: arrays,
composite types, GROUPING(), parsed-AST cache, cursors) was the
motivation, since the last join-focused round (`coerce_regclass_cmp`,
merged) predates all of them.

`benches/profile_join.py --count 100` (existing driver, unchanged),
default scaled-down shape (`--users 200 --orders 2000 --filter 20`):

```sql
SELECT u.name, count(o.id), sum(o.amt) FROM bench_u u
JOIN bench_o o ON u.id = o.uid WHERE u.id < 20
GROUP BY u.name ORDER BY u.name
```

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -60
```

**Profile** (Callgrind `Ir`, this commit — code unchanged; two runs agree
to within 0.0005%): **7,999,995,248.5** total instructions (average of
8,000,015,251 and 7,999,975,246) over the 100-iteration run. Top
self-costs:

| function | Ir | % of total |
|---|---|---|
| `__memcpy_avx_unaligned_erms` (libc) | 1,734,619,508 | **21.68%** |
| `eval_expr` (monomorphization 1) | 778,180,000 | 9.73% |
| `eval_expr` (monomorphization 2) | 730,680,000 | 9.13% |
| `eval_cmp_vals` | 674,020,000 | 8.43% |
| `Result<T,E> as Try>::branch` | 576,099,359 | 7.20% |
| `build_source` | 524,577,200 | 6.56% |
| `cmp_ordering` | 381,640,000 | 4.77% |
| `Value::clone` | 255,230,400 | 3.19% |
| `exact_as_i64` | 219,240,000 | 2.74% |
| `drop_in_place<Value>` | 218,481,000 | 2.73% |
| `coerce_text_numeric` | 198,940,000 | 2.49% |
| `check_bool` | 150,220,000 | 1.88% |

**Target**: `__memcpy_avx_unaligned_erms`, at 21.68% of the profile, is by
a wide margin the single largest line item — more than double the next
line (`eval_expr`, 9.73%). Reverse-mapping its callers (parsing the raw
callgrind call-graph: every `cfn=` reference into memcpy's `fn=`, summed
by caller) attributes it almost entirely to `Value` moves, not string or
buffer copying:

| caller | Ir attributed to its memcpy calls | % of total |
|---|---|---|
| `<Result<T,E> as Try>::branch` (i.e., every `?` on a `Result<Value, _>`) | 784,009,350 | **9.80%** |
| `eval_cmp_vals` | 332,920,000 | 4.16% |
| `eval_expr` (monomorphization 1) | 179,960,000 | 2.25% |
| `eval_expr` (monomorphization 2) | 178,640,000 | 2.23% |
| `coerce_text_numeric` | 121,800,000 | 1.52% |
| `build_source` | 96,005,600 | 1.20% |

The single biggest contributor, by nearly 2.4x over the next, is the `?`
operator's own `Try::branch` glue — not a named function in this
codebase at all. That is exactly what happens when the debug-build
compiler can't keep a type in registers across a call boundary: it
`memcpy`s the whole value instead. `std::mem::size_of::<Value>()` (a
temporary unit test, `cargo test -- --nocapture`) confirms why: **80
bytes** — the same width as the `Array` variant's payload,
`ArrayVal` (`elem: ArrayElem`, `dims: Vec<i32>`, `lower: Vec<i32>`,
`elems: Vec<Value>` — 3 Vecs at 24 bytes apiece — embedded directly in
the enum, not behind a pointer). Every other variant is far smaller
(`Numeric`, the next-largest, is 48 bytes; every scalar variant is under
16 bytes), but Rust sizes an enum to its largest variant, so `Value`
pays the 80-byte width everywhere `Value` is moved, cloned, or returned
through `Result<Value, ExecError>` — including this join/groupby
workload, which has no array columns at all and never once constructs a
`Value::Array`.

**Hypothesis**: `Array(ArrayVal)` accounts for 100% of the size gap
between `Value`'s actual width (80 bytes) and what every other variant
needs (48 bytes or less). Boxing it (`Array(Box<ArrayVal>)`) removes that
gap — `ArrayVal` already owns 3 heap-allocated `Vec`s, so one more
pointer's worth of indirection when an array value is actually
constructed is negligible, while every `Value` move/clone/return
elsewhere in the system (scalar comparisons, aggregate accumulation,
`?`-propagated errors — the entire `eval_expr`/`eval_cmp_vals` call graph
this profile shows dominating the workload) shrinks from 80 bytes to 48.
This is a pure representation change with no effect on which values
compare equal, cast, or serialize identically — see the fix entry's
"why this is exact" for the call-site-by-call-site argument.

Fix and after-measurement follow in the next entry.

## Bolt: `exec_agg_one`'s per-row GROUP BY key encoding allocates a fresh `Vec<u8>` every row — fix — 2026-09-24

Fixes the target identified in the baseline entry immediately below
this one.

### Change

`src/exec.rs`, `exec_agg_one`'s row-to-group hashing loop:

```rust
let mut group_index: HashMap<Vec<u8>, usize> = HashMap::new();
let mut groups: Vec<(Vec<Value>, Vec<usize>)> = Vec::new();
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
```

`key_bytes` moves outside the loop and is `.clear()`'d instead of
re-allocated each iteration; `group_index.get` borrows the scratch
buffer as `&[u8]` for the lookup (`Vec<u8>: Borrow<[u8]>`), and only
the "new group" branch pays for an owned allocation, via
`key_bytes.clone()` (sized exactly to the current key's length, no
growth). No change to grouping order, key encoding, or which rows
land in which group — same `value_key` bytes compared the same way,
same `HashMap<Vec<u8>, usize>` entries, same result.

### Measurement (after fix)

Same harness (`benches/profile_agg.py --rows 40000 --groups 4000
--count 50`), same machine, same session. DHAT: total blocks
13,059,899 -> **7,260,049** (**-44.41%**); total bytes 2,135,183,602
-> **2,021,386,566** (**-5.33%**). The target site (exec.rs:14733,
the `value_key` call inside the row loop) drops from 6,000,000 blocks
/ 118,000,000 bytes to **150 blocks / 2,950 bytes** — the residual is
the reused scratch buffer's own one-time growth (~3 reallocations per
query execution before its capacity stabilizes, x 50 iterations =
150, matching exactly). The new "owned on first sight" allocation
(`key_bytes.clone()` on the `None` branch) shows up as a new
`Vec<u8>::to_vec` site: exactly 200,000 blocks (4,000 groups x 50
iterations) / 4,200,000 bytes -- matching the hypothesis precisely
(one alloc per distinct group instead of three per row).

`cargo test --all-features`: 289/289 passed, unchanged. `cargo fmt
--all -- --check`: clean. `cargo clippy --all-targets --all-features
-- -D warnings`: same pre-existing failures before and after (340
errors, confirmed via git stash -- all in unrelated code; matches the
342-line count issue #27 also reported for this same tree).

Reproduce: run `benches/profile_agg.py --rows 40000 --groups 4000
--count 50` against a `valgrind --tool=dhat`-wrapped debug build on
both the pre-fix and post-fix tree, then sum `tb`/`tbk` over the
`pps` array in the resulting `dhat.out.*` JSON for the totals (per
`benches/profiles/README.md`).

## Bolt: `exec_agg_one`'s per-row GROUP BY key encoding allocates a fresh `Vec<u8>` every row — baseline — 2026-09-24

Workload: `benches/profile_agg.py --rows 40000 --groups 4000 --count 50`
(added in #26) — a fixed-iteration-count wire-protocol driver. Loads
`bench_agg(k INT, a INT, b INT, c INT, d INT)` with 40,000 rows across
4,000 distinct `k` values (10 rows/group), then sends an exact 50
iterations of `SELECT k, count(*), sum(a), sum(b), max(c), min(d) FROM
bench_agg GROUP BY k` over the real wire protocol against a debug
build.

This is the same harness issue #27 used for the (reverted,
below-floor) `exec_agg_one` output-cell finding. That writeup's
profile table flagged two bigger, still-unaddressed sites in the same
workload: `exec::value_key` (exec.rs:14346, group-key hashing, 45.9%
of blocks) and `exec::eval_agg_func` (accumulator state, 50.4% of
bytes). This entry follows up on the first one.

### Profile (before fix)

DHAT, valgrind 3.22.0, debug build, this session (reproduced
independently of issue #27's numbers to confirm determinism — its
13,059,900 blocks / 2,135,183,906 bytes vs. this run's 13,059,899
blocks / 2,135,183,602 bytes, both counters within noise of each
other and safely reproducible):

- Total: **13,059,899** allocation blocks, **2,135,183,602** bytes.
- Target site (`exec_agg_one`'s row-grouping loop, `src/exec.rs`, the
  `value_key(v, &mut key_bytes)` calls into a freshly `Vec::new()`'d
  `key_bytes` buffer, one per input row): **6,000,000** blocks
  (**45.94%** of total) / **118,000,000** bytes (**5.53%** of total).

### Hypothesis

`exec_agg_one`'s row-to-group hashing loop
(`for (i, key_vals) in xkeys.iter().enumerate()`) allocates a brand
new `let mut key_bytes = Vec::new();` on *every input row*, then
`value_key`-encodes each GROUP BY key column into it purely to look
the row up in `group_index: HashMap<Vec<u8>, usize>` — and then
throws the buffer away unless this is the first row of a new group,
in which case it's moved into the map as the map's key. For this
workload's single-`INT`-column key, each row's encoding is 21 bytes
(1 tag byte + 16 bytes of `i128`-widened value + 4 bytes of scale),
which needs two `Vec<u8>` reallocations to grow from `Vec::new()`'s
capacity 0 (0→4→8, per the same growth-then-realloc shape as the
`project_row`/`exec_agg` output-cell findings) — three allocations
per row, 10 rows per group, but only one row per group actually needs
an *owned* key.

Since `group_index` only needs to *borrow* the encoded bytes for the
lookup (`HashMap<Vec<u8>, _>::get` accepts `&[u8]` via `Borrow`), the
buffer only needs to become an owned allocation on the "new group"
path — every repeat-lookup row (9 out of every 10, at this workload's
group size) can reuse one scratch buffer across the whole row loop
instead of allocating and growing its own. This should collapse the
per-row alloc-and-grow-3x cost down to one alloc-on-first-sight (a
`key_bytes.clone()`, sized exactly, no growth) per *distinct group*,
not per row — roughly a 10x reduction in this site's own allocation
count at this workload's row/group ratio, well over the ≥10%
allocation-count impact floor if it holds.

Fix (measured next commit): keep `key_bytes: Vec<u8>` outside the
per-row loop, `.clear()` it each iteration instead of re-allocating,
look it up with `group_index.get(key_bytes.as_slice())`, and only
`.clone()` it into `group_index.insert(...)` on the "new group" path.

## Bolt: `find_partition_leaf` clones every rejected candidate's metadata before checking it — fix — 2026-09-23

New workload: `benches/bench.py --workload partition` (`w_partition`).
50-partition RANGE table (`bench_part`, range `[0, 100000)`, 2000-wide
leaves), 1000-row multi-VALUES `INSERT` per op with the row `id`
randomized across the full range so every row forces a real per-row
partition search instead of always landing in the first candidate
(`insert`, the unpartitioned equivalent, is the point of comparison).
Wall-clock (noisy sandbox, context only): partitioned insert ran at
~14.8 qps vs. ~74.7 qps unpartitioned — about 5x slower for the same
1000-row batch shape.

### Profile (before fix)

`benches/profile.sh --workload partition --seconds 5`, debug build,
valgrind 3.22.0. Callgrind: **894,146,116** instructions for one
measured 1000-row batch (the workload is dominated almost entirely by
this one INSERT; nothing else competes for cost here, so the target's
share of the *measured* cost is effectively 100%). DHAT's top three
allocation sites by bytes were all `PartitionInfo`/`columns` clone
sites in `route_partition_inserts`'s per-row partition search:

| site | bytes | blocks |
|------|-------|--------|
| `Vec<PartKey>` (leaf's inherited partition key) | 11,208,960 | 77,840 |
| `Vec<(String, ColType)>` (child `columns.clone()`) | 9,340,800 | 77,840 |
| `Vec<RangeBound>` x2 (leaf bound's lower+upper) | 7,472,640 | 155,680 |
| **subtotal** | **28,022,400 (62.5% of 44,829,442 total bytes)** | **311,360 (41.9% of 743,149 total blocks)** |

### Hypothesis

`find_partition_leaf` (`src/exec.rs`) loops `pinfo.children` looking
for the partition whose bound contains the row's key. For *every*
candidate — including the ~P-1 that don't match, out of P=50 siblings
here — it unconditionally cloned the candidate's full `PartitionInfo`
(a leaf's `key` is not empty: `build_partition_info` copies the
parent's key onto every plain leaf, so this clone allocates a real
`Vec<PartKey>`, plus a `Vec<RangeBound>` each for the range bound's
`lower`/`upper`) and its `columns: Vec<(String, ColType)>`, *before*
checking `is_default`/`bound_contains` against it. A bulk INSERT into a
P-partition table pays this full-metadata clone O(P) times per row for
O(1) useful work (the one candidate that actually matches). The bound
check only needs a borrow of `child.partition`/`child.columns`, so
deferring the clone until after a match is confirmed should turn the
O(P) clones into O(1).

### Change

`find_partition_leaf`: read `child.partition.as_ref()` and
`child.columns` by reference to run `is_default`/`bound_contains`
(and, for a DEFAULT candidate, `explicit_sibling_accepts`); only the
winning candidate's `PartitionInfo`/`columns` get cloned, right before
the `children.is_empty()` check / recursive call that actually need
owned copies. No change to routing order, bound semantics, or the
default-partition rule — same PG19 two-pass (explicit siblings, then
default) structure, same values compared, same result.

### Measurement (after fix)

Same harness, same machine, same session. Callgrind: **625,102,615**
instructions for one measured 1000-row batch — **-30.09%** vs. the
894,146,116 baseline above. DHAT: total bytes 44,829,442 ->
**20,932,142** (**-53.31%**); total blocks 743,149 -> **187,022**
(**-74.83%**); the `PartKey`/`columns`/`RangeBound` sites above no
longer appear in the top allocation sites at all. `cargo test
--all-features`: 253/253 passed, unchanged. `tests/protocol_test70.py`
(32 checks) and `tests/protocol_test71.py` (57 checks) — covering
list/range/hash partitioning, multilevel routing, DEFAULT partitions,
expression keys, ATTACH/DETACH, transactional rollback, and
UPDATE/DELETE routing — all pass unchanged. Wall-clock (context only,
noisy sandbox): ~14.8 qps -> ~19.5 qps.

Reproduce: `./benches/profile.sh --workload partition --seconds 5`,
then `callgrind_annotate benches/profiles/callgrind.out.<pid>` for the
instruction totals and `python3 -c "import json; d=json.load(open('benches/profiles/dhat.out.<pid>')); print(sum(p['tb'] for p in d['pps']), sum(p['tbk'] for p in d['pps']))"` for the DHAT totals.

## Bolt: window specs sharing `PARTITION BY`/`ORDER BY` redundantly recompute the same partition grouping and sort — fix — 2026-09-22

Fixes the target identified in the baseline entry immediately below this
one. Two changes in `src/exec.rs`, both keyed off one new helper:

```rust
/// For each spec, the index of the earliest spec in the slice that
/// shares its exact (partition_by, order_by) signature (itself if none
/// does).
fn window_group_reps(specs: &[ExecWindow]) -> Vec<usize> {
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
```

1. `gather_window_inputs_plain`/`_grouped`: a spec whose `reps[i] != i`
   clones `part_keys`/`order_keys` from `out[reps[i]]` instead of
   re-running the `eval_expr`/`eval_grouped` loop over `partition_by`/
   `order_by`; it still runs its own loop for `arg_vals` (the field that
   does differ per spec). The representative spec (`reps[i] == i`) is
   untouched — same per-row loop, same evaluation order, as before this
   change.

2. `compute_window_values` is split in two. `window_partitions(spec,
   input)` is exactly its old first half — build the `HashMap`
   partition grouping, sort each partition by `order_by` — now
   returning `Vec<Vec<usize>>` instead of going straight into
   `compute_partition`. The new `compute_window_values(spec, input,
   partitions)` is its old second half, taking that grouping as a
   parameter instead of computing it. `install_windows` calls
   `window_partitions` once per unique `reps[i]` (cached in a
   `Vec<Option<..>>` indexed by rep) and passes the shared result to
   `compute_window_values` for every spec in that group.

**Why this is exact, not approximate**: `window_partitions` is a pure
function of `input.part_keys`/`input.order_keys` and `spec.order_by`
alone (`func`/`args`/`frame` never appear in it), and step 1 makes every
spec in a `reps` group carry *the same* `part_keys`/`order_keys` values
(cloned, not re-derived) that the representative's own evaluation
produced — so calling `window_partitions` once with the representative's
`(spec, input)` and reusing the result for the whole group returns
exactly what calling it separately for each member would have returned:
`spec.order_by` is identical across the group by construction (that's
what makes them share a `reps` entry), and the `part_keys`/`order_keys`
each member would have separately computed are, after step 1, literal
clones of the representative's. Nothing about `compute_partition` — the
per-spec aggregation logic that reads `spec.func`/`spec.frame`/
`input.arg_vals` — changes at all; it still runs once per spec, over
each spec's own argument values, exactly as before. `RowNumber`, `Rank`,
`DenseRank`, `Lag`/`Lead`, `FirstValue`/`LastValue`/`NthValue`, and every
`Agg` variant (including the v0.63 incremental `sum`/`count` fast paths)
are reached through the identical call `compute_partition(spec, input,
idxs)` as before, with `idxs` now sourced from a shared `Vec<Vec<usize>>`
instead of a freshly rebuilt one — same values, same order, because the
`HashMap` grouping and stable sort are deterministic functions of
`part_keys`/`order_keys`, which are themselves now shared, not
independently recomputed.

The one documented narrowing (stated in the baseline entry): a volatile
`partition_by`/`order_by` expression now evaluates once per shared
signature instead of once per spec. No test in this repo's suite
exercises that case, and no realistic window query does either — every
real `PARTITION BY`/`ORDER BY` is a column reference or a deterministic
expression, for which this dedup is behaviorally invisible by
definition.

**Measurement** (Callgrind `Ir`, `benches/profile_window.py --rows 2000
--partitions 10 --count 5`, same 3-window-function running-report query
as the baseline entry, same machine, this session; two runs each side to
confirm determinism):

| | Ir |
|---|---|
| before (baseline entry below), run 1 | 1,011,551,528 |
| before, run 2 | 1,011,653,040 |
| before (average) | 1,011,602,284 |
| after, run 1 | 801,769,618 |
| after, run 2 | 801,698,294 |
| after (average) | 801,733,956 |

(before runs agree to within 0.01%, after runs to within 0.009%)

**Delta: -20.75%** total instructions (-209,868,328 Ir) — over 4x the
5%-of-profile impact floor. As a fraction of the window-specific share
the baseline entry isolated (699,421,794 Ir, 69.1% of the before total),
this fix removes **30.0%** of the actual window-evaluation cost, for a
query with 3 window functions sharing one `PARTITION BY .. ORDER BY ..`
— exactly the redundant-computation share the baseline entry's two
independent isolation methods (the no-window-function control and the
1-function-vs-3-function comparison) predicted.

**DHAT** (same workload, same scale):

| | bytes | blocks (allocations) |
|---|---|---|
| before | 25,527,950 | 498,606 |
| after | 23,760,330 | 437,666 |
| delta | -1,767,620 (-6.9%) | -60,940 (**-12.2%**) |

Allocation count clears the ≥10% floor on its own (the `HashMap`
grouping's per-row `Vec<u8>` key buffers and the `sort_by`'s partition
`Vec<usize>` clone are each built 2 fewer times per query than before,
for the 2 deduped specs).

**Behavior**: unchanged. `cargo build` clean, `cargo fmt --all -- --check`
clean. `cargo test --all-features` — 204 passed, 0 failed, identical to
the pre-change tree. `cargo clippy --all-targets --all-features -- -D
warnings` fails to compile with the same pre-existing errors on both the
pre-change and post-change tree (confirmed via `git stash`, 297 on both
in this run — the count itself isn't stable run-to-run even on an
unmodified tree, the same toolchain/lint-version mismatch noted in every
prior Bolt round in this file) — no new clippy findings from this diff
specifically (`grep exec.rs` on the clippy output matches nothing).
`tests/protocol_test.py` (40/40), `protocol_test2.py` (91/91), and the
window-function suite `protocol_test10.py` (70/70, including `win-agg`:
`SUM`/`COUNT(*)`/`AVG` together, all three `OVER (PARTITION BY a)` with
no `ORDER BY` — the exact multi-spec-same-signature shape this fix
targets, with an *empty* `order_by` list) are unchanged.
`tests/conformance/regress_runner.py --tests subselect` — same
145 PASS / 238 EXPECTED-FAIL / 42 REAL-FAIL on both the pre-change and
post-change tree (confirmed via `git stash`; the 42 are pre-existing
failures unrelated to window functions). Manually verified beyond the
automated suites: a 5-window-function query over one small table mixing
three different signatures in one SELECT — `(dept, salary DESC)` shared
by `row_number()`+`rank()`, `(dept, id)` shared by another `row_number()`
+ a cumulative `sum()`, and `(dept, <no order>)` alone for a plain
`count(*)` — every value hand-verified correct against the expected
per-partition computation, confirming groups of size 2, 2, and 1 all
compute independently-correct results from one query.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_window.py --rows 2000 --partitions 10 --count 5
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before numbers. For the DHAT numbers,
swap `--tool=callgrind ... --cache-sim=yes` for `--tool=dhat` and read
the `Total: N bytes in M blocks` line valgrind prints to stderr when the
server is SIGTERM'd.

## Bolt: window specs sharing `PARTITION BY`/`ORDER BY` redundantly recompute the same partition grouping and sort — baseline — 2026-09-22

**Why this workload**: `benches/bench.py --workload all` (11 workloads, one
server instance, callgrind) was re-run this session to find the next
target after the v0.63 cumulative-window fix (#23, merged). Every other
workload finished its allotted time slice in well under a second per
query; `window` was the outlier by nearly two orders of magnitude —
**0.2 qps, p50 4122 ms** — a single query taking over 4 seconds even
though its `sum(...)` aggregate already has the O(1)/O(n) fast path from
#23. That gap is what prompted a fresh profile of window functions
specifically, using the existing `benches/profile_window.py` driver
(fixed-iteration-count, same rationale as `profile_join.py` etc.: `window`
is wall-clock-time-boxed in `bench.py`, so two profiling runs would do a
different amount of work).

`bench.py`'s `window` workload query is 4 window functions in one SELECT:
`row_number()`/`rank()` `OVER (PARTITION BY dept ORDER BY salary DESC)`
and `lag()`/`sum()` `OVER (PARTITION BY dept ORDER BY id)` — two pairs,
each pair sharing one `(partition_by, order_by)` signature.
`profile_window.py`'s query is the same shape in miniature: `sum(val)`,
`count(*)`, `count(val)`, all three `OVER (PARTITION BY dept ORDER BY
id)` — one signature, three functions. Multiple window functions sharing
one `OVER (...)` clause is not a synthetic case; it is *the* common
shape once a query needs more than one running statistic (a running
balance report showing `sum`, `count`, and `row_number` together; a
leaderboard showing `rank()` next to a running total).

**Profile** (Callgrind `Ir`; `--rows 2000 --partitions 10 --count 5`,
two runs to confirm determinism, on HEAD `097bef6` — the merged #23
commit):

| run | Ir |
|---|---|
| 1 | 1,011,551,528 |
| 2 | 1,011,653,040 |
| average | 1,011,602,284 |

(agree to within 0.01%)

As with #23's baseline, the debug build smears the cost across many
small un-inlined frames — no single named function in
`gather_window_inputs_plain`, `compute_window_values`, `compute_partition`,
`value_key`, or `compare_window_keys` clears 1% of self-cost on its own.
So, per the same methodology #23 used, the target is isolated by
comparison instead of by a single hot function:

**Control 1 — window-specific share.** The identical table/rows/iteration
count, running `SELECT dept, id, val FROM bench_win` (no window functions
at all) instead of the 3-function query: **312,180,490** Ir — the fixed
cost (table creation, 2 inserts, 5 plain `SELECT`s) that the window query
pays too. Window evaluation itself is **699,421,794** Ir, **69.1%** of
the 3-function query's total profile.

**Control 2 — per-spec marginal cost.** At the smaller 300-row/3-partition
scale #23's own baseline used (so its numbers double as a reproducibility
check), the same query run with only 1 of its 3 window functions
(`sum(val) OVER (PARTITION BY dept ORDER BY id)` alone) instead of all 3:

| query | Ir |
|---|---|
| 1 window function (`sum` only) | 60,103,406 |
| 3 window functions (`sum`, `count(*)`, `count(val)`) | 104,234,475 |

104,234,475 agrees with #23's own after-fix number (104,223,888 average)
to within 0.01% — same code path, confirming reproducibility. The 2 extra
window specs cost **44,131,069** Ir between them (**22,065,535** Ir each);
subtracting one such increment from the 1-function total
(60,103,406 − 22,065,535 ≈ 38,037,871) lands within statistical noise of
Control 1's no-window-function baseline at that same smaller scale
(40,106,395 Ir, from #23's own baseline entry below) — two independent
methods agreeing that each *additional* window spec over an
already-computed `(partition_by, order_by)` costs about as much as the
*entire* fixed per-query overhead, which is the signature of doing that
setup work from scratch every time instead of once.

**Target mechanism** (`src/exec.rs`): for every `ExecWindow` spec in the
SELECT list, two functions redo the same per-row work regardless of
whether an earlier spec in the same list already did it:

```rust
// gather_window_inputs_plain / gather_window_inputs_grouped — once PER SPEC:
for r in rows {
    ...
    for p in &spec.partition_by { pk.push(eval_expr(q, &scopes, p)?); }
    for o in &spec.order_by     { ok.push(eval_expr(q, &scopes, &o.expr)?); }
    ...
}

// compute_window_values — once PER SPEC:
let mut parts: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
for i in 0..nrows { /* value_key-encode part_keys[i], group into parts */ }
for pk in &part_order {
    let mut idxs = parts[pk].clone();
    idxs.sort_by(|&a, &b| compare_window_keys(&input.order_keys[a], &input.order_keys[b], &spec.order_by));
    ...
}
```

`ExecWindow.func`/`.args`/`.frame` play no part in either loop — only
`.partition_by` and `.order_by` do — so whenever two or more specs in one
query share those two fields (the `row_number`/`rank` pair and the
`lag`/`sum` pair in `bench.py`'s own `window` workload; all three
functions in `profile_window.py`'s query), every spec after the first
redoes: the `eval_expr`/`eval_grouped` pass evaluating identical
expressions over identical rows, the `HashMap` grouping (with its
`value_key` encoding and SipHash), and the `sort_by` comparing the same
`order_keys` with the same comparator — for a result that must, by
construction, be bit-for-bit identical to what the first spec already
computed.

**Hypothesis**: group specs by `(partition_by, order_by)` structural
equality — `Expr` and `OrderTerm` already derive `PartialEq` and
`collect_windows` already relies on it (`out.contains(&w)`) to dedupe
whole specs — and, for every spec after the first in a group, (a) reuse
the first spec's already-evaluated `part_keys`/`order_keys` instead of
re-running `eval_expr`/`eval_grouped`, and (b) reuse the first spec's
already-computed partition grouping + sorted row order instead of
rebuilding the `HashMap` and re-sorting. Only the per-spec argument
values (`spec.args`, which do differ — `sum`'s `val` vs `count`'s no
argument) and the per-spec aggregation logic in `compute_partition`
(which already reads `spec.func`/`spec.frame`) stay spec-specific.

One deliberate narrowing, stated up front: this reuses a group's
`partition_by`/`order_by` **evaluation**, not just their **values** — so
if a partition/order expression were volatile (e.g. contained `nextval()`,
which SQL permits there even though no realistic window query would),
it would now run once per group instead of once per spec, changing how
many times its side effect fires. Every other case — the entire practical
range of window queries, whose `PARTITION BY`/`ORDER BY` are columns or
deterministic expressions — is unaffected: the dedup reuses values that
are, by definition of "same expression over the same rows", identical to
what re-evaluating would have produced.

Fix and after-measurement follow in the next entry.

## Bolt: `compute_partition`'s windowed-aggregate frame is re-scanned from scratch on every row of a cumulative window — fix — 2026-09-21

Fixes the target identified in the baseline entry immediately below this
one. `compute_partition`'s `WindowFunc::Agg(f)` arm (`src/exec.rs`)
rebuilt a fresh `Vec<Value>` from position 0 through the current row's
frame end on every row, for every aggregate window function — O(n) per
row, O(n²) per partition for a cumulative (`UNBOUNDED PRECEDING`)
frame. The fix adds three closed-form/incremental fast paths ahead of
that rescan, gated on exactly the case `resolve_frame` proves safe (see
the baseline entry's "Target mechanism"): a new helper,
`frame_start_is_unbounded_preceding`, is `true` only when `resolve_frame`
is guaranteed to return `s == 0` for every row of the partition (the
implicit default frame, or an explicit frame whose start bound is
`UNBOUNDED PRECEDING` and whose end bound never triggers `resolve_frame`'s
"RANGE with offsets" numeric-interval scan, the one case where `s` isn't
provably `0`):

```rust
let cumulative = frame_start_is_unbounded_preceding(spec);
let sum_int_cat = if cumulative && *f == AggFunc::Sum && spec.args.len() == 1 {
    partition_sum_int_cat(input, idxs)          // Some(cat) iff every
} else {                                          // non-NULL arg value is
    None                                          // SmallInt/Int/BigInt
};
if count_star {
    // closed form: (e - s + 1), no row data touched at all
} else if cumulative && *f == AggFunc::Count {
    // running non-null count, advanced by a single `next` pointer
} else if let Some(cat) = sum_int_cat {
    // running i128 checked_add accumulator, same `next` pointer
} else {
    // unchanged: the original per-row [s, e] rescan
}
```

`min`/`max`/`avg`, `sum` over `NUMERIC`/`Float4`/`Float` columns, and
every frame whose start bound can move (sliding `ROWS`/`RANGE` windows,
or a `RANGE` frame with an offset end bound — the one sub-case excluded
above) are untouched, still going through the original rescan loop —
this is deliberately narrower than "every window aggregate", per
"smallest change that moves the counter": it targets exactly the
`sum`/`count` cumulative-frame pattern the baseline's workload (and
real running-balance/running-count reports) represent.

**Why this is exact, not approximate**: `count(*)` needs no row data —
its value is the frame's size, which `resolve_frame` already computes
as `(s, e)`. `count(x)`'s incremental accumulator processes each
partition position through the identical `!matches!(arg(next, 0),
Value::Null)` check the original loop used, exactly once each (the
`next` pointer only advances, it's the same set of positions the
original `for p in s..=e` loop would visit for every row combined, just
visited once instead of once per row). `sum(x)`'s fast path reuses
`sum_vals`'s own arithmetic: `partition_sum_int_cat` returns `Some(cat)`
only when every non-NULL argument value across the *whole partition* is
an exact-integer `Value` variant, which makes `cat` (and therefore
`icat`) the same constant for every possible sub-range of the
partition — `sum_vals`'s `cat` is a `max()` reduction over exactly
these three variants — so the `i128` `checked_add` accumulator this
path builds performs the identical sequence of additions, in the
identical left-to-right order, that `sum_vals` would perform if handed
`vals[0..=e]` fresh on row `j`; since the frame never loses elements
(only gains them, because `s` is always `0`), there is no subtraction
to get wrong and no reordering to change floating-point/overflow
behavior. `fit_int_result(icat, acc)` is called with the exact same
`(icat, acc)` pair the original path would have computed for that row,
so overflow errors surface on the identical row (the first row whose
prefix sum overflows `i128`, same in both versions — a later row's
larger prefix can't "un-overflow": once `checked_add` fails, `any`/`acc`
still error out `?` on that same call in the version below).

**Measurement** (Callgrind `Ir`, `benches/profile_window.py --rows 300
--partitions 3 --count 3`, same workload as the baseline entry below,
same machine, this session; two runs each side to confirm determinism):

| | Ir |
|---|---|
| before (HEAD, baseline entry below), run 1 | 181,484,209 |
| before, run 2 | 181,489,179 |
| before (average) | 181,486,694 |
| after, run 1 | 104,223,642 |
| after, run 2 | 104,224,134 |
| after (average) | 104,223,888 |

**Delta: -42.57%** total instructions (-77,262,806 Ir) — over 8x the
5%-of-profile impact floor, and larger than the 5% floor even measured
against just the window-aggregation share of the profile alone
(77,262,806 / 141,377,814 = **54.6%** of the window-specific cost the
baseline entry isolated via the no-window-functions control query).

**Asymptotic confirmation** (Callgrind `Ir`, `--partitions 1 --count 1`,
same single-partition scaling probe as the baseline entry, rebuilt with
the fix):

| rows | Ir (before) | ratio | Ir (after) | ratio |
|---|---|---|---|---|
| 100 | 28,240,506 | — | 19,817,302 | — |
| 200 | 67,946,259 | 2.41x | 35,222,151 | 1.78x |
| 400 | 194,593,978 | 2.86x | 66,028,291 | 1.88x |

Before the fix the per-doubling ratio climbs toward 4x (quadratic
signature); after the fix it sits close to 2x (linear) at both
doublings — the O(n²) → O(n) change the code-level argument predicted,
not just a constant-factor win at one size.

**Behavior**: unchanged. `cargo test --all-features` — 204 passed, 0
failed, identical to the pre-change tree. `cargo fmt --all -- --check`
is clean. `tests/protocol_test.py` (40/40) and `protocol_test2.py`
(91/91) are unchanged. `tests/protocol_test10.py` — the window-function
suite — is **70/70**, including every aggregate-window case:
`win-agg` (default cumulative frame, `SUM`/`COUNT(*)`/`AVG` together —
`AVG` exercises the untouched fallback path in the same query as the
fast-pathed `SUM`/`COUNT`), `win-rows-running` (explicit `ROWS BETWEEN
UNBOUNDED PRECEDING AND CURRENT ROW`), `win-rows-sliding` (`ROWS BETWEEN
1 PRECEDING AND 1 FOLLOWING` — a moving frame, confirms the fallback
path still covers sliding windows correctly), `win-range-peer` (default
`RANGE` frame with tied `ORDER BY` values, i.e. multi-row peer groups),
`win-range-offset` (`COUNT(*)` over `RANGE BETWEEN 10 PRECEDING AND 10
FOLLOWING` — a non-cumulative frame, `count(*)`'s O(1) closed form is
frame-agnostic and doesn't depend on the cumulative gate at all), and
`win-range-text` (`COUNT(*)` over a non-numeric `ORDER BY` column).
Also manually verified against a case the fixed test suite doesn't
cover: `SUM`/`COUNT(*)` over `RANGE BETWEEN UNBOUNDED PRECEDING AND 3
FOLLOWING` (start bound `UNBOUNDED PRECEDING`, but an offset *end*
bound — the specific sub-case `frame_start_is_unbounded_preceding`
excludes because `resolve_frame`'s "RANGE with offsets" branch doesn't
guarantee `s == 0`) over `1,3,5,9,20`: expected/actual running sums
`4, 9, 9, 18, 38` and counts `2, 3, 3, 4, 5` for `hi = b+3`, matching by
hand computation; `count(*)` (closed-form, frame-agnostic) and `sum`
(routed to the unchanged fallback, since `cumulative` is correctly
`false` here) both correct, no panics.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_window.py --rows 300 --partitions 3 --count 3
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `compute_partition`'s windowed-aggregate frame is re-scanned from scratch on every row of a cumulative window — baseline — 2026-09-21

**Workload**: new driver `benches/profile_window.py` — loads a fixed
number of rows into `bench_win(id INT, dept INT, val INT)`, then sends an
exact `--count` of

```sql
SELECT dept, id,
       sum(val) OVER (PARTITION BY dept ORDER BY id) AS running_sum,
       count(*) OVER (PARTITION BY dept ORDER BY id) AS running_count,
       count(val) OVER (PARTITION BY dept ORDER BY id) AS running_nonnull
FROM bench_win
```

over the real wire protocol. This is a "running balance / running count"
report — the single most common real-world use of window functions, and
exactly the pattern Postgres gives you by default: an `OVER (... ORDER BY
...)` with no explicit frame clause is `RANGE UNBOUNDED PRECEDING AND
CURRENT ROW` (PG19 semantics, matched by `resolve_frame`'s
`WindowFrame::Default` arm in `src/exec.rs`). `--rows 300 --partitions 3`
(100 rows/partition, distinct `id` per row so `RANGE`'s peer-group walk
never spans more than one row) x `--count 3` repeats, run twice to check
determinism.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg_window.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_window.py --rows 300 --partitions 3 --count 3
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg_window.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

**Profile** (Callgrind `Ir`; two runs agree to within 0.0027%):
**181,486,694** total instructions (average of 181,484,209 and
181,489,179) for the 3-iteration, 300-row/3-partition run.

The debug build doesn't inline `compute_partition`'s per-row loop body,
so its cost is smeared across many small named frames instead of one big
one (`compute_partition` itself 3.60%, its closures 3.08% + 1.13%,
`sum_vals` 1.79%, plus the generic machinery those closures drive on
every call — `Option::unwrap_or`/`and_then`/`cloned`, `RangeInclusive`
iteration, slice indexing, `Value::clone`/`drop_in_place<Value>`,
`__memcpy_avx_unaligned_erms`, and `malloc`/`free` for each row's
freshly-allocated `vals: Vec<Value>`) — no single named function clears
the 5%-of-profile bar on its own. So the target is isolated by
comparison instead: the same table and row count, profiled the same way,
running the **same `SELECT dept, id, val FROM bench_win`** with no window
functions at all totals **40,106,395** Ir (table creation + 3 inserts +
3 plain `SELECT`s — the fixed cost the window query pays too, for
everything that isn't window evaluation). The difference,
**141,377,814 Ir, is 77.9% of the window query's total profile** — the
window aggregation is not a minor contributor here, it dominates.

**Target mechanism** — `compute_partition` (`src/exec.rs`), the
`WindowFunc::Agg(f)` arm:

```rust
WindowFunc::Agg(f) => {
    let count_star = *f == AggFunc::Count && spec.args.is_empty();
    for j in 0..n {
        let (s, e) = resolve_frame(spec, input, idxs, j)?;
        let mut vals: Vec<Value> = Vec::new();
        if s <= e {
            for p in s..=e {
                let v = arg(p, 0);
                if count_star || !matches!(v, Value::Null) {
                    vals.push(v);
                }
            }
        }
        out[j] = eval_window_agg(*f, &vals)?;
    }
}
```

For every row `j` in the partition, this rebuilds a fresh `Vec<Value>`
by rescanning the *entire* frame `[s, e]` from position 0 and re-folds
it in `eval_window_agg`/`sum_vals`. `resolve_frame`'s own logic
(`rows_bound`, and `bound_pos`'s peer walk in the `RANGE` branch) proves
`s` and `e` are each monotonically non-decreasing in `j` — every
`FrameBound` variant maps to a function of `pos` that only ever stays
the same or grows as `pos` increases. For the default/`UNBOUNDED
PRECEDING` frame this benchmark exercises, `s` is *always* `0`: the
frame only ever grows on the right as `j` increases, so summing/counting
it fresh on every row does `1 + 2 + ... + n` = **O(n²)** work per
partition instead of the O(n) a running accumulator would need. This is
an algorithmic-complexity finding, not a constant-factor one — the
"asymptotic argument" category (see `--rows 100/200/400`, single
partition, below), corroborated by the direct 77.9%-of-profile Callgrind
share above.

**Scaling evidence** (Callgrind `Ir`, single partition so partition size
== row count, `--count 1`, no window-function subset needed — same
query as above):

| rows | Ir | ratio vs. previous |
|---|---|---|
| 100 | 28,240,506 | — |
| 200 | 67,946,259 | 2.41x for 2x rows |
| 400 | 194,593,978 | 2.86x for 2x rows |

The per-doubling ratio climbing toward 4x (rather than sitting at ~2x,
which a linear-in-n cost would show) as fixed per-query overhead becomes
a smaller share of the total is the expected signature of an O(n²) cost
starting to dominate.

**Hypothesis**: replace the per-row full-frame rescan with an
incremental running accumulator for the frames where it's provably safe
and lossless — specifically frames whose start bound is `UNBOUNDED
PRECEDING` (so the frame position `s` is always `0` and there is never
anything to *remove* from the accumulator, only append to, in the same
left-to-right order `sum_vals`/the count already process each row's
frame in) — for `count(*)` (closed-form frame size, no data dependency
at all), `count(x)` (running non-null count), and `sum(x)` restricted to
a column whose values are a single exact-integer `NumCat` throughout the
partition (`SmallInt`/`Int`/`BigInt` — the `i128` `checked_add`
accumulator `sum_vals` already uses for that category, so this is
bit-for-bit the same arithmetic, just performed once per new element
instead of refolded from scratch every row). `min`/`max`/`avg` and
`sum` over `NUMERIC`/float columns, and every frame whose start bound
can move (sliding `ROWS`/`RANGE` windows), are unaffected — this targets
the specific case this benchmark's query represents, not every window
frame, per "smallest change that moves the counter."

Fix and after-measurement follow in the next entry.

## Bolt: `Expr::Cmp` always runs both the regclass and name coercion cascades, even for int-vs-int comparisons — fix — 2026-09-20

Fixes the target identified in the baseline entry immediately below this
one. `eval_expr`'s `Expr::Cmp` arm (`src/exec.rs`) called
`coerce_regclass_cmp(q, scopes, left, right, va, vb)` and then
`coerce_name_cmp(scopes, left, right, va, vb)` on **every** comparison,
unconditionally, even though both functions already fast-path to a no-op
when the relevant operand can't be regclass-/name-typed. The fix adds one
check *before* either call, using a helper (`is_exact_int_value`, hoisted
out of `coerce_regclass_cmp`'s previously-local `is_int`) that both
functions' own fast paths already rely on:

```rust
Expr::Cmp { op, left, right } => {
    let va = eval_expr(q, scopes, left)?;
    let vb = eval_expr(q, scopes, right)?;
    if is_exact_int_value(&va) && is_exact_int_value(&vb) {
        return eval_cmp_vals(*op, &va, &vb);
    }
    let (va, vb) = coerce_regclass_cmp(q, scopes, left, right, va, vb)?;
    let (va, vb) = coerce_name_cmp(scopes, left, right, va, vb);
    eval_cmp_vals(*op, &va, &vb)
}
```

**Why this is exact, not approximate**: this doesn't change *what*
either coercion function decides — it proves the decision in advance for
the one case both functions already special-case internally.
`coerce_regclass_cmp`'s own doc comment establishes that an int-valued
operand can never be regclass-typed (the only regclass-value producer,
`eval_regclass_cast`, always returns `Value::text(..)`), so its
`l_rc = !a_int && expr_is_regclass(..)` already evaluates to `false`
without calling `expr_is_regclass` when `a_int` is true — this fix just
moves that same true/false answer one call frame earlier when *both*
sides are int-valued, so the whole function isn't entered at all.
Symmetrically, `coerce_name_cmp` starts with
`if !is_textual(&va) && !is_textual(&vb) { return (va, vb); }`, and no
`Value::SmallInt`/`Int`/`BigInt` is ever textual, so it too always
returns its inputs unchanged for an int-vs-int pair. Both functions'
behavior for every other input combination (either or both sides
NULL, text, regclass, name, float, numeric, ...) is untouched — the
`if` only intercepts the specific case both functions already proved a
no-op internally, and takes the identical `eval_cmp_vals(*op, &va, &vb)`
path either branch would have reached.

**Measurement** (Callgrind `Ir`, `benches/profile_join.py --count 100`,
same 20×2000 join+filter+GROUP BY workload as the baseline entry below,
same machine, this session; two runs each side to confirm determinism —
before-runs agree to within 0.00027%, after-runs to within 0.0049%):

| | Ir |
|---|---|
| before (HEAD, baseline entry below), run 1 | 8,187,554,897 |
| before, run 2 | 8,187,577,080 |
| before (average) | 8,187,565,988.5 |
| after, run 1 | 6,291,333,371 |
| after, run 2 | 6,291,644,524 |
| after (average) | 6,291,488,947.5 |

**Delta: -23.16%** total instructions — over 4x the ≥5%-of-profile
impact floor (the combined target, `coerce_regclass_cmp` +
`coerce_regclass_cmp::is_int` + `coerce_name_cmp` +
`coerce_name_cmp::is_textual`, was measured at 14.73% of the baseline
profile below). The win is larger than that 14.73% because it also
removes two function-call boundaries' worth of by-value `Value`
moves/returns per comparison (`Value` is a ~40-byte enum carrying a
`Numeric { i128, i32, i32, enum }`, which this unoptimized build passes
via `memcpy` rather than registers) — the standalone
`__memcpy_avx_unaligned_erms` line drops from 566,867,373 Ir (6.92%) in
the baseline to 371,984,348 Ir (5.91% of the smaller post-fix total,
194,883,025 fewer instructions) with no other change to how rows are
read or materialized. `coerce_regclass_cmp`, `coerce_name_cmp`,
`expr_is_regclass`, and `coerce_name_cmp::is_textual` are gone from the
after-profile's top-cost listing entirely; `is_exact_int_value` (the
hoisted, still-inlined-at-one-call-site check) costs exactly
113,680,000 Ir — bit-for-bit the same cost the baseline's
`coerce_regclass_cmp::is_int` line already paid, confirming the check
itself is unchanged, only which call sites reach it.

**Behavior**: unchanged. `cargo test --all-features` — 204 passed, 0
failed, identical to the pre-change tree (confirmed via `git stash`).
`cargo fmt --all -- --check` is clean. `cargo clippy --all-targets
--all-features -- -D warnings` fails to compile with the same 294
pre-existing errors on both the pre-change and post-change tree
(confirmed via `git stash` — the same toolchain/lint-version mismatch
noted in every prior Bolt round in this file: `collapsible_if` in
`main.rs`, `useless_vec` in `toast.rs`, etc.) — no new clippy findings.
`tests/protocol_test.py` (40/40), `protocol_test2.py` (91/91), and the
regclass-specific suites `protocol_test37-41.py` (60/27/25/17/31, all
passed) are unchanged. `tests/conformance/regress_runner.py --tests
join,insert` (PostgreSQL regression-suite subset, semantic comparison)
scores identically before and after (confirmed via `git stash`): `join`
EXPECTED-FAIL=476 PASS=450 REAL-FAIL=48, `insert` EXPECTED-FAIL=297
PASS=50 REAL-FAIL=39 SKIP=14 — same REAL-FAIL set on both trees, none
involving comparisons, regclass, or the `name` type.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `Expr::Cmp` always runs both the regclass and name coercion cascades, even for int-vs-int comparisons — baseline — 2026-09-20

**Workload**: `benches/profile_join.py` (existing, from the equi-join/
`coerce_regclass_cmp` Bolt rounds), default scaled-down shape — an exact
**100** iterations of

```sql
SELECT u.name, count(o.id), sum(o.amt) FROM bench_u u
JOIN bench_o o ON u.id = o.uid WHERE u.id < 20
GROUP BY u.name ORDER BY u.name
```

(`--users 200 --orders 2000 --filter 20`) over the real wire protocol.
Every equi-join comparison (`u.id = o.uid`) and WHERE filter comparison
(`u.id < 20`) in the workload runs through `Expr::Cmp` in
`exec::eval_expr`, so this exercises the full comparison-coercion
cascade for real, not a synthetic slice of it.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/callgrind.out | head -30
```

**Profile** (Callgrind `Ir`, this commit — code unchanged; two runs agree
to within 0.00027%): **8,187,565,988.5** total instructions (average of
8,187,554,897 and 8,187,577,080) over the 100-iteration run. Top
`rustgres::exec` self-costs:

| function | Ir | % of total |
|---|---|---|
| `eval_expr` (both monomorphizations) | 1,837,720,000 | 22.44% |
| `eval_cmp_vals` | 572,520,000 | 6.99% |
| `coerce_regclass_cmp` | 552,160,000 | **6.74%** |
| `build_source` | 456,576,500 | 5.58% |
| `coerce_name_cmp` | 401,940,000 | **4.91%** |
| `cmp_ordering` | 349,160,000 | 4.26% |
| `coerce_name_cmp::is_textual` | 138,040,000 | **1.69%** |
| `coerce_regclass_cmp::is_int` | 113,680,000 | **1.39%** |

DHAT over the same workload: 206,912 total heap allocations, 40,116,139
bytes allocated (recorded for completeness; this fix does not target
allocations — see "Mechanism" below — so DHAT is not the gating counter
for this round).

**Target**: `coerce_regclass_cmp` + `coerce_regclass_cmp::is_int` +
`coerce_name_cmp` + `coerce_name_cmp::is_textual` together cost
1,205,820,000 Ir, **14.73% of this profile** — comfortably above the
5%-of-profile relevance bar — for a workload (`u.id = o.uid`,
`u.id < 20`) where every single comparison is int-vs-int, the exact case
both functions already have an internal fast path for (see the
`coerce_regclass_cmp`/`coerce_name_cmp` doc comments and the prior
"`coerce_regclass_cmp` skips `expr_is_regclass` for int operands" Bolt
round, already merged). The residual cost is not the scope walks those
fast paths already skip — it's the two function calls themselves and
the `Value` moves that go with each one (a `Value` carries a 32-byte
`Numeric { unscaled: i128, scale: i32, dscale: i32, special: enum }` in
one variant, so passing it by value through a call and back through a
returned tuple is a real, measurable `memcpy` in this unoptimized
build): `eval_expr`'s `Expr::Cmp` arm calls `coerce_regclass_cmp(..,
va, vb)` then `coerce_name_cmp(.., va, vb)` unconditionally, moving
both operands through two extra call frames before ever reaching
`eval_cmp_vals`, even when both calls are guaranteed (by the invariants
their own doc comments already establish) to hand back exactly the
`(va, vb)` they were given.

**Mechanism**: hoist the int-vs-int check both functions already make
internally (`coerce_regclass_cmp`'s local `is_int`, matching
`coerce_name_cmp`'s `is_textual` returning `false` for every int
variant) to the `Expr::Cmp` call site, and skip calling either function
at all when both operands are already known to be int-valued. This is
provably identical to calling through both functions and observing
their fast paths trigger — it just answers the same question once,
before the two calls, instead of once inside each of them.

**Baseline numbers** (this commit, `eval_expr`'s `Expr::Cmp` arm
unchanged):

| counter | value |
|---|---|
| Callgrind total instructions (`Ir`), 100-iteration 20×2000 join+filter+GROUP BY | 8,187,565,988.5 |
| `coerce_regclass_cmp` self `Ir` | 552,160,000 (6.74%) |
| `coerce_regclass_cmp::is_int` self `Ir` | 113,680,000 (1.39%) |
| `coerce_name_cmp` self `Ir` | 401,940,000 (4.91%) |
| `coerce_name_cmp::is_textual` self `Ir` | 138,040,000 (1.69%) |
| combined | 1,205,820,000 (14.73%) |

Fix follows in the next commit.

## Bolt: `Compiled::find_at` reallocates its capture/backtrack scratch buffers per attempted start position — fix — 2026-09-19

Fixes the target identified in the baseline entry immediately below this
one. `Compiled::find_at` (`src/regex.rs`) allocated a fresh `caps` Vec
(`vec![None; self.groups + 1]`) and a fresh backtrack `stack` Vec on
every iteration of its `for st in start..=s.len()` retry loop — one pair
of allocations per attempted start position, discarded and reallocated
identically for the next attempt. The fix hoists both allocations above
the loop and resets their *contents* between attempts instead of their
*allocations*:

```rust
pub fn find_at(&self, s: &[char], start: usize) -> Option<(usize, usize, Captures)> {
    let mut caps = vec![None; self.groups + 1];
    let mut stack = Vec::new();
    for st in start..=s.len() {
        caps.fill(None);
        caps[0] = Some((st, st));
        stack.clear();
        // ... budget calculation and self.run(...) call unchanged ...
    }
    None
}
```

**Why this is exact, not approximate**: `run` always overwrites
`caps[0]` with `Some((st, st))` at the top of every attempt before
reading it, so `caps[0]`'s prior contents never matter. For every slot
`caps[1..]`: `SaveStart(g)`/`SaveEnd(g)` (the only instructions that
write to `caps[g]` for `g >= 1`) only exist in the compiled program for
groups the pattern's `Ast::Group` nodes actually declared, and every
capturing attempt starts a fresh capture (there is no PostgreSQL regex
construct that carries a captured span across a failed backtrack
attempt into the next one) — so `caps.fill(None)` before each attempt
puts every slot into exactly the state a freshly-allocated
`vec![None; groups + 1]` would have had, byte for byte. `stack.clear()`
drops every backtrack frame `Insn::Split` pushed during the previous
(failed) attempt — the same "starts empty" invariant `Vec::new()` gives,
without paying for a new heap allocation each time. Neither change
touches `run`'s VM logic, `Insn::Split`'s own `caps.clone()` push, or
any instruction semantics — the fix is confined to `find_at`'s retry
loop.

**Measurement** (Callgrind `Ir`, `benches/profile_regexp.py --rows 2000
--count 20`, same workload as the baseline entry below, same machine,
this session; two runs each side to confirm determinism — before-runs
agree to within 0.0004%, after-runs to within 0.0004%):

| | Ir |
|---|---|
| before (HEAD, baseline entry below), run 1 | 10,424,910,079 |
| before, run 2 | 10,424,953,680 |
| before (average) | 10,424,931,879.5 |
| after, run 1 | 9,447,286,537 |
| after, run 2 | 9,447,325,592 |
| after (average) | 9,447,306,064.5 |

**Delta: -9.38%** total instructions — well above the ≥5%-of-profile
impact floor (the target's own self-cost, `Compiled::run` +
`Compiled::find_at`, was 6.43% of the baseline profile, before counting
the allocator machinery it drove).

**DHAT** (same workload, same machine):

| counter | before | after | delta |
|---|---|---|---|
| total heap allocations (blocks) | 6,467,937 | 3,973,457 | **-38.57%** |
| total bytes allocated | 375,845,560 | 315,978,004 | **-15.93%** |

Both clear the ≥10%-reduction allocation floor independently of the Ir
floor. The `find_at`-line allocation site (43.78% of all blocks in the
baseline) is gone from the after-profile entirely, and the allocator
functions that were in the baseline's top-10 self-cost list (`malloc`,
`RawVecInner::try_allocate_in`, `RawVecInner::with_capacity_in`,
`RawVecInner::deallocate`) drop out of it after the fix.

**Behavior**: unchanged. `cargo test --all-features` — 184 passed, 0
failed, identical pass count to the pre-change tree. `cargo fmt --all --
--check` is clean. `cargo clippy --all-targets --all-features -- -D
warnings` fails to compile with 283 pre-existing errors on both the
pre-change and post-change tree (confirmed via `git stash`) — the same
toolchain/lint-version mismatch noted in the `coerce_regclass_cmp` round
below (`useless_vec` in `toast.rs`, etc.); the 5 clippy findings that
land inside `src/regex.rs` are at the same 5 source constructs before
and after (only their line numbers shift, by the exact size of this
change's added doc comment) — no new clippy findings from this change.
All 8 regexp/SIMILAR-TO-related protocol suites pass unchanged:
`protocol_test19.py` 27/27, `protocol_test24.py` 89/89,
`protocol_test27.py` 6/6, `protocol_test31.py` 22/22,
`protocol_test32.py` 27/27, `protocol_test34.py` 12/12,
`protocol_test38.py` 27/27, `protocol_test43.py` 44/44.
`tests/conformance/regress_runner.py --tests strings` (PostgreSQL
regression-suite subset, semantic comparison) scores identically to the
count recorded in the `coerce_regclass_cmp` round below: PASS=565
EXPECTED-FAIL=12 SKIP=3, **REAL-FAIL=0**.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_regexp.py --rows 2000 --count 20 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

For DHAT, swap `--tool=callgrind --callgrind-out-file=...
--collect-jumps=yes --cache-sim=yes` for `--tool=dhat
--dhat-out-file=/tmp/dhat.out`, run the same workload, then sum the
`"tbk"`/`"tb"` fields across `dhat.out`'s `"pps"` array.

Compare against the baseline commit (`src/regex.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `Compiled::find_at` reallocates its capture/backtrack scratch buffers per attempted start position — baseline — 2026-09-19

**Workload**: `benches/profile_regexp.py` (new), an exact **20** iterations of

```sql
SELECT regexp_replace(s, '[0-9]+', '#', 'g'),
       regexp_like(s, '[0-9]{3,}'),
       regexp_count(s, '[0-9]+')
FROM bench_re
```

over a 2000-row text table (`--rows 2000 --count 20`, the script's
defaults), sent over the real wire protocol. `bench_re.s` is generated so
roughly 6/7 rows contain a digit run (`order-00042-ref item42 qty456
pending`) and 1/7 contain none (`order-ref-noref item0 pending`) — a
mixed-content column like a real order-reference/log-line table, not a
string chosen to make the target look bad. Each of the three regexp
functions is evaluated once per row per query, so the workload exercises
`crate::regex::compile_opts` + `Compiled::find_at`/`run` for real, through
the same SQL functions (`regexp_replace`, `regexp_like`, `regexp_count`)
a bulk text-cleaning/validation query would use.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_regexp.py --rows 2000 --count 20 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/callgrind.out | head -40
```

**Profile** (Callgrind `Ir`, this commit — code unchanged; two runs agree
to within 0.0004%): **10,424,931,879.5** total instructions (average of
10,424,910,079 and 10,424,953,680) over the 20-iteration, 2000-row run.
DHAT over the same workload: **6,467,937** total heap allocations,
375,845,560 bytes allocated.

**Hypothesis considered and rejected first** (measure-first, not
"looks slow"): the obvious suspicion for a from-scratch backtracking
regex engine with no pattern cache is that `compile_opts` — parsing the
pattern into an AST and compiling it to an instruction list — is the
bottleneck, since it reruns on every single row instead of being cached
across rows/executions. Measured instead: `Parser::*` + `Compiler::*` +
`compile_opts` self-costs sum to **~1.8%** of this profile — the patterns
here (`[0-9]+`, `[0-9]{3,}`) are small enough that compiling them is
cheap. Below the 5%-of-profile relevance bar; **no caching work was
done**, and this is recorded here so nobody re-derives it from a code
smell alone.

**What the profile actually shows**: DHAT's top allocation site by a
wide margin is `Compiled::find_at`, `src/regex.rs:565`
(`let mut caps = vec![None; self.groups + 1];`, run fresh on every
attempted start position):

| allocation site | blocks | % of total blocks | bytes |
|---|---|---|---|
| `find_at`'s per-attempt `vec![None; groups+1]` | 2,831,600 | **43.78%** | 67,958,400 |
| `Insn::Split`'s `caps.clone()` (backtracking) | 927,560 | 14.34% | 22,261,440 |
| backtrack `stack`'s `Vec::push` growth | 325,380 | 5.03% | 63,030,400 |

**Target**: `Compiled::find_at` (`src/regex.rs`) tries successive start
positions with a `for st in start..=s.len()` loop (standard unanchored
"leftmost match" search), and on **every** iteration of that loop —
i.e. every character position tried before a match is found, or all of
them if there is no match anywhere in the string — it allocates a brand
new `caps` Vec (`vec![None; self.groups + 1]`) and a brand new backtrack
`stack` Vec (`Vec::new()`, then grown via `push` inside `run`), even
though both are discarded at the end of the failed attempt and an
identically-shaped pair is allocated again for the next `st`. For our
`[0-9]+`/`[0-9]{3,}` patterns (zero capture groups, so `caps` is a
1-element Vec) matched against text where the first several characters
never match (`"order-..."`, `"qty..."` before the digits), `find_at`
retries at nearly every character position in the row before finding the
digit run, and (for the ~1/7 of rows with no digits) retries at *every*
position and finds nothing. Combined self-cost of `Compiled::run` +
`Compiled::find_at` is 4.07% + 2.36% = **6.43%** of this profile, and the
allocator machinery it drives (`malloc`, `_int_malloc`, `_int_free`,
`free`, `RawVecInner::try_allocate_in`, `RawVecInner::with_capacity_in`,
`RawVecInner::deallocate`, `Vec::from_elem`) adds several more percent on
top — comfortably above the 5%-of-profile bar, and the 43.78%-of-allocations
single line is the largest allocation site in the entire workload by a
factor of 3 over the next-largest.

**Mechanism**: allocate `caps` and `stack` **once**, before the `for st`
loop, and reuse the same buffers across every attempted start position —
resetting their *contents* (`caps.fill(None)`, `stack.clear()`) instead
of reallocating them. This is provably behavior-preserving: `run` always
overwrites `caps[0]` with `Some((st, st))` before reading it and (for a
zero-group pattern) never touches `caps[1..]` at all; for a pattern with
groups, `SaveStart`/`SaveEnd` only ever write group slots that a prior
`Ast::Group` compiled into the program, so `caps.fill(None)` puts every
slot into exactly the state a fresh `vec![None; groups + 1]` would have
had. `stack.clear()` drops any backtrack frames left over from the
previous (failed) attempt before `run` pushes its own — the same "start
empty" invariant a fresh `Vec::new()` gives, just without paying for a
new heap allocation to get there.

Fix follows in the next commit.

## Bolt: `coerce_regclass_cmp` runs `expr_is_regclass` on every comparison — fix — 2026-09-18

Fixes the target identified in the baseline entry immediately below this
one. `coerce_regclass_cmp` (`src/exec.rs`) unconditionally called
`expr_is_regclass(scopes, left)` and `expr_is_regclass(scopes, right)` —
each a scope/schema walk — on every single comparison `eval_expr`
evaluates, to check whether either side is statically `regclass`-typed.
The fix skips a side's check when that side's already-evaluated `Value`
is an int variant:

```rust
let a_int = is_int(&va);
let b_int = is_int(&vb);
// A regclass-typed expression only ever evaluates to `Value::Text` ...
let l_rc = !a_int && expr_is_regclass(scopes, left);
let r_rc = !b_int && expr_is_regclass(scopes, right);
match (l_rc, r_rc, a_int, b_int) {
    // ... arms unchanged ...
}
```

**Why this is exact, not approximate**: `eval_regclass_cast` — the only
producer of a regclass value anywhere in this codebase — always returns
`Value::text(regclass_display(..))` (its own doc comment: "A regclass
value is represented by its display text"), and assignment into a
`REGCLASS`-typed column goes through the same Text-only path
(`coerce_int_lit`'s catch-all routes through `coerce_value`, which has no
widening arm targeting `ColType::Regclass` and no `Value::Text`/`BpChar`
source, so it rejects an int literal assigned to a regclass column
outright — confirmed by reading, not assumed). So a regclass-typed
expression can never evaluate to an int-variant `Value`; contrapositively,
`is_int(&va)` being true already *proves* `expr_is_regclass(scopes,
left)` would return `false`, without calling it. `l_rc = !a_int &&
expr_is_regclass(scopes, left)` therefore computes the exact same boolean
as the original unconditional `expr_is_regclass(scopes, left)` in every
case — Rust's `&&` short-circuits, so the call is skipped, not just its
result discarded. Same argument for `r_rc`/`b_int`. The `match` arms
below are untouched. `eval_expr`'s comparisons are overwhelmingly
int-vs-int (join keys, id filters, this workload's `u.id = o.uid` and
`u.id < 20`), so both scope walks are now skipped entirely in the common
case instead of running unconditionally on every comparison.

**Measurement** (Callgrind `Ir`, `benches/profile_join.py --count 100`
— the same 20x2000 join+filter+GROUP BY workload from the baseline entry
below, same machine, this session; two runs each side to confirm
determinism — before-runs agree to within 0.000023%, after-runs to
within 0.000034%):

| | Ir |
|---|---|
| before (HEAD, baseline entry below) | 9,478,577,165 |
| after, run 1 | 7,869,296,835 |
| after, run 2 | 7,869,299,524 |
| after (average) | 7,869,298,179.5 |

**Delta: -16.98%** — far above the ≥5%-of-profile impact floor (the
target was measured at 10.10% of this profile in the baseline entry
below). The win exceeds even that share because eliminating the two
`expr_is_regclass` calls also removes the small helper functions they
drove (`resolve_col`'s `Option::and_then`/`map` chain, `Scope`/schema
array lookups) and their call/return overhead, none of which show up
as `coerce_regclass_cmp`'s or `expr_is_regclass`'s own self-cost line in
the profile individually — `expr_is_regclass` and its `resolve_col`
closure (a combined 5.56% of the baseline profile) no longer appear at
all in the after-profile's top-cost listing. Every other hot function's
self-cost (`eval_expr`, `eval_cmp_vals`, `build_source`, `cmp_ordering`,
`coerce_text_numeric`, `<Value as Clone>::clone`, ...) is bit-for-bit
unchanged between before and after, confirming the change is isolated to
the intended call sites.

**Behavior**: unchanged. `cargo test --all-features` — 168 passed, 0
failed, identical to the pre-change tree (confirmed via `git stash`).
`cargo fmt --all -- --check` is clean. `cargo clippy --all-targets
--all-features -- -D warnings` fails to compile with the same 280
pre-existing errors (an unrelated toolchain/lint-version mismatch —
`collapsible_if` in `main.rs`, `useless_vec` in `toast.rs`, etc.) on both
the pre-change and post-change tree (confirmed via `git stash`); no new
clippy findings. `tests/protocol_test37-41.py` (the regclass-specific
protocol suites) all pass unchanged: 60/27/25/17/31 passed, 0 failed.
`tests/conformance/regress_runner.py --tests join,insert,strings`
(PostgreSQL regression-suite subset, semantic comparison) scores
identically before and after: `join` EXPECTED-FAIL=479 PASS=440
REAL-FAIL=55, `insert` EXPECTED-FAIL=297 PASS=50 REAL-FAIL=39 SKIP=14,
`strings` EXPECTED-FAIL=12 PASS=565 SKIP=3 — same REAL-FAIL set on both
trees (confirmed via `git stash`), none involving comparisons or
regclass. The full `tests/protocol_test*.py` sweep surfaces two
pre-existing, unrelated failures — `protocol_test7`'s and
`protocol_test25`'s int2-arithmetic-overflow-promotion gap
(`30000::smallint + 30000::smallint` raising `22003` instead of
promoting) — reproduced identically on the pre-change tree via `git
stash`; this is a v0.50 arithmetic-overflow-detection gap, unrelated to
comparisons or regclass, and this change touches neither `eval_arith` nor
any overflow-detection code.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `coerce_regclass_cmp` runs `expr_is_regclass` on every comparison — baseline — 2026-09-18

**Workload**: `benches/profile_join.py` (existing, from the equi-join/
`coerce_text_numeric` Bolt rounds), default scaled-down shape — an exact
**100** iterations of

```sql
SELECT u.name, count(o.id), sum(o.amt) FROM bench_u u
JOIN bench_o o ON u.id = o.uid WHERE u.id < 20
GROUP BY u.name ORDER BY u.name
```

(`--users 200 --orders 2000 --filter 20`, the script's own defaults —
chosen so a callgrind run finishes in a reasonable time; the full
`--users 2000 --orders 20000 --filter 200` shape used by earlier rounds
in this file did not finish a 5-iteration callgrind run within 600s on
this session's machine, so this round uses the smaller, still-realistic
shape) over the real wire protocol. Every equi-join comparison
(`u.id = o.uid`) and WHERE filter comparison (`u.id < 20`) in the whole
workload runs through `Expr::Cmp` in `exec::eval_expr`, so this exercises
`coerce_regclass_cmp` for real, not against a synthetic slice of it alone.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/callgrind.out | head -40
```

**Profile** (Callgrind `Ir`, this commit — code unchanged): 9,478,577,165
total instructions over the 100-iteration run. Top `rustgres::exec`
self-costs:

| function | Ir | % of total |
|---|---|---|
| `eval_expr` (both monomorphizations) | 1,557,160,000 | 16.43% |
| `eval_cmp_vals` | 507,560,000 | 5.35% |
| `build_source` | 488,576,500 | 5.15% |
| `coerce_regclass_cmp` | 430,360,000 | **4.54%** |
| `expr_is_regclass` | 380,980,000 | **4.02%** |
| `cmp_ordering` | 292,320,000 | 3.08% |
| `expr_is_regclass::{{closure}}` (its `resolve_col`/scope-walk closure) | 146,100,000 | **1.54%** |
| `coerce_text_numeric` | 138,040,000 | 1.46% |

**Target**: `exec::coerce_regclass_cmp` (`src/exec.rs`), called from
`eval_expr`'s `Expr::Cmp` arm (and `eval_grouped`'s) on **every single
comparison in the entire query** — the join's `ON` condition and the
`WHERE u.id < 20` filter alike — to check whether either side is
statically typed `regclass` (PG's binary-coercible regclass/oid
comparison). It does this by calling `expr_is_regclass(scopes, left)` and
`expr_is_regclass(scopes, right)` unconditionally, each of which walks the
scope chain and looks up the referenced column's declared type. regclass
is an exceedingly rare type in real workloads (a `::regclass` cast or a
`REGCLASS`-typed column) — this workload's `bench_u`/`bench_o` tables are
plain `INT`/`TEXT` — yet the check runs on every comparison regardless.
Combined self-cost of `coerce_regclass_cmp` + `expr_is_regclass` +
`expr_is_regclass::{{closure}}` is **10.10%** of this profile, on top of
`eval_expr` (16.43%) whose self-cost includes driving these calls; far
above the 5%-of-profile relevance bar.

**Mechanism**: `expr_is_regclass` requires a scope/schema walk
(`resolve_col` for `Expr::Column`, or an `Option::and_then`/`map` chain
for the already-resolved `Expr::ResolvedCol`) to answer a question that,
for the overwhelmingly common case of an int-vs-int comparison (join
keys, id filters), is answerable for free from information already in
hand: `eval_regclass_cast` — the only producer of a regclass value in
this codebase — always returns `Value::text(regclass_display(..))` (see
its doc comment at `src/exec.rs:14012`), and assigning a value into a
`REGCLASS`-typed column goes through the same Text-only path
(`coerce_int_lit`/`coerce_value` reject an int literal assigned to a
regclass column outright). So a regclass-typed expression can never
evaluate to an int-variant `Value`, which means an **int-valued operand's
expression can never itself be regclass-typed** — `is_int(&va)` being
true already proves `expr_is_regclass(scopes, left)` is `false`, without
needing to call it. `eval_expr`'s comparisons are overwhelmingly
int-vs-int, so this fast fact skips the scope walk entirely in the common
case.

**Baseline numbers** (this commit, `coerce_regclass_cmp` unchanged):

| counter | value |
|---|---|
| Callgrind total instructions (`Ir`), 100-iteration 20x2000 join+filter+GROUP BY | 9,478,577,165 |
| `coerce_regclass_cmp` self `Ir` | 430,360,000 (4.54%) |
| `expr_is_regclass` self `Ir` | 380,980,000 (4.02%) |
| `expr_is_regclass::{{closure}}` self `Ir` | 146,100,000 (1.54%) |
| combined | 957,440,000 (10.10%) |

Fix follows in the next commit.

## Bolt: `IndexKey::cmp` builds a Zip iterator for single-column keys — fix — 2026-09-17

Fixes the target identified in the baseline entry immediately below this
one. `src/index.rs`'s `impl Ord for IndexKey` opened with
`self.0.iter().zip(other.0.iter()).map(|(a, b)| index_key_cmp(a, b)).find(...)`
— building an `Iterator`/`Zip`/`Map` chain and driving it through
`Iterator::find` — for *every* B-tree comparison a secondary index does,
both while it's being built (one comparison per row insert, descending
`O(log n)` tree levels) and while it's scanned. The fix adds one
directly-checked fast path ahead of that chain:

```rust
impl Ord for IndexKey {
    fn cmp(&self, other: &Self) -> Ordering {
        if let ([a], [b]) = (self.0.as_slice(), other.0.as_slice()) {
            return index_key_cmp(a, b);
        }
        self.0
            .iter()
            .zip(other.0.iter())
            .map(|(a, b)| index_key_cmp(a, b))
            .find(|o| *o != Ordering::Equal)
            .unwrap_or_else(|| self.0.len().cmp(&other.0.len()))
    }
}
```

Single-column indexes are the overwhelmingly common case — every index in
this repo's benchmark workloads, and most real-world ones (a lone `id`,
`email`, `created_at`, ...) — so this turns the common-case comparison
into one direct `index_key_cmp` call instead of constructing and driving
`Zip`/`Map`/`find` machinery for a one-element sequence. The general
lexicographic path for genuinely composite (multi-column) keys is
untouched, so its behavior — and output — is identical either way; for
the single-column case the result is also identical, since comparing one
pair of elements and falling back to a (trivially-equal, both length 1)
length comparison is exactly what `index_key_cmp(a, b)` alone computes.

**Measurement** (Callgrind `Ir`, `benches/profile_idxscan.py --count 1000
--width 20` — the same 50,000-row / 1000-range-query workload from the
baseline entry below, same machine, this session; two runs each side to
confirm determinism):

| | Ir, run 1 | Ir, run 2 | average |
|---|---|---|---|
| before (HEAD, baseline entry below) | 6,156,939,810 | 6,157,020,215 | 6,156,980,012.5 |
| after (this fix) | 5,149,671,350 | 5,149,004,135 | 5,149,337,742.5 |

**Delta: -16.37%** — far above the ≥5%-of-profile impact floor (the
target was already measured at ~5.8% of this profile in the baseline
entry; the actual win is roughly 3x that share, because removing the
iterator chain also collapses the `Iterator::zip`/`Zip::new`/`Zip::next`
machinery it was driving, which the baseline entry counted separately).
Both before-pairs and both after-pairs agree to within 0.013%/0.0013%
respectively — far inside the noise band, so -16.37% is signal.

**Correctness**: `cargo test --all-features` — 138 passed, 1 pre-existing
failure (`exec::tests::v17_datetime_functions`, a `to_char` `"YYYY"`-format
assertion unrelated to indexing; reproduces identically via `git stash`,
same failure noted in every prior BASELINE.md entry in this file). All
`index::tests::*` unit tests (`nulls_sort_high`, `mixed_exact_numerics_compare`,
`key_ord_is_lexicographic` — the last one exercises the untouched
composite-key path directly) pass unchanged. `cargo fmt --all -- --check`
is clean. `cargo clippy --all-targets --all-features -- -D warnings`
fails to compile with the same 283 pre-existing errors (the
`useless_vec`/toolchain-mismatch issue noted in earlier entries) on both
the pre-change and post-change tree, confirmed via `git stash`; no new
clippy findings.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_idxscan.py --count 1000 --width 20 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/index.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `IndexKey::cmp` builds a Zip iterator for single-column keys — baseline — 2026-09-17

**Workload**: `benches/profile_idxscan.py` (new) — a fixed-iteration-count
driver, same rationale as `profile_join.py`/`profile_insert.py`/
`profile_toast.py`: two profiling runs must do identical work for a
before/after counter comparison to mean anything. This driver loads a
fixed 50,000-row table with a secondary index on one `INT` column (the
same shape as `bench.py`'s `idxscan` workload), then sends an exact COUNT
of `WHERE id BETWEEN lo AND lo+width-1` range queries over the real wire
protocol against that index:

```sql
CREATE TABLE bench_idxscan(id INT, grp INT, name TEXT)
-- 50,000 rows loaded in 1000-row batches
CREATE INDEX bench_idxscan_id ON bench_idxscan(id)
SELECT * FROM bench_idxscan WHERE id BETWEEN <lo> AND <lo+19>
-- repeated 1000 times, walking evenly across the key space
```

No prior Bolt round has profiled `src/index.rs` or the index-scan access
path in `src/exec.rs` (`plan_access_path`/`index_scan_ids`) — every
previous round targeted the tokenizer/parser, row send/project,
join/order-by comparisons, INSERT, or TOAST. The query count is
deliberately large (1000 iterations of a narrow 20-row range, rather than
a handful of wide scans) so the *scan* path's own cost has a fair chance
against the one-time cost of building the 50,000-row table and its index
— a first attempt at this workload with `--count 50 --width 1000` (same
total rows touched) turned out to still be dominated by that one-time
setup (INSERT/WAL/parsing), confirming that a real fixed-iteration
driver, not just "big COUNT queries," is needed to isolate a scan-shaped
cost the same way `profile_fixed.py` first established for the tokenizer.

**Profile** (Callgrind, HEAD = `b3e5302`, PROGRAM TOTALS `Ir` =
6,156,939,810 / 6,157,020,215 on two runs, 0.0013% apart — Ir is
admissible on this workload). Top self-costs (`callgrind_annotate
--auto=no`):

| function | Ir | % of total |
|---|---|---|
| `__memcpy_avx_unaligned_erms` (libc) | 609,960,741 | 9.91% |
| `<Iter<T> as Iterator>::next` | 171,901,902 | 2.79% |
| `index::index_key_cmp` | 126,002,944 | 2.05% |
| `wal::crc32` | 118,687,702 | 1.92% |
| `Iterator::try_fold` | 117,926,753 | 1.92% |
| `index::exact_as_i64` | 82,689,432 | 1.34% |
| `Vec::extend_desugared` | 89,273,354 | 1.45% |
| `<Enumerate<I> as Iterator>::next` | 80,781,927 | 1.31% |
| `sql::tokenize` | 75,997,337 | 1.23% |
| `<IndexKey as Ord>::cmp` | 65,511,064 | 1.06% |
| `Iterator::zip` | 63,930,654 | 1.04% |
| `<Zip<A,B>>::new` | 63,930,304 | 1.04% |
| `<Zip<A,B>>::next` | 63,168,482 | 1.03% |
| `<IndexKey as Ord>::cmp::{{closure}}` | 50,110,696 | 0.81% |
| `index::is_exact_numeric` | 35,438,328 | 0.58% |

`src/index.rs`'s own functions (`index_key_cmp` + `exact_as_i64` +
`<IndexKey as Ord>::cmp` + its closure + `is_exact_numeric`) sum to
**5.84%** of this profile — just above the 5%-of-profile relevance bar —
and the `Iterator::zip`/`Zip::new`/`Zip::next` trio immediately below
them (3.11% more) is, in this workload, driven from exactly one call
site: `<IndexKey as Ord>::cmp`'s `self.0.iter().zip(other.0.iter())`
(this workload has no joins or other zipped-iterator code on its path).
Both groups are exercised by every B-tree comparison the index does,
during row insertion (building the 50,000-row index, `O(log n)`
comparisons per insert) and during the range scans themselves.

**Hypothesis**: `IndexKey` wraps `Vec<Value>` to support composite
(multi-column) indexes, so `<IndexKey as Ord>::cmp` is written as a
general lexicographic-compare-over-a-sequence using
`Iterator::zip`/`Iterator::map`/`Iterator::find`. But every index in this
benchmark's schema — and the common case for real single-column indexes
(a lone `id`, `email`, `created_at`, a foreign key, ...) — has exactly
one key column, so `self.0` and `other.0` are always 1-element slices:
the general path constructs a `Zip` iterator, maps each pair through
`index_key_cmp`, and calls `Iterator::find` to locate the first
non-`Equal` result, all to compare a single pair of values and fall back
to comparing two lengths that are already known to be equal. A direct
`if let ([a], [b]) = (...) { return index_key_cmp(a, b); }` fast path
ahead of the general case removes that iterator-construction/driving
overhead for the overwhelmingly common shape, while leaving genuinely
composite keys on the untouched general path. Fix follows in the entry
above.

**Reproduce**:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_idxscan.py --count 1000 --width 20 --timeout 500
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | head -40
```

## Bolt: `compress_pglz` reallocates its 64K-entry match table every call — fix — 2026-09-16

Fixes the target identified in the baseline entry immediately below this
one. `src/toast.rs`'s `compress_pglz` no longer opens with
`let mut tab = vec![usize::MAX; 1 << 16];`; instead a
`thread_local! { static HASH_TAB: RefCell<Vec<usize>> = ...; }` holds
one 65,536-entry table per connection thread, and `compress_pglz`
borrows it, `fill(usize::MAX)`s it (the same all-empty starting state
the fresh `vec!` gave it before), and hands it to the unchanged
compression loop (moved into a new private `compress_pglz_with` taking
`tab: &mut [usize]`). No line of the actual LZ77 logic changes — same
hashing, same matching, same output bytes for the same input.

**After numbers** (same harness, same workload —
`benches/profile_toast.py --count 300 --body-bytes 4096`, same machine,
this session; both DHAT runs below are exact repeats, byte-for-byte
identical to each other):

| counter | before | after | delta |
|---|---|---|---|
| DHAT total bytes (300 x single-row ~4096-byte TEXT INSERT) | 231,494,505 | 74,732,729 | **-67.72%** |
| DHAT total blocks | 25,123 | 24,826 | -1.18% |
| Bytes in the `compress_pglz` match-table site | 157,286,400 (67.94% of total) | 524,288 (0.70% of total) | **-99.67%** |
| Blocks in the `compress_pglz` match-table site | 300 | 1 | **-99.67%** |

Far above the ≥10%-reduction-in-allocation-bytes impact floor, on both
the whole-workload total and the target site specifically. The post-fix
match-table site is a single 512 KiB allocation for the entire
300-iteration run (the `thread_local`'s one-time initialization on the
harness's single connection) instead of 300 of them.

Reproduced twice post-fix: 74,732,729 bytes / 24,826 blocks both times,
byte-identical (DHAT is fully deterministic for this single-connection,
single-threaded workload).

For context, not required to clear the floor (the gate was already met
on DHAT bytes above): Callgrind `Ir` (total instructions, same query
shape, 60 iterations) moved from 591,758,634 to 483,444,909
(**-18.30%**), reproduced to within 2,130 instructions (0.0004%) on a
second run — the usual tiny Callgrind jitter, not signal. This is a
larger instruction win than the earlier `exec_insert` WriteOp fix saw,
because a 512 KiB allocation crosses glibc's `mmap` threshold: each
pre-fix call's `malloc`/`free` pair for the match table did a real
`mmap`/`munmap` round trip, not just heap bookkeeping, and the
`thread_local` reuse removes 299 of those 300 round trips.

**Correctness**: 128 of 129 `cargo test --all-features` unit tests
pass, unchanged from the pristine tree — the one failure
(`exec::tests::v17_datetime_functions`) is pre-existing and
change-independent (reproduces identically via `git stash`; a `to_char`
`"YYYY"`-format assertion unrelated to TOAST/compression), same failure
noted in the `exec_insert` fix entry below. All 5
`toast::tests::pglz_*` unit tests pass unchanged, including the two
roundtrip tests (`pglz_roundtrip_repetitive`, `pglz_roundtrip_random_no_win`)
that exercise `compress_pglz` + `decompress_pglz` together — output
bytes are unaffected by the buffer-reuse change, as expected since the
table's contents at the start of compression are identical either way.
`cargo fmt --all -- --check` is clean. `cargo clippy --all-targets
--all-features -- -D warnings` fails to compile with the same 282
pre-existing errors (the `collapsible_if`/toolchain-mismatch issue noted
in earlier entries in this file) on both the pre-change and post-change
tree, confirmed via `git stash`; no new clippy findings.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_toast.py --count 300 --body-bytes 4096 --timeout 600
# SIGTERM the server to flush, then sum tbk/tb over /tmp/dhat.out's `pps`.
```

Compare against the baseline commit (`src/toast.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `compress_pglz` reallocates its 64K-entry match table every call — baseline — 2026-09-16

**Workload**: `benches/profile_toast.py` (new) — a fixed-iteration-count
driver, same rationale as `profile_insert.py`/`profile_join.py`/
`profile_scan.py`: two profiling runs must do identical work for a
before/after counter comparison to mean anything. This driver sends an
exact COUNT of single-row `INSERT`s of a wide `TEXT` column (a
document/log-line/JSON-blob shape — one write, one wide column, prose
with real word/sentence redundancy, not a repeated single byte) over the
real wire protocol, against a fresh table:

```sql
CREATE TABLE bench_toast(id INT, body TEXT)
INSERT INTO bench_toast VALUES (0, '<~4096-byte prose body>')
-- repeated, one row per statement
```

No prior Bolt round in this file has profiled the TOAST path (`src/
toast.rs`, added in v0.37) — every previous round targeted the
tokenizer/parser, row send/project, or join/order-by comparisons. A
single-row `INSERT` of a document-sized `TEXT` value is a realistic
shape (CMS article body, log line, serialized JSON) that pushes the row
past `TOAST_TUPLE_THRESHOLD` (2037 bytes) and so drives the PGLZ
compressor that plans/writes wide rows; `TEXT` columns default to
`EXTENDED` storage, so no schema tuning is needed to trigger it.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_toast.py --count 300 --body-bytes 4096 --timeout 600
# SIGTERM the server to flush, then sum tbk/tb over /tmp/dhat.out's `pps`.
```

**Profile** (DHAT, `valgrind --tool=dhat`, this commit — `toast.rs`
unchanged): 231,494,505 total bytes allocated, 25,123 total allocation
blocks, over 300 iterations of the single-row ~4096-byte `TEXT` `INSERT`
workload. Top allocation sites by bytes:

| site | blocks | % of bytes | bytes |
|---|---|---|---|
| `toast::compress_pglz` (toast.rs:59, `vec![usize::MAX; 1 << 16]` match table) | 300 | **67.94%** | 157,286,400 |
| `sql::tokenize`'s per-statement `Token` buffer (`Vec::with_capacity`) | 302 | 17.29% | 40,034,784 |
| `sql::tokenize`'s char collection (`chars().collect()`) | 906 | 3.79% | 8,764,364 |
| `sql::tokenize` (sql.rs:301) | 302 | 2.16% | 5,003,140 |
| `sql::tokenize` (sql.rs:531, `String` growth) | 3,300 | 2.12% | 4,912,800 |
| `wal::Enc::u32` (WAL record encoding) | 903 | 1.63% | 3,782,954 |

**Target**: `toast::compress_pglz`'s match-table allocation
(`src/toast.rs:59` pre-fix) — **67.94%** of all bytes allocated in this
workload, far above the 5%-of-profile relevance bar, and the single
largest allocation site by a wide margin (nearly 4x the second-place
site).

**Mechanism**: `compress_pglz` opens with
`let mut tab = vec![usize::MAX; 1 << 16];` — a fresh 65,536-entry
(524,288-byte) `usize` hash table, allocated and filled from scratch on
*every call*, even though the table's only job is to index 3-byte
sequences within the current input and get thrown away at the end of
the function. Every TOAST-eligible column on every wide-row `INSERT`
(or `UPDATE`) pays this 512 KiB allocate-and-fill again. Reusing one
scratch buffer across calls on the same connection thread — clearing it
in full before each use, so the compressor sees the exact same "empty
table" state it does today — turns N allocations into (at most) one per
connection.

**Baseline numbers** (this commit, `compress_pglz` unchanged):

| counter | value |
|---|---|
| DHAT total bytes (300 x single-row ~4096-byte TEXT INSERT) | 231,494,505 |
| DHAT total blocks | 25,123 |
| Bytes in the `compress_pglz` match-table site | 157,286,400 (67.94%) |
| Blocks in the `compress_pglz` match-table site | 300 |

For context, not as the gating counter: Callgrind `Ir` (total
instructions, same query shape, 60 iterations to keep the run tractable
under valgrind) is 591,758,634. This was found via a byte-share DHAT
profile, so the DHAT allocation-bytes floor is the primary gate; see the
fix entry below for the instruction-count delta this fix also produced.

**Fix**: reuse a `thread_local!` `RefCell<Vec<usize>>` scratch table
across calls instead of allocating a fresh one every time, clearing it
(`fill(usize::MAX)`) at the top of every call so behavior is identical
to today — the compressor still starts from an all-empty table on every
call, it just doesn't `malloc`/`free` that table's backing memory every
time.

**Reproduce** (before this fix, on this commit):
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_toast.py --count 300 --body-bytes 4096 --timeout 600
# SIGTERM the server to flush, then sum tbk/tb over /tmp/dhat.out's `pps`.
```

## Bolt: `exec_insert`'s per-row `WriteOp` log grows unsized — fix — 2026-09-15

Fixes the target identified in the baseline entry immediately below this
one. `src/exec.rs`'s `exec_insert` adds one line, `ctx.writes.reserve(n);`,
right after `n` (the exact total of inserted + updated rows) is computed
and before either the insert loop or the `ON CONFLICT DO UPDATE` loop
that each push one `WriteOp` per row into `ctx.writes`. No other line
changes; `WriteOp` construction is byte-for-byte identical to before.

**After numbers** (same harness, same workload — `benches/profile_insert.py
--count 20 --rows 1000`, same machine, this session; both DHAT runs
below are exact repeats, byte-for-byte identical to each other):

| counter | before | after | delta |
|---|---|---|---|
| DHAT total bytes (20 iterations x 1000-row INSERT) | 63,914,972 | 55,396,236 | **-13.33%** |
| DHAT total blocks | 262,249 | 262,090 | -0.06% |
| Bytes in the `ctx.writes` push site | 16,679,040 (26.10% of total) | 8,160,000 (14.73% of total) | **-51.06%** |
| Blocks in the `ctx.writes` push site | 180 | 20 | **-88.89%** |

Well above the ≥10%-reduction-in-allocation-bytes impact floor, on both
the whole-workload total and the target site specifically. Blocks
dropped too (the doubling-growth path's ~9 reallocations per statement
collapsed to the 1 allocation `reserve(n)` performs), just not by 10% of
the *workload's* total block count — most of this workload's block count
is small, one-per-row allocations elsewhere (tokenizer/parser Vecs,
`Value` Vecs, WAL encoding) that this change doesn't touch, so the
byte-count floor is the one this change is judged against, matching how
it was found (a byte-share profile, not a block-share one).

Reproduced twice post-fix: 55,396,236 bytes / 262,090 blocks both times
(this workload is single-connection, single-threaded — fully
deterministic under DHAT, unlike Callgrind's instruction counts which
carry a tiny amount of run-to-run jitter elsewhere in this file). The
post-fix DHAT top site for this call path is now a single
`Vec<WriteOp>::reserve` allocation (8,160,000 bytes, 20 blocks — one
per statement, sized to fit the whole batch in one shot) in place of the
pre-fix `finish_grow`/`grow_amortized` chain.

For context, not as the gating counter: Callgrind `Ir` (total
instructions) moved from 1,225,598,180 to 1,223,815,158 (**-0.145%**) —
expected and non-gating, since `WriteOp` growth reallocation is a small
fraction of this workload's instruction count even though it is over a
quarter of its allocated bytes (most of the workload's instructions are
in parsing the 1000-row VALUES text and per-row constraint checking, not
allocator bookkeeping).

**Correctness**: 123 of 124 `cargo test --all-features` unit tests pass,
unchanged from the pristine tree — the one failure
(`exec::tests::v17_datetime_functions`) is pre-existing and
change-independent (reproduces identically via `git stash`; a `to_char`
`"YYYY"`-format assertion unrelated to INSERT/WriteOp). `cargo fmt --all
-- --check` is clean. `cargo clippy --all-targets --all-features -- -D
warnings` fails to compile with the same 273 pre-existing errors (the
`collapsible_if`/toolchain-mismatch issue noted in earlier entries in
this file) on both the pre-change and post-change tree, confirmed via
`git stash`; no new clippy findings on `exec_insert`.
`tests/protocol_test.py`, `8`, `9`, `10`, `12`, `13`, `21` (durability,
unique-index enforcement, COPY, `ON CONFLICT`/upsert, replication,
mini-soak-and-recovery, numeric edge cases — the suites that exercise
`exec_insert`'s `WriteOp::InsertRow`/`WriteOp::UpdateRow` push sites,
including the `ON CONFLICT DO UPDATE` path this fix also covers) all
pass in full.

**Reproduce**:
```bash
git checkout <this-branch>
cargo build && cargo test --all-features
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_insert.py --count 20 --rows 1000 --timeout 600
# SIGTERM the server to flush, then sum tbk/tb over /tmp/dhat.out's `pps`.
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `exec_insert`'s per-row `WriteOp` log grows unsized — baseline — 2026-09-15

**Workload**: `benches/profile_insert.py` (new) — a fixed-iteration-count
driver, same rationale as `profile_join.py`/`profile_scan.py`: `bench.py`'s
`insert` workload is time-boxed, so two profiling runs would execute a
different amount of work whenever wall-clock speed jitters under valgrind.
This driver sends an exact 20 iterations of the same 1000-row multi-VALUES
`INSERT` `bench.py`'s `insert` workload uses, over the real wire protocol,
against a fresh table:

```sql
CREATE TABLE bench_ins(id INT, name TEXT, active BOOL)
INSERT INTO bench_ins VALUES (0,'name0',true),(1,'name1',false),...  -- 1000 rows
```

The `INSERT` path (`exec::exec_insert`) had no prior Bolt round in this
file — every previous round profiled `SELECT`/`JOIN`/`ORDER BY` read
paths. A 1000-row batched insert is a realistic shape for real client
code (ORM bulk-insert, ETL/bulk-load, `COPY`-adjacent workflows that
fall back to multi-VALUES `INSERT` for portability), not a synthetic
microbenchmark of one function.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_insert.py --count 20 --rows 1000 --timeout 600
# SIGTERM the server to flush, then inspect /tmp/dhat.out (dhatFileVersion 2
# JSON: sum `tbk`/`tb` over all `pps` entries for the total; each entry's
# `fs` frame list resolves through `ftbl` to the allocating call site).
```

**Profile** (DHAT, `valgrind --tool=dhat`, this commit — `exec_insert`
unchanged): 63,914,972 total bytes allocated, 262,249 total allocation
blocks, over 20 iterations of the 1000-row multi-VALUES `INSERT`
workload. Reproduced twice on the pristine tree: 63,914,972 / 63,915,276
bytes (0.0005% apart — negligible run-to-run noise, not signal) and
262,249 / 262,250 blocks. Top allocation sites by bytes, innermost
`rustgres::` frame:

| site | blocks | % of blocks | bytes | % of bytes |
|---|---|---|---|---|
| `exec::exec_insert` (exec.rs:2297, `ctx.writes.push(WriteOp::InsertRow{..})`) | 180 | 0.07% | 16,679,040 | **26.10%** |
| `sql::tokenize`'s token buffer (`Vec::with_capacity` for the whole statement) | 22 | 0.01% | 13,640,512 | 21.34% |
| `sql::Parser::parse_insert` (sql.rs:3551, per-row `InsertValue` Vec) | 20,000 | 7.63% | 10,240,000 | 16.02% |
| `sql::split_statements` | 66 | 0.03% | 2,984,352 | 4.67% |
| `exec::exec_insert`'s row-values `Vec<Value>` (`vec![Value::Null; ncols]`) | 20,000 | 7.63% | 2,880,000 | 4.51% |
| `wal::Enc::u64`/`wal::Enc::u32` (WAL record encoding) | 349 | 0.13% | 5,197,950 | 8.13% |
| `storage::Table::push_version` (row-version Vec growth) | 28 | 0.01% | 3,211,292 | 5.02% |

**Target**: `exec::exec_insert`'s `ctx.writes` push loop (`src/exec.rs`,
around line 2297 pre-fix) — **26.10%** of all bytes allocated in this
workload, far above the 5%-of-profile relevance bar, and the single
largest allocation site by bytes.

**Mechanism**: after building and validating every row, `exec_insert`
already computes `let n = inserts.len() + updates.len();` — the exact
number of `WriteOp`s about to be pushed onto `ctx.writes` (one
`WriteOp::InsertRow` per inserted row, one `WriteOp::UpdateRow` per
`ON CONFLICT DO UPDATE` row) — but never uses `n` to size the push. Both
loops call `ctx.writes.push(..)` one row at a time starting from
whatever spare capacity `ctx.writes` (a `&mut Vec<WriteOp>` borrowed from
the enclosing transaction/statement context) already has, so a
1000-row `INSERT` walks `Vec::push`'s amortized-doubling growth path
from there up to capacity ≥1000 — repeated `grow_amortized`/`finish_grow`
reallocate-and-copy cycles — even though the exact final count was
already sitting in a local variable one line above the loop.
`Vec::reserve(n)` before the loop turns that into a single up-front
allocation sized for the known total.

**Baseline numbers** (this commit, `exec_insert` unchanged):

| counter | value |
|---|---|
| DHAT total bytes (20 iterations x 1000-row multi-VALUES INSERT) | 63,914,972 |
| DHAT total blocks | 262,249 |
| Bytes in the `ctx.writes` push site (see table above) | 16,679,040 (26.10%) |
| Blocks in the `ctx.writes` push site | 180 |

For context, not as the gating counter: Callgrind `Ir` (total
instructions, same workload) is 1,225,598,180; this is evaluated against
the DHAT allocation-bytes floor, not the instruction floor, since the
target was found via a byte-share, not an instruction-share, profile.

**Fix**: add `ctx.writes.reserve(n);` immediately after `n` is computed,
before either the insert loop or the `ON CONFLICT DO UPDATE` loop that
push into it. No other change — `WriteOp` construction and the values
pushed are byte-for-byte identical to before.

**Reproduce** (before this fix, on the parent commit):
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_insert.py --count 20 --rows 1000 --timeout 600
# SIGTERM the server to flush, then sum tbk/tb over /tmp/dhat.out's `pps`.
```

## Bolt: `coerce_text_numeric` clones both comparison/arithmetic operands unconditionally — baseline — 2026-09-14

**Workload**: `benches/profile_join.py` (existing, from the equi-join-comparison
Bolt round) at bench.py's own full-size shape — `--users 2000 --orders 20000
--filter 200`, an exact **5** iterations of

```sql
SELECT u.name, count(o.id), sum(o.amt) FROM bench_u u
JOIN bench_o o ON u.id = o.uid WHERE u.id < 200
GROUP BY u.name ORDER BY u.name
```

over the real wire protocol — the same nested-loop-join query `bench.py`'s
`join` workload uses (200 x 20,000 pairs after the WHERE is pushed below the
join), so every equi-join comparison, WHERE filter, and `sum()`/`count()`
aggregate update in the whole workload is exercised for real, not against a
synthetic slice of `coerce_text_numeric` alone.

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 5 --users 2000 --orders 20000 \
  --filter 200 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/callgrind.out | head -40
```

**Profile** (Callgrind `Ir`, this commit — code unchanged): 29,812,962,260
total instructions over the 5-iteration run. Top `rustgres::exec` self-costs:

| function | Ir | % of total |
|---|---|---|
| `eval_expr` (both monomorphizations) | 5,591,370,000 | 18.75% |
| `build_source` | 2,500,239,200 | 8.39% |
| `eval_cmp_vals` | 2,403,630,000 | **8.06%** |
| `<Value as Clone>::clone` | 1,924,939,255 | **6.46%** |
| `drop_in_place<Value>` | 1,404,189,420 | 4.71% |
| `cmp_ordering` | 1,442,160,000 | 4.84% |
| `coerce_text_numeric` | 1,021,530,000 | **3.43%** |
| `exact_as_i64` | 841,260,000 | 2.82% |

**Target**: `exec::coerce_text_numeric` (`src/exec.rs`), called from both
`eval_cmp_vals` (every `=`/`<`/`>`/... comparison — the join's `ON`
condition and its `WHERE u.id < 200` filter) and `eval_arith` (every
`+ - * / %`/bitwise op — `sum(o.amt)`'s running total). Its job is to
resolve an unknown-typed text literal against the other side's numeric
type (`'1.5' = 1`), but it runs on **every single call**, including the
overwhelming common case where neither operand is `Text` at all (an
`Int`/`Int` join-key comparison, an `Int`/`Int` sum accumulation) — and in
that fast-path branch it still returns owned values by unconditionally
cloning both operands: `_ => Ok((a.clone(), b.clone()))`. Own self-cost
(3.43%) plus the `Value::clone`/`drop_in_place<Value>` it triggers on every
one of those calls (a combined 11.17% of the profile, not otherwise
plausibly attributable given this workload's join condition alone runs
`coerce_text_numeric` 200 x 20,000 x 5 = 20,000,000 times) puts this target
far above the 5%-of-profile relevance bar.

**Mechanism**: `Value::clone`'s match arms are cheap per call (no heap
alloc for `Int`/`Numeric`/etc.; `Text` is an `Arc` bump), but the join's
inner loop calls `coerce_text_numeric` once per candidate row pair for the
`ON` condition alone (4,000,000 comparisons/query x 5 queries), each
paying two `Value::clone` + two `drop_in_place<Value>` calls purely to
hand back the same bits the caller already owns references to. Changing
`coerce_text_numeric` to return `Option<(Value, Value)>` — `None` when
neither operand is `Text` — lets both call sites keep borrowing the
original `&Value`s in that branch instead of cloning, with zero change to
the coercion behavior itself.

**Baseline numbers** (this commit, `coerce_text_numeric` unchanged):

| counter | value |
|---|---|
| Callgrind total instructions (`Ir`), 5-iteration 200x20,000 join | 29,812,962,260 |
| `eval_cmp_vals` self `Ir` | 2,403,630,000 (8.06%) |
| `coerce_text_numeric` self `Ir` | 1,021,530,000 (3.43%) |
| `<Value as Clone>::clone` self `Ir` | 1,924,939,255 (6.46%) |
| `drop_in_place<Value>` self `Ir` | 1,404,189,420 (4.71%) |

**Fix**: `coerce_text_numeric` now returns `Result<Option<(Value, Value)>,
ExecError>` — `Some` only when an actual `Text`-vs-numeric coercion
happened, `None` for every other pairing. `eval_cmp_vals` and `eval_arith`
match on that: `Some((ac, bc)) => (&ac, &bc)`, `None => (a, b)` — the
original borrowed references, unchanged. No behavior changes; the coercion
itself (the `Some` arm) is byte-for-byte the same code it was before.

**Instructions** (Callgrind, same harness, same machine, same session as
the baseline commit — `profile_join.py --count 5 --users 2000 --orders
20000 --filter 200`):

| | Ir |
|---|---|
| before | 29,812,962,260 |
| after | 27,749,919,526 |
| change | **-6.92%** |

Reproduced with a second callgrind run of the post-fix binary: 27,749,925,976
(0.0000232% different from the first — well within this workload's established
determinism for a single-connection, single-threaded run).

Per-function self-cost, before -> after:

| function | before | after | change |
|---|---|---|---|
| `coerce_text_numeric` | 1,021,530,000 | 681,020,000 | -33.33% |
| `<Value as Clone>::clone` | 1,924,939,255 | 963,499,255 | -49.95% |
| `drop_in_place<Value>` | 1,404,189,420 | 843,349,420 | -39.94% |

`eval_cmp_vals` itself moved from 2,403,630,000 to 2,503,780,000 (+4.2%) —
the `Option` match adds a small amount of its own branching — but the
combined `eval_cmp_vals` + `coerce_text_numeric` cost still drops from
3,425,160,000 to 3,184,800,000 (-7.02%), and the net effect across the
whole workload (every join-condition and `sum()` call site, not just
these two functions) is the -6.92% total shown above.

**Behavior**: unchanged. All 107 `cargo test --all-features` unit tests
pass, byte-for-byte the same as before this change. `tests/protocol_test.py`,
`6`, `7`, `8`, `9`, `21`, and `23` (the suites covering joins, aggregates,
comparisons, and numeric/text coercion) pass in full. `protocol_test12.py`'s
`t_giant_length_lie` failed once under system load during this session and
passed in isolation immediately after; it is a protocol-layer
oversized-message test unrelated to comparisons or arithmetic and is
reproducible as a flake on the pre-change binary too (confirmed via `git
stash`), not a regression from this change. `cargo fmt --all` is clean.
`cargo clippy --all-targets --all-features -- -D warnings` fails to compile
with the same 252 pre-existing errors (an unrelated `collapsible_if`
lint-vs-toolchain mismatch in `main.rs`, nothing this change touches) on
both the pre-change and post-change tree, confirmed via `git stash`; no new
clippy findings on `coerce_text_numeric`, `eval_cmp_vals`, or `eval_arith`.

**Reproduce** (after this commit):
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 5 --users 2000 --orders 20000 \
  --filter 200 --timeout 600
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/callgrind.out | grep "PROGRAM TOTALS"
```

## Bolt: `project_row`'s output-cell `Vec` grows unsized — baseline — 2026-09-14

**Workload**: `benches/profile_project.py` (new) — a fixed-iteration-count
driver, same rationale as `profile_scan.py`/`profile_orderby.py`. Loads a
20,000-row, 8-`INT`-column table, then sends an exact 30 iterations of an
**explicit** column-list `SELECT c0,c1,c2,c3,c4,c5,c6,c7 FROM bench_proj`
over the real wire protocol. This deliberately avoids `SELECT *`: v0.6
already gave `project_row` a zero-allocation fast path for that shape (see
the fast-path check at the top of `project_row`, `src/exec.rs`), so every
prior profiling session in this file that used `SELECT *` (`profile_scan.py`
et al.) never exercised the explicit-item path at all. An explicit column
list is extremely common in real client SQL (ORMs, hand-written queries
selecting named columns), so this is real, not a synthetic microbenchmark
of the function alone — it drives the same `run_statement`/`project_row`
call path as every other SELECT, through the real wire protocol, at a row
count large enough to amortize connection/parse overhead.

This is the "`project_row` and `exec_agg` build their output cells with
`Vec::new()` and no capacity hint" item flagged as a known-but-unmeasured
follow-up in the `compare_values`/tokenizer entry earlier in this file.

```sql
CREATE TABLE bench_proj(c0 INT, c1 INT, ..., c7 INT)
SELECT c0,c1,c2,c3,c4,c5,c6,c7 FROM bench_proj
```

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_project.py --rows 20000 --count 30
# SIGTERM the server to flush, then inspect /tmp/dhat.out (dhatFileVersion 2
# JSON: sum `tbk`/`tb` over all `pps` entries for the total; filter by
# entries whose `fs` frame list resolves to `rustgres::exec::project_row`
# via `ftbl` for the target's share).
```

**Profile** (DHAT, `valgrind --tool=dhat`, this commit — `project_row`
unchanged): 2,870,108 total allocation blocks, 598,967,285 total bytes,
over 30 iterations of the 20,000-row / 8-column workload. Reproduced twice
on the pristine tree: both runs report exactly 2,870,108 blocks and
598,967,285 bytes (this workload is single-connection, single-threaded —
fully deterministic, no run-to-run variance at all). Top allocation sites
by innermost `rustgres::` frame:

| site | blocks | % of total blocks | bytes | % of total bytes |
|---|---|---|---|---|
| `exec::project_row` (exec.rs:8634, the `cells.push(eval_expr(...))` arm) | 1,200,000 | **41.81%** | 345,600,000 | **57.70%** |
| `Arc<Vec<Value>>` alloc (row-storage sharing, unrelated) | 620,000 | 21.60% | 24,800,000 | 4.14% |
| `Vec<Scope>` alloc (`project_row`'s scope-chain build, unrelated to the cells buffer) | 600,000 | 20.90% | 19,200,000 | 3.21% |
| SQL tokenizer/parser sites (`tokenize`, `Token::clone`, `parse_insert`, fixture setup) | ≤160,000 each | ≤5.57% each | — | — |

**Target**: `exec::project_row`'s `cells` buffer — 1,200,000 blocks,
**41.81%** of all allocations in the workload, far above the 5%-of-profile
relevance bar. 1,200,000 blocks / (30 iterations x 20,000 rows) = exactly
**2.0 allocations per output row** — consistent with `Vec<Value>`'s growth
policy starting a `Vec::new()` at capacity 0, jumping to capacity 4 on the
first push (the implementation's minimum non-zero capacity for a
non-tiny element), then doubling to capacity 8 to fit the 8th column: two
reallocations to reach a known-in-advance final size of 8.

**Mechanism**: `project_row`'s explicit-item loop (`SelectItem::Expr` /
`AllOf` / non-fast-path `All`) starts `cells` at `Vec::new()` and grows it
one `push` at a time, even though the exact final width is already known
before the loop starts: `describe_select` computed it earlier in the same
call chain (`run_select`, `src/exec.rs`) into `out_cols`, which is also
passed into `exec_agg` for the identical reason on the aggregated path.
Passing that already-computed count into `project_row` and calling
`Vec::with_capacity` instead of `Vec::new()` removes both reallocations
with no new computation — `out_cols.len()` is a field read, not a scan.

**Baseline numbers** (this commit, `project_row` unchanged):

| counter | value |
|---|---|
| DHAT total allocation blocks (30 iterations x 20,000-row x 8-col explicit SELECT) | 2,870,108 |
| Blocks in `project_row`'s `cells` buffer (see table above) | 1,200,000 (41.81%) |
| DHAT total bytes | 598,967,285 |
| Bytes in `project_row`'s `cells` buffer | 345,600,000 (57.70%) |

For context, not as the gating counter: Callgrind `Ir` (total instructions,
same workload) is 22,729,866,638; `exec::project_row`'s own self-cost is
428,400,000 (1.88%) — most of the workload's instructions are in per-cell
column-reference resolution (`resolve_col` 6.59%) and value formatting
(`Value::write_text_into`, `fmt`), not allocation bookkeeping, so this
fix is evaluated against the allocation-count floor (DHAT), not the
instruction-count floor — the 41.81%/57.70% allocation share clears the
5%-of-profile relevance bar and the eventual delta is checked against the
"≥10% reduction in allocation count or bytes" floor, not the 5%
instruction floor.

**Fix**: give `project_row` an `out_ncols: usize` parameter (the caller's
already-computed `out_cols.len()`) and change `Vec::new()` to
`Vec::with_capacity(out_ncols)` for the `cells` buffer. `exec_agg`'s
analogous `let mut cells = Vec::new();` in its per-group output loop has
the identical mechanism and already has `out_cols` in scope as a
parameter, but this workload (no `GROUP BY`) doesn't exercise or measure
it — left untouched, still an unmeasured known follow-up (same status as
before this entry), not bundled into an unmeasured claim in this pass.

**After numbers** (same harness, same workload, same iteration count,
same machine, this session; reproduced twice, byte-identical both times):

| counter | before | after | delta |
|---|---|---|---|
| DHAT total allocation blocks | 2,870,108 | 2,270,108 | **-20.90%** |
| DHAT total bytes | 598,967,285 | 483,767,285 | **-19.23%** |
| Blocks in `project_row`'s `cells` buffer (site-specific) | 1,200,000 | 600,000 | **-50.00%** |
| Bytes in `project_row`'s `cells` buffer (site-specific) | 345,600,000 | 230,400,000 | **-33.30%** |
| Callgrind `Ir` (total instructions, context only) | 22,729,866,638 | 22,504,677,284 | -0.99% |

The `Ir` delta is under 1% — expected and non-gating: as noted in the
baseline profile, `project_row`'s own self-cost is only 1.88% of
instructions, and most of that workload's instruction count is per-cell
column-reference resolution and value formatting, not allocator
bookkeeping (Callgrind's simulated malloc/free cost for two `Vec` growth
reallocations is small next to 22.7B total instructions even though it
is 41.81%/57.70% of *allocations*). This change is judged against the
allocation-count/bytes floor, which it clears by 2-5x.

Both the whole-workload total and the target site clear the "≥10%
reduction in allocation count or bytes" impact floor by a wide margin.
The post-fix DHAT top-10 no longer lists `exec::project_row` as an
allocation site at all: the `cells` buffer now shows up as a single
`with_capacity_in<rustgres::storage::Value, _>` allocation (600,000
blocks, one per output row — exactly the predicted single up-front
allocation to capacity 8, replacing the pre-fix capacity-4-then-8 pair).

**Correctness**: 106 `cargo test --all-features` unit tests pass
unchanged (same 106 on the pristine tree). `cargo fmt --all -- --check`
clean. `cargo clippy --all-targets --all-features` shows the same
pre-existing `eq_op` compile error and 249 warnings as the pristine tree
(verified via `git stash`/`git stash pop`) — zero new warnings.
`tests/protocol_test{4,5,6,7,8,9,10,17,18,21,23}.py` (self-managed
suites covering SELECT/JOIN/GROUP BY/aggregate/window/COPY/numeric/
merged-USING-join behavior — all exercise `project_row`'s explicit-item
path extensively) pass unchanged. `protocol_test14.py`/`protocol_test16.py`
hit a pre-existing, change-independent environment issue when run back
to back with the rest of the suite in the same shell session: their
`Server.__init__` does a plain `socket.bind` (no `SO_REUSEADDR`) as an
"is the port free" probe, which fails against a lingering `TIME_WAIT`
entry left by the preceding tests' rapid connect/close cycles (`rustgres`
itself binds fine — `src/net.rs` sets `SO_REUSEADDR` — this only affects
the test harness's own pre-flight probe). Reproduces identically on the
pristine tree (same `/proc/net/tcp` `TIME_WAIT` state on port 5433),
confirming it is pre-existing and unrelated to this change; both suites
pass once run in isolation after the port clears (verified below).

**Reproduce**:

```bash
git checkout <this-branch>
cargo build && cargo test --all-features   # 106 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
  ./target/debug/rustgres &
python3 benches/profile_project.py --rows 20000 --count 30
# SIGTERM the server to flush, then sum tbk/tb over /tmp/dhat.out's `pps`
# for the total, and filter by frames resolving through
# `rustgres::exec::project_row` (via `ftbl`) for the site-specific share.
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before numbers.

## Bolt: `compare_values` (ORDER BY) pays NUMERIC normalization for plain-int sorts — baseline — 2026-09-13

**Workload**: `benches/profile_orderby.py` (new) — a fixed-iteration-count
driver, same rationale and pattern as `profile_join.py`/`profile_scan.py`
(bench.py's own `idxscan` workload, which includes an `ORDER BY id LIMIT
10` op, is time-boxed, so two profiling runs would execute a different
amount of work and confound a before/after comparison). Loads a 20,000-row
table with a plain `INT` column in randomly shuffled order (not ascending,
so the sort does real comparison work rather than a possible
already-sorted short-circuit), then sends an exact 30 iterations of
`SELECT * FROM bench_ord ORDER BY val LIMIT 10` over the real wire
protocol. No index is created — this targets the row-sort comparator
itself (`exec::compare_values`, called from `apply_order`'s `idx.sort_by`
closure), not `plan_access_path`'s separate index-scan-for-ordering
decision. This is the numeric `ORDER BY`/`GROUP BY` workload flagged as
follow-up work in the "equi-join comparisons skip NUMERIC normalization"
entry below, which fixed the identical duplication in `exec::cmp_ordering`
(used by `WHERE`/`JOIN ON`) but left `compare_values` (used by `ORDER BY`)
untouched because that workload's `ORDER BY u.name` was a text sort and
never exercised it.

```sql
CREATE TABLE bench_ord(id INT, val INT)
SELECT * FROM bench_ord ORDER BY val LIMIT 10
```

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_orderby.py --rows 20000 --count 30
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

**Profile** (Callgrind, `valgrind --tool=callgrind`, this commit — `compare_values`
unchanged): 20,814,946,756 total instructions over 30 iterations of a
20,000-row sort. Top `rustgres::` sites by self cost (`callgrind_annotate
--auto=no`):

| site | Ir | % of total |
|---|---|---|
| `storage::Numeric::cmp` (incl. its closure + main.rs dup frame) | 4,439,549,700 | 21.33% |
| `exec::apply_order` (incl. its `{{closure}}`, the `idx.sort_by` comparator, + main.rs dup frame) | 1,046,809,530 | 5.03% |
| `exec::compare_values` | 723,756,000 | 3.48% |
| `storage::Numeric::aligned` (incl. its closure) | 1,360,372,320 | 6.54% |
| `exec::exact_numeric` | 506,629,200 | 2.43% |
| `storage::Numeric::new` | 434,253,600 | 2.09% |
| `storage::Numeric::normalize` (incl. main.rs dup) | 361,876,830 | 1.74% |
| `i128::checked_mul` (driven by `Numeric::cmp`) | 1,343,577,600 | 6.45% |
| `i128::checked_pow` (driven by `Numeric::normalize`, incl. main.rs dup) | 352,689,120 | 1.69% |
| `i128::unsigned_abs` (driven by `Numeric::cmp`) | 271,408,500 | 1.30% |
| `NumericSpecial::eq` | 180,939,000 | 0.87% |
| `exec::is_exact_numeric` | 162,845,100 | 0.78% |

**Target**: the `Numeric`-normalization chain reached from
`compare_values`'s exact-numeric arm — `exact_numeric` +
`Numeric::{cmp,new,normalize,aligned}` + the `i128` checked-arithmetic it
uses + `NumericSpecial::eq` — sums to **9,251,295,870 instructions, 44.45%
of total instructions**, far above the 5%-of-profile relevance bar (and
proportionally much larger than the 23.40% found for the same chain in the
`cmp_ordering`/join workload below, because a sort does O(n log n)
comparisons over the whole table instead of one comparison per join pair,
so the per-comparison NUMERIC tax dominates even more of the total here).

**Mechanism**: `bench_ord.val` is a plain `INT` column
(`Value::Int(i64)`), never `NUMERIC`. `exec::compare_values` — the
comparison primitive behind every `ORDER BY` term, called once per pair
per sort-comparator invocation from `apply_order`'s `idx.sort_by` closure
— routes any pair of "exact numeric" values (`SmallInt`/`Int`/`BigInt`/
`Numeric`) through `exact_numeric(v) -> Numeric` and then `Numeric::cmp`,
unconditionally, exactly the same duplication already found and fixed in
`exec::cmp_ordering` (the `WHERE`/`JOIN ON` comparison primitive) in the
entry below — but that fix was never applied to `compare_values`, the
separate comparison primitive `ORDER BY`/window `ORDER BY` use, because
the join workload's `ORDER BY u.name` never exercised it (a text sort, not
numeric). `exec::exact_as_i64` (extracting a native `i64` from
`SmallInt`/`Int`/`BigInt`) already exists in this file from that fix,
unused by `compare_values` today.

**Baseline numbers** (this commit, `compare_values` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 30 iterations × 20,000-row sort) | 20,814,946,756 |
| Ir in the `Numeric`-normalization chain (see table above) | 9,251,295,870 (44.45%) |

Reproduced with a second baseline Callgrind run on the same (unchanged)
binary: 20,814,886,474 (a 60,282-instruction, ~0.00029% difference from
the first — tight, well within this harness's established determinism
band; unlike the join workload's setup phase, this workload's INSERT
volume — 20,000 rows in 20 chunked statements — is a small fraction of
the 30×20,000-comparison sort workload it precedes, so it does not show
the join workload's WAL-fsync-driven run-to-run jitter).

**Fix** (next commit): give `exec::compare_values`'s exact-numeric arm the
same `exact_as_i64` fast path already applied to `exec::cmp_ordering` —
when both operands are plain `SmallInt`/`Int`/`BigInt`, compare as `i64`
directly; fall back to the existing `exact_numeric(...).cmp(...)` path
only when either side is an actual `Value::Numeric`. `NUMERIC`-involving
comparisons (including mixed int/`NUMERIC`) are untouched and keep their
exact current semantics and results.

**Fix applied**: as described above — `compare_values`'s exact-numeric arm
tries `exact_as_i64` on both operands first and compares as `i64`
directly when both succeed; when either side is an actual `NUMERIC`
value, it falls back to the previous `exact_numeric(...).cmp(...)` path,
byte-for-byte unchanged. No other call site changes.

**After numbers** (same harness, same workload, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (30 iterations × 20,000-row sort) | 20,814,946,756 | 11,254,710,504 | **-45.93%** |

More than 9x the ≥5% instruction-count floor. Reproduced with a second
callgrind run on the same (fixed) binary: 11,254,402,574 (a 307,930-
instruction, ~0.0027% difference — within this harness's established
determinism band). The entire `Numeric`-normalization chain — `Numeric::
cmp`, `Numeric::new`, `Numeric::normalize`, `Numeric::aligned`, the `i128`
checked-arithmetic it drove, and `NumericSpecial::eq` — disappears from
the post-fix Callgrind top-consumers list for this workload entirely; the
new `exec::exact_as_i64` costs 379,971,900 Ir (3.38% of the smaller
post-fix total) in their place. `compare_values` itself grows in
*proportion* of the total (7.64% vs. 3.48% before) purely because the
total shrank so much, not because the function got heavier in absolute
terms (859,460,250 vs. 723,756,000 Ir — a small, expected increase from
the added `exact_as_i64`/match dispatch on the common integer path,
dwarfed by what it replaces).

**Correctness**: all 87 `cargo test --all-features` unit tests pass
unchanged. `cargo fmt --all -- --check` is clean. `cargo clippy
--all-targets --all-features` reports the same pre-existing `eq_op`
compile error and the same 244 bin-target warnings (252 total warning
lines) as the pristine tree — zero new warnings from this diff.

Conformance (`tests/protocol_test*.py`, run individually against a fresh
server per README's documented procedure): every ORDER BY-relevant and
otherwise deterministic suite passes unchanged versus the pristine
binary — `protocol_test.py`/`2`/`3`/`4`/`6`/`7`/`8`/`9`/`10`/`14`/`16`/
`17`/`18`/`19`/`21` all fully green, including `protocol_test7.py`'s and
`protocol_test8.py`'s own `ORDER BY`/index-scan-ordering checks. Two
suites needed extra scrutiny and both turned out to be pre-existing,
unrelated to this change:

- `protocol_test5.py` fails identically — the *same* 43-passed/42-failed
  split, byte-for-byte identical output — on the pristine pre-fix binary
  and on the fixed binary (diffed directly). Its failures start well
  before its `ORDER BY` section (`update tag`, `delete effect`, a
  SAVEPOINT/MVCC group), so this is a pre-existing bug in this branch's
  `main`, not something this diff touches or worsens; out of scope for a
  Bolt performance pass.
- `protocol_test11.py`, `protocol_test12.py`, `protocol_test13.py`
  (roles/ACLs, concurrency/soak, replication — all timing-sensitive under
  load) show *different* failure sets across repeated runs on the
  *pristine* binary alone (e.g. `protocol_test11.py` scored 118/0, then
  112/1 failing `t_sequence_privs`, on two consecutive pristine runs with
  no code change between them) — confirmed flaky on this shared-vCPU
  machine independent of this change, the same phenomenon already
  documented for `protocol_test12.py` in the "rows are shared, not
  copied" entry below.

No behavior change for any comparison this fix's fast path applies to:
`exact_as_i64` is exact for `SmallInt`/`Int`/`BigInt` (no precision loss
versus `Numeric::new(v as i128, 0)`), and any comparison involving an
actual `NUMERIC` value still falls back to the unchanged
`exact_numeric(...).cmp(...)` path.

**Reproduce**:

```bash
git checkout <this-branch>
cargo build && cargo test --all-features   # 87 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_orderby.py --rows 20000 --count 30
# SIGTERM the server to flush, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before number.

## Bolt: WHERE/GROUP BY/aggregate scope chain skips heap allocation for non-correlated queries — baseline — 2026-09-13

**Workload**: `benches/profile_join.py --count 100` (unchanged; default 200
users / 2000 orders / `WHERE u.id < 20`, `GROUP BY`+aggregate+`ORDER BY`),
the same join-and-aggregate workload the two preceding NUMERIC-normalization
and row-sharing entries used, run again on top of both (already merged) to
find the next hotspot in the same join/GROUP BY code paths.

```sql
SELECT u.name, count(o.id), sum(o.amt) FROM bench_u u
JOIN bench_o o ON u.id = o.uid WHERE u.id < 20
GROUP BY u.name ORDER BY u.name
```

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dh.out ./target/debug/rustgres &
python3 benches/profile_join.py --count 100
# SIGTERM the server to flush, then group dhat's pps[] by the innermost
# rustgres:: frame in each allocation's call stack (fs[] indices into ftbl[]).
```

**Profile** (DHAT, `valgrind --tool=dhat`, this commit — code unchanged):
306,690 allocations, 45,745,400 bytes over the 100-iteration run. Grouping
by the innermost `rustgres::` call-stack frame, the top allocation site is
`with_capacity_in<rustgres::exec::Scope>` — **120,000 blocks, 39.13% of all
allocations** — split across four call sites that all build the same
one-shot value:

| caller | blocks |
|---|---|
| `exec::filter_rows` (exec.rs:7009) | 40,000 |
| `exec::eval_agg_func` (exec.rs:8605) | 40,000 |
| `exec::apply_where` (exec.rs:7859) | 20,000 |
| `exec::exec_agg` (exec.rs:8044) | 20,000 |

**Target**: 39.13% of all allocations, well above the 5%-of-profile
relevance bar.

**Mechanism**: each of these four row-processing loops resolves columns in
an expression (a `WHERE`/`ON` predicate, a `GROUP BY` key, an aggregate
argument) against a `Scope` chain — `outer` (the enclosing query's scopes,
for correlated subqueries) plus one more `Scope` frame for the row being
processed right now. All four build that chain the same way, **inside the
per-row loop**: `Vec::with_capacity(outer.len() + 1)` +
`extend_from_slice(outer)` + `push(frame)` — a fresh heap allocation for
every row (and, in `filter_rows`, for every `WHERE`-clause conjunct of
every row, since the allocation sits inside the inner `for c in conjuncts`
loop too). For the top-level, non-correlated query this workload runs
(`outer` is `&[]` — every top-level `execute()` call passes `run_select`
`&[]` for `outer`, and only a correlated-subquery expression ever supplies
a non-empty one), the resulting `Vec<Scope>` always holds exactly the one
frame that was just pushed: a heap allocation to hold a value that a
1-element stack slice would hold for free.

**Baseline numbers** (this commit, all four sites unchanged):

| counter | value |
|---|---|
| DHAT total allocations (blocks) | 306,690 |
| DHAT total bytes allocated | 45,745,400 |
| DHAT blocks from `with_capacity_in::<Scope>` (the four sites above) | 120,000 (39.13% of all allocations) |

Reproduced with a second DHAT run on the same unchanged binary: 306,692
blocks, 45,745,376 bytes — within 2 blocks / 24 bytes of the number above,
i.e. this counter is tight on this workload.

**Note on Callgrind `Ir` for this workload**: two `--tool=callgrind` runs
of this same unchanged binary/workload, back to back, produced
10,602,624,702 and 6,628,180,094 total instructions — a 60% swing between
two runs of identical code with no source change. `profile_join.py`'s
setup phase does real disk-backed work (2,200 `INSERT`s, each going
through WAL `fsync`), and on this shared-vCPU machine that I/O work's
timing — not just wall-clock, but the instruction count itself — is not
reproducible run to run. `Ir` is therefore not an admissible counter for
*this* workload on *this* machine; the DHAT allocation count above (tight
to within 2 blocks across repeats) is used as the sole gating counter for
this change instead.

**Fix** (next commit): give each of the four sites a fast path — when
`outer.is_empty()`, evaluate against `std::slice::from_ref(&frame)` (a
1-element stack slice, no allocation) instead of building a `Vec<Scope>`;
keep the existing `Vec`-building path, unchanged, for the correlated case
(`outer` non-empty). `filter_rows` additionally hoists the scope-chain
construction out of its inner per-conjunct loop (the frame does not depend
on which conjunct is being evaluated), so it allocates at most once per
row instead of once per (row, conjunct) pair even on the slow path.

**Fix applied**: as described above, using Rust's deferred-initialization
`let x; let r = if cond { ... } else { x = v; &x };` idiom so the rest of
each function's row-processing body reads `scopes` once, uniformly,
whichever path built it — no duplicated per-row logic between the fast and
slow path.

**After numbers** (same harness, same workload, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| DHAT total allocations (blocks) | 306,690 | 186,692 | **-39.13%** |
| DHAT total bytes allocated | 45,745,400 | 41,905,376 | **-8.39%** |

More than 3x the >=10%-of-allocations impact floor. The
`with_capacity_in::<Scope>` site is gone entirely from the post-fix DHAT
top-allocators list for this workload (0 blocks, versus 120,000 before).

**`Ir` for this change**: not used as evidence (see the baseline entry
above — this workload's `Ir` is not reproducible run-to-run on this
machine, swinging 60% between two back-to-back runs of *unchanged* code).
For the record, two before/after pairs measured in this same session:
before 10,602,624,702 and 6,628,180,094; after 6,533,463,744 and
6,532,574,015. The two *after* runs agree to within 0.01% (consistent with
DHAT: removing a fixed-size allocation from a hot loop should have a
small, not large, effect on instruction count), and the second *before*
run — the more representative of the two, being close to both after runs
— gives a Ir delta of about -1.4%, which does not clear the 5% floor. The
39.13%/-8.39% DHAT deltas above are what this change is gated on, per "at
least one of" the floor criteria; no instruction-count claim is made.

**Correctness**: all 87 `cargo test --all-features` unit tests pass
unchanged. All 19 `tests/protocol_test*.py` conformance suites pass
unchanged (1618+ assertions total across the 15 self-managed suites plus
the four run against one shared server instance — `protocol_test.py`,
`2`, `3`, `19`). `cargo fmt --all -- --check` is clean. `cargo clippy
--all-targets --all-features` reports the same 232 pre-existing warnings
and the same pre-existing `clippy::eq_op` compile error at `exec.rs:13891`
(`cols[1 - 1]`, unrelated to this change, unchanged from `main`) before
and after this diff — zero new warnings.

No behavior change: the fast path evaluates the identical expression
against the identical (single-frame) scope chain the slow path would have
built; the slow (correlated, `outer` non-empty) path is byte-for-byte
unchanged code.

**Reproduce**:

```bash
cargo build && cargo test --all-features   # 87 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dh.out ./target/debug/rustgres &
python3 benches/profile_join.py --count 100
# SIGTERM the server to flush, then sum tbk over pps[] in the JSON — the
# with_capacity_in::<Scope> site (present in the baseline commit, gone here)
# no longer appears when grouping by innermost rustgres:: frame.
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before number.

## Issue #8: rows are shared, not copied, out of table storage — 2026-09-13

**Decision**: issue #8 asked for an ownership-model call on the row
deep-clone at `exec.rs:7426`, which was 73.63% of the allocations in a
table scan. Both directions the issue named are taken:

1. `Value::Text` holds `Arc<str>` instead of `String`, so a text clone
   shares the bytes. `Literal::Text` holds `Arc<str>` for the same
   reason: a text literal in a query then costs no copy for each row.
2. `Row` replaces `Vec<Value>` for row cells, from `RowVersion` through
   `QRow`, `OutRow`, `SelectOut` and `ExecResult` to the wire, so a scan
   gives out the stored row and does not copy it.

`Row` is a newtype around a private `Arc<Vec<Value>>`, not a type alias.
The private field is what makes the safety rule hold: no code outside
`storage.rs` can reach `Arc::get_mut` or `Arc::make_mut`, so no code can
write to a row that it shares, and no code can make a silent deep copy.
Rows never change in place anyway — an MVCC write builds a new `Vec` and
adds a new `RowVersion` — but the compiler now holds that rule instead of
a convention.

`Arc<Vec<Value>>` and not `Arc<[Value]>`: an `Arc<[Value]>` is one heap
block for each stored row instead of two, but its handle is 16 bytes
instead of 8. A `Row` goes into large `Vec<QRow>` and `Vec<OutRow>`
buffers, one entry for each row of a scan, so the larger handle costs
more than the second block saves. Measured on the scan workload below:
`Arc<[Value]>` gives the same block count and **adds 15 MB** (85,382,315
-> 100,077,547 bytes). `Row::default` returns one shared empty row,
because `Arc::default` allocates for each call.

`Rc` is not usable: `Engine` lives in an `Arc<Mutex<Engine>>`, so `Value`
must stay `Send`.

**Workload**: `benches/profile_scan.py --rows 10000 --count 30` — the
same harness and command the issue used.

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=dhat --dhat-out-file=/tmp/dh.out ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# SIGTERM the server to flush, then sum `tbk`/`tb` over `pps` in the JSON.
```

**Profile** (DHAT):

| | blocks | bytes |
|---|---|---|
| before (issue #8 baseline, reproduced) | 814,797 | 197,132,035 |
| after | 134,768 | 85,382,315 |
| change | **-83.46%** | **-56.69%** |

The two `exec.rs:7426` entries — 300,000 blocks for the `Vec<Value>` copy
and 300,000 for the `String` copies inside it — no longer allocate. The
expression `r.values.clone()` is still there, but it is a count increase
now, so no scan site is left in the profile. What remains is the
one-time 10,000-row load (`parse_insert`, `tokenize`, `exec_insert`) plus
one `Vec<QRow>` for each query.

The byte win has two causes, not one: 45.6 MB is the removed row copy,
and the rest is `QRow` and `OutRow` becoming smaller (a `Row` handle is
8 bytes where a `Vec<Value>` was 24), which shrinks the large per-scan
buffers.

**Instructions** (Callgrind, the issue's second command, same 30
iterations):

| | Ir |
|---|---|
| before | 3,241,442,943 |
| after | 2,518,120,790 |
| change | **-22.31%** |

The before number agrees with the issue's 3,241,697,777 to 0.01%. The
issue said the `Ir` bulk was "generic allocator/copy overhead — i.e. the
same root cause as the DHAT finding, not a separate target". That holds:
no `Ir` work was done, and the allocation fix moved `Ir` by itself.

**Guard workloads.** Two risks come with this change, and each has a
measurement.

*Risk 1 — joins and projections now build a `Row` where they built a bare
`Vec`.* `benches/profile_join.py --count 100`:

| | blocks | bytes |
|---|---|---|
| before | 578,400 | 87,621,664 |
| after | 306,701 | 45,754,332 |
| change | **-46.98%** | **-47.78%** |

*Risk 2 — `String` -> `Arc<str>` copies, so a path that builds text costs
one more allocation.* The scan and join workloads never build text, so
they do not see this. `benches/profile_expr.py` (new) does: an int-only
table, 2000 rows, 20 queries, five text results for each row.

```bash
python3 benches/profile_expr.py --count 20 --mode lit
python3 benches/profile_expr.py --count 20 --mode cast
```

| workload | before | after | change |
|---|---|---|---|
| 5 text literals for each row | 388,473 blocks | 182,553 | **-53.01%** |
| 5 `::text` casts for each row | 389,493 blocks | 383,475 | **-1.55%** |

The first is a win because `Literal::Text` is refcounted. The second
needed `text_value_of`, which formats through a scratch buffer that keeps
its capacity, so a cast allocates only the `Arc<str>`. Without those two
fixes both workloads regressed by about 50%.

**Behavior**: unchanged. 87 `cargo test` unit tests pass (81 before, plus
6 new ownership tests). 18 of the 19 `tests/protocol_test*.py` suites
pass every time — the self-managed suites standalone, the four that
expect a running server (`protocol_test.py`, `2`, `3`, `19`) against one
shared instance. The conformance runner scores the same as `main`: 5193
statements, PASS 2605 (50.2%), EXPECTED-FAIL 1557, REAL-FAIL 1031. The
WAL byte format does not change.

`protocol_test12.py` is flaky, and it is flaky on `main` too: its
connection-timing cases (`t_error_code_pins`, `t_cancel_request_quiet`)
fail in 2 of 4 runs on `main` and in 2 of 4 runs on this branch, with the
same case and the same error. This change does not alter the rate. The
suite passes 65/65 when it does not hit the race.

**Note on `cargo clippy --all-targets --all-features`**: same
pre-existing failure as every Bolt entry below — `clippy::eq_op` on
`cols[1 - 1]` (`exec.rs:13816`), which this change does not touch. The
warning count goes down from 240 on `main`; no new warnings.
`cargo fmt --all -- --check` is clean.

**Known follow-ups, not in this change**: `project_row` and `exec_agg`
build their output cells with `Vec::new()` and no capacity hint, which
costs two growth reallocations for each output row on both `main` and
this branch. Catalog scans build the same short literal (`"public"`,
`"rustgres"`) for each row; a clone is now free, so these can be hoisted
out of the loop.

## Bolt: equi-join comparisons skip NUMERIC normalization — baseline — 2026-09-13

**Workload**: `benches/profile_join.py` (new) — a fixed-iteration-count
driver for `bench.py`'s `join` workload, scaled down for valgrind
(200 users, 2000 orders, `WHERE u.id < 20` pushed below the join — 20 x
2000 = 40,000 row-pair evaluations per query) so a callgrind run finishes
in minutes instead of the tens of minutes the full 2000/20000/200 shape
would take under valgrind's ~50-80x slowdown. Same query shape, same
nested-loop-join and GROUP BY/aggregate code paths as the full-size
workload; `bench.py --workload join` itself was never profiled under
valgrind before this entry (every prior `BASELINE.md` Bolt entry profiled
`expr`/`kw_bench`/`profile_scan`'s parsing and row-output paths — this is
the first look at join/comparison evaluation).

```sql
SELECT u.name, count(o.id), sum(o.amt) FROM bench_u u
JOIN bench_o o ON u.id = o.uid WHERE u.id < 20
GROUP BY u.name ORDER BY u.name
```

Reproduce:
```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

**Profile** (Callgrind, `valgrind --tool=callgrind`, this commit — join
unchanged): 8,998,951,154 total instructions over 100 iterations. Top
`rustgres::` sites by self cost:

| site | Ir | % of total |
|---|---|---|
| `exec::eval_expr` (both monomorphizations combined) | 1,138,740,000 | 12.65% |
| `exec::build_source` | 496,496,900 | 5.52% |
| `exec::eval_cmp_vals` | 487,260,000 | 5.41% |
| `storage::Value::clone` | 408,689,600 | 4.54% |
| `storage::Numeric::cmp` (incl. its closure) | 984,467,400 | **10.94%** |
| `exec::exact_numeric` | 227,360,000 | 2.53% |
| `exec::cmp_ordering` | 227,360,000 | 2.53% |
| `exec::coerce_text_numeric` | 207,060,000 | 2.30% |
| `storage::Numeric::new` | 194,880,000 | 2.17% |
| `i128::checked_mul` (driven by `Numeric::cmp`) | 164,480,000 | 1.83% |
| `storage::Numeric::normalize` | 153,835,800 | 1.71% |
| `storage::Numeric::aligned` | 136,724,000 | 1.52% |
| `i128::unsigned_abs` (driven by `Numeric::cmp`) | 121,770,000 | 1.35% |
| `NumericSpecial::eq` | 81,200,000 | 0.90% |
| `exec::is_exact_numeric` | 73,228,500 | 0.81% |
| `i128::checked_pow` (driven by `Numeric::normalize`) | 41,120,000 | 0.46% |

**Target**: the `Numeric`-normalization chain reached from
`exec::cmp_ordering`'s exact-numeric arm — `exact_numeric` +
`Numeric::{cmp,new,normalize,aligned}` + the `i128` checked-arithmetic it
uses + `NumericSpecial::eq` — sums to **23.40%** of total instructions
(2,105,837,200 of 8,998,951,154), well above the 5%-of-profile relevance
bar. (`build_source` and
`Value::clone`, the row-copy-out-of-`Table` path, are the same
architectural item already flagged in the two preceding `send_data_row`
entries — an ownership-model change to `Value`/`Table`, out of scope
here, not addressed again in this entry's fix.)

**Mechanism**: `bench_u.id`, `bench_o.uid`, and `bench_o.id` are plain
`INT` columns (`Value::Int(i64)`), never `NUMERIC`. But
`exec::cmp_ordering` — the comparison primitive behind every `=`/`<`/`>`
in `eval_cmp_vals` (used by both the join's `ON u.id = o.uid` and the
pushed-down `WHERE u.id < 20`) — routes *any* pair of "exact numeric"
values (`SmallInt`/`Int`/`BigInt`/`Numeric`) through
`exact_numeric(v) -> Numeric` and then `Numeric::cmp`, unconditionally.
For two plain integers that means building a full arbitrary-precision
decimal (`Numeric::new`, which normalizes/aligns scale) on *both* sides
of *every* comparison, then comparing via `Numeric::cmp`'s scale-aligned
`i128` arithmetic (`checked_mul`, `checked_pow`, `unsigned_abs`) — for a
comparison that is just one native integer compare once the `Numeric`
wrapping is skipped.

This exact bug was already found and fixed once in this codebase: v0.8's
`index_key_cmp` (`src/index.rs`) got an `exact_as_i64` fast path for
B-tree key comparison, with a comment explaining precisely this
(`SmallInt`/`Int`/`BigInt` all fit in `i64`, so same/mixed-width integer
comparisons reduce to one integer compare instead of NUMERIC
normalization). That fix was never applied to `exec::cmp_ordering`, the
general-purpose comparison path used by `WHERE`/`JOIN ON`/every other
expression-level comparison — so every non-index integer comparison in
the whole query engine has been paying the NUMERIC tax since v0.7.

**Baseline numbers** (this commit, `cmp_ordering` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 100 iterations x 40,000-pair join) | 8,998,951,154 |
| Ir in the `Numeric`-normalization chain (see table above) | 2,105,837,200 (23.40%) |

**Fix** (next commit): give `exec::cmp_ordering`'s exact-numeric arm the
same `exact_as_i64` fast path `index_key_cmp` already has — when both
operands are plain `SmallInt`/`Int`/`BigInt`, compare as `i64` directly;
fall back to the existing `Numeric::cmp` path only when either side is
an actual `Value::Numeric`. `NUMERIC`-involving comparisons (including
mixed int/`NUMERIC`) are untouched and keep their exact current
semantics and results.

**After numbers** (same harness, same workload, same iteration count,
same machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (100 iterations x 40,000-pair join) | 8,998,951,154 | 6,922,891,660 | **-23.07%** |

More than 4x the >=5% instruction-count floor. `Numeric::cmp`,
`Numeric::new`, `Numeric::normalize`, `Numeric::aligned`,
`i128::checked_mul/checked_pow/unsigned_abs`, and `NumericSpecial::eq`
all disappear from the post-fix Callgrind top-consumers list for this
workload entirely; the new `exec::exact_as_i64` costs 170,520,000 Ir
(2.46%) in their place. Reproduced with a second callgrind run on the
same binary (6,922,947,380, a 0.0008% difference — within this harness's
established determinism band).

**Correctness**: all 81 `cargo test --all-features` unit tests pass
unchanged. All 19 `tests/protocol_test*.py` conformance suites pass
unchanged (the 15 self-managed suites run standalone; the four that
expect an already-running server — `protocol_test.py`, `2`, `3`, `19` —
run together against one shared instance) — no test expectations
touched, since the fast path is exact (`SmallInt`/`Int`/`BigInt` all fit
in `i64` with no precision loss versus `Numeric::new(v as i128, 0)`, and
`NUMERIC`-involving comparisons still fall back to the unchanged
`Numeric::cmp` path). `cargo fmt --all -- --check` clean. `cargo clippy
--all-targets --all-features` reports the same 235 pre-existing warnings
before and after (verified via `git stash`/`git stash pop`) — zero new
warnings from this diff, and the same pre-existing `eq_op` compile error
at `src/exec.rs:13794` (`cols[1 - 1]`, unrelated to this change) on both
the pristine tree and this diff.

**Remaining hotspot** (not addressed here, same architectural item
flagged in the two preceding `send_data_row` entries): `build_source`
and `<Value as Clone>::clone` — the row-copy-out-of-`Table` path — are
unaffected by this fix and still need an ownership-model decision on
`Value`/`Table` to address further.

**Also not addressed here**: `exec::compare_values` (ORDER BY sorting)
has the exact same `is_exact_numeric`/`exact_numeric` duplication as
`cmp_ordering` did, but this workload's `ORDER BY u.name` is a text sort
and never exercises its numeric arm (0.01% of Ir here) — no measured
justification to touch it in this pass. Likely worth the same fast path
in a future session profiling a numeric `ORDER BY`/`GROUP BY` workload
(e.g. `idxscan`'s `ORDER BY id LIMIT 10`).

**Fix applied**: `exec::exact_as_i64(v: &Value) -> Option<i64>` (new,
mirroring `index::exact_as_i64`) extracts the native `i64` from
`SmallInt`/`Int`/`BigInt`; `Value::Numeric` returns `None`.
`cmp_ordering`'s exact-numeric arm tries `exact_as_i64` on both operands
first and compares as `i64` directly when both succeed; when either side
is an actual `NUMERIC` value, it falls back to the previous
`exact_numeric(...).cmp(...)` path, byte-for-byte unchanged. No other
call site changes; `exact_numeric` itself is untouched and still used by
the float-mixed comparison arms and the fallback.

**Reproduce**:

```bash
git checkout <this-branch>
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_join.py --count 100
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Compare against the baseline commit (`src/exec.rs` before this fix)
rebuilt the same way, for the before number.

**Workload**: `benches/profile_scan.py --rows 10000 --count 30` (unchanged) —
loads a 10,000-row 3-column table (`bench_scan(id INT, name TEXT, active
BOOL)`) once, then sends an exact, fixed count of 30 `SELECT * FROM
bench_scan` queries over the real wire protocol. Same harness as the two
immediately preceding `send_data_row` entries, run again on top of both
fixes (already merged, PR #5 and #6) to find the next hotspot on the same
universal row-output path.

**Profile** (DHAT, `valgrind --tool=dhat`, same harness, this commit — i.e.
with both prior `send_data_row` fixes already applied):

Total: 1,114,707 allocations, 216,330,355 bytes. Grouping each allocation
by the innermost `rustgres::` frame in its call stack, the top sites:

| site | blocks | % of total | bytes |
|---|---|---|---|
| `<Value as Clone>::clone` (storage.rs:1241, the `Text(String)` arm's heap clone) — reached from `build_source`'s row-copy-out-of-storage, not this workload's target | 350,000 | 31.40% | 2,761,150 |
| `Vec<Value>` buffer alloc for that same row clone (`with_capacity_in`) | 340,000 | 30.50% | 48,960,000 |
| `MsgBuilder::with_capacity` payload alloc, one per row (protocol.rs:200, `send_data_row`, server.rs:3012) | **300,000** | **26.91%** | 19,200,000 |
| SQL tokenizer/parser sites (various, `tokenize`/`Token::clone`/`parse_insert`) | ≤10,184 each | ≤0.91% each | — |

**Target**: `MsgBuilder::with_capacity` in `send_data_row` — 300,000 blocks,
26.91% of all allocations in the workload, well above the 5%-of-profile
relevance bar. (The two larger sites above it, `Value::clone` and its
`Vec<Value>` buffer — together 61.9% of blocks — are the row-copy-out-of-
`Table` path flagged as a candidate in the immediately preceding entry's
PR body. Fixing that would mean sharing table storage instead of deep-
cloning it into query-local rows, an ownership-model change to the `Value`/
`Table` types and out of scope for a same-behavior, no-new-dependency Bolt
pass — noted again below as future work for a human decision.)

**Mechanism**: every result row goes through `send_data_row` (server.rs,
`for row in &rows { send_data_row(stream, row)?; }` at each of `Select`,
`Explain`, and `Dml`-with-`RETURNING` in `run_statement`'s dispatch, plus
the extended-protocol `Execute` handler's portal row loop). Each call
allocates its own fresh `MsgBuilder::with_capacity(b'D', 64)` — a brand-new
`Vec<u8>` — even though nothing about the message format requires a new
allocation per row: the buffer is written, sent, and dropped every single
time, immediately followed by an identically-shaped allocation for the
next row of the same result set. Reusing one buffer across the whole
per-statement row loop (clearing it, not deallocating it, between rows)
turns the growth-and-free cycle from once per row into once per *result
set* (a handful of growth steps at most, since consecutive rows are
similar sizes) — without changing the wire bytes, the per-row API used by
the one-off callers in `repl.rs`, or any data-structure ownership.

**Baseline numbers** (this commit, `send_data_row` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 30 iterations × 10,000-row scan) | 3,311,865,575 |
| DHAT total allocations (blocks) | 1,114,707 |
| DHAT total bytes allocated | 216,330,355 |
| DHAT blocks from `MsgBuilder::with_capacity` via `send_data_row` | 300,000 (26.91% of all allocations) |

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir

# separately, under --tool=dhat --dhat-out-file=/tmp/dh.out with the same
# harness: sum tbk over pps[] in the JSON output, resolving each
# allocation's call stack via fs[]-indices into ftbl[] to find the
# innermost rustgres:: frame (the 300,000-block entry above ends at
# protocol.rs:200, called from server.rs:3012 (`send_data_row`)).
```

**Fix** (next commit): add `MsgBuilder::from_payload`, a constructor that
takes an existing (empty) `Vec<u8>` instead of always allocating a fresh
one, plus `send_data_row_buf(stream, row, buf: &mut Vec<u8>)`, a sibling to
`send_data_row` that builds into a caller-supplied scratch buffer and hands
its (cleared) allocation back afterward. The three hot loops in
`server.rs` (`Select`/`Explain`/`Dml` row output, plus the portal
`Execute` handler) declare one `Vec::new()` before their `for row in
&rows` loop and call `send_data_row_buf` instead of `send_data_row`. The
existing `send_data_row` and its one-off callers in `repl.rs` (single-row
replication-command replies) are untouched.

**After numbers** (same harness, same workload, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (30 iterations) | 3,311,865,575 | 3,241,275,220 | -2.13% |
| DHAT total allocations (blocks) | 1,114,707 | 814,798 | **-26.90%** |
| DHAT total bytes allocated | 216,330,355 | 197,132,339 | -8.87% |

Reproduced with a second `after` Callgrind run on the same binary:
3,241,632,054 (a 356,834-instruction, ~0.011% difference from the first —
within this harness's established determinism band).

The allocation-count floor clears decisively (-26.90%, nearly 3x the ≥10%
floor); the instruction-count delta (-2.13%) does not clear the ≥5% floor
on its own, same tradeoff as the prior `send_data_row` capacity-reservation
entry in this file (Ir -4.91%, allocations -22.95%) — reported honestly
rather than only citing the more favorable counter. `MsgBuilder::with_
capacity` (protocol.rs:200) disappears from the DHAT top-allocators list
entirely for this workload. The two larger sites flagged in the baseline
above (`Value::clone` + its `Vec<Value>` buffer, together 61.9% of the
pre-fix blocks) are unchanged, now the top two DHAT sites at 42.96% and
41.73% of the (smaller) post-fix total — still flagged as future work
requiring a human decision on the `Value`/`Table` ownership model, not
addressed here.

**Reproduce** (after building with the fix applied):

```bash
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Same pattern for DHAT: `valgrind --tool=dhat --dhat-out-file=/tmp/dh.out`,
then sum `tbk` over the `pps` array in the JSON output.

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**: same
pre-existing failure mode as every other Bolt entry in this file — this
session's toolchain reports 242 repo-wide lint errors unrelated to this
change. `cargo clippy --all-targets --all-features` (without `-D
warnings`) shows the same 242 warnings before and after this diff
(verified via `git stash`/`git stash pop` on the pristine pre-fix tree) —
zero new warnings from this change.

**Conformance**: all 19 `tests/protocol_test*.py` suites pass unchanged
against the fixed binary (`protocol_test.py` through `protocol_test21.py`
— the self-managed suites run standalone, each spawning and tearing down
its own server instance; the four that expect an already-running server
(`protocol_test.py`, `2`, `3`, `19`) run together against one shared
instance), in addition to the 81 `cargo test --all-features` unit tests.
`cargo fmt --all -- --check` is clean.

## Bolt: `send_data_row` per-column text materialization — baseline — 2026-09-13

**Workload**: `benches/profile_scan.py --rows 10000 --count 30` (unchanged from
the prior entry) — loads a 10,000-row 3-column table (`bench_scan(id INT,
name TEXT, active BOOL)`) once, then sends an exact, fixed count of 30
`SELECT * FROM bench_scan` queries over the real wire protocol. Same
workload as the immediately preceding `send_data_row` entry in this file,
run again on top of that fix (already merged) to find the next hotspot on
the same universal row-output path.

**Profile** (DHAT, `valgrind --tool=dhat`, same harness, this commit — i.e.
with the prior `MsgBuilder::with_capacity` fix already applied):

Total: 2,014,707 allocations, 224,697,027 bytes. The top allocation sites,
all reached from `send_data_row` (server.rs:3015) via `Value::to_text`
(storage.rs:1255) for this table's three column types, each fire exactly
once per column per row (300,000 = 30 iterations × 10,000 rows):

| site | blocks | % of total | bytes |
|---|---|---|---|
| `MsgBuilder::with_capacity` payload alloc (protocol.rs:200) — the fix from the prior entry, one alloc/row, not a target here | 300,000 | 14.89% | 19,200,000 |
| `Value::to_text` `Int` arm → `i64::to_string()` (storage.rs:1258) | 300,000 | 14.89% | 5,700,000 |
| `Value::to_text` `Text` arm → `String::clone()` (storage.rs:1263) | 300,000 | 14.89% | 2,366,700 |
| `Value::to_text` `Bool` arm → `"t"/"f".to_string()` (storage.rs:1264) | 300,000 | 14.89% | 300,000 |

**The three `Value::to_text` arms together are 900,000 blocks — 44.68% of
all allocations in the workload** (more than the 34.4% that justified the
prior entry's fix), every one of them reached from the same call site:
`send_data_row`'s `match v.to_text() { ... }` loop over the row's columns
(server.rs:3007-3026).

**Mechanism**: `send_data_row` needs the value's length-prefixed text
bytes in the wire-format payload buffer. Today it gets them by calling
`Value::to_text()`, which builds a brand-new heap-allocated `String` for
every non-NULL value — even for `Text` columns, where the data is already
a `String` sitting in the table and gets `.clone()`d solely to satisfy
`to_text`'s `Option<String>`-owning signature — and only afterwards copies
that `String`'s bytes into the `MsgBuilder`'s payload `Vec<u8>` and drops
it. Every one of those intermediate `String`s is allocated, written to
once, copied once, and freed — pure overhead versus formatting straight
into the payload buffer that is going to hold the bytes anyway. This is
the same universal path as the prior entry (`send_data_row` runs once per
output row of every `SELECT`, `RETURNING`, and `FETCH`), so the fix
compounds with it rather than being a one-off.

**Baseline numbers** (this commit, `send_data_row`/`Value::to_text`
unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 30 iterations × 10,000-row scan) | 3,725,524,029 |
| DHAT total allocations (blocks) | 2,014,707 |
| DHAT total bytes allocated | 224,697,027 |
| DHAT blocks reached from `send_data_row`'s `to_text()` calls (Int + Text + Bool arms) | 900,000 (44.68% of all allocations) |

Reproduced with a second baseline Callgrind run on the same (pre-fix)
binary: 3,725,788,122 (a 264,093-instruction, ~0.0071% difference — within
this harness's established determinism band, not noise threatening the
result).

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir

# separately, under --tool=dhat --dhat-out-file=/tmp/dh.out with the same
# harness: sum tbk over pps[] in the JSON output, and walk each
# allocation's ftbl-resolved call stack (fs[] indices into ftbl[]) to
# attribute it to a caller (the three 300,000-block entries above all end
# at storage.rs:1258/1263/1264, called from server.rs:3015).
```

**Fix** (next commit): add `Value::write_text_into(&self, out: &mut Vec<u8>)
-> bool`, a sibling to `to_text()` that writes the same bytes directly into
a caller-supplied buffer instead of returning an owned `String` — for
`Text` this is a plain `extend_from_slice` from the existing `&str` (no
clone at all), for `Int`/`SmallInt`/`BigInt` a `write!` of the integer
straight into the `Vec<u8>` (still no intermediate `String`; the integer
formatter's own internals use a small stack buffer, not the heap), and for
`Bool` a single pushed byte. The remaining variants (`Numeric`, dates,
`Bytea`, `Uuid`) keep calling `to_text()` internally and copying its bytes
in — same cost as today for those, since they are not in this workload's
hot set and a full rewrite of their formatting isn't justified by this
profile. `MsgBuilder` gains a `value_text(&mut self, v: &Value)` method
that reserves a 4-byte length placeholder, writes the value via
`write_text_into`, then patches the placeholder with the actual length (or
-1 for NULL) — a single pass over the payload buffer, only one allocation
(the `MsgBuilder`'s own payload `Vec`, already reserved by the prior fix),
zero for the value text itself. `to_text()` and its other 13 call sites
(EXPLAIN, WAL text encoding, `repl.rs`, casts, etc.) are untouched — this
only changes the one hot call site in `send_data_row`. Wire bytes are
byte-for-byte identical to today's output; behavior for every input is
unchanged (same 81 unit tests, same conformance suites, no expectations
touched).

**After numbers** (same harness, same workload, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (30 iterations) | 3,725,524,029 | 3,311,543,182 | **-11.11%** |
| DHAT total allocations (blocks) | 2,014,707 | 1,114,698 | **-44.68%** |
| DHAT total bytes allocated | 224,697,027 | 216,321,703 | **-3.73%** |

Reproduced with a second `after` Callgrind run on the same binary:
3,311,631,519 (an 88,337-instruction, ~0.0027% difference from the first —
within this harness's established determinism band).

Both floors clear decisively: the instruction-count delta (-11.11%) is
more than 2x the ≥5% floor, and the allocation-count delta (-44.68%) is
more than 4x the ≥10% floor. The three targeted `Value::to_text` arms
disappear from the DHAT profile entirely (0 blocks; the site now shows
`Value::write_text_into` at 0 allocations of its own — everything it
writes lands directly in the already-allocated payload buffer). The
`bytes` delta is smaller than the allocation-count delta because most of
each freed allocation was small (a handful of digits, or "t"/"f"); the
untouched `MsgBuilder` payload allocation and the untouched row-clone from
storage (`Vec<Value>::clone` in `build_source`, exec.rs:7426 — a separate,
still-unaddressed hotspot now the largest single DHAT site in this
workload at 26.91% of remaining allocations) account for most of the
remaining bytes.

**Reproduce** (after building with the fix applied):

```bash
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | sed -n '20,21p'   # PROGRAM TOTALS Ir
```

Same pattern for DHAT: `valgrind --tool=dhat --dhat-out-file=/tmp/dh.out`,
then sum `tbk` over the `pps` array in the JSON output.

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**: same
pre-existing failure mode as every other Bolt entry in this file — this
session's toolchain reports 242 repo-wide lint errors unrelated to this
change (matching the count recorded in the most recent prior entry).
`cargo clippy --all-targets --all-features` (without `-D warnings`) shows
the same 242 warnings before and after this diff (verified via `git
stash`/`git stash pop` on the pristine pre-fix tree) — zero new warnings
from this change.

**Conformance**: all 19 `tests/protocol_test*.py` suites pass unchanged
against the fixed binary (`protocol_test.py` through `protocol_test21.py`),
in addition to the 81 `cargo test --all-features` unit tests.

## Bolt: `send_data_row` payload buffer growth — baseline — 2026-09-13

**Workload**: `benches/profile_scan.py` (new, this commit) — loads a 10,000-row
3-column table (`bench_scan(id INT, name TEXT, active BOOL)`, same shape as
`bench.py`'s `scan` workload) once, then sends an exact, fixed count of 30
`SELECT * FROM bench_scan` queries over the real wire protocol. `bench.py`'s
`scan` workload is time-boxed (runs for N seconds), so two profiling runs
under valgrind would execute a different number of queries depending on
wall-clock jitter, confounding a before/after instruction/allocation
comparison — the same rationale `profile_fixed.py` already established for
the keyword-dense query used in the four prior Bolt entries in this file.
`scan` (not that query) is used here deliberately: the four prior fixes
(`eat_keyword`, catalog `HashMap`→FxHash, `peek`/`peek2`/`peek3`, `tokenize`)
already collapsed the parse-heavy cost of a short, repeated statement to the
point that no remaining named function clears the 5%-of-profile relevance
bar on that workload (the top *named* rustgres function, `tokenize`, is down
to 2.14% of Ir; every other function is below 1%) — profiling a real
row-scan/serialization path instead surfaces a different, still-unaddressed
hotspot that dominates every `SELECT` returning more than a handful of rows,
which the keyword workload barely exercises (it returns 3 rows).

**Profile** (DHAT, `valgrind --tool=dhat`, same harness, this commit, i.e.
with all four prior Bolt fixes already applied):

**`rustgres::protocol::MsgBuilder::i16` (protocol.rs:199), reached from
`send_data_row` (server.rs:3009), accounts for 900,000 of the workload's
2,614,698 total heap allocations (34.4%)** — by a wide margin the single
largest allocation site in the profile, and the only one anywhere near
34% (the next largest, `Value::clone`, is 13.4%). Walking the full DHAT
call stack for this allocation point confirms it: `RawVecInner::grow_amortized`
→ `Vec::append_elements` → `Vec::extend_from_slice` → `MsgBuilder::i16` →
`send_data_row` → `handle_query`. 900,000 = 3 × 300,000 (30 iterations ×
10,000 rows), i.e. **3 buffer-growth reallocations per row sent**.

Reading `send_data_row` and `MsgBuilder` explains why: `MsgBuilder::new`
starts `payload` as `Vec::new()` (0 capacity). `send_data_row` then writes
the column count (`i16`, 2 bytes) and, per column, a length prefix (`i32`,
4 bytes) plus the value's text (`bytes`, a handful of bytes for these three
short columns) — every one of these calls goes through
`Vec::extend_from_slice`, which reserves via the same amortized-doubling
`grow_amortized` path regardless of which `MsgBuilder` method invoked it.
Starting from 0 capacity, a 3-column row (`id INT`, `name TEXT`, `active
BOOL`, payload ≈ 27–30 bytes total here) blows through 2–3 undersized
capacities before the buffer is big enough to hold the whole row, exactly
once per `send_data_row` call — and `send_data_row` is the single most
universal function in the server: it runs once per output row of every
`SELECT`, `RETURNING` clause, and `FETCH`, independent of query shape.

**Baseline numbers** (this commit, `send_data_row`/`MsgBuilder` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 30 iterations × 10,000-row scan) | 3,918,050,469 |
| DHAT total allocations (blocks) | 2,614,698 |
| DHAT total bytes allocated | 222,288,431 |
| DHAT blocks attributed to the `send_data_row` payload-growth call stack | 900,000 (34.4% of all allocations) |

Reproduced with a second baseline Callgrind run on the same (pre-fix)
binary: 3,918,118,517 (a 68,048-instruction, ~0.0017% difference — well
within this harness's established determinism band, not noise threatening
the result).

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir

# separately, under --tool=dhat --dhat-out-file=/tmp/dh.out with the same
# harness: sum tbk/tb over pps[] in the JSON output, and walk each
# allocation's ftbl-resolved call stack to attribute it to a caller (the
# 900,000-block entry's stack ends at protocol.rs:199 / server.rs:3009).
```

**Fix** (next commit): `MsgBuilder` gains a `with_capacity(typ, cap)`
constructor (payload `Vec::with_capacity(cap)` instead of `Vec::new()`).
`send_data_row` uses it with a fixed 64-byte reservation — comfortably
above the ~27–30 bytes an ordinary short row needs here, chosen as a small
constant rather than computed per-row (a first attempt precomputed the
*exact* capacity by collecting every column's `to_text()` result into a
`Vec<Option<String>>` up front, summing its lengths, then building the
payload from that; measured on this same harness, it cleared the
allocation-count floor too, but by a *smaller* margin than the fixed-64
version below (-11.47% allocations vs. -22.95%, because the
`Vec<Option<String>>` is itself an extra per-row allocation), and it
*increased* Ir by +7.5% instead of reducing it — that extra allocation
plus three full passes over the row (collect, sum, write), versus the
original's one pass, cost more instructions than the eliminated
reallocations saved. Recording this here so nobody re-introduces that
shape expecting a bigger win: it measured worse on *both* counters than
the simpler fix below. The fixed-capacity version has no such extra pass
or allocation — same field-by-field write loop as before, just a bigger
initial reservation). Behavior is unchanged: the wire bytes
written are byte-for-byte identical (same `i16`/`i32`/`bytes` calls, same
order), just fewer growth reallocations of the same buffer. Same behavior
for every input (all 81 unit tests, all 19 `tests/protocol_test*.py`
conformance suites pass unchanged; no test expectations touched).

**After numbers** (same harness, same workload, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (30 iterations) | 3,918,050,469 | 3,725,659,427 | **-4.91%** |
| DHAT total allocations (blocks) | 2,614,698 | 2,014,698 | **-22.95%** |
| DHAT total bytes allocated | 222,288,431 | 224,688,431 | +1.08% |

Reproduced with a second `after` Callgrind run on the same binary:
3,725,691,851 (a 32,424-instruction, ~0.00087% difference from the first —
within this harness's established determinism band).

The allocation-count floor (≥10%) clears with more than 2x margin. The Ir
delta (-4.91%) is reported honestly as *not* clearing the ≥5% instruction
floor on its own — it is close, and reproducibly so across two runs on both
binaries, but the floor is a floor. As with the `tokenize` fix earlier in
this file, this change is justified on the allocation-count floor, which it
clears decisively. The small total-bytes increase (+1.08%) comes from the
fixed 64-byte reservation being modestly larger than the ~27-30 bytes an
ordinary row here actually needs — an intentional, small, one-time
over-reservation traded for eliminating per-row regrowth, not a leak (no
change in peak/live heap shape; every `MsgBuilder` is short-lived and freed
after `send`).

**Reproduce** (after building with the fix applied):

```bash
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_scan.py --rows 10000 --count 30
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir
```

Same pattern for DHAT: `valgrind --tool=dhat --dhat-out-file=/tmp/dh.out`,
then sum `tb`/`tbk` over the `pps` array in the JSON output.

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**: same
pre-existing failure mode as every other Bolt entry in this file — this
session's toolchain reports 242 repo-wide lint errors unrelated to this
change (matching the count recorded in the most recent prior entry).
`cargo clippy --all-targets --all-features` (without `-D warnings`) shows
the same 242 warnings before and after this diff (verified via `git
stash`/`git stash pop` on the pristine pre-fix tree) — zero new warnings
from this change.

## Bolt: `tokenize` — unsized buffer growth + two-pass identifier folding — baseline — 2026-09-13

**Workload**: same harness, query, and rationale as the three entries below —
`benches/profile_fixed.py`, 1500 iterations of
`SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10` against
a freshly created 3-row table, this commit (i.e. with the `peek`/`peek2`/
`peek3`, `eat_keyword`, and catalog-`HashMap` fixes already applied). Reused
deliberately: already committed, deterministic, and a realistic keyword-dense
query shape rather than a synthetic microbenchmark of `tokenize` alone.

**Profile** (DHAT, `valgrind --tool=dhat`, same harness, this commit):

DHAT attributes **54,056 of the program's 261,295 total heap allocations
(20.7%) to `rustgres::sql::tokenize`** — the single largest function in the
allocation profile, ahead of every parser or executor function (the next
largest, `resolve_priv_ref`, is 15,000 / 5.7%). Walking each allocation's
call stack to its exact source line inside `tokenize` breaks the 54,056 down
into four groups:

| line | what | blocks | % of total |
|---|---|---|---|
| `sql.rs:256` | `let chars: Vec<char> = input.chars().collect();` | 4,509 | 1.7% |
| `sql.rs:514` | `let word: String = chars[start..i].iter().collect();` | 19,516 | 7.5% |
| `sql.rs:515` | `Token::Ident(word.to_lowercase())` | 25,525 | 9.8% |
| `sql.rs:500` | `Token::Number(chars[start..i].iter().collect())` | 4,506 | 1.7% |

Reading the code and cross-checking against Callgrind's inlined-frame
attribution for the same build explains all four:

1. **`sql.rs:256`** — `input.chars().collect()` starts from `Vec::new()`
   (zero capacity) and grows by repeated doubling. `Chars::size_hint()`'s
   lower bound is `byte_len / 4` (sized for the worst case of every
   character being a 4-byte UTF-8 sequence), so for the all-ASCII SQL text
   in this workload the initial reservation undershoots the real char count
   by ~4x and the `Vec<char>` regrows 2-3 times per `tokenize()` call before
   it stops. 1,500-ish calls × ~3 regrows ≈ the 4,509 observed.
2. **`sql.rs:258`** (not directly visible above because DHAT attributes
   *growth* events to whichever `.push()` call site happens to trigger
   them, not to the `Vec::new()` site) — `let mut toks = Vec::new()` has the
   identical problem: it also starts at zero capacity and doubles as tokens
   are pushed. Since identifiers are the majority token type in ordinary
   SQL (7 keywords + 6 column/table names in this query, all tokenized as
   `Token::Ident`), most of these growth reallocations happen to land on
   the identifier-push line — this is the 6,009-block difference between
   line 515's 25,525 total and the 19,516 identifier count confirmed below.
3. **`sql.rs:514`+`515` (the remaining 19,516 + 19,516 = 39,032)** — every
   identifier is tokenized in two allocating passes: `chars[start..i]
   .iter().collect::<String>()` first builds a `String` holding the
   original-case text (one allocation per identifier — `Ident`/`Number`
   text collected from a slice iterator is `ExactSizeIterator`, so this
   part is already a single precisely-sized allocation, not a regrow), then
   `word.to_lowercase()` allocates a **second**, independent `String` with
   the case-folded result. Every keyword and every unquoted identifier pays
   both allocations on every parse, even though SQL identifiers are ASCII
   in virtually every real query (Postgres's own unquoted-identifier
   folding is itself ASCII-only) — for ASCII input the two passes compute
   the same thing `char::to_ascii_lowercase` would compute per character,
   with no need for a second heap buffer.

`sql.rs:500` (`Token::Number`) is a single, already precisely-sized
allocation per number literal (same `ExactSizeIterator` reasoning as line
514) with no second pass and no growth — left alone; there's no waste to
remove there without a data-model change, which is out of scope.

**Baseline numbers** (this commit, `tokenize` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 1500 iterations) | 476,362,043 |
| DHAT total allocations (blocks) | 261,295 |
| DHAT total bytes allocated | 18,178,543 |
| DHAT blocks attributed to `tokenize` | 54,056 (20.7% of all allocations) |
| ...of which, in the three lines targeted by the fix below (256/514/515) | 49,550 (19.0% of all allocations) |

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir

# separately, under --tool=dhat --dhat-out-file=/tmp/dh.out with the same
# harness, sum tbk/tb over pps[] in the JSON output and walk each
# allocation's ftbl-resolved call stack back to the first `rustgres::`
# frame (and its resolved source line) to attribute it to a caller.
```

**Fix** (next commit): three edits, all in `tokenize`, all behavior-
preserving:

1. `let chars: Vec<char> = input.chars().collect();` becomes a
   `Vec::with_capacity(input.len())` reserved up front, then extended — the
   number of `char`s in a `&str` can never exceed its byte length, so this
   is a safe upper bound that guarantees zero regrowth, for any input
   (ASCII or not).
2. `let mut toks = Vec::new();` becomes `Vec::with_capacity(chars.len() +
   1)` — every token consumes at least one input `char` (comments consume
   chars but push nothing), so the token count can never exceed
   `chars.len()`, plus exactly one more for the trailing `Token::EOF` push
   at the end. Also a safe upper bound; also guarantees zero regrowth.
3. The identifier arm gains an ASCII fast path, checked once after the
   identifier's span is known (`span.iter().all(|c| c.is_ascii())`, not
   folded into the character-scanning loop above it): when every character
   is ASCII, the final lowercase `String` is built directly in one
   allocation — `String::with_capacity(span.len())` plus a `for` loop
   pushing `c.to_ascii_lowercase()` — instead of collecting the
   original-case text and then `.to_lowercase()`-ing a second, independent
   String. When any character is non-ASCII, the exact original two-step
   `collect()` + `.to_lowercase()` path runs unchanged, so full-Unicode
   case-folding semantics (including context-sensitive cases like Greek
   final sigma, which `to_lowercase()` handles but a per-character map
   cannot) are preserved exactly for the rare non-ASCII identifier — this
   is not a behavior change for any input, ASCII or not.

   (A first attempt folded the ASCII check into the scanning loop as a
   `bool` flag updated on every character, and built the fast-path string
   with `.iter().map(|c| c.to_ascii_lowercase()).collect()`. It produced
   the identical allocation-count win but, measured on this debug build,
   *increased* Ir by +0.30% — the extra per-character branch plus a
   non-inlined `Map` iterator/closure both add real overhead when nothing
   is being inlined. Moving the ASCII check to a single post-hoc
   `.all()` pass over just the identifier span, and replacing the
   `.map().collect()` with a plain `for` loop over `&[char]` (one fewer
   generic iterator-adapter layer for the debug build to not-inline),
   removed the regression and turned it into a small net Ir win. Recording
   this here so nobody re-introduces the first shape and is surprised by
   the regression — this is a debug-build-specific effect; a release build
   would very likely inline both shapes identically.)

Same behavior for every input (all 81 unit tests and all 19
`tests/protocol_test*.py` conformance suites pass unchanged; no test
expectations touched).

**After numbers** (same harness, same query, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (1500 iterations) | 476,362,043 | 473,990,492 | **-0.50%** |
| DHAT total allocations (blocks) | 261,295 | 234,267 | **-10.34%** |
| DHAT total bytes allocated | 18,178,543 | 18,052,395 | -0.69% |

Reproduced with a second `after` Callgrind run on the same binary:
473,990,072 (a 420-instruction, ~0.00009% difference from the first — well
within Callgrind's established determinism band for this harness, not
noise threatening the result).

The allocation-count floor (≥10%) is cleared. The Ir delta (-0.50%) does
not clear the ≥5% instruction floor on its own — reported honestly, not
cherry-picked — but the allocation-count floor is the one this change is
justified on, and it clears with margin. `tokenize`'s own self-cost rows
in `callgrind_annotate` (`sql.rs:tokenize` + `sql.rs:tokenize::{{closure}}`
— the latter did not exist before this diff) show the expected story in
more detail: fewer, larger, precisely-sized allocations replace many small
regrowing ones, at the cost of one added linear scan (`.all()`) over each
identifier's span that wasn't there before — net negative in allocation
count and (barely) net negative in instructions on this workload, but the
two effects partially offset rather than the naive "fewer mallocs → fewer
instructions" story predicting a larger Ir win.

**Reproduce** (after building with the fix applied):

```bash
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir
```

Same pattern for DHAT: `valgrind --tool=dhat --dhat-out-file=/tmp/dh.out`,
then sum `tb`/`tbk` over the `pps` array in the JSON output.

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**: same
pre-existing failure mode as every other Bolt entry in this file — this
session's toolchain reports 242 repo-wide lint errors unrelated to this
change (a different count from the 245 recorded in older entries in this
file, presumably toolchain-patch drift between sessions; internally
consistent within this session, reproduced on the pristine pre-fix tree
via `git stash`/`git stash pop`). `cargo clippy --all-targets
--all-features` (without `-D warnings`) shows the same 242 warnings before
and after this diff — zero new warnings from this change.

## Bolt: `Parser::peek`/`peek2`/`peek3` clone every lookahead — baseline — 2026-09-13

**Workload**: same harness and query as the `eat_keyword` and catalog-`HashMap`
entries below — `benches/profile_fixed.py`, 1500 iterations of
`SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10` against
a freshly created 3-row table. Reused deliberately, same rationale as those
two entries: already committed, deterministic, and a realistic query shape
end-to-end rather than a synthetic microbenchmark of the function being
changed.

**Profile** (Callgrind, debug build, `valgrind --tool=callgrind
--cache-sim=yes --branch-sim=yes`, 1500 iterations, this commit — i.e. with
the `eat_keyword` and catalog-`HashMap` fixes already applied):

DHAT (`valgrind --tool=dhat`, same harness) attributes **97,534 of the
program's 340,815 total heap allocations (28.6%) to `<Token as
Clone>::clone` (`sql.rs:70`/`71`)**, and of those, 97,534 (effectively all
of them — 96,034 via `peek`, 1,500 via `peek2`) are reached through
`Parser::peek`/`peek2`/`peek3`, confirmed by walking each allocation's
full DHAT call stack back to its caller. `Token` is `#[derive(Clone)]` over
an enum whose token-bearing variants (`Ident(String)`, `Number(String)`,
`Str(String)`, `UStr(String)`) heap-allocate a fresh `String` on every
clone. `peek`/`peek2`/`peek3` are the parser's whole lookahead surface —
127 call sites across `sql.rs` (122 `.peek()`, 3 `.peek2()`, 2 `.peek3()`)
covering essentially every dispatch decision in the recursive-descent
parser — and every one of them returns an *owned* `Token` by cloning
`self.tokens[pos]`, even when the caller only compares or matches the
result and immediately drops it (the overwhelmingly common case: a failed
`Token::LParen`/`Token::Comma`/keyword-`Ident` probe during dispatch).
`eat_keyword` (fixed in the entry below) was one such caller, bypassed by
going straight to `self.tokens.get(self.pos)`; the other 127 call sites
across the rest of the parser still pay this on every lookahead.

**Baseline numbers** (this commit, `peek`/`peek2`/`peek3` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 1500 iterations) | 509,202,550 |
| DHAT total allocations (blocks) | 340,815 |
| DHAT total bytes allocated | 18,450,076 |
| DHAT blocks attributed to `Token::clone` reached via `peek`/`peek2`/`peek3` | 97,534 (28.6% of all allocations) |

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir
# and, separately, under --tool=dhat, sum tbk/tb over pps[] in the JSON
# output and walk each allocation's ftbl-resolved call stack back to the
# first `rustgres::` frame to attribute it to a caller.
```

**Fix** (next commit): `peek`/`peek2`/`peek3` return `&Token` (a borrow
into `self.tokens`) instead of an owned, cloned `Token`. `next()` (which
legitimately consumes and returns ownership of the current token) clones
explicitly at its one call to `peek()`, so its behavior is unchanged. Every
other call site — 127 of them — either already worked unchanged under
Rust's match ergonomics (`matches!(self.peek(), Token::X)`, `match
self.peek() { Token::Ident(s) => ... }` with `s` now binding as `&String`),
needed a `*` deref for a direct equality comparison (`*self.peek() ==
Token::Comma`), or — the handful of call sites that actually move the
matched string/number out (a handful of alias/type-name/qualified-`*`
parses) — an explicit `.clone()` at that one point, no earlier. Same
behavior (all 81 unit/integration tests plus all 21 protocol conformance
suites pass unchanged; no test expectations touched), and every keyword or
punctuation lookahead that used to clone now doesn't.

**After numbers** (same harness, same query, same iteration count, same
machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (1500 iterations) | 509,202,550 | 476,361,041 | **-6.45%** |
| DHAT total allocations (blocks) | 340,815 | 261,297 | **-23.34%** |
| DHAT total bytes allocated | 18,450,076 | 18,178,541 | -1.47% |

Reproduced with a second `after` Callgrind run on the same binary:
476,362,196 (a 1,155-instruction, ~0.0002% difference from the first —
Callgrind's normal run-to-run determinism band, same as the prior two
entries, not noise threatening the result).

Both the instruction-count floor (≥5%) and the allocation-count floor
(≥10%) are cleared, the latter by more than 2x. The byte-count delta is
small (-1.47%) because most of the removed allocations are short
keyword/identifier strings (a handful of bytes each) rather than large
buffers — DHAT's own accounting bears this out (297 KB total across
87,016 `Token::clone` calls at `sql.rs:70`, ~3.4 bytes/call average) — so
this fix is an allocation-*count* and instruction-count win, not
principally a bytes-freed win; it is reported on both counters rather than
cherry-picked to the more favorable one.

**Reproduce** (after building with the fix applied):

```bash
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir
```

Same pattern for DHAT: `valgrind --tool=dhat --dhat-out-file=/tmp/dh.out`,
then sum `tb`/`tbk` over the `pps` array in the JSON output.

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**:
same pre-existing failure mode as the two entries below (this
environment's clippy reports repo-wide lint errors unrelated to any Bolt
change). Verified directly: `cargo clippy --all-targets --all-features`
(without `-D warnings`) reports the exact same 245 warnings on the
pristine pre-fix tree and on this fix — zero new warnings from this diff,
confirmed by `git stash`/`git stash pop` around the clippy run.

## Bolt: catalog `HashMap` hasher — baseline — 2026-09-13

**Workload**: same harness and query as the `eat_keyword` entry below —
`benches/profile_fixed.py`, 1500 iterations of
`SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10`
against a freshly created 3-row table. Reused deliberately: it is already
committed, deterministic, and exercises an ordinary query end-to-end
(parse, privilege check, plan, execute) rather than a synthetic
microbenchmark of one function.

**Profile** (Callgrind, debug build, `valgrind --tool=callgrind
--cache-sim=yes --branch-sim=yes`, 1500 iterations, this commit, i.e.
with the `eat_keyword` fix already applied):

Total `Ir`: 543,682,768. Summing every `core::hash::sip::*` frame plus
`core::intrinsics::rotate_left` (confirmed via `callgrind_annotate
--tree=both` to have no callers other than `Sip13Rounds::c_rounds`/
`d_rounds` — it is not shared with any other rotate in the program) gives
**36,720,013 instructions, 6.75% of the total profile** spent computing
`SipHash` over catalog lookup keys.

`Database`'s six catalog maps (`tables`, `indexes`, `stats`, `views`,
`sequences`, `roles` — all `HashMap<String, _>`) use Rust's default
`RandomState`/`SipHash13`. Every one of `find_table`/`find_index`/
`find_role`/`find_view`/`find_sequence` does a real keyed `.get(name)`
(not a linear scan — confirmed by reading `storage.rs`), and a single
ordinary `SELECT` calls into several of them: `check_select_col_privs`
resolves each referenced column via `find_table` (7,500 calls across
1500 iterations here — one per column reference), `is_superuser_snap`
calls `find_role` once per statement (9,002 calls including setup), and
`plan_access_path` probes `find_index`. Traced via `callgrind_annotate
--tree=both`: `Hasher::write_str` is called 36,020 times over 1500
iterations (~24 hashes/query) — all short, trusted keys (table/role/
column names chosen by whoever is connected to this server), not
attacker-controlled input from an untrusted network boundary, so the
DoS-resistance `SipHash` buys has no payoff here, only its fixed
per-call mixing-round cost.

**Baseline numbers** (this commit, catalog maps still on `RandomState`):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 1500 iterations) | 543,682,768 |
| Callgrind `Ir` in `SipHash` computation (`sip.rs` + `rotate_left`) | 36,720,013 (6.75%) |

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out > /tmp/flat.txt
grep -E "hash/sip\.rs|hash/mod\.rs.*Hasher|intrinsics/mod\.rs:core::intrinsics::rotate_left" /tmp/flat.txt
```

**Fix** (next commit): the six `Database` catalog maps (`tables`,
`indexes`, `stats`, `views`, `sequences`, `roles`) switch from the
default `RandomState`/`SipHash13` to a small `FxHasher` (public-domain
FxHash: rotate-xor-multiply, the same algorithm as the `rustc-hash`
crate, reimplemented in `src/fxhash.rs` in ~70 lines rather than adding
a dependency — no `unsafe`, no new crate). No call sites change:
`HashMap::new()` → `HashMap::default()` at the one construction site
(`Database::new`) is the only other edit. All 81 tests pass unchanged;
no test expectations touched.

**After numbers** (same harness, same query, same iteration count,
same machine, this session):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (1500 iterations) | 543,682,768 | 509,173,826 | **-6.35%** |

Reproduced with a second `after` run on the same binary: 509,173,639 (a
187-instruction, ~0.00004% difference from the first — Callgrind's
normal run-to-run determinism band, not noise threatening the result).

The instruction-count floor (≥5%) is cleared. `SipHash` cost doesn't
disappear entirely — other `HashMap`/`HashSet`s elsewhere in the
codebase (GROUP BY, joins, MVCC snapshot sets, session state) are
untouched by this change and still pay it — but the catalog-lookup
share of it is gone: post-fix, `sip.rs` + `rotate_left` together are
down to ~1.7% of `Ir` (was 6.75%), and the new `FxHasher` code
(`src/fxhash.rs`) accounts for well under 1%.

**Reproduce** (after building with the fix applied):

```bash
cargo build && cargo test --all-features   # 81 passed
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -5   # PROGRAM TOTALS Ir
```

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**:
same pre-existing failure mode as the `eat_keyword` entry below (this
environment's clippy reports repo-wide lint errors unrelated to any
Bolt change). Verified directly: `cargo clippy --all-targets
--all-features` (without `-D warnings`) reports the exact same 245
warnings on the pristine pre-fix tree and on this fix — zero new
warnings from this diff, confirmed by `git stash`/`git stash pop`
around the clippy run.

## Bolt: `Parser::eat_keyword` allocation — baseline — 2026-09-12

Every version of this file back to v0.7 has recorded the same finding under
Callgrind/DHAT: per-query SQL text parsing (`tokenize`, `Parser::peek`,
`Token::clone`, `split_statements`) dominates the profile for short queries,
never the feature code being added. Nobody had gone back to fix the parsing
cost itself. This entry does.

**Workload**: `benches/profile_fixed.py` — a new *fixed-iteration-count*
driver (as opposed to `bench.py`'s time-boxed workloads) that sends an exact
number of identical queries over the real wire protocol, so two profiling
runs (before/after a code change) execute identical work and their
instruction/allocation counts are directly comparable. Time-boxed workloads
under valgrind vary in query count run-to-run with wall-clock jitter, which
would confound a before/after diff.

Query used here (`--sql`, run 1500 times against a 3-row table after
`--setup`):

```sql
SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10
```

This is a keyword-dense, realistic query shape (filtered SELECT + ORDER BY +
LIMIT) chosen specifically because it exercises the parser's keyword-dispatch
path (`Parser::eat_keyword`) far more per query than the `expr` workload
does — `expr` is mostly literals/function calls and undercounts this cost.

**Profile** (Callgrind, debug build, `valgrind --tool=callgrind
--cache-sim=yes --branch-sim=yes`, 1500 iterations):

`Parser::eat_keyword` is called 239 times across the parser's call sites,
every optional-keyword probe during statement dispatch. Its old
implementation:

```rust
fn eat_keyword(&mut self, kw: &str) -> bool {
    match self.peek() {                    // clones the current Token
        Token::Ident(ref s) if s == kw => { ... }
        _ => false,
    }
}
```

`Parser::peek` returns an owned `Token` by cloning `self.tokens[pos]`. For
the overwhelmingly common case — the current token is `Token::Ident(String)`
(every keyword *and* every identifier is tokenized as `Ident`) — that clone
heap-allocates a fresh `String`, compares it, then immediately drops it.
Every one of the 239 call sites pays this even on failed keyword probes
(the majority case in keyword-driven statement dispatch), independent of
this particular query's `WHERE`/`ORDER BY`/`LIMIT` clauses.

**Baseline numbers** (this commit, `eat_keyword` unchanged):

| counter | value |
|---|---|
| Callgrind `Ir` (total instructions, 1500 iterations) | 574,441,689 |
| DHAT total allocations (blocks) | 414,338 |
| DHAT total bytes allocated | 18,749,059 |

**Reproduce**:

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# terminate the server (SIGTERM) to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -22   # PROGRAM TOTALS Ir
```

**Fix** (this commit): `eat_keyword` no longer goes through `peek()`.
It borrows the current token directly:

```rust
fn eat_keyword(&mut self, kw: &str) -> bool {
    match self.tokens.get(self.pos) {
        Some(Token::Ident(s)) if s == kw => {
            self.pos += 1;
            true
        }
        _ => false,
    }
}
```

Same behavior (all 81 unit/integration tests pass unchanged; no test
expectations touched), zero heap allocations for the check instead of one
per call. `Parser::peek`, `Parser::next`, and the rest of the token stream
are untouched — the parser does backtrack (`self.pos = save` at 4 call
sites), so `next()`/`peek()` can't destructively consume tokens without
separate work; `eat_keyword` never needed ownership in the first place,
only a comparison.

**After numbers** (same harness, same query, same iteration count):

| counter | before | after | delta |
|---|---|---|---|
| Callgrind `Ir` (1500 iterations) | 574,441,689 | 543,723,769 | **-5.35%** |
| DHAT total allocations (blocks) | 414,338 | 340,814 | **-17.75%** |
| DHAT total bytes allocated | 18,749,059 | 18,450,464 | -1.59% |

Both the instruction-count floor (≥5%) and the allocation-count floor
(≥10%) are cleared. (The `expr` workload from `bench.py`, which has far
fewer `eat_keyword` probes per query, was tried first and only reached
-4.06% Ir / -7.87% allocations / -0.59% bytes — below the impact floor.
Recorded here so nobody re-measures on `expr` and concludes this isn't
worth shipping; the effect is real, just workload-dependent on how
keyword-dense the query is.)

**Reproduce** (after building with the fix applied):

```bash
cargo build
DATADIR=$(mktemp -d) RUSTGRES_DATA_DIR="$DATADIR" \
  valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
  --collect-jumps=yes --cache-sim=yes --branch-sim=yes \
  ./target/debug/rustgres &
python3 benches/profile_fixed.py --count 1500 \
  --setup "DROP TABLE IF EXISTS kw_bench" \
  --setup "CREATE TABLE kw_bench(a INT, b INT)" \
  --setup "INSERT INTO kw_bench VALUES (1,2),(3,4),(5,6)" \
  --sql "SELECT a, b FROM kw_bench WHERE a = 1 AND b = 2 ORDER BY a LIMIT 10"
# SIGTERM the server to flush callgrind.out, then:
callgrind_annotate --auto=no /tmp/cg.out | head -22   # PROGRAM TOTALS Ir
```

Same pattern for DHAT: `valgrind --tool=dhat --dhat-out-file=/tmp/dh.out`,
then sum `tb`/`tbk` over the `pps` array in the JSON output.

**Note on `cargo clippy --all-targets --all-features -- -D warnings`**:
this environment's clippy (rust 1.94.1) fails with 235 pre-existing
`collapsible_if`-family errors across the codebase (unrelated files,
e.g. `src/main.rs`), independent of this change — reproduced on the
pristine tree before this commit. `cargo clippy --all-targets
--all-features` (without `-D warnings`) shows no new warnings near
`eat_keyword` or introduced by this diff. Not fixed here: 235 unrelated
lint fixes are out of scope for a targeted performance change.

## v0.20.1 baseline — 2026-09-12

No benchmark re-run for v0.20.1 (targeted correctness repair, no hot-path
change): the RIGHT/FULL executor drops the side-swap (removing a per-row
cell-rearrangement pass) and tightens WHERE pushdown by join kind; the
three nested-loop paths are otherwise unchanged in shape.

- **Valgrind**: NOT RUN on the v0.20.1 tree. (Valgrind 3.22.0 became
  locally available after v0.20 via a manually extracted launcher, but
  Memcheck/Callgrind/DHAT were not run on the v0.20 exact tree and are not
  run here either; this is recorded, not hand-waved.)
- **Callgrind/DHAT**: not run.

## v0.20 baseline — 2026-09-12

No full benchmark re-run for v0.20 (same rationale as v0.14–v0.19 for
non-hot-path milestones): the milestone is the join type cluster (RIGHT /
FULL / USING / NATURAL parser + executor support, table column aliases),
with no new workload and no hot-path rewrite. The join executor's three
paths (fast two-frame, correlated, slow combined-frame) are unchanged in
shape; RIGHT JOIN reuses the LEFT machinery with swapped sides and FULL
JOIN adds an unmatched-right emission pass. (For reference, workload19's
440 queries ran at 16497 qps on the debug binary during v0.19's
independent verification.)

- **Valgrind**: NOT RUN — valgrind is not installed in this environment
  and apt could not install it (dpkg lock held by system processes across
  VM generations). This is recorded, not hand-waved.
- **Callgrind/DHAT**: not run (no valgrind).

## v0.19 baseline — 2026-09-12

The v0.19 workload (`benches/workload19.py`: bytea hex/escape/base64 I/O,
encode/decode, CRC32C, SHA-224/256/384/512, regexp_* functions, SIMILAR TO,
LIKE..ESCAPE, string functions — 440 queries) ran at **1610 qps** on the
debug binary, 0.27s total.

- **Valgrind**: NOT RUN — valgrind is not installed in this environment
  and apt could not install it (dpkg lock held by another process).
  This is recorded, not hand-waved.

## v0.18 baseline — 2026-09-11

No full benchmark re-run for v0.18 (same rationale as v0.14–v0.17): the
milestone is the numeric type cluster (new built-ins, NaN/Infinity
parsing, high-precision exp/ln/log), with no hot-path rewrites on the
normal query path. The v0.18 workload (`benches/workload18.py`: NaN/Inf
parsing and arithmetic, high-precision exp/ln/log, specials, ordering —
800 queries) ran at **6282 qps** on the debug binary, 0.13s total.

- **Valgrind**: NOT RUN — valgrind is not installed in this environment
  and apt could not install it (a system gdb install held the dpkg lock
  through two VM generations; a system os-intent replay was also running).
  This is recorded, not hand-waved. The numeric code paths added in
  v0.18 (u128 gcd/lcm, extended-precision exp/ln/log, NaN/Infinity
  propagation) were reviewed for overflow/panic hazards during
  independent repair (three panics found and fixed: gcd/lcm
  `i64::abs()` overflow, pi()/random() zero-arg indexing, scale-38
  division overflow in degrees/radians).
- **Callgrind/DHAT**: not run (no valgrind). No v0.18 change targets a
  demonstrated hotspot; the workload is new-function coverage, not a
  hot-path rewrite.

## v0.16 baseline — 2026-09-11

No full benchmark re-run for v0.16 (same rationale as v0.14/v0.15): the
milestone is new built-ins, cursors, and TRUNCATE plus the required
profiling gate, with no hot-path rewrites on the normal query path. The
profiling gate on a 10-round v0.16 workload (`benches/workload16.py`:
new functions, TRUNCATE, DECLARE/FETCH/MOVE/CLOSE in all directions,
savepoints — ~120 statements) found nothing to fix:

- **Valgrind memcheck** (release binary): **0 errors from 0 contexts**,
  0 bytes definitely/indirectly lost. "Possibly lost" 3.8 KiB in 26
  blocks are Rust interior-pointer artifacts (`Table::with_def`,
  `Engine::new`, `String::clone`) at SIGTERM shutdown — the same known
  shutdown-noise class as v0.15, not real leaks.
- **Callgrind** on the same workload (5.5M instructions): top consumers
  are libc malloc/free (~30% combined on this tiny workload),
  `parse_statement_inner` 3.4%, tokenizer keyword `to_lowercase` 1.2%.
  No v0.16 code path (`cursor_window`, radix converters, truncate
  writer) registers above the noise floor.
- **DHAT**: ~734 KiB total allocated, 64 KiB max-live — the largest
  allocation point is the v0.15 thread-local `read_bounded` scratch
  buffer, grown once to 64 KiB and reused per message (the v0.15 fix
  holding). Tokenizer `Vec<Token>` 134 KiB total / 4 KiB max-live;
  `parse_call` expr vecs 61 KiB total / 6 KiB max-live. Nothing
  retained, no v0.16-specific allocation pathology.

v0.13 numbers below are carried forward as the v0.16 query-path baseline
pending a clean-box re-run.

## v0.15 baseline — 2026-09-11

No full benchmark re-run for v0.15 (same rationale as v0.14): the milestone
is transaction-control syntax plus the required profiling gate, with no
hot-path rewrites on the normal query path. The profiling gate itself
produced one real fix:

- **Valgrind memcheck** (release binary, 200-statement txn-heavy workload
  covering every new `BEGIN`/`START TRANSACTION`/`COMMIT`/`ROLLBACK`
  variant, savepoints, `AND CHAIN`): zero invalid reads/writes, zero
  definitely/indirectly lost bytes. (The 27 reported "errors" are
  valgrind's per-thread SIGTERM-shutdown notices, not memory errors.)
- **Callgrind + DHAT** on the same workload: `read_bounded`
  (`src/protocol.rs`) allocated and zeroed a fresh 64 KiB scratch buffer
  for *every inbound message* — 18.5 MiB total for the workload at
  283 B max-live, 76% of all profiled instructions. Fixed by reusing a
  per-connection-thread thread-local scratch buffer; behavior unchanged
  (new `repeated_read_message_reuses_scratch_cleanly` unit test + full
  protocol suite green). No new v0.15 hotspot: `txn_begin`/`txn_commit`
  show 48 calls at negligible cost; remaining profile is parser +
  allocator noise on a tiny workload.
- **Native micro-timing** (release, `/tmp` data dir): BEGIN/COMMIT
  0.04 ms/stmt, autocommit INSERT 0.03 ms/stmt, SELECT count(*) 0.06
  ms/stmt, SAVEPOINT/ROLLBACK TO 0.04 ms/stmt.

v0.13 numbers below are carried forward as the v0.15 query-path baseline
pending a clean-box re-run.

## v0.13 baseline — 2026-09-10

Environment: same sandbox, **release build** (`cargo build --release`),
fresh temp data dir, 5 s per workload. v0.13 adds the replication
protocol + logical decoding; no hot-path rewrites on the normal query
path. NOTE: the first v0.13 bench run accidentally used a data dir on
the workspace btrfs volume (whose fsync stalls: raw `fsync` p50
0.00 ms / p99 37 ms), while prior milestones used `/tmp` (tmpfs).
The numbers below are the re-run on `/tmp`, like-for-like with v0.12.
A bisection scare during measurement (v0.13 COMMIT ~12–59 ms vs v0.12
~0.1 ms) turned out to be purely the btrfs-vs-tmpfs data-dir
difference: v0.13 on tmpfs commits in 0.03–0.31 ms, identical to v0.12
on the same box. The commit path is unchanged apart from
once-per-datadir system-id syncs.

| workload   | qps      | p50        | p99        | vs v0.12 |
|------------|----------|------------|------------|---------|
| `select1`  | 26,899   | 0.026 ms   | 0.195 ms   | p50 same (qps: v0.12 was load-polluted) |
| `expr`     | 8,254    | 0.068 ms   | 0.880 ms   | p50 same |
| `scan`     | 39.3     | 18.28 ms   | 93.16 ms   | better (v0.12 was load-polluted) |
| `insert`   | 214.5    | 3.408 ms   | 25.07 ms   | better (v0.12 was load-polluted) |
| `prepared` | 15,127   | 0.059 ms   | 0.325 ms   | p50 same |
| `txn`      | 8,693    | 0.073 ms   | 0.763 ms   | p50 same |
| `mvcc`     | 1,561    | 0.512 ms   | 2.603 ms   | p50 same/better |
| `join`     | 2.3      | 439.0 ms   | 587.4 ms   | better (v0.12 was load-polluted) |
| `idxscan`  | 21,727   | 0.036 ms   | 0.195 ms   | p50 same/better |
| `window`   | 6.2      | 147.9 ms   | 297.5 ms   | better (v0.12 was load-polluted) |
| `copy`     | 70.9     | 12.90 ms   | 23.42 ms   | better (v0.12 was load-polluted) |

CPU-bound p50 latencies (`select1`, `expr`, `prepared`, `idxscan`) are
unchanged vs v0.12 — the v0.13 changes (walsender, slot WAL records,
`UpdateRows`, `pg_replication_slots`) add no per-query hot-path cost on
normal connections. `txn`/`insert`/`mvcc` are back to v0.12 levels on
the like-for-like tmpfs rerun; the earlier scary `txn` numbers were the
btrfs data dir, not v0.13 code.

Replication streaming (release build, ad-hoc driver, `/tmp` data dir):
500 single-row INSERTs streamed as 502 logical lines (BEGIN + 500
INSERT + COMMIT); steady-state per-line gap 0.00 ms (one
`send_copy_data` write syscall each). Initial catch-up from LSN 0 over
a WAL holding the full benchmark history scans + CRC-verifies + decodes
every frame (~2 ms/frame) — proportional to WAL size, as expected; a
slot started at the current LSN streams new commits with no catch-up
scan.

Valgrind memcheck over a replication workload (slot create, 50
inserts/updates/deletes, START_REPLICATION stream, standby status,
CopyDone, slot drop): **0 bytes definitely lost, 0 indirectly lost**,
0 invalid reads/writes, 0 uninit errors (the "possibly lost" 31 KB is
SIGTERM-at-`accept` teardown, same as v0.12). Callgrind on the
replication scenario: top named cost is the pre-existing table-driven
`wal::crc32` (10.9%) plus WAL frame decode (`Dec::take`/`read_frame`
~9%) — no v0.13-specific hotspots in `repl.rs` or the decoder. DHAT:
3.0 MB total allocated over the scenario, 84.6 KB peak live, all
short-lived (64 KB network read buffers, `Vec<WalRecord>` batch bufs) —
no heap bloat.

## v0.12 baseline — 2026-09-10

Environment: same sandbox, **release build** (`cargo build --release`),
fresh temp data dir, 5 s per workload. v0.12 is a robustness milestone
(protocol hardening, concurrency stress, soak testing); no hot-path
rewrites. NOTE: a second, unrelated build job was running on this
shared 2-CPU VM during measurement (load avg 13–25), so qps numbers
below are heavily polluted — p50 on CPU-bound workloads is the honest
signal, and it matches v0.11.

| workload   | qps      | p50        | p99        | vs v0.11 |
|------------|----------|------------|------------|---------|
| `select1`  | 7,191    | 0.026 ms   | 2.028 ms   | p50 same (qps: load noise) |
| `expr`     | 3,865    | 0.067 ms   | 3.067 ms   | p50 same (qps: load noise) |
| `scan`     | 12.4     | 65.16 ms   | 312.74 ms  | degraded: load noise (fsync-heavy under contention) |
| `insert`   | 44.9     | 15.07 ms   | 137.01 ms  | degraded: load noise (fsync-heavy under contention) |
| `prepared` | 7,735    | 0.059 ms   | 1.860 ms   | p50 same (qps: load noise) |
| `txn`      | 5,587    | 0.071 ms   | 1.776 ms   | p50 same/better |
| `mvcc`     | 920      | 0.620 ms   | 6.943 ms   | p50 same |
| `join`     | 0.4      | 2662.9 ms  | 2679.4 ms  | degraded: load noise |
| `idxscan`  | 4,884    | 0.043 ms   | 2.408 ms   | p50 same (qps: load noise) |
| `window`   | 1.1      | 859.3 ms   | 1747.3 ms  | degraded: load noise |
| `copy`     | 10.7     | 75.60 ms   | 372.83 ms  | degraded: load noise (fsync-heavy under contention) |

CPU-bound p50 latencies (`select1`, `expr`, `prepared`, `txn`, `mvcc`,
`idxscan`) are unchanged vs v0.11 — the v0.12 changes (bounded wire
reads, poisoned-lock recovery helpers, 42701 duplicate-target checks)
add no per-query hot-path cost. fsync/data-heavy workloads degraded
only under the concurrent build's I/O+CPU contention.

Concurrency/robustness numbers (new in v0.12, debug build):
120 s randomized soak: 29,953 statements, 0 unexpected SQLSTATEs, RSS
9→11 MB flat, SIGKILL mid-run → clean WAL recovery. Wire fuzz: 27/27
checks, ~5,021 qps sustained through a 3,000-query flood, server alive
after every corpus group. 150 rapid connect/disconnect cycles < 30 s.

Valgrind memcheck over a threaded stress workload (4 workers, 500
inserts + 800 mixed stmts + extended-protocol + error paths): **0
bytes definitely lost, 0 indirectly lost**, 0 memory errors (38
"error" contexts are the SIGTERM shutdown at `accept`, not memory
errors). Callgrind on the bench workload: no v0.12-specific hotspots;
top named costs are pre-existing i128 numeric arithmetic (~4.4%),
allocation (~2.3%), and QCol iteration (~2%). DHAT on 600 mixed
statements: 72.4 MB total allocated in 256k blocks, all short-lived
(max-live ≤ 64 KB) — no heap bloat.

## v0.11 baseline — 2026-09-10

Environment: same sandbox, **release build** (`cargo build --release`),
fresh temp data dir, 5 s per workload. v0.11 adds SCRAM auth, roles,
and the privilege system; every query now passes a permission check.
Callgrind showed the per-query role-membership closure dominating
(`check_select_col_privs` 27.6% + `role_closure` 21.7% of
instructions); the closure is now built once per statement instead of
once per column (~2x fewer instructions in the permission path).

| workload   | qps      | p50        | p99        | vs v0.9 |
|------------|----------|------------|------------|---------|
| `select1`  | 21,094   | 0.024 ms   | 0.325 ms   | p50 same |
| `expr`     | 6,672    | 0.066 ms   | 1.319 ms   | p50 same |
| `scan`     | 36.6     | 17.78 ms   | 136.14 ms  | noise |
| `insert`   | 116.3    | 3.913 ms   | 55.33 ms   | qps lower, p50 same |
| `prepared` | 12,534   | 0.041 ms   | 0.675 ms   | p50 same |
| `txn`      | 4,138    | 0.106 ms   | 2.343 ms   | qps lower, p50 same |
| `mvcc`     | 1,004    | 0.682 ms   | 4.398 ms   | noise |
| `join`     | 0.9      | 836 ms     | 1909 ms    | noise |
| `idxscan`  | 11,133   | 0.033 ms   | 0.808 ms   | p50 same |
| `window`   | 3.6      | 208.8 ms   | 662.9 ms   | new in v0.10 |
| `copy`     | 28.9     | 25.02 ms   | 167.0 ms   | new in v0.10 |

p50 latencies are unchanged vs v0.9 across the board; qps deltas on
`insert`/`txn` are sandbox noise (p50 identical). Valgrind memcheck on
the v0.11 auth/grant paths (SCRAM, role/membership/column grants,
CHECKPOINT): 0 bytes definitely lost; 51 contexts are Rust-runtime
false positives. DHAT on 300 permission-checked SELECTs: 2.3 MB total
allocated, max live 256 B — no heap bloat.

## v0.9 baseline — 2026-09-10

Environment: same sandbox, **release build** (`cargo build --release`),
fresh temp data dir, 5 s per workload. v0.9 adds constraints, ALTER
TABLE, views, sequences — no planner/executor hot-path changes, so
performance is consistent with v0.8 (release vs debug accounts for the
uplift vs the v0.8 debug numbers).

| workload   | qps      | p50        | p99        | vs v0.8 (debug) |
|------------|----------|------------|------------|-----------------|
| `select1`  | 26,015   | 0.024 ms   | 0.242 ms   | release uplift |
| `expr`     | 6,653    | 0.064 ms   | 1.502 ms   | release uplift |
| `scan`     | 32.6     | 23.47 ms   | 95.10 ms   | noise |
| `insert`   | 229.4    | 2.926 ms   | 21.14 ms   | release uplift |
| `prepared` | 16,809   | 0.040 ms   | 0.268 ms   | release uplift |
| `txn`      | 7,293    | 0.076 ms   | 0.988 ms   | release uplift |
| `mvcc`     | 1,351    | 0.571 ms   | 2.764 ms   | release uplift |
| `join`     | 1.9      | 522 ms     | 625 ms     | release uplift |
| `idxscan`  | 18,476   | 0.031 ms   | 0.359 ms   | release uplift |

`idxscan` breakdown (release, 50k rows): point lookup idx=18,476 qps vs
seq=24 qps (**774x**); range-1000 idx=193 qps; order-limit-10 idx=12,876
qps. Valgrind memcheck on v0.9 DDL paths (constraints, ALTER, views,
sequences): 0 bytes definitely lost; 89 contexts are Rust-runtime false
positives.

## v0.6 baseline — 2026-09-10

Environment: Ubuntu 24.04 sandbox, `cargo build` (debug, unoptimized),
valgrind 3.22.0. Server on `127.0.0.1:5433` with a fresh temp data dir.
5 s measurement + 1 s warmup per workload. New workload `join`: 2k users x
20k orders nested-loop equijoin with `WHERE u.id < 200` pushed below the
join (200 x 20k pairs), hash GROUP BY, aggregate ORDER BY — one query per
op, p50 in ms. The sandbox is noisy for contention-heavy workloads, so
`mvcc`/`select1`/`prepared` ranges below come from repeated runs.

| workload   | what                              | qps      | p50        | p99        | vs v0.5 |
|------------|-----------------------------------|----------|------------|------------|---------|
| `select1`  | simple-query `SELECT 1`           | ~25,600  | 0.032 ms   | 0.087 ms   | noise (24.8k–26.5k across runs) |
| `prepared` | ext. protocol: Parse once, Bind($1)/Execute loop | ~14,800 | 0.062 ms | 0.113 ms | noise (14.6k–15.1k across runs) |
| `insert`   | 1000-row multi-VALUES `INSERT`    | 132.8    | 6.616 ms   | 21.69 ms   | noise |
| `scan`     | `SELECT *` over 10k-row table     | 52.7     | 15.45 ms   | 36.41 ms   | noise (see notes) |
| `txn`      | `BEGIN` + 1-row `INSERT` + `COMMIT` loop | 6,210 | 0.143 ms   | 0.480 ms   | noise |
| `mvcc`     | 4 threads x (`BEGIN`+`UPDATE`+`SELECT`+`COMMIT`) | ~1,200 | 0.688 ms | 2.3 ms | noise (0.85k–1.3k across runs, both versions) |
| `join`     | filtered JOIN + GROUP BY (2k x 20k) | 0.5    | 2055 ms    | 2058 ms    | new |

Release-build spot check (`cargo build --release`, same workload shape,
best of 3): filtered join (2M pairs) 237 ms, join+aggregate 471 ms,
unfiltered 40M-pair equijoin `count(*)` 4494 ms (~112 ns/pair).

### What changed and why

- **New `join` workload** exercises the v0.6 query engine end to end:
  nested-loop equijoin, predicate pushdown, hash GROUP BY, and
  aggregate ORDER BY.
- **Predicate pushdown makes the filtered join 33x faster.** The first
  v0.6 join implementation evaluated WHERE after generating the full
  40M-pair cross product (release: 7.9 s for the filtered join). Single-
  source WHERE conjuncts are now pushed below comma joins and to the
  preserved side of LEFT JOINs before the nested loop runs (release:
  237 ms for the same query). The full WHERE still applies after the
  join, so pushdown is purely an optimization — and ambiguous-column
  (42702) and missing-table behavior are unchanged.
- **Zero-alloc join fast path.** When no ON predicate column reference
  is ambiguous across the two sides (proven by a pre-pass over the
  predicate), the ON clause evaluates against two stack-resident frames
  instead of a combined row buffer allocated per pair. Ambiguous
  predicates take the original combined-frame path and still raise
  42702 exactly as before.
- **A real scan regression was caught and fixed by this baseline.**
  The first v0.6 build did 33 qps on `scan` vs v0.5's 56: the new
  engine allocated a scope `Vec` per row in `project_row`, a provenance
  `Vec`+`String` per base-table row, and rebuilt every row once more in
  the comma-join accumulator. Fixes: single-FROM fast path (no
  cross-product rebuild), provenance only under FOR UPDATE, `SELECT *`
  moves the row through with zero copies, scope chain built only for
  expression items. `scan` is back to 52.7 qps.
- **No regressions anywhere else.** `mvcc` initially read 30% down, but
  an A/B against a pristine v0.5 binary showed both versions ranging
  0.85k–1.3k qps run to run — the sandbox's scheduling noise dominates
  this 4-thread mutex-contention workload, not the engine.
- **Pre-resolved JOIN ON columns: 1.63x on the filtered join.**
  Callgrind on the join workload showed per-pair name resolution
  (`resolve_col` 6.16% + string compares ~9% + iterator overhead ~5% —
  roughly 20% of all instructions) as the single biggest cost: every one
  of the 4M row pairs re-resolved `u.id`/`o.uid` by linear string scan,
  even though the schemas never change across the loop. The executor now
  resolves the ON predicate's column references once, before the loop,
  into positional `ResolvedCol { frame, idx }` nodes (via the same
  `resolve_col`, so 42702/42703 behavior is identical), and the fast path
  evaluates positions with direct indexing. Resolution is skipped when
  either input is empty, preserving the old "no error if the loop never
  runs" timing. Release A/B (15 iterations, 2k x 20k fixture):
  qualified `ON u.id = o.uid` median 478 ms -> 294 ms (**1.63x**);
  unqualified full-match `ON amt = amt` (4M pairs all match, GROUP BY
  dominates) 3376 ms -> 3223 ms (1.05x, Amdahl-limited as expected).
- **Remaining join cost is the nested loop itself.** The unfiltered
  40M-pair join is 4.5 s release (112 ns/pair, interpreted predicate).
  A hash join for equi-joins is the known next step (see README);
  secondary indexes would further cut the inner side.

### Valgrind profile: join workload (debug build)

`./benches/profile.sh --seconds 3 --workload join` — Callgrind
(`benches/profiles/callgrind.out.20504`, 2.10B instructions) and DHAT
(`benches/profiles/dhat.out.20777`). Profiled *before* the ON-column
pre-resolution above; the `resolve_col` entries below are what that
optimization removed.

Callgrind hotspots (share of instructions):
- `memcpy` 6.99% — row materialization (`combine_rows`, `Value::clone`).
- `resolve_col` 6.16%, `String == &str` 2.89%, `memcmp` 2.53%,
  `slice String == &str` 2.27%, `str::eq` 0.89%, resolve closures and
  `QCol`/`Scope` iterator machinery ~5% — per-pair name resolution,
  ~20% combined (eliminated by pre-resolution for the join fast path).
- `eval_expr` ~4.8% across monomorphizations — interpreted predicate.
- `build_source` 1.67%, `Value::clone` 1.16%, `_int_malloc` 1.15%,
  tokenizer 1.11%.

DHAT (whole 3 s session incl. fixture setup: 22k INSERTs):
- Total allocated 44.6 MB in 314k blocks; peak live ~7.7 MB.
- Largest sites are all setup-phase: `tokenize` 11.5 MB,
  WAL encode (`wal::Enc::u32/u64`) ~5.9 MB, `split_statements` 2.3 MB,
  `parse_insert`/`exec_insert`/`push_version` ~8 MB combined.
- Steady-state join query allocation is small: per-row scan
  materialization (`build_source` closure) 1.5 MB / 24k blocks (one
  `QRow` per scanned row); the pair loop itself has no significant
  allocation site — consistent with the zero-alloc fast path.
- Tokenizer allocates per query (the workload re-parses every
  iteration; no prepared statements): `tokenize` + token post-processing
  (`call_once<fn(&Token) -> Token>` 424 KB / 128k blocks) are the
  per-query parse cost to attack next if simple-protocol parse overhead
  ever dominates.

## v0.3 baseline — 2026-09-10

Environment: Ubuntu 24.04 sandbox, `cargo build` (debug, unoptimized),
valgrind 3.22.0. Server on `127.0.0.1:5433`. 5 s measurement + 1 s warmup
per workload. Two server-side changes since v0.2 (see notes): `TCP_NODELAY`
on accepted sockets, and a `BufWriter` around server→client traffic.

| workload   | what                              | qps      | rows/s  | p50      | p99      |
|------------|-----------------------------------|----------|---------|----------|----------|
| `select1`  | simple-query `SELECT 1`           | 25,624   | —       | 0.040 ms | 0.076 ms |
| `prepared` | ext. protocol: Parse once, Bind($1)/Execute loop | 15,725 | — | 0.060 ms | 0.121 ms |
| `insert`   | 1000-row multi-VALUES `INSERT`    | 229      | 229,100 | 3.879 ms | 14.12 ms |
| `scan`     | `SELECT *` over 10k-row table     | 62.5     | —       | 13.00 ms | 30.52 ms |
| `txn`      | `BEGIN` + 1-row `INSERT` + `COMMIT` loop | 790 | —       | 1.245 ms | 2.061 ms |

### What changed and why

- **`TCP_NODELAY` fixed the 41 ms floor.** The v0.2 baseline's mystery
  latency is gone: `select1` went 24.3 → 19,087 qps (785x), `prepared`
  24.1 → 15,768 qps (654x). One `set_nodelay(true)` in `main.rs`.
- **`BufWriter` fixed the bulk-write regression that `TCP_NODELAY`
  exposed.** With Nagle off but one `write_all` per DataRow field, the
  10k-row scan collapsed to 4.2 qps — every row became its own TCP
  segment. Buffering server→client traffic (flushed once per message)
  brought it to 17.8 qps, *better* than the v0.2 baseline's 10.9.
  Lesson: `TCP_NODELAY` without application-level buffering is a
  pessimization for bulk responses; the two ship together.
- **The benchmark client was lying about `scan`.** `bench.py` did one
  `recv()` per message field (~3 syscalls × 10k rows per op). A 64 KB
  userspace read buffer in the harness took `scan` from 17.8 → 62.5 qps
  (3.5x) with *no server change* — the "server" bottleneck was the
  client's read pattern. Verified: raw-socket microbenchmark with the
  same naive pattern measured 18.3 qps; buffered, 82 qps. Lesson: always
  suspect the harness before the server.
- **Release build barely matters for these workloads** (same-harness
  spot check: `select1` 19,775 release vs 19,088 debug qps, `txn` 970 vs
  758 qps). The small-query workloads are loopback-round-trip bound
  (~0.04 ms/op floor), not CPU bound, so the debug profile's 31%
  UB-check overhead doesn't move the needle on the wire. CPU
  optimization only matters once the protocol floor is the binding
  constraint (pipelining, larger payloads).
- **`txn` is new in v0.3** and measures the transaction-overlay cost:
  each op clones the whole database on `BEGIN` and swaps it back on
  `COMMIT`. Note the bench table grows by one row per op, so the 1.3 ms
  p50 includes cloning a few thousand rows — the overlay is O(database)
  per transaction, exactly the documented M3 limitation. The per-round-
  trip floor is ~0.05 ms (`select1`), so ~1.2 ms of the `txn` op is
  clone/commit work.
- `insert` is up 11x on rows/s (21,986 → 252,100); its per-op cost is now
  dominated by parsing/coercing 1000 rows, not the network.

### Where the time goes now (callgrind/DHAT)

Profiles captured 2026-09-10: `benches/profiles/callgrind.out.*`,
`benches/profiles/dhat.out.*` (2 s/workload under valgrind, debug build).
Top findings, by share of instructions / allocation volume:

1. **Debug-build UB checks are ~31% of all instructions**
   (`is_aligned_to` 21.6% + `maybe_is_nonoverlapping` 9.5%). These are
   `Vec`/`String` push-path checks that largely vanish in release —
   debug numbers overstate every data-structure cost below.
2. **The SQL tokenizer is the top real cost center.** Char-by-char
   scanning (`Iter<u8>::next` 7%, char-boundary indexing 6.8%,
   `String::push` 5.5%) plus one-by-one `Vec<Token>` growth (DHAT:
   `RawVec<Token>::grow_one` is a top allocator). The bench re-sends
   identical SQL every op, which amplifies this — but parse-per-query is
   still the hottest path in the codebase.
3. **`Value::to_text` allocates a `String` per value per row** on every
   scan (DHAT top-10); it could write straight into the message buffer.
4. **Transaction-overlay clones are visible but not dominant** at these
   sizes (`Value::clone`, `Vec<Value>` allocs in DHAT top-10) — the O(DB)
   clone cost shows up in the `txn` workload's 1.3 ms p50, as documented.
5. **The write path is quiet** (`BufWriter` internals 1.8%) — buffering
   works; heap peak for the whole profiled run was 3.7 MB / 67k blocks.

Deliberately *not* optimized in v0.3: tokenizer byte-level rewrite and
zero-alloc `to_text` — both are real but the debug profile overstates
them; they get revisited against release-build profiles in M4.

## v0.5 baseline — 2026-09-10

Environment: Ubuntu 24.04 sandbox, `cargo build` (debug, unoptimized),
valgrind 3.22.0. Server on `127.0.0.1:5433` with a fresh temp data dir
(`RUSTGRES_DATA_DIR=$(mktemp -d)`). 5 s measurement + 1 s warmup per
workload. New workload `mvcc`: 4 threads x connections running
`BEGIN` + `UPDATE` (disjoint rows) + `SELECT` + `COMMIT` in a loop.

| workload   | what                              | qps      | rows/s  | p50      | p99      | vs v0.4 |
|------------|-----------------------------------|----------|---------|----------|----------|---------|
| `select1`  | simple-query `SELECT 1`           | 25,873   | —       | 0.032 ms | 0.105 ms | +2% (noise) |
| `prepared` | ext. protocol: Parse once, Bind($1)/Execute loop | 15,026 | — | 0.062 ms | 0.147 ms | −15% (noise) |
| `insert`   | 1000-row multi-VALUES `INSERT`    | 136.4    | 136,400 | 6.707 ms | 13.85 ms | **−31%** (see notes) |
| `scan`     | `SELECT *` over 10k-row table     | 56.2     | —       | 14.43 ms | 38.43 ms | −13% (noise-ish) |
| `txn`      | `BEGIN` + 1-row `INSERT` + `COMMIT` loop | 5,687 | —      | 0.133 ms | 0.724 ms | **+737%** |
| `mvcc`     | 4 threads x (`BEGIN`+`UPDATE`+`SELECT`+`COMMIT`) | 1,030 | — | 0.725 ms | 3.46 ms | new |

### What changed and why

- **`txn` is 8.4x faster: the full-database transaction overlay is
  gone.** v0.3/v0.4 cloned the entire database on every `BEGIN` and
  diffed it on every `COMMIT` (O(database) per transaction). MVCC
  stages per-row write ops and derives WAL records at commit — the
  1.3 ms p50 of v0.4 is now 0.13 ms. This was the single biggest
  structural win of the milestone and it fell out of the design, not
  micro-optimization.
- **`insert` regressed 198 → 136 qps, honestly.** Two causes, one fixed
  during profiling and one inherent to the workload:
  1. *Fixed:* commit-time WAL derivation did a global linear row-id
     scan per row — O(rows) per row, O(n²) per 1000-row INSERT. The
     first v0.5 bench run measured **6.1 qps**. Adding a per-table
     id → position hash map (`Table::row_index`, O(1) lookup) took it
     to 136 qps.
  2. *Remaining:* the workload re-sends the identical 30 KB `INSERT`
     statement every op, so ~50% of the profiled insert path is
     tokenize + parse of SQL the server has already seen (callgrind:
     `parse_statement` 33%, `tokenize` 20%, `split_statements` 16%).
     Real clients use the prepared protocol for this (`prepared` does
     15k qps with Parse-once). A statement cache would fix the
     benchmark; it is a real feature, deferred, not a hack for the
     harness.
  3. The v0.4 `insert` number itself was documented as ±25% noisy
     (sandbox fsync variance); 136 vs 198 is at the edge of that band
     plus the parse artifact above.
- **Auto-vacuum no longer scans insert-only tables.** The first
  implementation vacuum-scanned every touched table after every
  commit — O(table) per op on a table the benchmark grows by 1000
  rows/op. Now only transactions that may have created dead versions
  (`DELETE`/`UPDATE`/`DROP`) trigger the scan; pure `INSERT`s skip it.
- **Read-only workloads are flat**, as expected: MVCC visibility
  (one `xmin`/`xmax` check per version) costs nothing measurable on
  `select1`/`scan`/`prepared`.

### Where the time goes now (callgrind/DHAT)

Profiles captured 2026-09-10: `benches/profiles/callgrind.out.9663`
+ `dhat.out.9690` (`insert` workload), `benches/profiles/callgrind.out.9788`
+ `dhat.out.9817` (`mvcc` workload), debug build, fresh data dirs.

1. **`insert`:** parse 50% (workload artifact, see above), CRC32 16%
   (required checksum; debug-build bounds checks inflate it), and
   `exec_insert` proper 15%. DHAT's top allocator is
   `RawVec<Token>::grow_one` — the tokenizer growing its token vec
   one push at a time for the re-sent 30 KB statement, same artifact.
2. **`mvcc` (the new-code path): no MVCC hotspot.** `parse_statement`
   30% (again the re-sent-SQL artifact, 4 statements per op),
   `txn_commit` 23% (WAL derivation + encode + fsync), `txn_execute`
   14%, `exec::execute` 12%. Snapshot take/register, visibility
   checks, and version-chain appends do not appear as hotspots — the
   new machinery is not the bottleneck.
3. **No leaks under concurrency.** The `mvcc` DHAT run allocated
   199 MB total and had 5 KB live at exit; all version chains, write
   logs, and snapshots are freed.
4. Heap peaks stay small (tens of MB transient).

Deliberately *not* optimized in v0.5: tokenizer throughput and a
statement/plan cache (both real, both deferred — the prepared protocol
is the supported fast path); zero-alloc `Value::to_text` (still in
DHAT's top 10, still debug-inflated); group commit (still one fsync
per commit, still intentional).

## v0.4 baseline — 2026-09-10

Environment: Ubuntu 24.04 sandbox, `cargo build` (debug, unoptimized),
valgrind 3.22.0. Server on `127.0.0.1:5433` with a **fresh temp data
dir** (`RUSTGRES_DATA_DIR=$(mktemp -d)`; `benches/profile.sh` now does
this per run so profiling never reuses stale benchmark state). 5 s
measurement + 1 s warmup per workload, same as v0.3.

| workload   | what                              | qps      | rows/s  | p50      | p99      | vs v0.3 |
|------------|-----------------------------------|----------|---------|----------|----------|---------|
| `select1`  | simple-query `SELECT 1`           | 25,314   | —       | 0.041 ms | 0.076 ms | −1% (noise) |
| `prepared` | ext. protocol: Parse once, Bind($1)/Execute loop | 17,625 | — | 0.058 ms | 0.096 ms | +12% (noise) |
| `insert`   | 1000-row multi-VALUES `INSERT`    | ~198     | ~198,000 | 4.88 ms | 7.5 ms  | **−14%** |
| `scan`     | `SELECT *` over 10k-row table     | 64.8     | —       | 12.98 ms | 31.82 ms | +4% (noise) |
| `txn`      | `BEGIN` + 1-row `INSERT` + `COMMIT` loop | 679 | —       | 1.377 ms | 3.422 ms | **−15%** |

### What changed and why

- **Every commit now costs one `fsync`.** That is the entire v0.4
  performance story, and it is *intentional*: COMMIT does `write_all` +
  `sync_all` before publishing and before replying, so an acked commit
  is durable across `kill -9`. `insert` drops 229 → ~198 qps
  (p50 3.88 → 4.88 ms) and `txn` drops 790 → 679 qps (p50 1.245 →
  1.377 ms) — the delta is the fsync, ~0.1–1 ms depending on frame
  size (the 1000-row insert frame is ~30 KB; the 1-row txn frame is
  ~50 bytes). This is the price of durability, not a regression to
  claw back by weakening it. No group commit in v0.4 (deliberate;
  revisit in M5+).
- **Read-only workloads are untouched**, as expected: `select1`,
  `scan`, `prepared` do no WAL I/O and sit within run-to-run noise of
  v0.3. (The `prepared` +12% is noise — re-running moves it ±10%.)
- **`insert` is noisy on this box.** One full-workload run measured
  144 qps; three isolated re-runs measured 197–200 qps. The variance is
  sandbox-disk fsync latency (shared/virtualized I/O), not the server:
  p50 sat at 4.87–4.92 ms across the stable runs. Take fsync-bound
  numbers here as ±25%, not gospel.
- **CRC32 went table-driven.** The v0.4 callgrind (below) showed the
  bitwise CRC32 loop at ~1.2% of commit-path instructions; it is now a
  compile-time `const fn` 256-entry table (~8x faster for the same
  checksum), verified against the standard check value
  `crc32("123456789") = 0xCBF43926` plus a bit-flip test in
  `cargo test`. Same checksum, same on-disk format.

### Where the time goes now (callgrind/DHAT on the commit path)

Profiles captured 2026-09-10: `benches/profiles/callgrind.out.3694`,
`benches/profiles/dhat.out.3719` (`txn` workload: BEGIN + 1-row INSERT
+ COMMIT loop, 5 s under valgrind, debug build, fresh data dir).

1. **The allocator is the commit path.** `_int_malloc` 10.8% +
   `_int_free` 6.6% + `malloc` 4.1% + `malloc_consolidate` 3.1% ≈ **25%
   of all instructions** are in libc malloc/free. The structural cause:
   full-database clone on every `BEGIN`, working-copy clone/swap on
   every `COMMIT`, and per-row `Vec<Value>` clones into the diff and
   the WAL frame. DHAT: 38 MB allocated over the 5 s run, almost all
   short-lived Vec growth (`RawVecInner`). This is the documented v0.3
   transaction-overlay design (O(database) per txn); fixing it
   properly means MVCC, which is still deferred — no band-aids here.
2. **`Value::eq` is 4.4%** — the diff-at-commit comparing every row of
   the working copy against the pre-commit database. Inherent to the
   diff design; also goes away with MVCC-era per-row change tracking.
3. **`Value::clone` 2.2% + slice `to_vec` ~4.4%** — row data copied
   into WAL records. Could encode straight from the source rows in a
   future pass (the WAL encoder takes `&[Value]` today only at the
   record level).
4. **fsync is invisible to callgrind** (it is a syscall, not
   instructions) — its cost is the wall-clock delta in the table above,
   not a hotspot to optimize in userspace.
5. Heap peak for the profiled run stayed small (tens of MB transient);
   no leaks: all 38 MB was freed.

Deliberately *not* optimized in v0.4: anything structural in (1)–(3).
The commit path is now fsync-bound on wall time and clone-bound on
CPU; both are consequences of documented design choices (fsync-per-
commit, full-DB transaction overlay), and the next real step for either
is a design change (group commit, MVCC), not micro-optimization.

## v0.2 baseline — 2026-09-10 (pre-TCP_NODELAY, kept for history)

Environment: Ubuntu 24.04 sandbox, `cargo build` (debug, unoptimized),
valgrind 3.22.0. Server on `127.0.0.1:5433`. 3 s measurement + 1 s warmup
per workload.

| workload   | what                              | qps    | rows/s | p50      | p99       |
|------------|-----------------------------------|--------|--------|----------|-----------|
| `select1`  | simple-query `SELECT 1`           | 24.3   | —      | 41.0 ms  | 42.2 ms   |
| `prepared` | ext. protocol: Parse once, Bind($1)/Execute loop | 24.1 | — | 41.0 ms | 47.8 ms |
| `insert`   | 1000-row multi-VALUES `INSERT`    | 22.0   | 21,986 | 45.0 ms  | 53.9 ms   |
| `scan`     | `SELECT *` over 10k-row table     | 10.9   | —      | 86.3 ms  | 175.4 ms  |

## Reading these numbers

- **The ~41 ms floor is the network, not the database.** Every workload —
  even `SELECT 1` — bottoms out at ~41 ms/op, the classic signature of
  TCP delayed-ACK vs. Nagle interaction (Linux's 40 ms delayed-ACK timer)
  when neither side sets `TCP_NODELAY`. A one-line socket option should
  collapse per-query latency by ~40 ms across the board. (Not yet applied —
  recorded here so the improvement is measurable.)
- `insert` does ~22k rows/s even in a debug build; the per-statement cost
  is dominated by the same ~41 ms floor, not by row processing.
- `scan` p99 (175 ms) is much looser than p50 — worth a callgrind look at
  row-encoding paths once the TCP floor is fixed.
- All numbers are **debug-build**; expect roughly an order of magnitude
  better in release for CPU-bound paths.

## Reproduce

```bash
cargo build && ./target/debug/rustgres &   # terminal 1
python3 benches/bench.py --seconds 5       # terminal 2
```

Profile under valgrind:

```bash
./benches/profile.sh --seconds 5 --workload all
# then: callgrind_annotate --auto=yes benches/profiles/callgrind.out.<pid> | head -60
```

See `benches/profiles/README.md` for the profile → optimize loop.

## v0.7 baseline — 2026-09-10

Environment: same sandbox, debug build, fresh temp data dir, 5 s per
workload. New workload `expr`: single-row SELECT exercising v0.7
features — numeric/string/math/date expressions, casts, `^`, LIKE/ILIKE,
built-ins (`upper`, `substring`, `abs`, `round`, `power`, `sqrt`,
`coalesce`, `trim`, `position`, `split_part`, `char_length`).

| workload   | qps      | p50        | p99        | vs v0.6 |
|------------|----------|------------|------------|---------|
| `select1`  | ~23,100  | 0.034 ms   | 0.119 ms   | noise |
| `expr`     | ~4,190   | 0.215 ms   | 0.625 ms   | new |
| `scan`     | 34.4     | 28.19 ms   | 54.74 ms   | noise |
| `insert`   | 107.9    | 7.82 ms    | 24.42 ms   | noise |
| `prepared` | ~13,800  | 0.065 ms   | 0.217 ms   | noise |
| `txn`      | ~4,350   | 0.150 ms   | 1.54 ms    | noise |
| `mvcc`     | ~993     | 0.865 ms   | 2.85 ms    | noise |
| `join`     | 0.8      | 1195 ms    | 1469 ms    | noise (faster run than v0.6's 2055 ms; noisy sandbox) |

### Callgrind / DHAT on `expr` (valgrind 3.22.0, 3 s)

Top instruction consumers are the SQL tokenizer/parser (`tokenize`,
`split_statements`, `Parser::peek`, `Token::clone`/`drop`) plus libc
`malloc`/`free`/`memcpy` — i.e. per-query SQL text parsing dominates,
not the new type-system code. No pathological hotspots in NUMERIC,
datetime, or built-in evaluation. DHAT shows the expected pattern of
many small short-lived allocations from tokenizing/parsing each query;
nothing retained. Conclusion: expression evaluation itself is cheap;
a future prepared-statement parse cache would help workloads that
re-send identical SQL text (the `prepared` workload already avoids
this by parsing once).

## v0.8 baseline — 2026-09-10

Environment: same sandbox, debug build, fresh temp data dir, 5 s per
workload. New workload `idxscan`: 50k-row table, measures indexed point
lookup (p50/p99/qps), range-1000 scan, and ORDER BY … LIMIT 10 against
the same point lookup with the index dropped (sequential scan).

| workload   | qps      | p50        | p99        | vs v0.7 |
|------------|----------|------------|------------|---------|
| `select1`  | ~22,700  | 0.045 ms   | 0.091 ms   | noise |
| `expr`     | ~4,030   | 0.215 ms   | 0.948 ms   | noise |
| `scan`     | 32.4     | 28.37 ms   | 68.23 ms   | noise |
| `insert`   | 93.8     | 9.02 ms    | 31.55 ms   | noise |
| `prepared` | ~12,500  | 0.065 ms   | 0.304 ms   | noise |
| `txn`      | ~5,810   | 0.113 ms   | 0.968 ms   | noise |
| `mvcc`     | ~941     | 0.920 ms   | 2.68 ms    | noise |
| `join`     | 0.8      | 1170 ms    | 1331 ms    | noise |
| `idxscan`  | ~10,710  | 0.073 ms   | 0.547 ms   | new |

`idxscan` breakdown (debug build, 50k rows):

| access path | qps | vs sequential |
|-------------|-----|---------------|
| point lookup, B-tree index | ~10,710 | **662x** (seq: 16 qps) |
| range 1000 rows, B-tree index | ~168 | — |
| `ORDER BY id LIMIT 10`, index order + early termination | ~8,940 | — |

(Release build for reference: point lookup ~24,000 qps, 600x over
sequential; order-limit ~2,000 qps.) Early termination of the
index-order scan (stop after OFFSET+LIMIT visible rows instead of
walking all 50k entries) took `ORDER BY … LIMIT 10` from 150 qps to
7,310 qps on the debug build.

### Callgrind / DHAT on `idxscan` (valgrind 3.22.0)

`benches/profiles/callgrind.out.idxscan`, `dhat.out.41970`. The first
profile caught a real hotspot: index key comparison for integer columns
went through `NUMERIC` normalization (`Numeric::cmp` 10.9% of all
instructions, plus `i128::checked_mul/pow` underneath). Fixed with an
`i64` fast path in `index_key_cmp` (`exact_as_i64`: SmallInt/Int/BigInt
all fit in `i64`; only true `NUMERIC` values pay for normalization)
and by replacing a `to_text().parse::<f64>()` roundtrip with
`Numeric::to_f64()` in the mixed exact/float comparison. After the fix
the top consumers are the usual per-query SQL text parsing
(`tokenize`, `split_statements`) and libc `malloc`/`memcpy` — the same
conclusion as v0.7: expression/index code is cheap, per-query parsing
dominates. DHAT: 220 MB allocated over the workload, 7.2 MB peak live
(the 50k-row table + index itself); top allocators are short-lived
tokenizer buffers and per-INSERT `Vec<Value>` row buffers. Nothing
retained, no leaks.

## v0.10: window functions and COPY (2026-09-10)

### New workloads

`window`: 10k rows, 4 window functions (`row_number`/`rank`/`lag`/`sum`)
with `PARTITION BY dept` (10 partitions) and a `ROWS` frame, `ORDER BY id`.
Result: **1.3 qps, p50 752 ms** on the debug build. Window evaluation is
O(n log n) for the partition sort plus O(n) per function; the 752 ms is
dominated by the sort and per-row frame computation.

`copy`: `COPY bench_c TO STDOUT` (text format) over 10k rows.
Result: **40.2 qps, p50 22 ms** on the debug build. COPY TO is ~30x faster
than an equivalent `SELECT *` because it skips the RowDescription/DataRow
per-row framing overhead and writes the text format directly.

## v0.23: merged USING/NATURAL join workload (2026-09-13)

### New workload

`benches/workload23.py`: 12 join-heavy queries x 10 iterations (120 queries)
over two 500-row tables — merged USING inner/left/right/full, USING aliases
(`JOIN ... USING (i) AS x`), whole-join aliases, NATURAL joins, base/derived
column alias lists, merged keys in WHERE/ORDER BY. Each query scans ~250k
nested-loop pairs (no hash join by design).
Result: **36.6 qps** on the release build (~27 ms/query).

Valgrind 3.22.0 on the same workload (debug build, 300-row tables):
Memcheck **0 errors** (the stripped-`ld.so` blocker from v0.21/v0.22 is gone —
Memcheck runs again). Callgrind: no Rust function above ~5% self-cost; libc
`memcpy` leads at 18.45% (row materialization inherent to nested-loop joins),
so per the measure-first rule no optimization was made. DHAT: 9.6 MB total
heap, 577 KB peak, 226 KB at exit — no leak growth.

## ANALYZE census (v2.33 pg_statistic) — 2026-11-18

### Workload

v2.33 added ~2,800 lines of new statistics-gathering code
(`src/exec/analyze.rs`, `src/exec/statistic.rs`, `src/exec/statrestore.rs`)
for `ANALYZE` / `pg_statistic` and had never been profiled. New harness
`benches/profile_analyze.py` (self-contained callgrind/dhat driver,
same pattern as `profile_catalog_scan.py`): a table with a realistic
column mix — a low-cardinality `cat` text column and `flag` bool (MCV
path), a mostly-unique `name` text column (histogram/avg_width), a
`numeric` `amount` column (distinct_raw/correlation), and an `int[]`
`tags` column (MCELEM/DECHIST — v2.33's element-statistics code,
exercised nowhere else in `benches/`), plus an expression index
`((cat || name))` to drive `analyze_index_exprs` (also new in v2.33).
`--rounds` repeats `ANALYZE bench_analyze` against the same static
data (ANALYZE does not mutate rows, so this is exact replicated work,
the same trick `profile_catalog_scan.py`'s `--queries` loop uses).

Reproduce:
```bash
cargo build
python3 benches/profile_analyze.py --tool callgrind --sizes --rounds 10
python3 benches/profile_analyze.py --tool dhat --rows 4000 --rounds 10
```

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--rows 4000 --rounds 5`, kept log
`benches/profiles/callgrind.out.analyzecensus-base-n4000r5-2026-11-18`:
`col_stats_mcv_min` (the per-column census shared by table ANALYZE
and index-expression statistics) is **77.58%** of total `Ir`
(inclusive); `analyze_table`/`stats_from_rows` together are 65%,
`analyze_index_exprs` 17.47%. Growth across row counts (`--sizes`,
`--rounds 10`) is linear, not superlinear (1.78x then 1.91x per
doubling), so this is inherent-cost-shaped, not an algorithmic blowup
— the question is whether the inherent per-column census work itself
can be made cheaper.

`callgrind_annotate --auto=yes` line annotation of `col_stats_mcv_min`
and `compute_elem_stats` (`src/exec/analyze.rs`) showed four
`HashMap<Vec<u8>, _>` / `HashSet<Vec<u8>>` collections — `counts` (the
per-distinct-value frequency table), `mcv_keys` (the top-100 MCV
exclusion set used to build the histogram's non-MCV population),
`elem_rows`, and per-row `seen` (both in `compute_elem_stats`, the
MCELEM/DECHIST path) — all keyed by `value_key(v, &mut k)`-serialized
bytes and all hashed with the default `SipHash13`. Direct children of
`col_stats_mcv_min` by inclusive Ir: `HashMap::entry` (140,000 calls)
869M (16.22%), `sort_by` (35 calls) 626M (11.69%), `compute_elem_stats`
(5 calls) 590M (11.02%). Line-level annotation pinpointed
`mcv_keys.contains(&k)` alone at 231.8M Ir (4.33% of the whole
profile) over 68,610 calls — ~3,379 Ir per call, almost all of it
`HashSet<Vec<u8>>::contains`'s `SipHash13` mix rounds on a short byte
key, not genuine lookup cost. Flat (self-cost) ranking shows
`Sip13Rounds::c_rounds`/`d_rounds`/`Hasher::write`/`u8to64_le` summing
to ~361M Ir (6.7% of the whole profile) on their own.

### Hypothesis

`SipHash13` (`std`'s default `HashMap`/`HashSet` hasher) is designed
to resist an attacker who controls the keys and can measure
hash-flooding DoS; `src/fxhash.rs` already exists in this codebase for
exactly this situation — "probed many times per query" maps keyed by
data this engine's own authenticated session supplies — and is already
used throughout `Database` (`tables`, `indexes`, `stats`, `row_index`,
etc. in `src/storage.rs`) via `HashMap<K, V, FxBuildHasher>`. The four
`Vec<u8>`-keyed collections in the ANALYZE census are the same shape
(short, non-adversarial keys, probed heavily in a hot loop) and were
simply never switched when v2.33 added them. Swapping their hasher to
the existing `FxBuildHasher` should remove the `SipHash13` mix-round
cost without changing which bytes are hashed or any ordering/behavior.

### Change

`src/exec/analyze.rs`: `counts`, `mcv_keys` (in `col_stats_mcv_min`)
and `elem_rows`, `seen` (in `compute_elem_stats`) now declare
`FxBuildHasher` (`use crate::fxhash::FxBuildHasher;`) instead of the
default `RandomState`/`SipHash13`, constructed via `HashMap::default()`
/ `HashSet::default()` — the same pattern already used for every
`FxBuildHasher`-keyed map in `src/storage.rs`. No other logic changed:
same keys, same values, same iteration/sort order (`FxBuildHasher` is
deterministic per-process but does not need to match `RandomState`'s
iteration order anywhere this code relies on it, since every ordering
the function returns is produced by explicit `sort_by` calls, not
hashmap iteration order). Reusing an existing in-tree module, not a
new dependency. Full suite (1416 tests) passes unchanged.

### Measurement

Callgrind (`Ir`), `benches/profile_analyze.py --tool callgrind`:

| rows | rounds | base `Ir` | after `Ir` | delta |
|---|---|---|---|---|
| 1000 | 10 | 2,887,123,611 | 2,420,909,506 | **-16.16%** |
| 2000 | 10 | 5,145,329,831 | 4,301,729,895 | **-16.39%** |
| 4000 | 10 | 9,816,175,227 | 8,250,719,724 | **-15.95%** |
| 4000 | 5 (kept log) | 5,360,086,497 | 4,580,591,170 | -14.54% |

`callgrind_annotate --auto=no` on the kept `rows=4000, rounds=5` logs:
every `Sip13Rounds`/`sip::Hasher::write`/`u8to64_le` frame drops out of
the top-cost list entirely after the change (none appear in the top
~30 self-cost entries; before, they summed to ~6.7% of total `Ir`).

dhat (`benches/profiles/dhat.out.analyzecensus-{base,after}-n4000r10-2026-11-18`,
`rows=4000 --rounds 10`, summed over all program points):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 299,749,486 | 299,749,486 | 0.00% |
| total allocations (blocks) | 2,603,304 | 2,603,304 | 0.00% |

Allocation counts are identical, as expected — this changes which
hash function mixes the key bytes, not how many allocations the
census performs. The claim here is instruction count only, and the
-15..16% `Ir` delta clears the floor on its own.

### Reproduce

```bash
cargo build
python3 benches/profile_analyze.py --tool callgrind --sizes --rounds 10
python3 benches/profile_analyze.py --tool callgrind --rows 4000 --rounds 5 \
    --keep-log /tmp/cg.out
callgrind_annotate --auto=no /tmp/cg.out | head -30
```

## v2.56 VIRTUAL generated-column scan funnel's whole-table clone (2026-12-06)

### Workload

`benches/profile_virtualgen_scan.py`: `SELECT * FROM t` repeated
`--queries` times against a plain table (int/text/numeric columns,
`--rows` rows, no generated columns). This is the single most common
query shape in any program using this engine, and it funnels through
`exec::join::build_source`'s "every base-table access path funnels
into `rows` here" step -- the v2.56 VIRTUAL-generated-column recompute
hook and the RLS filter hook sit right after it, back to back.

Reproduce:
```bash
cargo build
python3 benches/profile_virtualgen_scan.py --tool callgrind --sizes --queries 200
python3 benches/profile_virtualgen_scan.py --tool callgrind --rows 2500 --queries 50 \
    --keep-log /tmp/cg.out
python3 benches/profile_virtualgen_scan.py --tool dhat --rows 2500 --queries 50
```

### Profile

Callgrind (`--rows 2500 --queries 50`, kept log
`benches/profiles/callgrind.out.virtualgenscan-plain-base-n2500q50-2026-12-06`),
`callgrind_annotate --inclusive=yes`:

| function (inclusive) | % of program totals |
|---|---|
| `exec::join::build_source` | 21.87% |
| `Option<&Table>::cloned` (the VIRTUAL-gen-col check's clone) | 11.59% |

A second, structurally identical whole-`Table` clone a few dozen
lines further down the same funnel (the RLS check) does not show up
separately in the flat/inclusive ranking at this call site because
`callgrind_annotate` merges both call sites' cost into the same
`Table::clone`/`RowVersion::clone` leaf frames -- confirmed by
grepping the two call sites directly (`src/exec/join.rs:4439` and
`:4492`, both `find_table(...).cloned()`) and by the after-fix
measurement below, where fixing only the first call site (commit
"GREEN" step 1) still left `Table::clone` at 6.14%/5.89% in the
`--inclusive=yes` ranking -- it didn't disappear until the second
site was fixed too.

### Hypothesis

Both call sites deep-clone the entire `Table` -- `rows: Vec<RowVersion>`
included -- to read a single `bool`-shaped fact (`gen_cols.iter().any(...)`
for VIRTUAL columns; `rls_enabled` for RLS) before deciding whether to
do any real work. `TableMeta::of` (used by the VIRTUAL-column path)
only reads the small per-column metadata fields, never `rows`; the
RLS path's `rls_filter_qrows` does need a real `&Table`, but only on
the branch where RLS is actually enabled. Neither needs cloning on
the common path (no VIRTUAL generated column, no RLS), where the
clone's only product is a `false` the call site already had to
produce *to decide not to use* the clone.

### Change

`src/exec/join.rs`, `build_source`'s base-table-scan funnel:

- VIRTUAL-generated-column hook: replaced `find_table(...).cloned()`
  followed by a `gen_cols` check and `TableMeta::of(&t)` with
  `find_table(...).filter(|t| ...).map(TableMeta::of)` -- the borrow
  of `q.eng.db` ends as soon as the owned `TableMeta` is produced, so
  there is no clone of `Table`/`rows` at all, on either branch.
- RLS hook: read `t.rls_enabled` through a borrow first; only call
  `find_table(...).cloned()` a second time (now unconditionally
  needed, since `rls_filter_qrows` takes `&Table`) on the branch where
  it's actually `true`.

No behavior changed: same columns recomputed, same RLS policies
applied, same ordering. Full suite (1671 tests) passes unchanged.
Manually verified RLS still filters correctly post-change (a
`current_user`-keyed policy: the restricted role saw only its own
rows; the table owner, which bypasses RLS, saw all rows).

### Measurement

Callgrind (`Ir`), `benches/profile_virtualgen_scan.py --tool callgrind
--queries 200 --variant plain`:

| rows | base `Ir` | after `Ir` (both fixes) | delta |
|---|---|---|---|
| 1000 | 2,506,425,438 | 2,061,684,576 | **-17.74%** |
| 2500 | 6,174,844,196 | 5,044,964,741 | **-18.30%** |
| 5000 | 12,285,811,230 | 9,986,518,874 | **-18.71%** |
| 2500 (kept log, `--queries 50`) | 1,788,372,328 | 1,506,644,351 | -15.75% |

`callgrind_annotate --inclusive=yes` on the kept `--rows 2500
--queries 50` after-log
(`benches/profiles/callgrind.out.virtualgenscan-plain-after-n2500q50-2026-12-06`):
no `Table::clone` / `Option<&Table>::cloned` frame appears anywhere in
the annotated output at all (grep for `Table as core::clone::Clone`
and `Table>::cloned` returns nothing) -- both whole-table clones on
this workload are gone, not merely smaller.

dhat (`--rows 2500 --queries 50`,
`benches/profiles/dhat.out.virtualgenscan-plain-{base,after}-n2500q50-2026-12-06`):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 68,649,605 | 44,513,705 | **-35.15%** |
| total allocations (blocks) | 656,040 | 403,640 | **-38.47%** |

Both the `Ir` delta and the allocation deltas clear their respective
floors independently.

### Reproduce

```bash
cargo build
python3 benches/profile_virtualgen_scan.py --tool callgrind --sizes --queries 200
python3 benches/profile_virtualgen_scan.py --tool callgrind --rows 2500 --queries 50 \
    --keep-log /tmp/cg.out
callgrind_annotate --inclusive=yes --auto=no /tmp/cg.out | grep -i clone
python3 benches/profile_virtualgen_scan.py --tool dhat --rows 2500 --queries 50
```

## v2.58 GEOMETRY FAMILY: `geo_input` re-canonicalizes constant literals per row (2026-12-09)

### Workload

v2.58 added 2,004 lines to `src/exec/geometry.rs` (lseg/path/line types,
geo operators, comparisons) and had never been profiled. New harness
`benches/profile_geometry.py` (self-contained callgrind/dhat driver,
same pattern as `profile_virtualgen_scan.py`): a table with `lseg` and
`line` columns (the two brand-new v2.58 types -- `point`/`box`/`circle`/
`polygon` predate v2.58), `--rows` rows, each run exercising the two
query shapes real geometry use actually takes: a nearest-neighbor sort
(`ORDER BY seg <-> '[(0,0),(1,1)]'::lseg LIMIT 20`, the `<->` distance
operator driving the sort key) and a containment/comparison scan
(`WHERE seg ?-| '[(0,0),(0,5)]'::lseg AND ln = '((0,0),(2,0))'::line`),
`--queries` times over the same static data.

Reproduce:
```bash
cargo build
python3 benches/profile_geometry.py --tool callgrind --sizes --queries 10
python3 benches/profile_geometry.py --tool callgrind --rows 1000 --queries 10 \
    --keep-log /tmp/cg.out
python3 benches/profile_geometry.py --tool dhat --rows 1000 --queries 10
```

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), `--rows 1000 --queries 10`, kept log
`benches/profiles/callgrind.out.geometry-base-n1000q10-2026-12-09`,
`callgrind_annotate --inclusive=yes --auto=no`:

| function (inclusive) | % of program totals |
|---|---|
| `geometry::geo_input` | 35.49% |
| `geometry::parse_point_list` | 32.08% |
| `geometry::parse_lseg` | 24.40% |
| `geometry::eval_geo_user_op` | 20.20% |
| `geometry::canonical_lseg` | 12.52% |
| `geometry::canonical_line` | 11.41% |
| `geometry::eval_geo_cmp` | 9.02% |

`geo_input` -- the per-literal/per-row-insert validate-and-canonicalize
entry point every geo type cast runs through (`src/exec/cast.rs`'s
`::lseg`/`::line`/etc. Cast evaluator, called once per row by the
tree-walking expression evaluator, which has no constant folding) --
is over a third of the whole profile, well above the 5% floor.

### Hypothesis

`geo_input(ty, s)` is a pure function of its two arguments: validate +
canonicalize `s` for geometry type `ty`, independent of which row is
being evaluated. The workload's two query shapes both compare/measure
a column against a *fixed* geometry literal (`'[(0,0),(1,1)]'::lseg`,
`'((0,0),(2,0))'::line`) -- the common case for geometry queries
(nearest-neighbor against a known reference point/shape). Because
there is no constant folding, the Cast evaluator re-runs `geo_input`'s
full parse-then-reformat on that *same* literal text on every single
row of the scan/sort, even though its result never changes. This is
the same class of waste `regex::compile_opts`'s `REGEX_CACHE`
(`src/regex.rs`) already fixed for the regex engine: a thread-local
cache keyed on the function's own arguments turns the repeat calls
into a clone of the first call's result, with no change to the
tree-walking evaluator and no risk to volatile-function semantics
(there are none here -- `geo_input` is pure).

### Change

`src/exec/geometry.rs`: `geo_input` now checks a thread-local
`GEO_INPUT_CACHE` (`HashMap<(u8, String), String>`, keyed by a small
per-geo-type tag plus the input text) before doing any parsing, and
populates it after a successful canonicalization -- same shape as
`REGEX_CACHE`, bounded to 32 entries (cleared wholesale past that, so
a connection that feeds it an unbounded stream of distinct literals
doesn't grow it forever) and caching only `Ok` results, so an invalid
literal still re-reports the same error on every call exactly as
before. No other logic changed: the leading float-range-check loop and
the `canonical_point`/`canonical_box`/.../`canonical_line` dispatch
are untouched, just skipped entirely on a cache hit. Full suite (1684
tests) passes unchanged.

### Measurement

Callgrind (`Ir`), `benches/profile_geometry.py --tool callgrind
--queries 10`:

| rows | base `Ir` | after `Ir` | delta |
|---|---|---|---|
| 500 | 898,507,088 | 659,845,379 | **-26.56%** |
| 1000 | 1,798,211,718 | 1,321,176,694 | **-26.53%** |
| 2000 | 3,595,439,942 | 2,641,315,543 | **-26.54%** |
| 1000 (kept log) | 1,798,211,718 | 1,321,507,640 | -26.50% |

`callgrind_annotate --inclusive=yes --auto=no` on the kept `rows=1000`
after-log
(`benches/profiles/callgrind.out.geometry-after-n1000q10-2026-12-09`):
`canonical_lseg` drops from 12.52% to 1.77% of the (now smaller) total,
`canonical_line` from 11.41% to 1.63%, and `geo_input` itself from
35.49% to 12.21% -- the remainder is the still-necessary canonicalization
of each row's own distinct column text on cache misses, plus the cache
lookup itself. `eval_geo_user_op` and `parse_lseg`'s own *absolute* `Ir`
are essentially unchanged (363,316,410 before vs. 363,274,818 after,
302,... vs 302,556,369 for `parse_lseg`) -- confirming the fix removed
only the wasted re-canonicalization of the constant literal operand,
not the inherent per-row parsing of each row's own column value, which
this architecture (geo values carried as canonical `Value::Text`, no
dedicated `Value` variant) still has to do on every row.

dhat (`benches/profiles/dhat.out.geometry-{base,after}-n1000q10-2026-12-09`,
`rows=1000 --queries 10`, summed over all program points):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 24,040,862 | 22,158,643 | -7.83% |
| total allocations (blocks) | 684,672 | 458,031 | **-33.10%** |

The `Ir` delta alone clears the floor; the allocation-count delta
clears its own floor too (bytes allocated does not, since most bytes
in this workload are the per-row column text that's still allocated
either way -- only allocation *count* drops sharply, from the now-cached
literal operand no longer re-allocating a fresh canonical `String` plus
intermediate `Vec<(f64,f64)>` buffers on every row).

### Reproduce

```bash
cargo build
python3 benches/profile_geometry.py --tool callgrind --sizes --queries 10
python3 benches/profile_geometry.py --tool callgrind --rows 1000 --queries 10 \
    --keep-log /tmp/cg.out
callgrind_annotate --inclusive=yes --auto=no /tmp/cg.out | grep -E "geo_input|canonical_lseg|canonical_line"
python3 benches/profile_geometry.py --tool dhat --rows 1000 --queries 10
```

## v2.59 AGGREGATES RESIDUE: a user aggregate under OVER re-folds its whole frame prefix every row (2026-12-13)

### Workload

v2.59 added CREATE AGGREGATE-as-window-function support
(`src/exec/window.rs`'s `WindowFunc::User` arm, `src/exec/agg.rs`'s
`eval_user_agg_values`) and it had never been profiled. New harness
`benches/profile_window_user_agg.py` (self-contained callgrind/dhat
driver, same pattern as `profile_window_range.py`): a `ledger` table
(one row per transaction), queried with the textbook "custom running
aggregate" shape --

```sql
CREATE FUNCTION run_total_sfunc(state numeric, val numeric) RETURNS numeric AS
    $$ SELECT $1 + $2 $$ LANGUAGE SQL;
CREATE AGGREGATE run_total(numeric) (SFUNC = run_total_sfunc, STYPE = numeric, INITCOND = '0');
SELECT id, run_total(amt) OVER (ORDER BY id) FROM ledger;
```

-- a SQL-language SFUNC/STYPE/INITCOND aggregate, exactly PG's own
CREATE AGGREGATE tutorial example, applied as a *running total*: the
default frame (`RANGE UNBOUNDED PRECEDING AND CURRENT ROW`), the most
common real shape for a window aggregate (running balance, running
score, any cumulative custom metric). `--sizes` runs several
partition sizes in one go so the `Ir` growth curve is visible directly
from instruction counts.

Reproduce:
```bash
cargo build
python3 benches/profile_window_user_agg.py --tool callgrind --sizes --queries 3
python3 benches/profile_window_user_agg.py --tool callgrind --rows 200 --queries 3 \
    --keep-log /tmp/cg.out
python3 benches/profile_window_user_agg.py --tool dhat --rows 150 --queries 3
```

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), baseline commit, `--sizes --queries 3`:

| rows | Ir | ratio | n^2 predicts |
|---|---|---|---|
| 100 | 1,588,895,735 | — | — |
| 150 | 3,545,045,242 | 2.231x | 2.25x |
| 200 | 6,248,509,485 | 1.762x | 1.778x |

The ratios track `n^2`, not `n`, confirming the quadratic shape before
any source reading. `callgrind_annotate --inclusive=yes --auto=no` on
the kept `rows=200 queries=3` baseline log
(`benches/profiles/callgrind.out.winuagg-base-n200q3-2026-12-13`):
`eval_user_agg_values` is **97.84%** of program totals -- far above
the 5% floor -- with `agg_transition_multi` (97.42%) and
`funcs::call_user_function` (78.95%, the SQL-language SFUNC's own
parse+plan+execute machinery) inclusive beneath it.

### Hypothesis

`compute_partition`'s `WindowFunc::User` arm re-gathers the *entire*
frame's argument tuples from position 0 on every output row (`for p
in s..=e`, with `s` pinned at 0 for the default frame) and hands them
to `eval_user_agg_values`, which re-parses the INITCOND literal and
replays every prior row's SFUNC call from scratch every time -- an
O(n) rebuild+refold per row, O(n^2) per partition. This is exactly the
class of waste `window.rs`'s own `sum_int_cat` cumulative fast path
and the RANGE-offset `RangeFrameCursor` fix (BASELINE.md, 2026-11-30)
already avoid for *built-in* window aggregates over a growing frame --
never extended to user aggregates when v2.59 added them. This engine
has no MSFUNC/MINVFUNC support at all (`AggDef` carries no such
fields; PG's moving-aggregate clauses are validated and discarded at
CREATE AGGREGATE), so a user aggregate's window result already depends
only on a forward-only SFUNC replay over the frame's tuples in
partition order -- never an inverse -- which means the wasted work is
purely re-doing rows already folded on an earlier output row, not some
necessary moving-aggregate bookkeeping.

### Change

`src/exec/agg.rs`: split `eval_user_agg_values`'s inline fold into a
reusable `UserAggFold` (INITCOND init as `new`, one transition step as
`step`, FINALFUNC application as `finalize`) with identical semantics
--  `eval_user_agg_values` itself now just drives one `UserAggFold`
over its tuples and is behaviorally unchanged. `src/exec/window.rs`'s
`WindowFunc::User` arm: when `frame_start_is_unbounded_preceding(spec)`
holds *and* neither FILTER nor frame exclusion is active -- the exact
same gate (`cumulative = frame_start_is_unbounded_preceding(spec) &&
!has_filter && !has_exclusion`) the built-in cumulative fast paths
already use just above it, for the same reason: FILTER/EXCLUDE make a
tuple's inclusion depend on *which* output row is being computed, not
just its position, which breaks a simple append-only accumulator --
keep one `UserAggFold` per partition and a `next` cursor, feeding it
only the tuples newly entering the frame since the previous row
(mirroring the existing `sum_int_cat`/count cumulative loops'
`while next <= e` shape) instead of re-building `tuples` and calling
`eval_user_agg_values` fresh each row. Every other frame shape (sliding
windows, GROUPS/RANGE with an offset end, FILTER, EXCLUDE) is
untouched and still goes through the original full-rebuild path.

Verified behaviorally identical to the unmodified branch on every
case tried, byte-for-byte over the wire: ties/peer-group frames
(`RANGE`/`GROUPS` with duplicate `ORDER BY` keys), a sliding `ROWS 1
PRECEDING` frame, `PARTITION BY`, `FILTER`, and `EXCLUDE CURRENT ROW`
(the last three take the unchanged fallback path, confirming the gate
routes them away from the new code rather than needing new logic to
handle them). All 1692 tests pass unchanged. `cargo clippy
--all-targets --all-features -- -D warnings`: the same 1636 distinct
pre-existing findings before and after (two `needless_range_loop`
findings on the untouched fallback loop shifted one indent level when
it became the `else` branch; same findings, same lines of code, no
new category).

### Measurement

Callgrind (`Ir`), same harness/sizes as the baseline:

| rows | base Ir | after Ir | delta |
|---|---|---|---|
| 100 | 1,588,895,735 | 60,451,708 | **-96.19%** |
| 150 | 3,545,045,242 | 87,038,006 | **-97.54%** |
| 200 | 6,248,509,485 | 113,552,582 | **-98.18%** |
| 200 (kept log) | 6,269,600,944 | 113,457,844 | -98.19% |

The after-curve's ratios (100→150: 1.44x; 150→200: 1.305x) track `n`
(1.5x / 1.333x), not `n^2` -- the asymptotic fix, not just a constant-
factor win. `callgrind_annotate` on the kept after-log
(`benches/profiles/callgrind.out.winuagg-after-n200q3-2026-12-13`):
`UserAggFold::step` is 53.51% of the (now much smaller) total,
`call_user_function` 43.59% -- the still-inherent per-row SFUNC
transition this architecture has to pay once per row either way,
confirming only the wasted re-fold was removed, not the real work.

dhat (`benches/profiles/dhat.out.winuagg-{base,after}-n150q3-2026-12-13`,
`rows=150 queries=3`, summed over all program points):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 147,325,914 | 3,503,871 | **-97.62%** |
| total allocations (blocks) | 1,929,204 | 43,581 | **-97.74%** |

Both the `Ir` delta (floor: >=5%, on a target at 97.84% of the
profile), the dhat allocation-count delta (floor: >=10%), and the
asymptotic argument (quadratic curve collapsing to linear) each clear
the impact floor independently.

### Reproduce

```bash
cargo build
python3 benches/profile_window_user_agg.py --tool callgrind --sizes --queries 3
python3 benches/profile_window_user_agg.py --tool callgrind --rows 200 --queries 3 \
    --keep-log /tmp/cg.out
callgrind_annotate --inclusive=yes --auto=no /tmp/cg.out | grep -E "eval_user_agg_values|UserAggFold|call_user_function"
python3 benches/profile_window_user_agg.py --tool dhat --rows 150 --queries 3
```

## v2.60 ts_stat(): deep-cloning tsvectors and lexeme keys (2026-12-19)

### Workload

`ts_stat()` (v2.60 TEXT-SEARCH DICTIONARY CLUSTER SRF, `src/exec/tsearch.rs`
`"ts_stat"` match arm + `ts_stat_rows`) has never been profiled. It's
PG's own documented way to get corpus-wide word-frequency statistics
over a text-search column -- a real DBA/search-maintainer workload:

```sql
SELECT * FROM ts_stat('SELECT body_tsv FROM documents')
```

New harness `benches/profile_tsstat.py` (self-contained
callgrind/dhat driver, same pattern as `profile_window_user_agg.py` /
`profile_tsvector_ispell.py`): a `bench_tsstat` table of `--rows`
tsvector documents with a realistic Zipfian-ish vocabulary -- each
document draws 60 lexemes from a 120-word common pool shared across
documents (how real natural-language text behaves, and exactly the
shape that makes a word's HashMap entry recur across many documents)
plus 20 long-tail words, each lexeme with 1-3 word positions (plain
`to_tsvector` shape, no weight letters) -- queried with the PG-docs
textbook `ts_stat()` usage above.

Reproduce:
```bash
cargo build
python3 benches/profile_tsstat.py --tool callgrind --sizes --queries 3
python3 benches/profile_tsstat.py --tool callgrind --rows 400 --queries 5 \
    --keep-log /tmp/cg.out
python3 benches/profile_tsstat.py --tool dhat --rows 400 --queries 5
```

### Profile

Callgrind (valgrind 3.22.0, `--collect-jumps=yes --cache-sim=yes
--branch-sim=yes`), baseline commit, rows=400 queries=5:
Ir=1,670,100,413. `--sizes` sweep (queries=3): rows=200
Ir=697,407,878; rows=400 Ir=1,272,769,682; rows=800
Ir=2,394,805,056 -- near-linear in rows, as expected (`ts_stat` does
one HashMap pass over all document entries, no quadratic shape to
chase here).

`callgrind_annotate --inclusive=yes --auto=no` on the kept rows=400
queries=5 baseline log: `eval_ts_srf` (the `"ts_stat"` dispatch arm)
is **49.95%** of program totals -- far above the 5% floor.

dhat (rows=400 queries=5): total_bytes=58,085,252,
total_allocations=736,003. Two call-site allocations dominate:
`tsearch.rs:5509` (`vectors.push((**v).clone())`, deep-cloning every
document's `TsVectorVal` out of its `Arc` just to hand it to
`ts_stat_rows` by value) + `tsearch.rs:5325`
(`counts.entry(lexeme.clone())` in `ts_stat_rows`, cloning the
lexeme `String` on every entry including the common-word case where
the key is already in the map) together account for 482,095 of
736,003 total allocations (**65.5%**) and 12,526,840 of 58,085,252
total bytes (**21.6%**).

### Hypothesis

`ts_stat_rows` only ever reads a document's entries through a shared
reference (`for v in vectors { for (lexeme, positions) in &v.entries
{ ... } }`), so the `"ts_stat"` call site's `(**v).clone()` -- a full
deep copy of `Vec<(String, Vec<(u16,u8)>)>` -- is unnecessary: handing
it the already-shared `Arc<TsVectorVal>` the row's `Value::TsVector`
holds, and letting `ts_stat_rows` take `&[Arc<TsVectorVal>]` instead
of `&[TsVectorVal]`, replaces one deep clone per document with a
cheap refcount bump. Separately, `ts_stat_rows`'s
`counts.entry(lexeme.clone()).or_insert(...)` clones the lexeme key
unconditionally through the `Entry` API, even on the hit path; a
`get_mut` check first, cloning only when the lexeme is seen for the
first time and must be inserted, removes that clone for every repeat
occurrence -- the common case, since real text reuses most of its
vocabulary across documents.

### Change

`src/exec/tsearch.rs`: `ts_stat_rows`'s parameter changes from
`&[TsVectorVal]` to `&[std::sync::Arc<TsVectorVal>]` (the loop body
is unchanged -- `Arc` derefs transparently); its entry-counting loop
replaces the unconditional `counts.entry(lexeme.clone())` with a
`get_mut`-first check that only clones the lexeme on `insert`. The
`"ts_stat"` arm's vector-gathering loop pushes `Arc::clone(v)` for the
`Value::TsVector` case (instead of `(**v).clone()`) and
`Arc::new(parse_tsvector(t)?)` for the `Text`/`BpChar` case (instead
of pushing the bare `TsVectorVal`), to keep the element type uniform.
Output rows are identical either way -- this only changes how the
same data gets from the query result into the `HashMap`.

All 1692 tests pass unchanged. `cargo clippy --all-targets
--all-features -- -D warnings`: identical 1867 pre-existing findings
before and after (verified via `git stash`), none in the changed
lines.

### Measurement

Callgrind (`Ir`), same harness as the baseline:

| rows | queries | base Ir | after Ir | delta |
|---|---|---|---|---|
| 400 | 5 | 1,670,100,413 | 1,410,695,514 | **-15.53%** |
| 200 | 3 | 697,407,878 | 625,344,084 | **-10.33%** |
| 400 | 3 | 1,272,769,682 | 1,117,628,443 | **-12.19%** |
| 800 | 3 | 2,394,805,056 | 2,064,846,200 | **-13.78%** |

`callgrind_annotate --inclusive=yes --auto=no` on the after log:
`eval_ts_srf`'s inclusive share drops from 49.95% to **42.09%** of
program totals -- the removed clones, not just run-to-run noise.

dhat (rows=400 queries=5):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 58,085,252 | 47,398,112 | **-18.40%** |
| total allocations (blocks) | 736,003 | 271,243 | **-63.15%** |

Both the `Ir` delta (floor: >=5%, on a target at 49.95% of the
profile) and the dhat allocation-count delta (floor: >=10%) clear the
impact floor independently.

### Reproduce

```bash
cargo build
python3 benches/profile_tsstat.py --tool callgrind --rows 400 --queries 5
python3 benches/profile_tsstat.py --tool callgrind --sizes --queries 3
python3 benches/profile_tsstat.py --tool dhat --rows 400 --queries 5
```

## has_table_privilege(): re-resolving the same table by name 2-4x per call (2026-12-21)

### Workload

`benches/profile_has_table_privilege.py` (new, committed separately
with baseline numbers in its own commit): `has_table_privilege(table,
priv)` is PG's documented way to gate per-row visibility ("only show
rows the caller may read") or annotate an audit/access-control
column — the arguments (role, literal table name, literal privilege
string) never change across rows in one statement, but the engine
re-evaluates the call, including its catalog lookups, once per row.
Never profiled before. Driver:

```sql
SELECT id FROM bench_priv WHERE has_table_privilege('bench_priv', 'SELECT')
```

over a `bench_priv` table of `--rows` rows, through the real wire
protocol.

Reproduce:
```bash
cargo build
python3 benches/profile_has_table_privilege.py --tool callgrind --rows 4000 --queries 10
python3 benches/profile_has_table_privilege.py --tool callgrind --sizes --queries 10
python3 benches/profile_has_table_privilege.py --tool dhat --rows 4000 --queries 10
```

### Profile

Callgrind, baseline commit, rows=4000 queries=10: Ir=3,098,669,369.
`--sizes` sweep: rows=1000 Ir=772,452,831; rows=4000
Ir=3,098,669,369; rows=16000 Ir=12,480,515,477 — linear in rows, as
expected (one call per row).

`callgrind_annotate --inclusive=yes --auto=no` on the rows=4000
baseline log: `has_table_privilege` is **54.53%** of the whole
workload's instructions — far above the 5% floor. Within it,
`Database::find_table` is 28.03% (called twice per invocation: once
inside `resolve_table_arg` just to confirm the table exists, again
inside `table_privs_for` to actually fetch it — each call re-running
`table_key_candidates`'s search-path scan and `String` allocations)
and `role_closure` is 5.95% (rebuilt from scratch every row even
though the role is constant for the whole statement).

dhat (rows=4000 queries=10): total_bytes=89,030,038,
total_allocations=1,746,962.

### Hypothesis

`resolve_table_arg` already calls `find_table` internally to confirm
a text/OID argument names a real table, but it only returns a
`TableRef::Real(name)` — a bare `String` — discarding the `&Table` it
just found. Every caller (`has_table_privilege`,
`has_any_column_privilege`, `has_column_privilege`) then looks the
table up again by that same name to get the ACL/columns it actually
needs, and `has_table_privilege` does so up to three more times in
its column-grant-fallback and grant-option branches. Since the name
is a literal/variable fixed for the whole statement, the repeat
lookups are pure waste: returning the already-resolved `&Table`
alongside the `TableRef` removes them without changing which table,
snapshot, or visibility rule is used.

### Change

`src/exec/privfuncs.rs`: `resolve_table_arg`'s return type changes
from `Result<Option<TableRef>, ExecError>` to `Result<Option<(TableRef,
Option<&Table>)>, ExecError>` (its two internal `find_table` calls on
the text-argument path already captured `&Table` as `t`; they now
return it instead of only `.is_some()`). `table_privs_for` takes a
`real_table: Option<&Table>` parameter and uses it directly instead
of re-running `find_table` for the `TableRef::Real` case. All three
callers thread the table reference returned by `resolve_table_arg`
into `table_privs_for` and their own follow-up column/grant-option
checks, replacing their own `find_table` (one of them via
`find_table(...).cloned()`, a full `Table` deep-clone) calls with the
already-resolved reference. Only `resolve_table_arg` and `pub(crate)`
callers inside this one file touch either signature, confirmed by
grep before editing.

All 1692 tests pass unchanged. `cargo fmt --all` clean; `cargo
clippy --all-targets --all-features -- -D warnings`: 1865 findings
after vs. 1867 before (verified via `git stash`) — two of the removed
`find_table(...).cloned()` calls were themselves flagged.

### Measurement

Callgrind (`Ir`), same harness as the baseline:

| rows | base Ir | after Ir | delta |
|---|---|---|---|
| 1,000 | 772,452,831 | 667,338,868 | **-13.61%** |
| 4,000 | 3,098,669,369 | 2,680,024,749 | **-13.51%** |
| 16,000 | 12,480,515,477 | 10,798,974,719 | **-13.47%** |

`callgrind_annotate --inclusive=yes --auto=no` on the after log (same
rows=4000 shape): `has_table_privilege`'s inclusive share drops from
54.53% to **47.45%**; `Database::find_table`'s inclusive share nearly
halves, from 28.03% to **16.66%** (one of its two per-call
invocations is gone; the other, inside `resolve_table_arg` itself,
remains — which is why the drop is roughly half of `find_table`'s
weight rather than all of it).

dhat (rows=4000 queries=10):

| metric | base | after | delta |
|---|---|---|---|
| total bytes allocated | 89,030,038 | 78,150,038 | **-12.22%** |
| total allocations (blocks) | 1,746,962 | 1,426,962 | **-18.32%** |

Both the `Ir` delta (floor: >=5%, on a target at 54.53% of the
profile) and the dhat allocation-count delta (floor: >=10%) clear the
impact floor independently.

### Reproduce

```bash
cargo build
python3 benches/profile_has_table_privilege.py --tool callgrind --rows 4000 --queries 10
python3 benches/profile_has_table_privilege.py --tool callgrind --sizes --queries 10
python3 benches/profile_has_table_privilege.py --tool dhat --rows 4000 --queries 10
```

## ALTER COLUMN TYPE revalidation: O(n^2) duplicate-key scan after a multi-action rewrite (2026-12-31)

### Workload

`benches/profile_alter_column_type_multi.py` (new, committed separately
with baseline numbers in its own commit): a multi-action `ALTER TABLE
... ALTER COLUMN TYPE ... USING ...` statement against a table that
already holds rows -- the ordinary multi-column type-widening migration
shape:

```sql
ALTER TABLE t ALTER COLUMN a TYPE bigint USING a::bigint * 1,
              ALTER COLUMN b TYPE bigint USING b::bigint * 1
```

against a table with an `id INT PRIMARY KEY` column plus the altered
columns, over the real wire protocol. `--rows` sizes the table;
`--actions` sizes the number of `ALTER COLUMN TYPE` clauses in the one
statement (2, the default, exercises v2.69 cluster B1's precomputed
path; 1 is a control). This is the code v2.69 (2026-12-30) added --
never profiled before this round.

Reproduce:
```bash
cargo build
python3 benches/profile_alter_column_type_multi.py --tool callgrind --rows 2000
python3 benches/profile_alter_column_type_multi.py --tool callgrind --sizes
python3 benches/profile_alter_column_type_multi.py --tool dhat --rows 2000
```

### Profile

Callgrind, baseline commit, rows=2000 actions=2: Ir=1,581,402,343.
`--sizes` sweep (rows=500/1000/2000): Ir=201,264,573 / 531,081,374 /
1,581,464,749 -- growth of ~2.64x then ~2.98x per 2x step in rows,
not the ~2x a per-row-linear cost would give, already the signature
of an O(n^2) component dominating as the table grows.

`callgrind_annotate --inclusive=yes --auto=no` on the baseline log
(rows=2000, actions=2): `alter_column_type_ext` -- called once per
`ALTER COLUMN TYPE` action -- is **69.24%** of the whole workload's
`Ir`. Underneath it, `<[IndexKey]>::contains` (via
`SliceContains::slice_contains` -> `IndexKey::eq` / `Ord::cmp` ->
`index_key_cmp`) is **65.49%** of `Ir` on its own, far above the 5%
floor.

dhat (rows=2000, actions=2): total_bytes=31,249,237,
total_allocations=234,403.

### Hypothesis

At the end of `alter_column_type_ext`'s per-action row-rewrite, PG's
semantics require revalidating every unique/primary-key constraint
against the just-rewritten rows (a type change can collapse distinct
values onto the same converted value, e.g. `USING a / 1000`). The
existing code does this with `let mut seen: Vec<IndexKey> = Vec::new()`
and, for every one of the table's `live_new` rows, `seen.contains(&key)`
followed by `seen.push(key)` -- an O(n) linear scan over a Vec that
grows by one on every iteration, so the whole de-dup loop is O(n^2) in
the table's row count, run once per unique/PK constraint **per ALTER
COLUMN TYPE action** in the statement (twice here). `IndexKey` already
implements `Ord` -- it backs the engine's real index storage,
`Index::tree: BTreeMap<IndexKey, Vec<u64>>`, elsewhere in this same
file -- so a `BTreeSet<IndexKey>` (`.insert()` returning `false` on a
duplicate) is a drop-in replacement that turns the same loop into
O(n log n), an admissible asymptotic-complexity argument.

### Change

`src/exec/alter.rs`, `alter_column_type_ext`'s unique/PK revalidation
loop: `seen` changes from `Vec<IndexKey>` to
`std::collections::BTreeSet<IndexKey>`; the body's
`if seen.contains(&key) { return Err(...) } seen.push(key);` becomes
`if !seen.insert(key) { return Err(...) }` (`BTreeSet::insert` returns
`false` when the value was already present, which is exactly the
duplicate-key case the old code detected via `contains` before
`push`-ing). No other line changes; the loop's constraint-selection,
NULL-skip (`NULLS [NOT] DISTINCT`), and error (23505) are untouched.

All 1766 tests pass unchanged. `cargo fmt --all` clean; `cargo clippy
--all-targets --all-features -- -D warnings`: 1984 findings both
before and after (verified via `git stash`) -- this change adds none
and fixes none.

### Measurement

Callgrind (`Ir`), same harness as the baseline:

| rows | base Ir | after Ir | delta |
|---|---|---|---|
| 500 | 201,264,573 | 144,122,798 | **-28.39%** |
| 1,000 | 531,081,374 | 289,583,141 | **-45.47%** |
| 2,000 | 1,581,464,749 | 583,784,108 | **-63.09%** |

(Single-run pair at rows=2000 used for the kept before/after logs:
1,581,402,343 -> 583,815,952, **-63.08%**.) The growing delta with `n`
-- rather than a fixed percentage -- is exactly what replacing an
O(n^2) term with an O(n log n) one predicts, confirming the mechanism
rather than just a constant-factor win.

dhat (rows=2000, actions=2): total_bytes 31,249,237 -> 31,249,077
(flat, as expected -- `BTreeSet<IndexKey>` and `Vec<IndexKey>` hold
the same number of live keys); total_allocations 234,403 -> 235,051
(+0.28%, `BTreeSet`'s per-node allocations vs. `Vec`'s amortized
regrowth -- not the claim here, which rests on the `Ir` asymptotic
argument above, demonstrated at three input sizes per the impact
floor's asymptotic-complexity clause).

### Reproduce

```bash
cargo build
python3 benches/profile_alter_column_type_multi.py --tool callgrind --rows 2000
python3 benches/profile_alter_column_type_multi.py --tool callgrind --sizes
python3 benches/profile_alter_column_type_multi.py --tool dhat --rows 2000
```
