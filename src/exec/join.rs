// v1.78 mechanical split: moved verbatim from src/exec.rs (29911-32838).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// v0.93: hash equi-join.
//
// A basic in-memory hash join for INNER joins whose ON predicate is a
// conjunction with at least one `left_col = right_col` equality between
// plain (resolved) column references. The build side is the right input;
// probing walks the left rows in order and emits matches with the right
// rows in their original order, so the output row order is identical to
// the nested loop's (left-major, right-minor).
//
// Correctness argument:
// * Only top-level AND conjuncts of the form `lcol = rcol` (one side in
//   the left frame, the other in the right frame) become hash keys. The
//   full ON predicate must be TRUE for a pair to be emitted, and a TRUE
//   equi conjunct requires equal keys — so any pair the hash lookup
//   skips could never have satisfied ON. Every candidate pair is
//   re-checked against the full resolved ON predicate with the same
//   two-frame scope the nested loop uses, so three-valued logic,
//   coercions, and residual (non-equi) conjuncts behave exactly as
//   before.
// * NULL key components never match: a `NULL = x` conjunct is never
//   TRUE, so build/probe both skip NULL keys (like PG's hash join,
//   which never inserts NULL keys).
// * The hash key canonicalization below is *consistent* with the
//   engine's `=` (eval_cmp_vals/cmp_ordering): whenever `a = b` is TRUE,
//   both sides produce equal key parts. Families are deliberately
//   narrow — mixed-type conjuncts (int = numeric is fine, int = text is
//   not) and exotic types decline, falling back to the nested loop.
//   The per-candidate full-predicate re-check additionally guards
//   against any false positive the hash might admit.
// * `RUSTGRES_NO_HASH_JOIN=1` disables the hash path (differential
//   testing against the nested loop).
// ---------------------------------------------------------------------------

/// v0.93: the hash family of one equi-join key column, from its static
/// `ColType`. Both sides of a conjunct must map to the same family;
/// anything else (mixed families, arrays, records, regclass, name,
/// json, composite) declines the hash join for that conjunct.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum HashFam {
    /// int2/int4/int8/numeric: normalized exact decimal
    /// (special, sign, magnitude, scale) — exactly `=` semantics, and
    /// mixed int/numeric conjuncts hash consistently.
    ExactNum,
    /// float4/float8: f64 bits (float4 widened, as in cmp_ordering).
    Float,
    /// text/varchar: raw bytes.
    Text,
    /// character(n): PG's bpcharcmp ignores trailing spaces.
    BpChar,
    Bool,
    Date,
    /// timestamp + timestamptz: the engine compares raw micros
    /// (UTC-only), so both hash the i64.
    Ts,
    Bytea,
    // v1.39
    Bit,
    Uuid,
    /// "char": the single byte.
    Char,
    PgLsn,
    Tid, // v1.40
}

pub(crate) fn hash_family(ty: &ColType) -> Option<HashFam> {
    Some(match ty {
        ColType::SmallInt | ColType::Int | ColType::BigInt | ColType::Numeric(_) => {
            HashFam::ExactNum
        }
        ColType::Float4 | ColType::Float => HashFam::Float,
        ColType::Text | ColType::Varchar(_) => HashFam::Text,
        ColType::Char(_) => HashFam::BpChar,
        ColType::Bool => HashFam::Bool,
        ColType::Date => HashFam::Date,
        ColType::Timestamp | ColType::Timestamptz => HashFam::Ts,
        ColType::Bytea => HashFam::Bytea,
        ColType::Bit => HashFam::Bit, // v1.39
        ColType::Uuid => HashFam::Uuid,
        ColType::SingleChar => HashFam::Char,
        ColType::PgLsn => HashFam::PgLsn,
        ColType::Tid => HashFam::Tid, // v1.40
        _ => return None,
    })
}

/// v0.93: one canonical hash-join key component. `Eq` on this enum
/// coincides with the engine's `=` returning TRUE within a family
/// (see the module docs above); the per-candidate re-check makes any
/// residual doubt moot.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum HashKeyPart {
    /// (special as u8, negative, magnitude, scale), canonicalized by
    /// `Numeric::hash_key`: trailing zeros stripped, so `5`, `5.0`,
    /// `5.00`, int4 `5`, and int8 `5` share one key — exactly `=`
    /// semantics, and mixed int/numeric conjuncts hash consistently
    /// (PG19's hashint8 is likewise "compatible with the values
    /// produced by hashint4 and hashint2 for logically equal
    /// inputs", src/backend/access/hash/hashfunc.c).
    ExactNum(u8, bool, crate::storage::NumKeyMag, i32),
    /// Canonicalized f64 bits: `-0.0` -> `0.0`, NaN -> standard NaN
    /// (see `canon_float_key`).
    Float(u64),
    Text(std::sync::Arc<str>),
    BpChar(std::sync::Arc<str>),
    Bool(bool),
    Date(i32),
    Ts(i64),
    Bytea(Vec<u8>),
    // v1.39: bit length matters (trailing bits are padding).
    BitString {
        bitlen: u32,
        bytes: Vec<u8>,
    },
    Uuid([u8; 16]),
    Char(u8),
    PgLsn(u64),
    Tid(u32, u32), // v1.40
}

/// v0.94: PG19 float hash canonicalization
/// (src/backend/access/hash/hashfunc.c, `hashfloat4`/`hashfloat8`):
/// "On IEEE-float machines, minus zero and zero have different bit
/// patterns but should compare as equal. We must ensure that they
/// have the same hash value" — so `-0.0` hashes as `0.0`; "NaNs can
/// have different bit patterns but they should all compare as equal.
/// For backwards-compatibility reasons we force them to have the
/// hash value of a standard NaN."
#[inline]
pub(crate) fn canon_float_key(f: f64) -> u64 {
    if f.is_nan() {
        f64::NAN.to_bits()
    } else if f == 0.0 {
        0
    } else {
        f.to_bits()
    }
}

pub(crate) fn hash_key_part(v: &Value, fam: HashFam) -> Option<HashKeyPart> {
    match fam {
        HashFam::ExactNum => {
            let n = match v {
                Value::SmallInt(i) => crate::storage::Numeric::new(*i as i128, 0),
                Value::Int(i) | Value::BigInt(i) => crate::storage::Numeric::new(*i as i128, 0),
                Value::Numeric(n) => n.clone(),
                _ => return None,
            };
            // v0.94: canonicalize defensively (trailing-zero strip),
            // so `5`, `5.0`, `5.00` share one key — see
            // `Numeric::hash_key`.
            let (special, neg, mag, scale) = n.hash_key();
            Some(HashKeyPart::ExactNum(special, neg, mag, scale))
        }
        HashFam::Float => match v {
            // v0.94: PG19 hashfloat4/hashfloat8 canonicalization
            // (src/backend/access/hash/hashfunc.c): float4 is widened
            // to float8 first, then `-0.0` hashes as `0` and every NaN
            // hashes as one standard NaN — matching `=` (float8_eq).
            Value::Float4(f) => Some(HashKeyPart::Float(canon_float_key(*f as f64))),
            Value::Float(f) => Some(HashKeyPart::Float(canon_float_key(*f))),
            _ => None,
        },
        HashFam::Text => match v {
            Value::Text(s) => Some(HashKeyPart::Text(s.clone())),
            _ => None,
        },
        HashFam::BpChar => match v {
            Value::BpChar(s) => Some(HashKeyPart::BpChar(crate::storage::rtrim_spaces(s).into())),
            _ => None,
        },
        HashFam::Bool => match v {
            Value::Bool(b) => Some(HashKeyPart::Bool(*b)),
            _ => None,
        },
        HashFam::Date => match v {
            Value::Date(d) => Some(HashKeyPart::Date(*d)),
            _ => None,
        },
        HashFam::Ts => match v {
            Value::Timestamp(t) | Value::Timestamptz(t) => Some(HashKeyPart::Ts(*t)),
            _ => None,
        },
        HashFam::Bytea => match v {
            Value::Bytea(b) => Some(HashKeyPart::Bytea(b.clone())),
            _ => None,
        },
        // v1.39
        HashFam::Bit => match v {
            Value::BitString(b) => Some(HashKeyPart::BitString {
                bitlen: b.bitlen,
                bytes: b.bytes.clone(),
            }),
            _ => None,
        },
        HashFam::Uuid => match v {
            Value::Uuid(u) => Some(HashKeyPart::Uuid(*u)),
            _ => None,
        },
        HashFam::Char => match v {
            Value::SingleChar(c) => Some(HashKeyPart::Char(*c)),
            _ => None,
        },
        HashFam::PgLsn => match v {
            Value::PgLsn(l) => Some(HashKeyPart::PgLsn(*l)),
            _ => None,
        },
        HashFam::Tid => match v {
            Value::Tid(b, o) => Some(HashKeyPart::Tid(*b, *o)),
            _ => None,
        },
    }
}

/// v0.93: extract the equi-join keys from a resolved ON predicate.
/// Returns the `(left_idx, right_idx, family)` key conjuncts, or `None`
/// when the hash join does not apply (no usable equi conjunct). `frame`
/// is the number of outer scopes; the left frame is `frame` and the
/// right frame is `frame + 1`.
pub(crate) fn hash_join_keys(
    pred: &Expr,
    n_outer: usize,
    lschema: &[QCol],
    rschema: &[QCol],
) -> Option<Vec<(usize, usize, HashFam)>> {
    if std::env::var("RUSTGRES_NO_HASH_JOIN").is_ok() {
        return None;
    }
    let (lf, rf) = (n_outer, n_outer + 1);
    let mut keys = Vec::new();
    for c in split_conjuncts(pred) {
        let Expr::Cmp { op, left, right } = c else {
            continue;
        };
        if !matches!(op, CmpOp::Eq) {
            continue;
        }
        let (Expr::ResolvedCol { frame: fl, idx: li }, Expr::ResolvedCol { frame: fr, idx: ri }) =
            (left.as_ref(), right.as_ref())
        else {
            continue;
        };
        // One side must be the left frame and the other the right frame
        // (either order); same-side or outer-frame equalities are not
        // join keys — they stay in the full predicate, re-checked per
        // candidate pair.
        let (li, ri) = match (*fl, *fr) {
            (a, b) if a == lf && b == rf => (*li, *ri),
            (a, b) if a == rf && b == lf => (*ri, *li),
            _ => continue,
        };
        let (Some(lt), Some(rt)) = (lschema.get(li), rschema.get(ri)) else {
            continue;
        };
        // An unsupported conjunct only disqualifies *itself*, not the
        // whole plan: another conjunct may still be a usable key, and the
        // full predicate (including this conjunct) is re-checked per
        // candidate pair.
        let (Some(lfam), Some(rfam)) = (hash_family(&lt.ty), hash_family(&rt.ty)) else {
            continue;
        };
        if lfam != rfam {
            continue;
        }
        keys.push((li, ri, lfam));
    }
    if keys.is_empty() {
        return None;
    }
    Some(keys)
}

/// v2.52: for a CROSS (comma) join, derive an extra join predicate from
/// the query's WHERE conjuncts that reference both sides. A comma join
/// otherwise materializes the full Cartesian product and lets the
/// post-join WHERE discard nearly all of it — for three partitioned
/// tables of a few hundred rows each that is ~10^7 wide rows, which
/// blew the 30s statement timeout (and the server's memory) on the
/// partition_join N-way queries (`plt1, plt2, plt1_e` with
/// `t1.b = t2.b AND t1.c = t2.c AND ltrim(t3.c, 'A') = t1.c`).
/// A conjunct qualifies only when every column reference is qualified,
/// names a qualifier of exactly one side, and at least one reference
/// hits each side; volatile conjuncts and anything `pushable_columns`
/// cannot see through (subqueries, whole-row refs, CASE, ...) are left
/// out. The full WHERE still applies after the join, so using a
/// conjunct here is purely a pre-filter — never a changed result.
pub(crate) fn cross_join_pred(
    db: &Database,
    where_: Option<&Expr>,
    lschema: &[QCol],
    rschema: &[QCol],
) -> Option<Expr> {
    let w = where_?;
    let lquals: HashSet<&str> = lschema.iter().map(|c| c.qual.as_str()).collect();
    let rquals: HashSet<&str> = rschema.iter().map(|c| c.qual.as_str()).collect();
    let mut pred: Option<Expr> = None;
    for c in split_conjuncts(w) {
        if expr_is_volatile(db, c) {
            continue;
        }
        let mut cols = Vec::new();
        if !pushable_columns(c, &mut cols) {
            continue;
        }
        // System columns (tableoid/ctid/xmin/...) are not schema
        // columns: they resolve per row from provenance via a fallback
        // in eval, so a borrowed predicate containing one cannot be
        // pre-resolved or hash-keyed (it raises 42703 against the
        // schema). Leave such conjuncts to the post-join WHERE, which
        // evaluates them with provenance attached. (Found by the
        // v2.52 full run: inherit's `a.tableoid = pg_class.oid`.)
        if cols.iter().any(|(_, n)| {
            matches!(
                n.as_str(),
                "tableoid" | "ctid" | "xmin" | "xmax" | "cmin" | "cmax"
            )
        }) {
            continue;
        }
        let mut has_l = false;
        let mut has_r = false;
        let mut ok = true;
        for (q, _) in &cols {
            let Some(qq) = q else {
                ok = false;
                break;
            };
            match (lquals.contains(qq.as_str()), rquals.contains(qq.as_str())) {
                (true, false) => has_l = true,
                (false, true) => has_r = true,
                // Outer-scope qualifier, or a qualifier present on both
                // sides (e.g. the empty merged-column qualifier): the
                // conjunct is not a clean two-side predicate here.
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || !has_l || !has_r {
            continue;
        }
        pred = Some(match pred {
            None => c.clone(),
            Some(p) => Expr::And(Box::new(p), Box::new(c.clone())),
        });
    }
    let pred = pred?;
    if !join_fast_path(&pred, lschema, rschema) {
        return None;
    }
    Some(pred)
}

/// v0.93: run the hash equi-join. Builds the hash table over the right
/// rows, then probes in left-row order; every candidate pair is
/// re-checked against the full ON predicate `pred` (the same two-frame
/// evaluation the nested loop performs), so the emitted rows are
/// exactly the nested loop's, in the same order.
///
/// Returns `Ok(None)` when a row carries a runtime value outside its
/// key family's variant set (should not happen for well-typed rows);
/// the caller then falls back to the nested loop, so correctness never
/// depends on the type system's promises.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_hash_join(
    q: &mut Q,
    outer: &[Scope],
    lschema: &[QCol],
    lrows: &[QRow],
    rschema: &[QCol],
    rrows: &[QRow],
    layout: &JoinLayout,
    kind: JoinKind,
    pred: &Expr,
    keys: &[(usize, usize, HashFam)],
) -> Result<Option<Vec<QRow>>, ExecError> {
    type JoinMap =
        std::collections::HashMap<Vec<HashKeyPart>, Vec<usize>, crate::fxhash::FxBuildHasher>;
    let mut table: JoinMap =
        std::collections::HashMap::with_capacity_and_hasher(rrows.len(), Default::default());
    // Build over the right side. Rows with a NULL key component can
    // never satisfy the equi conjunct (`NULL = x` is never TRUE) and
    // are skipped, exactly like PG's hash join.
    for (ri, r) in rrows.iter().enumerate() {
        let mut key = Vec::with_capacity(keys.len());
        let mut null_key = false;
        for (_, rj, fam) in keys {
            match &r.cells[*rj] {
                Value::Null => {
                    null_key = true;
                    break;
                }
                v => match hash_key_part(v, *fam) {
                    Some(p) => key.push(p),
                    None => return Ok(None),
                },
            }
        }
        if null_key {
            continue;
        }
        table.entry(key).or_default().push(ri);
    }
    let mut rows = Vec::new();
    // Probe in left-row order; matches emit right rows in original
    // order — identical output order to the nested loop.
    if outer.is_empty() {
        // Hot path: the two frames live in a stack array; Scope is Copy.
        for l in lrows {
            let mut key = Vec::with_capacity(keys.len());
            let mut ok = true;
            let mut null_key = false;
            for (li, _, fam) in keys {
                match &l.cells[*li] {
                    Value::Null => {
                        null_key = true;
                        break;
                    }
                    v => match hash_key_part(v, *fam) {
                        Some(p) => key.push(p),
                        None => {
                            ok = false;
                            break;
                        }
                    },
                }
            }
            if !ok {
                return Ok(None);
            }
            if null_key {
                continue;
            }
            let Some(bucket) = table.get(&key) else {
                continue;
            };
            let fl = Scope {
                schema: lschema,
                row: &l.cells,
                prov: None,
            };
            for &ri in bucket {
                let r = &rrows[ri];
                let fr = Scope {
                    schema: rschema,
                    row: &r.cells,
                    prov: None,
                };
                let scopes = [fl, fr];
                if check_bool(eval_expr(q, &scopes, pred)?, "join condition")? {
                    rows.push(combine_join_pair(l, r, layout, kind));
                }
            }
        }
    } else {
        // Correlated join (rare): one small scope Vec per candidate.
        for l in lrows {
            let mut key = Vec::with_capacity(keys.len());
            let mut ok = true;
            let mut null_key = false;
            for (li, _, fam) in keys {
                match &l.cells[*li] {
                    Value::Null => {
                        null_key = true;
                        break;
                    }
                    v => match hash_key_part(v, *fam) {
                        Some(p) => key.push(p),
                        None => {
                            ok = false;
                            break;
                        }
                    },
                }
            }
            if !ok {
                return Ok(None);
            }
            if null_key {
                continue;
            }
            let Some(bucket) = table.get(&key) else {
                continue;
            };
            for &ri in bucket {
                let r = &rrows[ri];
                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 2);
                scopes.extend_from_slice(outer);
                scopes.push(Scope {
                    schema: lschema,
                    row: &l.cells,
                    prov: None,
                });
                scopes.push(Scope {
                    schema: rschema,
                    row: &r.cells,
                    prov: None,
                });
                if check_bool(eval_expr(q, &scopes, pred)?, "join condition")? {
                    rows.push(combine_join_pair(l, r, layout, kind));
                }
            }
        }
    }
    Ok(Some(rows))
}

/// v0.23: a positional column alias list may be shorter than the column
/// list (the rest keep their names) but never longer — PostgreSQL raises
/// 42601 (`table "x" has 3 columns available but 4 specified`).
pub(crate) fn check_col_alias_arity(
    table_alias: &str,
    available: usize,
    col_aliases: &[String],
) -> Result<(), ExecError> {
    if col_aliases.len() > available {
        return Err(exec_err(
            "42601",
            format!(
                "table \"{table_alias}\" has {available} columns available but {} specified",
                col_aliases.len()
            ),
        ));
    }
    Ok(())
}

/// v0.23: apply a positional column alias list to a schema
/// (`FROM tbl AS t(a, b)`), with PostgreSQL's arity rule.
pub(crate) fn apply_col_aliases(
    mut schema: Vec<QCol>,
    table_alias: &str,
    col_aliases: &[String],
) -> Result<Vec<QCol>, ExecError> {
    check_col_alias_arity(table_alias, schema.len(), col_aliases)?;
    for (i, a) in col_aliases.iter().enumerate() {
        if i < schema.len() {
            schema[i].name = a.clone();
        }
    }
    Ok(schema)
}

/// v0.23: resolved layout of a `JOIN ... USING` / `NATURAL JOIN` output.
///
/// PostgreSQL merges each USING/NATURAL key into a single visible column
/// (merged keys first in USING order, then remaining left columns, then
/// remaining right columns) while keeping the original side columns
/// reachable through qualified references. The originals are preserved as
/// *hidden* columns: invisible to `*` and unqualified lookup, reachable
/// via `qual.*` and `qual.col`.
pub(crate) struct JoinLayout {
    /// `(left_idx, right_idx)` per merged column, in output order; also
    /// drives the implicit USING/NATURAL equality predicate.
    pub(crate) keys: Vec<(usize, usize)>,
    /// Per-output-cell source plan; `row_plan.len() == schema.len()` by
    /// construction so the combiner and the schema can never disagree
    /// (e.g. when a whole-join alias drops hidden cells).
    pub(crate) row_plan: Vec<CellSrc>,
    /// Final output schema: merged keys, left rest, right rest,
    /// propagated hidden, new hidden originals, USING-alias copies —
    /// after whole-join alias rewriting.
    pub(crate) schema: Vec<QCol>,
}

/// v0.23: where one output cell of a merged join comes from.
#[derive(Clone, Copy)]
pub(crate) enum CellSrc {
    /// Merged key: (left index, right index) — resolved per join kind.
    MergedKey(usize, usize),
    /// Pass-through cell from the left (index) or right row.
    Left(usize),
    Right(usize),
}

/// v0.23: resolve the merged columns of a USING/NATURAL join and plan the
/// output schema. Shared by the executor and the describe path so both
/// agree exactly.
pub(crate) fn plan_join(
    lschema: &[QCol],
    rschema: &[QCol],
    using: &[String],
    natural: bool,
    using_alias: Option<&str>,
    alias: Option<&str>,
    col_aliases: &[String],
) -> Result<JoinLayout, ExecError> {
    // The merged column names: NATURAL merges the common *visible* column
    // names in left-schema order; USING uses the clause order (deduped).
    let mut seen = HashSet::new();
    let names: Vec<String> = if natural {
        lschema
            .iter()
            .filter(|c| !c.hidden && seen.insert(c.name.clone()))
            .map(|c| c.name.clone())
            .filter(|n| rschema.iter().any(|c| !c.hidden && c.name == *n))
            .collect()
    } else {
        using
            .iter()
            .filter(|n| seen.insert((*n).clone()))
            .cloned()
            .collect()
    };
    // Each merged column must appear exactly once among its side's
    // *visible* columns (PostgreSQL 42703 / 42701).
    let mut keys = Vec::with_capacity(names.len());
    for col in &names {
        let find = |schema: &[QCol], side: &str| -> Result<usize, ExecError> {
            let mut found = None;
            for (i, c) in schema.iter().enumerate() {
                if !c.hidden && c.name == *col {
                    if found.is_some() {
                        return Err(exec_err(
                            "42701",
                            format!(
                                "common column name \"{col}\" appears more than once in {side} table"
                            ),
                        ));
                    }
                    found = Some(i);
                }
            }
            found.ok_or_else(|| {
                exec_err(
                    "42703",
                    format!(
                        "column \"{col}\" specified in USING clause does not exist in {side} table"
                    ),
                )
            })
        };
        let li = find(lschema, "left")?;
        let ri = find(rschema, "right")?;
        keys.push((li, ri));
    }
    let lkey: HashSet<usize> = keys.iter().map(|(l, _)| *l).collect();
    let rkey: HashSet<usize> = keys.iter().map(|(_, r)| *r).collect();
    let mut lpass = Vec::new();
    let mut lhid = Vec::new();
    for (i, c) in lschema.iter().enumerate() {
        if c.hidden {
            lhid.push(i);
        } else if !lkey.contains(&i) {
            lpass.push(i);
        }
    }
    let mut rpass = Vec::new();
    let mut rhid = Vec::new();
    for (i, c) in rschema.iter().enumerate() {
        if c.hidden {
            rhid.push(i);
        } else if !rkey.contains(&i) {
            rpass.push(i);
        }
    }
    // v0.23: `USING (...) AS x` exposes only the merged columns under `x`;
    // like a table alias, it must not collide with a sibling qualifier.
    if let Some(x) = using_alias {
        let clash = lschema
            .iter()
            .chain(rschema.iter())
            .filter(|c| !c.hidden)
            .any(|c| c.qual == x);
        if clash {
            return Err(exec_err(
                "42712",
                format!("table name \"{x}\" specified more than once"),
            ));
        }
    }
    // (QCol, CellSrc) pairs in output order; split into schema/row_plan
    // at the end so the two can never disagree (a whole-join alias drops
    // hidden cells from both together).
    let mut cells: Vec<(QCol, CellSrc)> =
        Vec::with_capacity(names.len() + lschema.len() + rschema.len() + keys.len());
    // Merged keys first, in USING/NATURAL order. The merged column belongs
    // to no single table (empty qualifier), like PostgreSQL's common
    // column; the originals stay reachable as hidden qualified columns.
    for (k, ((li, ri), col)) in keys.iter().zip(names.iter()).enumerate() {
        cells.push((
            QCol {
                qual: String::new(),
                name: col.clone(),
                ty: lschema[*li].ty.clone(),
                hidden: false,
                // Merged keys have no source qualifier; ordinal is the
                // key position (only USING-alias copies reuse it).
                src_ord: k as u32,
            },
            CellSrc::MergedKey(*li, *ri),
        ));
    }
    let push_visible =
        |cells: &mut Vec<(QCol, CellSrc)>, side: &[QCol], pass: &[usize], left: bool| {
            for &i in pass {
                let c = &side[i];
                cells.push((
                    QCol {
                        qual: c.qual.clone(),
                        name: c.name.clone(),
                        ty: c.ty.clone(),
                        hidden: false,
                        // Preserve the side's source order so `qual.*`
                        // expands in the side's own column order.
                        src_ord: c.src_ord,
                    },
                    if left {
                        CellSrc::Left(i)
                    } else {
                        CellSrc::Right(i)
                    },
                ));
            }
        };
    push_visible(&mut cells, lschema, &lpass, true);
    push_visible(&mut cells, rschema, &rpass, false);
    // Propagated hidden columns (nested joins): keep qualifier + value.
    for &i in &lhid {
        cells.push((lschema[i].clone(), CellSrc::Left(i)));
    }
    for &i in &rhid {
        cells.push((rschema[i].clone(), CellSrc::Right(i)));
    }
    // Preserved originals of this level's merged keys, for qualified refs
    // and `qual.*` — hidden from `*` and unqualified lookup. They keep
    // the side's source ordinal so `qual.*` emits the side's columns in
    // the side's own order (PostgreSQL), not in merged output order.
    for (li, _) in &keys {
        let c = &lschema[*li];
        cells.push((
            QCol {
                qual: c.qual.clone(),
                name: c.name.clone(),
                ty: c.ty.clone(),
                hidden: true,
                src_ord: c.src_ord,
            },
            CellSrc::Left(*li),
        ));
    }
    for (_, ri) in &keys {
        let c = &rschema[*ri];
        cells.push((
            QCol {
                qual: c.qual.clone(),
                name: c.name.clone(),
                ty: c.ty.clone(),
                hidden: true,
                src_ord: c.src_ord,
            },
            CellSrc::Right(*ri),
        ));
    }
    // USING-alias exposure copies (merged values, hidden).
    if let Some(x) = using_alias {
        for (k, ((li, ri), col)) in keys.iter().zip(names.iter()).enumerate() {
            cells.push((
                QCol {
                    qual: x.to_string(),
                    name: col.clone(),
                    ty: lschema[*li].ty.clone(),
                    hidden: true,
                    src_ord: k as u32,
                },
                CellSrc::MergedKey(*li, *ri),
            ));
        }
    }
    // v0.23: `(a JOIN b ...) AS x [(cols)]` — the alias hides the inner
    // table names: visible columns are requalified to `x` and the hidden
    // originals are dropped (PostgreSQL: the inner names are no longer
    // referenceable from outside).
    if let Some(x) = alias {
        cells.retain(|(c, _)| !c.hidden);
        // Reassign source ordinals in output order: `x.*` must expand in
        // the join's output order (PostgreSQL), not the sides' orders.
        for (i, (c, _)) in cells.iter_mut().enumerate() {
            c.qual = x.to_string();
            c.src_ord = i as u32;
        }
    }
    // v0.23: positional renames for a whole-join alias
    // (`(a JOIN b ...) AS x (cols)`). More aliases than visible output
    // columns is 42601 in PostgreSQL; fewer is fine.
    let visible = cells.iter().filter(|(c, _)| !c.hidden).count();
    check_col_alias_arity(alias.unwrap_or(""), visible, col_aliases)?;
    let mut vi = 0;
    for (c, _) in cells.iter_mut() {
        if c.hidden {
            continue;
        }
        if let Some(a) = col_aliases.get(vi) {
            c.name = a.clone();
        }
        vi += 1;
    }
    let mut schema = Vec::with_capacity(cells.len());
    let mut row_plan = Vec::with_capacity(cells.len());
    for (c, s) in cells {
        schema.push(c);
        row_plan.push(s);
    }
    Ok(JoinLayout {
        keys,
        row_plan,
        schema,
    })
}

/// v0.23: build one merged join output row from a kept `(l, r)` pair.
/// `l`/`r` are in side-schema layout (a null-extended side is all-NULL in
/// its own layout); the merged key value follows the join kind —
/// `COALESCE(left, right)` for FULL, the preserved side for RIGHT, the
/// left (equal to the right on a match) otherwise.
pub(crate) fn combine_join_pair(l: &QRow, r: &QRow, layout: &JoinLayout, kind: JoinKind) -> QRow {
    let merged = |li: usize, ri: usize| -> Value {
        let lv = &l.cells[li];
        match kind {
            // FULL: the merged key is COALESCE(left, right).
            JoinKind::Full if matches!(lv, Value::Null) => r.cells[ri].clone(),
            JoinKind::Right => r.cells[ri].clone(),
            _ => lv.clone(),
        }
    };
    // v0.23: follow the layout's row_plan so cells always match the
    // schema exactly (a whole-join alias drops hidden cells from both).
    let mut cells = Vec::with_capacity(layout.row_plan.len());
    for src in &layout.row_plan {
        cells.push(match *src {
            CellSrc::MergedKey(li, ri) => merged(li, ri),
            CellSrc::Left(i) => l.cells[i].clone(),
            CellSrc::Right(i) => r.cells[i].clone(),
        });
    }
    let mut prov = Vec::with_capacity(l.prov.len() + r.prov.len());
    prov.extend(l.prov.iter().cloned());
    prov.extend(r.prov.iter().cloned());
    QRow {
        cells: Row::new(cells),
        prov,
    }
}

/// v0.46: output column names of a table function, without evaluating
/// its arguments. Every current table function names its columns
/// independently of the argument values (`generate_series` and
/// `regexp_split_to_table` use the function name; `pg_input_error_info`
/// uses PG19's OUT parameter names). Used for the empty-input side of
/// an implicit-LATERAL join, where PG still reports the function's
/// columns with zero rows.
pub(crate) fn table_function_col_names(name: &str) -> Result<Vec<String>, ExecError> {
    // v2.18: updatability introspection may arrive schema-qualified.
    {
        let base = name.rsplit('.').next().unwrap_or(name);
        if base == "pg_relation_is_updatable" || base == "pg_column_is_updatable" {
            return Ok(vec![base.to_string()]);
        }
        // v2.35: the statistics import/clear functions are scalar
        // builtins; in FROM (e.g. LATERAL pg_restore_attribute_stats)
        // a scalar function is a one-row, one-column table whose
        // column is named for the function (PG19 func_table).
        if matches!(
            base,
            "pg_restore_relation_stats"
                | "pg_restore_attribute_stats"
                | "pg_restore_extended_stats"
                | "pg_clear_relation_stats"
                | "pg_clear_attribute_stats"
                | "pg_clear_extended_stats"
        ) {
            return Ok(vec![base.to_string()]);
        }
    }
    match name {
        // v2.60: text-search SRFs (PG19 tsfuncs).
        "ts_token_type" => Ok(["tokid", "alias", "description"]
            .iter()
            .map(|s| s.to_string())
            .collect()),
        "ts_parse" => Ok(["tokid", "token"].iter().map(|s| s.to_string()).collect()),
        "ts_debug" => Ok([
            "alias",
            "description",
            "token",
            "dictionaries",
            "dictionary",
            "lexemes",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()),
        "ts_stat" => Ok(["word", "ndoc", "nentry"]
            .iter()
            .map(|s| s.to_string())
            .collect()),
        // v2.60: scalar text-search functions in FROM are one-row
        // tables named for the function (PG19 func_table).
        "to_tsquery"
        | "plainto_tsquery"
        | "phraseto_tsquery"
        | "websearch_to_tsquery"
        | "to_tsvector"
        | "ts_headline"
        | "ts_lexize"
        | "ts_rewrite"
        | "get_current_ts_config"
        | "ts_rank"
        | "ts_rank_cd"
        | "numnode" => Ok(vec![name.to_string()]),
        "regexp_split_to_table" | "generate_series" => Ok(vec![name.to_string()]),
        // v2.40: string_to_table / generate_subscripts — one column
        // named for the function.
        "string_to_table" | "generate_subscripts" => Ok(vec![name.to_string()]),
        // v2.30: pg_mcv_list_items OUT columns (selfuncs SRF).
        "pg_mcv_list_items" => Ok(["index", "values", "nulls", "frequency", "base_frequency"]
            .iter()
            .map(|s| s.to_string())
            .collect()),
        // v0.79: unnest's single output column is named for the function.
        "unnest" => Ok(vec![name.to_string()]),
        // v0.99: parse_ident as a scalar function in FROM yields one row
        // with the text[] value (PG19: a scalar function in FROM is a
        // one-row table).
        "parse_ident" => Ok(vec![name.to_string()]),
        // v2.38: repeat() is scalar; in FROM it yields one row.
        "repeat" => Ok(vec![name.to_string()]),
        // v2.18: the updatability introspection functions are
        // scalar; in FROM they yield one row like parse_ident.
        "pg_relation_is_updatable" | "pg_column_is_updatable" => Ok(vec![name.to_string()]),
        "pg_input_error_info" => Ok(["message", "detail", "hint", "sql_error_code"]
            .iter()
            .map(|s| s.to_string())
            .collect()),
        // v2.48: pg_partition_tree OUT columns (PG19 partitionfuncs.c).
        "pg_partition_tree" => Ok(["relid", "parentrelid", "isleaf", "level"]
            .iter()
            .map(|s| s.to_string())
            .collect()),
        // v2.34: pg_stat_get_backend_* SRFs (pgstat.rs IO_SPEC /
        // backend_wal shapes).
        "pg_stat_get_backend_idset" => Ok(vec!["pg_stat_get_backend_idset".to_string()]),
        "pg_stat_get_backend_io" => Ok(crate::exec::IO_SPEC
            .iter()
            .map(|(n, _)| n.to_string())
            .collect()),
        "pg_stat_get_backend_wal" => Ok([
            "wal_records",
            "wal_fpi",
            "wal_bytes",
            "wal_fpi_bytes",
            "wal_buffers_full",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()),
        // v1.85: jsonb_path_query's single column is named after it.
        "jsonb_path_query" | "jsonb_path_query_tz" => Ok(vec![name.to_string()]),
        // v1.84: json/jsonb expansion SRFs.
        "json_each" | "json_each_text" | "jsonb_each" | "jsonb_each_text" => {
            Ok(vec!["key".to_string(), "value".to_string()])
        }
        "json_array_elements"
        | "json_array_elements_text"
        | "jsonb_array_elements"
        | "jsonb_array_elements_text" => Ok(vec!["value".to_string()]),
        "json_object_keys" | "jsonb_object_keys" => Ok(vec![name.to_string()]),
        _ => Err(exec_err(
            "42883",
            format!("function {name}() does not exist"),
        )),
    }
}

/// v1.84: static column types of the json expansion SRFs (the value
/// column mirrors the document type; _text variants are text).
pub(crate) fn json_srf_col_types(name: &str) -> Vec<ColType> {
    let value_ty = if name.ends_with("_text") {
        ColType::Text
    } else if name.starts_with("jsonb") {
        ColType::Jsonb
    } else {
        ColType::Json
    };
    if name.contains("each") {
        vec![ColType::Text, value_ty]
    } else if name.contains("object_keys") {
        vec![ColType::Text]
    } else {
        vec![value_ty]
    }
}

/// v0.46: output column types of a table function, resolved from the
/// evaluated argument values. `generate_series` reports PG's real
/// signatures (int4/int8/numeric, so the wire RowDescription carries
/// the right OIDs); the other table functions return text.
pub(crate) fn table_function_col_types(
    name: &str,
    vals: &[Value],
) -> Result<Vec<ColType>, ExecError> {
    // v2.18: updatability introspection may arrive schema-qualified.
    {
        let base = name.rsplit('.').next().unwrap_or(name);
        if base == "pg_relation_is_updatable" {
            return Ok(vec![ColType::Int]);
        }
        if base == "pg_column_is_updatable" {
            return Ok(vec![ColType::Bool]);
        }
    }
    match name {
        // v2.60: text-search SRF column types (PG19).
        "ts_token_type" => Ok(vec![ColType::Int, ColType::Text, ColType::Text]),
        "ts_parse" => Ok(vec![ColType::Int, ColType::Text]),
        "ts_debug" => Ok(vec![
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Array(crate::storage::ArrayElem::Text),
            ColType::Text,
            ColType::Array(crate::storage::ArrayElem::Text),
        ]),
        "ts_stat" => Ok(vec![ColType::Text, ColType::Int, ColType::Int]),
        // v2.60: scalar text-search functions in FROM (one row).
        "to_tsquery"
        | "plainto_tsquery"
        | "phraseto_tsquery"
        | "websearch_to_tsquery"
        | "ts_rewrite" => Ok(vec![ColType::TsQuery]),
        "to_tsvector" => Ok(vec![ColType::TsVector]),
        "ts_headline" | "get_current_ts_config" => Ok(vec![ColType::Text]),
        "ts_lexize" => Ok(vec![ColType::Array(crate::storage::ArrayElem::Text)]),
        "ts_rank" | "ts_rank_cd" => Ok(vec![ColType::Float4]),
        "numnode" => Ok(vec![ColType::Int]),
        // v2.35: statistics import returns bool; the clears return
        // void (declared Text, the engine's void stand-in).
        "pg_restore_relation_stats"
        | "pg_restore_attribute_stats"
        | "pg_restore_extended_stats" => Ok(vec![ColType::Bool]),
        "pg_clear_relation_stats" | "pg_clear_attribute_stats" | "pg_clear_extended_stats" => {
            Ok(vec![ColType::Text])
        }
        "regexp_split_to_table" => Ok(vec![ColType::Text]),
        // v2.48: pg_partition_tree (oid, oid, bool, int4).
        "pg_partition_tree" => Ok(vec![
            ColType::Oid,
            ColType::Oid,
            ColType::Bool,
            ColType::Int,
        ]),
        "repeat" => Ok(vec![ColType::Text]),
        "pg_input_error_info" => Ok(vec![ColType::Text; 4]),
        // v2.30: pg_mcv_list_items (int4, text[], bool[], float8, float8).
        "pg_mcv_list_items" => Ok(vec![
            ColType::Int,
            ColType::Array(crate::storage::ArrayElem::Text),
            ColType::Array(crate::storage::ArrayElem::Bool),
            ColType::Float,
            ColType::Float,
        ]),
        // v1.85: jsonb_path_query returns jsonb rows.
        "jsonb_path_query" | "jsonb_path_query_tz" => Ok(vec![ColType::Jsonb]),
        // v1.84: json/jsonb expansion SRFs.
        "json_each"
        | "json_each_text"
        | "jsonb_each"
        | "jsonb_each_text"
        | "json_array_elements"
        | "json_array_elements_text"
        | "jsonb_array_elements"
        | "jsonb_array_elements_text"
        | "json_object_keys"
        | "jsonb_object_keys" => Ok(json_srf_col_types(name)),
        // v0.99: parse_ident returns text[] (see eval_str_func).
        "parse_ident" => Ok(vec![ColType::Array(crate::storage::ArrayElem::Text)]),
        // v2.34: pg_stat_get_backend_* SRF types (pgstat.rs).
        "pg_stat_get_backend_idset" => Ok(vec![ColType::Int]),
        "pg_stat_get_backend_io" => Ok(crate::exec::IO_SPEC.iter().map(|(_, ty)| *ty).collect()),
        "pg_stat_get_backend_wal" => Ok(vec![
            ColType::BigInt,
            ColType::BigInt,
            ColType::Numeric(None),
            ColType::BigInt,
            ColType::BigInt,
        ]),
        // v2.18: updatability introspection result types.
        "pg_relation_is_updatable" => Ok(vec![ColType::Int]),
        "pg_column_is_updatable" => Ok(vec![ColType::Bool]),
        // v2.40: string_to_table yields text; generate_subscripts int.
        "string_to_table" => Ok(vec![ColType::Text]),
        "generate_subscripts" => Ok(vec![ColType::Int]),
        "generate_series" => {
            // PG resolves mixed int/numeric to the numeric signature and
            // int4/int8 mixes to int8 (implicit casts); all-NULL (strict,
            // zero rows) defaults to int4, like PG's unknown literals.
            // v2.53: the datetime forms return the bounds' type.
            let ty = if vals.iter().any(|v| matches!(v, Value::Timestamptz(_))) {
                ColType::Timestamptz
            } else if vals.iter().any(|v| matches!(v, Value::Timestamp(_))) {
                ColType::Timestamp
            } else if vals.iter().any(|v| matches!(v, Value::Numeric(_))) {
                ColType::Numeric(None)
            } else if vals.iter().any(|v| matches!(v, Value::BigInt(_))) {
                ColType::BigInt
            } else {
                ColType::Int
            };
            Ok(vec![ty])
        }
        _ => Err(exec_err(
            "42883",
            format!("function {name}() does not exist"),
        )),
    }
}

/// v0.46: the output schema of a function FROM item: the PG 19 column
/// alias arity rule (more aliases than columns is 42601), then the
/// v0.32/v0.43 naming (single-column functions take the table alias
/// when present, else the function name; explicit column aliases win;
/// multi-column functions keep their OUT names unless aliased
/// positionally).
/// v2.13: `function_item_schema` with PG19's naming rule made
/// explicit: the table-alias-as-column-name rule
/// (chooseScalarFunctionAlias) applies only to a default-named
/// scalar result. When the column names are authoritative — a
/// column definition list, OUT parameters, a named composite's
/// fields, a populate field list — the alias never renames them
/// (only positional column aliases do).
#[allow(clippy::too_many_arguments)]
pub(crate) fn function_item_schema_auth(
    name: &str,
    col_names: &[String],
    col_types: &[ColType],
    alias: &Option<String>,
    col_aliases: &[String],
    authoritative: bool,
) -> Result<Vec<QCol>, ExecError> {
    let qual = alias.clone().unwrap_or_else(|| name.to_string());
    // PG 19 arity rule for column aliases (more aliases than
    // columns is 42601), via check_col_alias_arity.
    check_col_alias_arity(&qual, col_names.len(), col_aliases)?;
    debug_assert_eq!(
        col_names.len(),
        col_types.len(),
        "table function names and types run in parallel"
    );
    let ncols = col_names.len();
    Ok(col_names
        .iter()
        .enumerate()
        .map(|(i, cn)| {
            let col_name = col_aliases
                .get(i)
                .cloned()
                .or_else(|| {
                    if ncols == 1 && !authoritative {
                        alias.clone()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| cn.clone());
            QCol {
                qual: qual.clone(),
                name: col_name,
                ty: col_types.get(i).copied().unwrap_or(ColType::Text),
                hidden: false,
                src_ord: i as u32,
            }
        })
        .collect())
}

/// v2.13: PG19 parse_relation.c column-definition-list errors
/// (all ERRCODE_SYNTAX_ERROR = 42601).
pub(crate) fn coldef_required_err() -> ExecError {
    exec_err(
        "42601",
        "a column definition list is required for functions returning \"record\"".to_string(),
    )
}
pub(crate) fn coldef_redundant_out_err() -> ExecError {
    exec_err(
        "42601",
        "a column definition list is redundant for a function with OUT parameters".to_string(),
    )
}
pub(crate) fn coldef_redundant_composite_err() -> ExecError {
    exec_err(
        "42601",
        "a column definition list is redundant for a function returning a named composite type"
            .to_string(),
    )
}
pub(crate) fn coldef_only_record_err() -> ExecError {
    exec_err(
        "42601",
        "a column definition list is only allowed for functions returning \"record\"".to_string(),
    )
}

/// v2.13: is this return type name a named composite (a CREATE
/// TYPE composite or a table rowtype)? Domains over composites are
/// scalar-class in PG's coldef rules, as are builtin scalars and
/// the RECORD pseudo-type itself.
pub(crate) fn is_named_composite_ret(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    ret_type: &str,
) -> bool {
    if ret_type.eq_ignore_ascii_case("record") {
        return false;
    }
    if let Some(st) = eng.db.find_type(ret_type) {
        return st.composite.is_some() && st.domain.is_none();
    }
    eng.db.find_table(ret_type, snap, &[own], session).is_some()
}

/// v2.13: validate a call-site column definition list against a
/// user function's result class (PG19 parse_relation.c
/// addRangeTableEntryForFunction). Also enforces the
/// required-list rule for RECORD returns without outputs.
pub(crate) fn validate_coldef_for_fdef(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    fdef: &crate::storage::FuncDef,
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<(), ExecError> {
    if !col_defs.is_empty() {
        if fdef.has_outputs() {
            return Err(coldef_redundant_out_err());
        }
        if fdef.ret_type.eq_ignore_ascii_case("record") {
            return Ok(());
        }
        if is_named_composite_ret(eng, snap, own, session, &fdef.ret_type) {
            return Err(coldef_redundant_composite_err());
        }
        return Err(coldef_only_record_err());
    }
    if fdef.ret_type.eq_ignore_ascii_case("record") && !fdef.has_outputs() {
        return Err(coldef_required_err());
    }
    Ok(())
}

/// v2.13: builtin result classes for the coldef rules: functions
/// whose PG definition carries OUT parameters (their coldef is
/// redundant) vs plain scalar/setof-scalar returns (coldef is only
/// allowed for RECORD).
pub(crate) fn validate_coldef_for_builtin(
    name: &str,
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<(), ExecError> {
    if col_defs.is_empty() {
        return Ok(());
    }
    if matches!(
        name,
        "pg_input_error_info"
            | "pg_get_keywords"
            | "json_each"
            | "json_each_text"
            | "jsonb_each"
            | "jsonb_each_text"
            | "pg_get_publication_tables"
    ) {
        return Err(coldef_redundant_out_err());
    }
    Err(coldef_only_record_err())
}

/// v2.13: resolve and evaluate ONE set-returning-function call of a
/// FROM item (also one part of a ROWS FROM list): returns
/// (column names, column types, rows, names-are-authoritative).
/// Column definition list validation lives here so the executor
/// and (through srf_static_schema) the Describe path agree.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_srf_call(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<(Vec<String>, Vec<ColType>, Vec<Row>, bool), ExecError> {
    // v1.85: named arguments in FROM-clause function items resolve
    // like everywhere else.
    let resolved_args;
    let args: &[Expr] = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
        resolved_args = resolve_named_args(q.eng, name, args)?;
        &resolved_args
    } else {
        args
    };
    // v2.57: expand VARIADIC markers like the scalar call path
    // (previously a FROM-clause `f(variadic array[...])` evaluated
    // the marker as an opaque call and overload resolution failed
    // 42883 for variadic user functions). `bind_args` keeps the
    // marker's inner array expression in place of the marker for
    // static polymorphic binding; `marker_empty_elem` records the
    // element type when an explicitly-supplied array expands to
    // zero elements, so resolution/binding can still see it.
    let mut bind_args: Vec<Expr> = Vec::with_capacity(args.len());
    let mut arg_vals = Vec::with_capacity(args.len());
    let mut marker_empty_elem: Option<ColType> = None;
    for a in args {
        if let Some(inner) = super::funcs::is_variadic_marker(a) {
            bind_args.push(inner.clone());
            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
            let elem_static = expr_type(q.eng, q.snap, q.own, q.session, &schemas, &[], &[], inner)
                .ok()
                .and_then(|ct| match ct {
                    ColType::Array(e) => Some(elem_scalar_type(e)),
                    _ => None,
                });
            let v = eval_expr(q, scopes, inner)?;
            match super::funcs::expand_variadic_value(v)? {
                Some(expanded) => {
                    if expanded.is_empty() {
                        marker_empty_elem = elem_static;
                    }
                    arg_vals.extend(expanded);
                }
                None => {
                    marker_empty_elem = elem_static;
                }
            }
        } else {
            bind_args.push(a.clone());
            arg_vals.push(eval_expr(q, scopes, a)?);
        }
    }
    // v2.18: updatability introspection in FROM is a one-row
    // scalar result (evaluated through the funcs.rs machinery).
    let base_name = name.rsplit('.').next().unwrap_or(name);
    if base_name == "pg_relation_is_updatable" || base_name == "pg_column_is_updatable" {
        let name = base_name;
        validate_coldef_for_builtin(name, col_defs)?;
        let v = if name == "pg_relation_is_updatable" {
            crate::exec::funcs::eval_pg_relation_is_updatable(q, &arg_vals)?
        } else {
            crate::exec::funcs::eval_pg_column_is_updatable(q, &arg_vals)?
        };
        let (names, types) = if col_defs.is_empty() {
            (
                table_function_col_names(name)?,
                table_function_col_types(name, &arg_vals)?,
            )
        } else {
            (
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| *t).collect(),
            )
        };
        return Ok((names, types, vec![Row::new(vec![v])], true));
    }
    // v2.35: the statistics import/clear functions are scalar
    // builtins — in FROM they evaluate once per (lateral) input row
    // through the scalar machinery and yield one row.
    if matches!(
        base_name,
        "pg_restore_relation_stats"
            | "pg_restore_attribute_stats"
            | "pg_restore_extended_stats"
            | "pg_clear_relation_stats"
            | "pg_clear_attribute_stats"
            | "pg_clear_extended_stats"
    ) {
        validate_coldef_for_builtin(base_name, col_defs)?;
        let call = Expr::Func {
            name: base_name.to_string(),
            args: args.to_vec(),
        };
        let v = eval_expr(q, scopes, &call)?;
        let (names, types) = if col_defs.is_empty() {
            (
                table_function_col_names(base_name)?,
                table_function_col_types(base_name, &arg_vals)?,
            )
        } else {
            (
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| *t).collect(),
            )
        };
        return Ok((names, types, vec![Row::new(vec![v])], true));
    }
    // v2.34: pg_stat_get_backend_* SRFs read the engine's stats
    // state (pgstat.rs).
    if is_pgstat_srf(base_name) {
        validate_coldef_for_builtin(base_name, col_defs)?;
        let (schema, qrows) =
            eval_pgstat_srf(q, base_name, args, scopes).expect("is_pgstat_srf gate")?;
        let (names, types) = if col_defs.is_empty() {
            (
                schema.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
                schema.iter().map(|c| c.ty).collect::<Vec<_>>(),
            )
        } else {
            (
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| *t).collect(),
            )
        };
        let rows: Vec<Row> = qrows.into_iter().map(|r| r.cells).collect();
        return Ok((names, types, rows, true));
    }
    // v2.30: pg_mcv_list_items decodes the stxdmcv payload built by
    // ANALYZE (strict: a NULL argument yields zero rows).
    if name == "pg_mcv_list_items" {
        validate_coldef_for_builtin(name, col_defs)?;
        let rows: Vec<Row> = match arg_vals.first() {
            Some(Value::Text(t)) => crate::exec::extstats::mcv_list_items_rows(t)
                .into_iter()
                .map(Row::new)
                .collect(),
            _ => Vec::new(),
        };
        let (names, types) = if col_defs.is_empty() {
            (
                table_function_col_names(name)?,
                table_function_col_types(name, &arg_vals)?,
            )
        } else {
            (
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| *t).collect(),
            )
        };
        return Ok((names, types, rows, true));
    }
    // v2.48: pg_partition_tree(regclass) — SETOF (relid oid,
    // parentrelid oid, isleaf bool, level int), PG19 partitionfuncs.c:
    // the root row first (parentrelid NULL, level 0), then descendants
    // depth-first. Rows depend on the live partition catalog, like
    // pg_get_publication_tables below. A NULL argument yields no rows;
    // an unknown relation is 42P01 via the regclass argument itself.
    if name == "pg_partition_tree" {
        validate_coldef_for_builtin(name, col_defs)?;
        let names = vec![
            "relid".to_string(),
            "parentrelid".to_string(),
            "isleaf".to_string(),
            "level".to_string(),
        ];
        let types = vec![ColType::Oid, ColType::Oid, ColType::Bool, ColType::Int];
        let mut rows: Vec<Row> = Vec::new();
        let root_name: Option<String> = match arg_vals.first() {
            Some(Value::Text(s)) => Some(
                s.rsplit('.')
                    .next()
                    .unwrap_or(s)
                    .trim_matches('"')
                    .to_string(),
            ),
            Some(Value::Int(i)) => q
                .eng
                .db
                .tables
                .keys()
                .find(|n| {
                    q.eng
                        .db
                        .find_table(n, q.snap, &q.all_xids, q.session)
                        .is_some_and(|t| t.oid as i64 == *i)
                })
                .cloned(),
            _ => None,
        };
        if let Some(root) = root_name {
            // v2.62: the argument may name a partitioned INDEX
            // (PG19 partitionfuncs.c accepts any partitioned
            // relation): emit the index tree that mirrors the
            // underlying table tree, keyed by the shared synthetic
            // index OIDs. A non-partitioned index yields just its
            // own row, like a leaf relation.
            let is_table = q
                .eng
                .db
                .find_table(&root, q.snap, &q.all_xids, q.session)
                .is_some();
            if !is_table {
                let defs =
                    crate::exec::catalog::visible_index_defs(&q.eng.db, q.snap, q.own, q.session);
                if let Some(root_def) = defs.iter().find(|d| d.name == root) {
                    let oids = crate::exec::catalog::index_oid_map_from(&q.eng.db, &defs);
                    fn walk_ix(
                        defs: &[IndexDef],
                        oids: &std::collections::HashMap<String, i64>,
                        name: &str,
                        parent: Option<i64>,
                        level: i64,
                        rows: &mut Vec<Row>,
                    ) {
                        let Some(&oid) = oids.get(name) else { return };
                        let children: Vec<String> = defs
                            .iter()
                            .filter(|d| d.parent_index.as_deref() == Some(name))
                            .map(|d| d.name.clone())
                            .collect();
                        rows.push(Row::new(vec![
                            Value::Int(oid),
                            parent.map(Value::Int).unwrap_or(Value::Null),
                            Value::Bool(children.is_empty()),
                            Value::Int(level),
                        ]));
                        for c in &children {
                            walk_ix(defs, oids, c, Some(oid), level + 1, rows);
                        }
                    }
                    let _ = root_def;
                    walk_ix(&defs, &oids, &root, None, 0, &mut rows);
                    let (names, types) = if col_defs.is_empty() {
                        (names, types)
                    } else {
                        (
                            col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                            col_defs.iter().map(|(_, t, _)| *t).collect(),
                        )
                    };
                    return Ok((names, types, rows, true));
                }
            }
            fn walk(q: &Q, name: &str, parent: Option<i64>, level: i64, rows: &mut Vec<Row>) {
                let Some(t) = q.eng.db.find_table(name, q.snap, &q.all_xids, q.session) else {
                    return;
                };
                let children: Vec<String> = t
                    .partition
                    .as_ref()
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                rows.push(Row::new(vec![
                    Value::Int(t.oid as i64),
                    parent.map(Value::Int).unwrap_or(Value::Null),
                    Value::Bool(children.is_empty()),
                    Value::Int(level),
                ]));
                for c in &children {
                    walk(q, c, Some(t.oid as i64), level + 1, rows);
                }
            }
            walk(q, &root, None, 0, &mut rows);
        }
        let (names, types) = if col_defs.is_empty() {
            (names, types)
        } else {
            (
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| *t).collect(),
            )
        };
        return Ok((names, types, rows, true));
    }
    // v2.04: pg_get_publication_tables reads the publication
    // catalog directly (its rows depend on catalog state, not on a
    // generic table-function evaluation).
    if name == "pg_get_publication_tables" {
        validate_coldef_for_builtin(name, col_defs)?;
        let rows = pg_get_publication_tables_rows(&q.eng.db, q.snap, q.own, q.session, &arg_vals)?;
        let nargs = arg_vals.len();
        return Ok((gpt_col_names(nargs), gpt_col_types(nargs), rows, true));
    }
    // v1.84: record-returning json functions resolve their row type
    // from the call site (base argument shape or column definitions),
    // before generic table-function dispatch.
    if is_json_record_function(name) {
        let (names, types, rows) =
            eval_json_record_table_function(q, scopes, name, args, &arg_vals, col_defs)?;
        return Ok((names, types, rows, true));
    }
    // v2.13: multi-argument unnest() — PG19 parse_clause.c expands
    // it into one unnest per argument, zipped like ROWS FROM.
    if name == "unnest" && args.len() > 1 {
        if !col_defs.is_empty() {
            return Err(exec_err(
                "42601",
                "UNNEST() with multiple arguments cannot have a column definition list".to_string(),
            ));
        }
        return eval_multi_unnest(q, scopes, args, &arg_vals);
    }
    // v0.86: user-defined functions in FROM (scalar composite-returning
    // functions expand to their fields; SETOF returns rows).
    // v0.87: resolve the best overload by (name, arg count, arg types).
    // v2.57: an explicitly-supplied empty VARIADIC array counts as
    // supplied for resolution (one synthetic element), as in the
    // scalar path.
    let resolution_vals;
    let resolve_vals: &[Value] = if let Some(elem) = marker_empty_elem {
        resolution_vals = {
            let mut v = arg_vals.clone();
            v.push(super::ddl_func::dummy_value_of(&elem));
            v
        };
        &resolution_vals
    } else {
        &arg_vals
    };
    if let Some(fdef) = resolve_function_overload(q.eng, name, resolve_vals) {
        // v2.57: expand declared parameter defaults for unsupplied
        // trailing inputs (PG19 call semantics), as in scalar calls.
        let arg_vals = super::funcs::pad_default_values(q, &fdef, &arg_vals)?;
        let mut arg_vals = arg_vals;
        // v2.57: polymorphic bindings from the argument expressions
        // (markers unwrapped in `bind_args`), computed once and
        // reused for the output-type resolution below.
        let bind = {
            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
            polymorphic_bindings(q.eng, q.snap, q.own, q.session, &fdef, &bind_args, &schemas)
        };
        // v2.57: a bare text literal bound to an anyarray /
        // anycompatiblearray parameter parses as an array literal
        // of the bound element type (PG19 coerces the unknown
        // literal against the determined array type at parse
        // time). Without this the body receives the raw text and
        // `$1 || '{1,2}'` dies 22P02 / concatenates as text.
        {
            let inputs: Vec<usize> = (0..fdef.arg_types.len())
                .filter(|i| fdef.arg_mode(*i).is_input())
                .collect();
            for (pos, di) in inputs.iter().enumerate() {
                if fdef.arg_mode(*di) == crate::sql::ArgMode::Variadic {
                    break;
                }
                let bare = fdef.arg_types[*di]
                    .rsplit('.')
                    .next()
                    .unwrap_or(&fdef.arg_types[*di])
                    .trim()
                    .to_ascii_lowercase();
                let elem = match bare.as_str() {
                    "anyarray" => bind.se,
                    "anycompatiblearray" => bind.ce,
                    _ => None,
                };
                if let Some(elem) = elem {
                    if let Some(v) = arg_vals.get(pos) {
                        if matches!(v, Value::Text(_) | Value::BpChar(_)) {
                            if let Ok(cv) =
                                eval_cast(v, ColType::Array(crate::storage::ArrayElem::of(&elem)))
                            {
                                arg_vals[pos] = cv;
                            }
                        }
                    }
                }
            }
        }
        // v2.40: PG19 polymorphic binding rules (see
        // check_polymorphic_args in funcs.rs). v2.57: the gate copy
        // also stands NULL in for a bare text literal at a
        // strict-family scalar position (an unknown literal never
        // determines the element type — PG19
        // enforce_generic_type_consistency), and an empty
        // explicitly-supplied VARIADIC array contributes one dummy
        // element, as in call_user_function.
        let gate_vals;
        let check_vals: &[Value] = {
            let inputs: Vec<usize> = (0..fdef.arg_types.len())
                .filter(|i| fdef.arg_mode(*i).is_input())
                .collect();
            let has_unknown_strict = arg_vals.iter().enumerate().any(|(pos, v)| {
                matches!(v, Value::Text(_) | Value::BpChar(_))
                    && matches!(
                        bind_args.get(pos),
                        Some(Expr::Literal(crate::sql::Literal::Text(_)))
                    )
                    && inputs.get(pos).is_some_and(|di| {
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
                    })
            });
            if marker_empty_elem.is_some() || has_unknown_strict {
                gate_vals = {
                    let mut g: Vec<Value> = arg_vals
                        .iter()
                        .enumerate()
                        .map(|(pos, v)| {
                            let unknown_strict = matches!(v, Value::Text(_) | Value::BpChar(_))
                                && matches!(
                                    bind_args.get(pos),
                                    Some(Expr::Literal(crate::sql::Literal::Text(_)))
                                )
                                && inputs.get(pos).is_some_and(|di| {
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
                            if unknown_strict {
                                Value::Null
                            } else {
                                v.clone()
                            }
                        })
                        .collect();
                    if let Some(elem) = marker_empty_elem {
                        g.push(super::ddl_func::dummy_value_of(&elem));
                    }
                    g
                };
                &gate_vals
            } else {
                &arg_vals
            }
        };
        super::funcs::check_polymorphic_args(&fdef, check_vals)?;
        let arg_vals = &arg_vals[..];
        validate_coldef_for_fdef(q.eng, q.snap, q.own, q.session, &fdef, col_defs)?;
        let (mut col_names, mut col_types, mut rows) =
            call_table_function(q, scopes, &fdef, &arg_vals, col_defs)?;
        // v2.57: polymorphic output types (OUT / RETURNS TABLE /
        // return) resolve from the call-site argument *expression*
        // types — the evaluated values cannot always carry them (a
        // point argument rides as text, so a body-built
        // anycompatiblearray of points would otherwise surface as
        // text[]). Resolved types replace the declaration fallbacks
        // and the produced cells are coerced to them, mirroring
        // PG19's caller-supplied result tupdesc.
        {
            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
            let bind =
                polymorphic_bindings(q.eng, q.snap, q.own, q.session, &fdef, &bind_args, &schemas);
            let declared: Vec<String> = if fdef.has_outputs() {
                crate::exec::fdef_output_defs(&fdef)
                    .iter()
                    .map(|o| o.type_name.clone())
                    .collect()
            } else if !fdef.table_cols.is_empty() {
                fdef.table_cols.iter().map(|(_, t)| t.clone()).collect()
            } else {
                vec![fdef.ret_type.clone()]
            };
            if declared.iter().any(|t| is_poly_type_name(t)) && col_names.len() == declared.len() {
                let resolved: Vec<ColType> = declared
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        resolve_poly_type(&bind, t)
                            .unwrap_or_else(|| col_types.get(i).copied().unwrap_or(ColType::Text))
                    })
                    .collect();
                if resolved != col_types {
                    let mut coerced_rows = Vec::with_capacity(rows.len());
                    for r in rows {
                        let cells: Vec<Value> = r.iter().cloned().collect();
                        coerced_rows.push(Row::new(super::funcs::coerce_from_cells(
                            cells, &resolved, &col_names,
                        )?));
                    }
                    rows = coerced_rows;
                    col_types = resolved;
                }
            }
        }
        // v2.13: a plain scalar result is named for the function and
        // typed by the declaration (PG's chooseScalarFunctionAlias
        // input), whatever the body's SELECT aliases say.
        let plain_scalar = !fdef.returns_set
            && !fdef.has_outputs()
            && !fdef.ret_type.eq_ignore_ascii_case("record")
            && !is_named_composite_ret(q.eng, q.snap, q.own, q.session, &fdef.ret_type);
        if plain_scalar && col_names.len() == 1 {
            col_names = vec![name.to_string()];
            if let Ok(ct) = crate::sql::coltype_by_name(&fdef.ret_type) {
                col_types = vec![ct];
            }
        }
        let authoritative = !plain_scalar;
        return Ok((col_names, col_types, rows, authoritative));
    }
    validate_coldef_for_builtin(name, col_defs)?;
    // v2.60: text-search SRFs (ts_token_type / ts_parse / ts_debug /
    // ts_stat) — they need the registry (config resolution) and, for
    // ts_stat, SPI execution of its query argument.
    if matches!(
        name,
        "ts_token_type"
            | "ts_parse"
            | "ts_debug"
            | "ts_stat"
            | "to_tsquery"
            | "plainto_tsquery"
            | "phraseto_tsquery"
            | "websearch_to_tsquery"
            | "to_tsvector"
            | "ts_headline"
            | "ts_lexize"
            | "ts_rewrite"
            | "get_current_ts_config"
    ) {
        let (names, types, rows) = super::tsearch::eval_ts_srf(q, name, &arg_vals)?;
        let (names, types) = if col_defs.is_empty() {
            (names, types)
        } else {
            (
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| *t).collect(),
            )
        };
        // A single-column function's column takes the table alias
        // as its name in PG (function_item_schema_auth's rename
        // rule), so single-column results are not authoritative.
        let authoritative = names.len() != 1;
        return Ok((names, types, rows, authoritative));
    }
    // v1.87: pg_input_error_info resolves user-defined types against
    // the live catalog (domains, composites, aclitem, reg*).
    let (col_names, row_vals) = if name == "pg_input_error_info" && arg_vals.len() == 2 {
        let (n, r) = pg_input_error_info_catalog(q, &arg_vals)?;
        (n, r)
    } else {
        eval_table_function(name, &arg_vals)?
    };
    // v0.46: PG's real output types (generate_series is int4/int8/
    // numeric, so the wire RowDescription carries the right OIDs and
    // the harness canonicalizes numerics by value, not by text).
    // v0.79: unnest returns setof the array's element type — from the
    // value when available, else statically (so `unnest(NULL::int[])`
    // still reports int4 with zero rows, like PG's declared return
    // type; a text *literal* coerces to text[], like PG's unknown
    // literal, while a typed text value has no unnest signature).
    let col_types = if name == "unnest" {
        if args.len() != 1 {
            return Err(exec_err(
                "42883",
                "function unnest() does not exist".to_string(),
            ));
        }
        // v1.94: unnest(tsvector) expands to PG tsvector_unnest's
        // three OUT columns (lexeme text, positions int2[], weights
        // text[]); eval_table_function already expanded the row
        // Records into cells under those names.
        if matches!(arg_vals[0], Value::TsVector(_)) {
            vec![
                ColType::Text,
                ColType::Array(crate::storage::ArrayElem::SmallInt),
                ColType::Array(crate::storage::ArrayElem::Text),
            ]
        } else if let Some(fields) =
            unnest_record_elem_fields(q.eng, q.snap, q.own, q.session, &args[0])
        {
            fields.into_iter().map(|(_, t)| t).collect::<Vec<ColType>>()
        } else if let Some(types) = unnest_value_record_types(&arg_vals[0]) {
            // v2.45: the static field lookup missed (the argument
            // expression was rewritten past CastNamed recognition —
            // the UPDATE ... FROM path does this), but the evaluated
            // array's record elements carry the same fields
            // eval_table_function named the columns from. Derive
            // the types from the value so names and types agree
            // (previously this shape hit the names/types arity
            // debug_assert and killed the connection thread).
            types
        } else {
            let elem_ty = match &arg_vals[0] {
                Value::Array(a) => elem_scalar_type(a.elem),
                Value::Text(_) | Value::BpChar(_) => ColType::Text,
                Value::Null => {
                    let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
                    match expr_type(
                        &mut *q.eng,
                        q.snap,
                        q.own,
                        q.session,
                        &schemas,
                        &[],
                        &[],
                        &args[0],
                    ) {
                        Ok(ColType::Array(e)) => elem_scalar_type(e),
                        // Typing failed (e.g. a CTE reference, which the
                        // Describe path types properly): zero rows either
                        // way; fall back to text for the column type.
                        _ => ColType::Text,
                    }
                }
                other => return Err(func_arg_err(name, other)),
            };
            vec![elem_ty]
        }
    } else {
        table_function_col_types(name, &arg_vals)?
    };
    let authoritative = is_json_expansion_srf(name) || name == "pg_input_error_info";
    let rows: Vec<Row> = row_vals.into_iter().map(Row::new).collect();
    Ok((col_names, col_types, rows, authoritative))
}

/// v2.13: multi-argument unnest(), zipped (PG19's transform of
/// `unnest(a, b, ...)` into separate unnests combined like ROWS
/// FROM: max length, NULL padding).
pub(crate) fn eval_multi_unnest(
    q: &mut Q,
    scopes: &[Scope],
    args: &[Expr],
    arg_vals: &[Value],
) -> Result<(Vec<String>, Vec<ColType>, Vec<Row>, bool), ExecError> {
    let mut all_names: Vec<String> = Vec::new();
    let mut all_types: Vec<ColType> = Vec::new();
    // Column-major values: one Vec<Value> per output column.
    let mut columns: Vec<Vec<Value>> = Vec::new();
    for (a, v) in args.iter().zip(arg_vals.iter()) {
        let (names, types, rows) = unnest_one_column_set(q, scopes, a, v)?;
        let ncols = names.len();
        all_names.extend(names);
        all_types.extend(types);
        let mut cols: Vec<Vec<Value>> = vec![Vec::new(); ncols];
        for r in &rows {
            for (i, c) in cols.iter_mut().enumerate() {
                c.push(r.get(i).cloned().unwrap_or(Value::Null));
            }
        }
        columns.extend(cols);
    }
    let nrows = columns.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut rows = Vec::with_capacity(nrows);
    for i in 0..nrows {
        rows.push(Row::new(
            columns
                .iter()
                .map(|c| c.get(i).cloned().unwrap_or(Value::Null))
                .collect(),
        ));
    }
    Ok((all_names, all_types, rows, false))
}

/// v2.13: one argument of a multi-arg unnest: (names, types, rows).
/// A composite-element array expands to the element's fields; a
/// tsvector expands to its three OUT columns; anything else is one
/// column named `unnest`.
pub(crate) fn unnest_one_column_set(
    q: &mut Q,
    scopes: &[Scope],
    arg: &Expr,
    val: &Value,
) -> Result<(Vec<String>, Vec<ColType>, Vec<Row>), ExecError> {
    if matches!(val, Value::TsVector(_)) {
        let (_, rows) = eval_table_function("unnest", std::slice::from_ref(val))?;
        return Ok((
            vec![
                "lexeme".to_string(),
                "positions".to_string(),
                "weights".to_string(),
            ],
            vec![
                ColType::Text,
                ColType::Array(crate::storage::ArrayElem::SmallInt),
                ColType::Array(crate::storage::ArrayElem::Text),
            ],
            rows.into_iter().map(Row::new).collect(),
        ));
    }
    if let Some(fields) = unnest_record_elem_fields(q.eng, q.snap, q.own, q.session, arg) {
        let (names, types): (Vec<String>, Vec<ColType>) = fields.into_iter().unzip();
        let mut rows = Vec::new();
        if let Value::Array(a) = val {
            for e in &a.elems {
                match e {
                    Value::Record(fs) => rows.push(Row::new(
                        names
                            .iter()
                            .map(|n| {
                                fs.iter()
                                    .find(|(fn_, _)| fn_ == n)
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or(Value::Null)
                            })
                            .collect(),
                    )),
                    _ => rows.push(Row::new(vec![Value::Null; names.len()])),
                }
            }
        }
        return Ok((names, types, rows));
    }
    let ty = match val {
        Value::Array(a) => elem_scalar_type(a.elem),
        Value::Null => {
            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
            match expr_type(
                &mut *q.eng,
                q.snap,
                q.own,
                q.session,
                &schemas,
                &[],
                &[],
                arg,
            ) {
                Ok(ColType::Array(e)) => elem_scalar_type(e),
                _ => ColType::Text,
            }
        }
        other => return Err(func_arg_err("unnest", other)),
    };
    let (_, rows) = eval_table_function("unnest", std::slice::from_ref(val))?;
    Ok((
        vec!["unnest".to_string()],
        vec![ty],
        rows.into_iter().map(Row::new).collect(),
    ))
}

/// v2.13: append the WITH ORDINALITY column (bigint, 1-based,
/// named `ordinality`) to a resolved function result.
pub(crate) fn apply_ordinality(
    names: &mut Vec<String>,
    types: &mut Vec<ColType>,
    rows: &mut [Row],
) {
    names.push("ordinality".to_string());
    types.push(ColType::BigInt);
    for (i, r) in rows.iter_mut().enumerate() {
        let mut cells: Vec<Value> = r.iter().cloned().collect();
        cells.push(Value::BigInt(i as i64 + 1));
        *r = Row::new(cells);
    }
}

/// v2.13: evaluate a ROWS FROM(...) item: each part resolves like a
/// single function call; the parts zip (max row count, NULL
/// padding). The top-level column definition list rules are PG19
/// parse_clause.c's: multiple functions -> 42601, WITH ORDINALITY
/// + coldef -> 42601, per-part + top-level -> 42601.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_rows_from_item(
    q: &mut Q,
    scopes: &[Scope],
    parts: &[RowsFromPart],
    alias: &Option<String>,
    col_aliases: &[String],
    col_defs: &[(String, ColType, Option<String>)],
    ordinality: bool,
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    let mut top_defs: &[(String, ColType, Option<String>)] = &[];
    if !col_defs.is_empty() {
        if parts.len() != 1 {
            return Err(exec_err(
                "42601",
                "ROWS FROM() with multiple functions cannot have a column definition list"
                    .to_string(),
            ));
        }
        if ordinality {
            return Err(exec_err(
                "42601",
                "WITH ORDINALITY cannot be used with a column definition list".to_string(),
            ));
        }
        if !parts[0].col_defs.is_empty() {
            return Err(exec_err(
                "42601",
                "multiple column definition lists are not allowed for the same function"
                    .to_string(),
            ));
        }
        top_defs = col_defs;
    }
    let mut all_names: Vec<String> = Vec::new();
    let mut all_types: Vec<ColType> = Vec::new();
    let mut part_rows: Vec<Vec<Row>> = Vec::with_capacity(parts.len());
    let mut widths: Vec<usize> = Vec::with_capacity(parts.len());
    for (i, part) in parts.iter().enumerate() {
        let defs = if i == 0 && !top_defs.is_empty() {
            top_defs
        } else {
            &part.col_defs
        };
        let (names, types, rows, _auth) = eval_srf_call(q, scopes, &part.name, &part.args, defs)?;
        widths.push(names.len());
        all_names.extend(names);
        all_types.extend(types);
        part_rows.push(rows);
    }
    let nrows = part_rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut rows: Vec<Row> = Vec::with_capacity(nrows);
    for i in 0..nrows {
        let mut cells: Vec<Value> = Vec::with_capacity(all_names.len());
        for (pi, pr) in part_rows.iter().enumerate() {
            match pr.get(i) {
                Some(r) => cells.extend(r.iter().cloned()),
                None => {
                    // Pad with NULLs for this part's column count.
                    cells.extend(std::iter::repeat_n(Value::Null, widths[pi]));
                }
            }
        }
        rows.push(Row::new(cells));
    }
    if ordinality {
        apply_ordinality(&mut all_names, &mut all_types, &mut rows);
    }
    finish_function_item_auth(
        "rows_from",
        alias,
        col_aliases,
        &all_names,
        &all_types,
        rows,
        true,
    )
}

/// v0.46: evaluate one function FROM item against `scopes`: argument
/// expressions, then the table function, then schema and rows. The
/// caller chooses the scope chain — the outer query's scopes for the
/// uncorrelated case, one accumulated input row per call for implicit
/// LATERAL.
/// v2.13: WITH ORDINALITY and ROWS FROM(...) route through the
/// shared SRF resolver (eval_srf_call) so every FROM shape follows
/// the same column-definition-list rules.
#[allow(clippy::too_many_arguments)]
/// v2.65: PG19 func_table special forms that are single-output
/// scalar expressions, not set-returning functions: COALESCE,
/// COLLATION FOR, CURRENT_DATE, LOCALTIMESTAMP, CAST (create_view
/// tt20v). The parser stores them as FromItem::Function with these
/// marker names.
pub(crate) fn is_from_expr_function(name: &str) -> bool {
    matches!(
        name,
        "coalesce"
            | "collation for"
            | "current_date"
            | "current_time"
            | "current_timestamp"
            | "localtime"
            | "localtimestamp"
            | "current_catalog"
            | "current_role"
            | "current_schema"
            | "current_user"
            | "user"
            | "session_user"
            | "system_user"
            | "cast"
    )
}

/// v2.65: the scalar expression a FROM special form stands for.
pub(crate) fn from_expr_function_expr(name: &str, args: &[Expr]) -> Option<Expr> {
    match name {
        "coalesce" | "localtimestamp" | "localtime" | "current_time" | "current_timestamp"
        | "current_catalog" | "current_role" | "current_schema" | "current_user" | "user"
        | "session_user" | "system_user" => Some(Expr::Func {
            name: name.to_string(),
            args: args.to_vec(),
        }),
        "current_date" => Some(Expr::Func {
            name: name.to_string(),
            args: Vec::new(),
        }),
        "collation for" => args.first().map(|a| Expr::CollationFor {
            expr: Box::new(a.clone()),
        }),
        "cast" => args.first().cloned(),
        _ => None,
    }
}

/// v2.65: FigureColname + range name for a FROM special form
/// (PG19: a single-output function RTE's column takes the alias
/// name when one is given; CAST's figure name is the type name).
pub(crate) fn from_expr_function_names(
    name: &str,
    args: &[Expr],
    alias: &Option<String>,
    col_aliases: &[String],
) -> (String, String) {
    let figure = match name {
        "collation for" => "collation".to_string(),
        "cast" => match args.first() {
            Some(Expr::Cast { to, .. }) => crate::exec::describe::coltype_pg_name(to),
            _ => "cast".to_string(),
        },
        other => other.to_string(),
    };
    let col = col_aliases
        .first()
        .cloned()
        .or_else(|| alias.clone())
        .unwrap_or_else(|| figure.clone());
    let qual = alias.clone().unwrap_or(figure);
    (qual, col)
}

/// v2.65: schema of a FROM special-form RTE (one column, or the
/// query-specified column definition list when one is written:
/// PG names/types the outputs from the list, execSRF.c).
pub(crate) fn from_expr_function_schema(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    name: &str,
    args: &[Expr],
    alias: &Option<String>,
    col_aliases: &[String],
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<Vec<QCol>, ExecError> {
    let expr = from_expr_function_expr(name, args)
        .ok_or_else(|| exec_err("42883", format!("function {} does not exist", name)))?;
    if !col_defs.is_empty() {
        let (qual, _) = from_expr_function_names(name, args, alias, col_aliases);
        return Ok(col_defs
            .iter()
            .enumerate()
            .map(|(i, (n, ty, _))| QCol {
                qual: qual.clone(),
                name: n.clone(),
                ty: ty.clone(),
                hidden: false,
                src_ord: i as u32,
            })
            .collect());
    }
    let ty = crate::exec::describe::expr_type(eng, snap, own, session, &[], &[], &[], &expr)?;
    let (qual, col) = from_expr_function_names(name, args, alias, col_aliases);
    Ok(vec![QCol {
        qual,
        name: col,
        ty,
        hidden: false,
        src_ord: 0,
    }])
}

/// v2.65: evaluate a FROM special-form RTE: exactly one row.
/// With a column definition list, the produced record must match
/// it in attribute count (PG19 execSRF.c tupledesc_match: 42804).
pub(crate) fn eval_from_expr_function(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
    alias: &Option<String>,
    col_aliases: &[String],
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    let schema = from_expr_function_schema(
        q.eng,
        q.snap,
        q.own,
        q.session,
        name,
        args,
        alias,
        col_aliases,
        col_defs,
    )?;
    let expr = from_expr_function_expr(name, args)
        .ok_or_else(|| exec_err("42883", format!("function {} does not exist", name)))?;
    let v = eval_expr(q, scopes, &expr)?;
    if !col_defs.is_empty() {
        let cells: Vec<Value> = match &v {
            Value::Record(fields) => fields.iter().map(|(_, fv)| fv.clone()).collect(),
            other => vec![other.clone()],
        };
        if cells.len() != col_defs.len() {
            return Err(exec_err(
                "42804",
                "function return row and query-specified return row do not match".to_string(),
            ));
        }
        return Ok((
            schema,
            vec![QRow {
                cells: Row::new(cells),
                prov: Vec::new(),
            }],
        ));
    }
    Ok((
        schema,
        vec![QRow {
            cells: Row::new(vec![v]),
            prov: Vec::new(),
        }],
    ))
}

pub(crate) fn eval_function_item(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
    alias: &Option<String>,
    col_aliases: &[String],
    col_defs: &[(String, ColType, Option<String>)],
    json_table: Option<&JsonTableSpec>,
    xml_table: Option<&XmlTableSpec>,
    ordinality: bool,
    rows_from: &[RowsFromPart],
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    if !rows_from.is_empty() {
        return eval_rows_from_item(
            q,
            scopes,
            rows_from,
            alias,
            col_aliases,
            col_defs,
            ordinality,
        );
    }
    // v1.89: JSON_TABLE — its own evaluator over the jsonpath engine.
    if name == "json_table" {
        let resolved_args;
        let args: &[Expr] = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
            resolved_args = resolve_named_args(q.eng, name, args)?;
            &resolved_args
        } else {
            args
        };
        let mut arg_vals = Vec::with_capacity(args.len());
        for a in args {
            arg_vals.push(eval_expr(q, scopes, a)?);
        }
        let spec = json_table.ok_or_else(|| {
            exec_err(
                "XX000",
                "json_table FROM item without a COLUMNS tree".to_string(),
            )
        })?;
        return super::jsontable::eval_json_table(
            q,
            scopes,
            spec,
            args,
            &arg_vals,
            alias,
            col_aliases,
        );
    }
    // v2.42: XMLTABLE — its own evaluator over the XML/XPath engine.
    if name == "xmltable" {
        let mut arg_vals = Vec::with_capacity(args.len());
        for a in args {
            arg_vals.push(eval_expr(q, scopes, a)?);
        }
        let spec = xml_table.ok_or_else(|| {
            exec_err(
                "XX000",
                "xmltable FROM item without a COLUMNS spec".to_string(),
            )
        })?;
        return super::xmltable::eval_xml_table(q, scopes, spec, &arg_vals, alias, col_aliases);
    }
    if ordinality && !col_defs.is_empty() {
        return Err(exec_err(
            "42601",
            "WITH ORDINALITY cannot be used with a column definition list".to_string(),
        ));
    }
    let (mut col_names, mut col_types, mut rows, authoritative) =
        eval_srf_call(q, scopes, name, args, col_defs)?;
    if ordinality {
        apply_ordinality(&mut col_names, &mut col_types, &mut rows);
    }
    finish_function_item_auth(
        name,
        alias,
        col_aliases,
        &col_names,
        &col_types,
        rows,
        authoritative,
    )
}

/// v1.84: evaluate a record-returning json function FROM item
/// (json(b)_populate_record(set), json(b)_to_record(set)). The row
/// type resolves from the call site: a column definition list when
/// present, else the populate base argument's named type or record
/// value; to_record* without definitions is PG's 42601. A NULL
/// document yields one base/NULL row for the scalar forms and no
/// rows for the set forms.
pub(crate) fn eval_json_record_table_function(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
    arg_vals: &[Value],
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<(Vec<String>, Vec<ColType>, Vec<Row>), ExecError> {
    let is_set = name.ends_with("recordset");
    let is_populate = name.contains("populate");
    let want_args = if is_populate { 2 } else { 1 };
    if args.len() != want_args || arg_vals.len() != want_args {
        return Err(exec_err(
            "42883",
            format!("function {name}() does not exist"),
        ));
    }
    let (fields, base_val): (Vec<PopField>, Option<Value>) = if is_populate {
        let base_val = arg_vals[0].clone();
        // PG19 validates a query-specified column definition list
        // against the function's intrinsic return row (the base
        // argument's static type) when that type is determinable:
        // count and field types must match exactly (42804).
        if !col_defs.is_empty() {
            if let Some(intrinsic) = static_base_field_types(q, scopes, &args[0]) {
                let mismatch = intrinsic.len() != col_defs.len()
                    || intrinsic
                        .iter()
                        .zip(col_defs.iter())
                        .any(|(t, (_, ct, _))| t != ct);
                if mismatch {
                    return Err(exec_err(
                        "42804",
                        "function return row and query-specified return row do not match",
                    ));
                }
            }
        }
        let fields = resolve_populate_fields(q, &args[0], &base_val, col_defs)?;
        (fields, Some(base_val))
    } else {
        if col_defs.is_empty() {
            return Err(exec_err(
                "42601",
                "a column definition list is required for functions returning \"record\"",
            ));
        }
        (
            resolve_populate_fields(q, &args[0], &Value::Null, col_defs)?,
            None,
        )
    };
    let col_names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
    let col_types: Vec<ColType> = fields.iter().map(|f| f.ty.clone()).collect();
    let base_fields: Option<Vec<(String, Value)>> = match &base_val {
        Some(Value::Record(fs)) => Some(fs.clone()),
        _ => None,
    };
    let doc_val = if is_populate {
        &arg_vals[1]
    } else {
        &arg_vals[0]
    };
    // Domain-typed base: PG coerces each result row to the domain.
    let domain = if is_populate {
        populate_domain_name(q, &args[0])
    } else {
        None
    };
    let check_row = |q: &mut Q, cells: &[Value]| -> Result<(), ExecError> {
        if let Some(dn) = &domain {
            let rec = Value::Record(
                col_names
                    .iter()
                    .cloned()
                    .zip(cells.iter().cloned())
                    .collect(),
            );
            check_domain_value(q, dn, &rec, false)?;
        }
        Ok(())
    };
    let mut rows: Vec<Row> = Vec::new();
    if *doc_val == Value::Null {
        if !is_set {
            let cells = fields
                .iter()
                .map(|f| {
                    base_fields
                        .as_ref()
                        .and_then(|b| b.iter().find(|(n, _)| n == &f.name).map(|(_, v)| v.clone()))
                        .unwrap_or(Value::Null)
                })
                .collect();
            rows.push(Row::new(cells));
        }
        return Ok((col_names, col_types, rows));
    }
    let tree = populate_doc_tree(name, doc_val)?
        .ok_or_else(|| exec_err("22023", "cannot call populate_composite on a scalar"))?;
    if is_set {
        let JsonbVal::Array(elems) = &tree else {
            return Err(exec_err(
                "22023",
                format!("cannot call {name} on a non-array"),
            ));
        };
        for el in elems {
            if !matches!(el, JsonbVal::Object(_)) {
                return Err(exec_err(
                    "22023",
                    format!("argument of {name} must be an array of objects"),
                ));
            }
            let vals = populate_fields(q, &fields, base_fields.as_ref(), el)?;
            check_row(q, &vals)?;
            rows.push(Row::new(vals));
        }
    } else {
        match &tree {
            JsonbVal::Object(_) => {
                let vals = populate_fields(q, &fields, base_fields.as_ref(), &tree)?;
                check_row(q, &vals)?;
                rows.push(Row::new(vals));
            }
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
    }
    Ok((col_names, col_types, rows))
}

/// v1.84: the statically determinable field types of a populate
/// base argument — a named composite cast's fields, or a ROW(...)
/// constructor's element types. None when no intrinsic row type is
/// determinable (PG then lets the column definition list rule).
pub(crate) fn static_base_field_types(
    q: &mut Q,
    scopes: &[Scope],
    base_expr: &Expr,
) -> Option<Vec<ColType>> {
    match base_expr {
        Expr::CastNamed { name, .. } => pop_fields_for_type(q, name)
            .ok()
            .map(|fs| fs.iter().map(|f| f.ty.clone()).collect()),
        Expr::Row(elems) => {
            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
            let mut out = Vec::with_capacity(elems.len());
            for e in elems {
                out.push(
                    expr_type(&mut *q.eng, q.snap, q.own, q.session, &schemas, &[], &[], e).ok()?,
                );
            }
            Some(out)
        }
        _ => None,
    }
}

/// v0.86: finish a user-defined function FROM item: build the output
/// schema (PG 19 column-alias arity rules) and wrap the rows.
/// v2.13: finish_function_item with authoritative column names
/// (see function_item_schema_auth).
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_function_item_auth(
    name: &str,
    alias: &Option<String>,
    col_aliases: &[String],
    col_names: &[String],
    col_types: &[ColType],
    rows: Vec<Row>,
    authoritative: bool,
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    let schema = function_item_schema_auth(
        name,
        col_names,
        col_types,
        alias,
        col_aliases,
        authoritative,
    )?;
    let rows = rows
        .into_iter()
        .map(|cells| QRow {
            cells,
            prov: Vec::new(),
        })
        .collect();
    Ok((schema, rows))
}

/// v0.46: true when a function FROM item's argument expressions reference
/// columns of the FROM items already accumulated to its left. PG treats
/// `FROM t, f(t.x)` as implicit LATERAL; such functions are re-evaluated
/// once per input row instead of once per query.
pub(crate) fn function_args_lateral(args: &[Expr], acc_schema: &[QCol]) -> bool {
    let mut refs = Vec::new();
    for a in args {
        collect_column_refs(a, &mut refs);
    }
    refs.iter().any(|(qt, nm)| match qt {
        Some(t) => acc_schema.iter().any(|c| c.qual == *t),
        None => acc_schema.iter().any(|c| c.name == *nm),
    })
}

/// v1.10: does this FROM item contain an explicit-LATERAL Derived,
/// VALUES, or Function at the current query level? Used for PG19
/// cross-nest LATERAL visibility (`FROM a, b JOIN LATERAL (SELECT a.x)
/// ...`): when the right subtree of a join contains a lateral item, the
/// subtree is rebuilt once per left row with the left row's scope
/// appended to the prefix. Does not descend into Derived subqueries
/// (separate query levels with their own prefix).
pub(crate) fn from_item_has_lateral(item: &FromItem) -> bool {
    match item {
        FromItem::Derived { lateral, .. }
        | FromItem::Values { lateral, .. }
        | FromItem::Function { lateral, .. } => *lateral,
        FromItem::Join { left, right, .. } => {
            from_item_has_lateral(left) || from_item_has_lateral(right)
        }
        _ => false,
    }
}

/// v1.10: PG19 forbids a CORRELATED lateral reference on RIGHT/FULL
/// joins (`ERROR: invalid reference to FROM-clause entry for table "a"`,
/// `DETAIL: The combining JOIN type must be INNER or LEFT for a LATERAL
/// reference`). Returns true when the lateral item references the
/// lateral scopes (prefix + immediate left). Uncorrelated LATERAL on
/// RIGHT/FULL is legal (the keyword is then a noise word).
pub(crate) fn lateral_is_correlated(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    bindings: &[Rc<CteBinding>],
    outer_schemas: &[&[QCol]],
    // v1.10: lateral-visible schemas, innermost last (prefix then left).
    scope_schemas: &[&[QCol]],
    right: &LateralRight,
) -> bool {
    // Does (qual, name) resolve to one of the lateral-visible schemas?
    // (Conservative: a qualifier matching a lateral schema, or an
    // unqualified name matching a visible column, counts as a lateral
    // reference — PG resolves such refs to the innermost scope.)
    let hits_lateral = |refs: &[(Option<String>, String)]| {
        refs.iter().any(|(qt, nm)| {
            scope_schemas.iter().any(|s| match qt {
                Some(t) => s.iter().any(|c| c.qual == *t),
                None => s.iter().any(|c| !c.hidden && c.name == *nm),
            })
        })
    };
    match right {
        LateralRight::Func {
            args, rows_from, ..
        } => {
            let mut refs = Vec::new();
            for a in *args {
                collect_column_refs(a, &mut refs);
            }
            for part in *rows_from {
                for a in &part.args {
                    collect_column_refs(a, &mut refs);
                }
            }
            hits_lateral(&refs)
        }
        LateralRight::Values { rows, .. } => {
            let mut refs = Vec::new();
            for row in *rows {
                for e in row {
                    collect_column_refs(e, &mut refs);
                }
            }
            hits_lateral(&refs)
        }
        LateralRight::Derived { sub, .. } => {
            // The subquery is correlated iff it resolves only with the
            // lateral scopes in the chain.
            let mut with: Vec<&[QCol]> =
                Vec::with_capacity(outer_schemas.len() + scope_schemas.len());
            with.extend_from_slice(outer_schemas);
            with.extend_from_slice(scope_schemas);
            let without_ok =
                describe_select(eng, snap, own, session, sub, bindings, outer_schemas).is_ok();
            let with_ok = describe_select(eng, snap, own, session, sub, bindings, &with).is_ok();
            !without_ok && with_ok
        }
    }
}

/// v1.10: a right-hand FROM item that must be evaluated once per left
/// row (PG19's LATERAL rule: the left row's columns are visible as the
/// innermost scope during evaluation). Explicit `LATERAL (SELECT ...)`
/// / `LATERAL (VALUES ...)` / `LATERAL func(...)` all arrive here; the
/// v0.46 implicit-LATERAL case (`FROM t, f(t.x)`) is the `Func` variant
/// with `explicit` unset in spirit.
#[derive(Clone, Copy)]
pub(crate) enum LateralRight<'a> {
    Func {
        name: &'a str,
        args: &'a [Expr],
        alias: &'a Option<String>,
        col_aliases: &'a [String],
        /// v1.84: typed column definitions (record functions).
        col_defs: &'a [(String, ColType, Option<String>)],
        /// v1.89: the JSON_TABLE COLUMNS tree (name == "json_table").
        json_table: Option<&'a JsonTableSpec>,
        /// v2.42: the XMLTABLE spec (name == "xmltable").
        xml_table: Option<&'a XmlTableSpec>,
        /// v2.13: WITH ORDINALITY on the function item.
        ordinality: bool,
        /// v2.13: ROWS FROM parts (empty for a plain function).
        rows_from: &'a [RowsFromPart],
    },
    Derived {
        sub: &'a SelectStmt,
        alias: &'a str,
        col_aliases: &'a [String],
    },
    Values {
        rows: &'a [Vec<Expr>],
        alias: &'a str,
        col_aliases: &'a [String],
    },
}

/// v1.10: static output schema of a LATERAL right-hand item, inferred
/// from types only (PG19 fixes the item's rowtype at plan time). Shared
/// by the executor and the Describe path so wire OIDs agree exactly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lateral_right_schema(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    bindings: &[Rc<CteBinding>],
    outer_schemas: &[&[QCol]],
    // v1.10: schemas visible to correlated references, innermost last:
    // the textually-preceding FROM-item schemas (cross-nest LATERAL)
    // followed by the immediate left input's schema.
    scope_schemas: &[&[QCol]],
    right: &LateralRight,
) -> Result<Vec<QCol>, ExecError> {
    match right {
        LateralRight::Func {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            json_table,
            xml_table,
            ordinality,
            rows_from,
        } => lateral_function_schema(
            eng,
            snap,
            own,
            session,
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            *json_table,
            *xml_table,
            // v1.10: arg type inference sees the innermost scope (the
            // immediate left input), as before.
            scope_schemas.last().copied().unwrap_or(&[]),
            *ordinality,
            rows_from,
        ),
        LateralRight::Derived {
            sub,
            alias,
            col_aliases,
        } => {
            // Correlated refs resolve against the enclosing schemas
            // with the left input innermost (PG19); textually-preceding
            // FROM-item schemas sit between the outer query and the
            // immediate left (cross-nest LATERAL).
            let mut schemas: Vec<&[QCol]> =
                Vec::with_capacity(outer_schemas.len() + scope_schemas.len());
            schemas.extend_from_slice(outer_schemas);
            schemas.extend_from_slice(scope_schemas);
            let cols = describe_select(eng, snap, own, session, sub, bindings, &schemas)?;
            // v0.23: more column aliases than output columns is 42601.
            check_col_alias_arity(alias, cols.len(), col_aliases)?;
            Ok(cols
                .into_iter()
                .enumerate()
                .map(|(i, (n, ty))| QCol {
                    qual: (*alias).to_string(),
                    name: col_aliases.get(i).cloned().unwrap_or(n),
                    ty,
                    hidden: false,
                    src_ord: i as u32,
                })
                .collect())
        }
        LateralRight::Values {
            rows,
            alias,
            col_aliases,
        } => {
            let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
            check_col_alias_arity(alias, ncols, col_aliases)?;
            let mut schemas: Vec<&[QCol]> =
                Vec::with_capacity(outer_schemas.len() + scope_schemas.len());
            schemas.extend_from_slice(outer_schemas);
            schemas.extend_from_slice(scope_schemas);
            Ok((0..ncols)
                .map(|i| {
                    // Static type inference (the Describe path shares
                    // this helper, so both agree); a column no row can
                    // hint is TEXT, like the non-LATERAL VALUES path.
                    let ty = rows
                        .iter()
                        .filter_map(|r| r.get(i))
                        .filter_map(|e| {
                            lateral_values_coltype(eng, snap, own, session, bindings, &schemas, e)
                        })
                        .max_by_key(type_rank)
                        .unwrap_or(ColType::Text);
                    QCol {
                        qual: (*alias).to_string(),
                        name: col_aliases
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("column{}", i + 1)),
                        ty,
                        hidden: false,
                        src_ord: i as u32,
                    }
                })
                .collect())
        }
    }
}

/// v1.10: static type of one LATERAL VALUES cell. `expr_type` needs
/// parsed CTE defs (unavailable here), so use the Describe-path helper
/// `hint_type` like `from_schema_item` does — except scalar subqueries,
/// which are described with the real enclosing scopes so a correlated
/// `VALUES ((SELECT s.i))` types as its true type, not TEXT.
pub(crate) fn lateral_values_coltype(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    bindings: &[Rc<CteBinding>],
    schemas: &[&[QCol]],
    e: &Expr,
) -> Option<ColType> {
    if let Expr::ScalarSub(sub) = e {
        let cols = describe_select(eng, snap, own, session, sub, bindings, schemas).ok()?;
        return if cols.len() == 1 {
            Some(cols[0].1.clone())
        } else {
            None
        };
    }
    hint_type(eng, snap, own, session, schemas, e)
}

/// v1.10: execute a join whose right side is LATERAL: the right item
/// is evaluated once per left row with the left row as the innermost
/// scope (PG19's LATERAL rule). The right schema is computed statically
/// up front, so an empty left input still yields the right columns.
/// `on`/`using` apply per pair like the normal path; RIGHT/FULL
/// preserve per-left-row unmatched right rows (each lateral
/// evaluation's rows are the inner set for their left row).
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_lateral_join(
    q: &mut Q,
    outer: &[Scope],
    // v1.10: scopes of textually-preceding FROM-item rows (cross-nest
    // LATERAL, PG19): visible to the right item between the outer query
    // and the immediate left row.
    prefix: &[Scope],
    lschema: &[QCol],
    lrows: &[QRow],
    right: &LateralRight,
    kind: JoinKind,
    on: &Option<Expr>,
    using: &[String],
    natural: bool,
    using_alias: Option<&str>,
    alias: Option<&str>,
    col_aliases: &[String],
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    // v1.26: LATERAL namespace marker (PG19 `scanNameSpaceForRefname` /
    // `check_agglevels_and_constraints`). Pushed once for the whole
    // join: every left row rebuilds the same scope shape
    // (`outer + prefix + [left row]`), and the marker pops on every
    // return path via the guard.
    let _lateral_ns = push_lateral_ns(q.depth, outer.len(), prefix.len());
    let outer_schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
    // Static schemas, innermost last: preceding FROM items, then the
    // immediate left input.
    let scope_schemas: Vec<&[QCol]> = prefix
        .iter()
        .map(|s| s.schema)
        .chain(std::iter::once(lschema))
        .collect();
    let rschema = lateral_right_schema(
        &*q.eng,
        q.snap,
        q.own,
        q.session,
        &q.ctes,
        &outer_schemas,
        &scope_schemas,
        right,
    )?;
    // Same merged layout as a regular join, so the describe path and
    // execution agree exactly.
    let layout = plan_join(
        lschema,
        &rschema,
        using,
        natural,
        using_alias,
        alias,
        col_aliases,
    )?;
    let schema = layout.schema.clone();
    // USING keys become a merged-key equijoin predicate, exactly like
    // the normal path; otherwise the explicit ON clause.
    let on_expr: Option<Expr> = if !layout.keys.is_empty() {
        let mut cond: Option<Expr> = None;
        for (li, ri) in &layout.keys {
            let lc = &lschema[*li];
            let rc = &rschema[*ri];
            let eq = Expr::Cmp {
                op: CmpOp::Eq,
                left: Box::new(Expr::Column {
                    table: Some(lc.qual.clone()),
                    name: lc.name.clone(),
                }),
                right: Box::new(Expr::Column {
                    table: Some(rc.qual.clone()),
                    name: rc.name.clone(),
                }),
            };
            cond = Some(match cond {
                None => eq,
                Some(c) => Expr::And(Box::new(c), Box::new(eq)),
            });
        }
        cond
    } else {
        on.clone()
    };
    let preserve_left = matches!(kind, JoinKind::Left | JoinKind::Full);
    let preserve_right = matches!(kind, JoinKind::Right | JoinKind::Full);
    let null_l = QRow {
        cells: Row::new(vec![Value::Null; lschema.len()]),
        prov: Vec::new(),
    };
    let null_r = QRow {
        cells: Row::new(vec![Value::Null; rschema.len()]),
        prov: Vec::new(),
    };
    let mut rows = Vec::new();
    for l in lrows {
        // The left row is the innermost scope when the right side is
        // evaluated; textually-preceding FROM rows (cross-nest LATERAL)
        // sit between the enclosing query scopes and the left row.
        let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + prefix.len() + 1);
        scopes.extend_from_slice(outer);
        scopes.extend_from_slice(prefix);
        scopes.push(Scope {
            schema: lschema,
            row: &l.cells,
            prov: None,
        });
        let rrows = eval_lateral_right(q, &scopes, &rschema, right)?;
        let mut matched_right = vec![false; rrows.len()];
        let mut matched = false;
        for (ri, r) in rrows.iter().enumerate() {
            // The ON clause sees the merged pair, like the normal
            // path's slow path (ambiguity raises 42702 identically).
            let pair = combine_join_pair(l, r, &layout, kind);
            let keep = match &on_expr {
                None => true,
                Some(p) => {
                    let frame = Scope {
                        schema: &schema,
                        row: &pair.cells,
                        prov: None,
                    };
                    let mut pscopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                    pscopes.extend_from_slice(outer);
                    pscopes.push(frame);
                    check_bool(eval_expr(q, &pscopes, p)?, "join condition")?
                }
            };
            if keep {
                matched = true;
                matched_right[ri] = true;
                rows.push(pair);
            }
        }
        if !matched && preserve_left {
            rows.push(combine_join_pair(l, &null_r, &layout, kind));
        }
        // v0.20 semantics: right rows that never matched are emitted
        // with NULLs for the left columns — per left row, since each
        // lateral evaluation's rows are that row's inner set.
        if preserve_right {
            for (ri, r) in rrows.iter().enumerate() {
                if !matched_right[ri] {
                    rows.push(combine_join_pair(&null_l, r, &layout, kind));
                }
            }
        }
    }
    Ok((schema, rows))
}

/// v1.10: cross-nest LATERAL (`FROM a, b JOIN LATERAL (SELECT a.x) ...`,
/// PG19). The right subtree contains a lateral item that may reference
/// the left row, so the subtree is rebuilt once per left row with the
/// left row's scope appended to the prefix. The merged output schema is
/// computed statically up front (via the describe path, which shares
/// `lateral_right_schema`/`plan_join` with execution); combination uses
/// the same per-pair ON/USING semantics as `eval_lateral_join`, without
/// the hash-join/pushdown fast paths. `right` is always a `Join` here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_cross_nest_join(
    q: &mut Q,
    outer: &[Scope],
    prefix: &[Scope],
    lschema: &[QCol],
    lrows: &[QRow],
    right: &FromItem,
    kind: JoinKind,
    on: &Option<Expr>,
    using: &[String],
    natural: bool,
    using_alias: Option<&str>,
    alias: Option<&str>,
    col_aliases: &[String],
    need_prov: bool,
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    // Static right schema (describe path) with the left schema as
    // preceding-sibling scope, so the merged layout never depends on
    // row values.
    let outer_schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
    let prefix_schemas: Vec<&[QCol]> = prefix.iter().map(|s| s.schema).collect();
    let mut rdesc: Vec<Vec<QCol>> = Vec::new();
    let mut right_prefix: Vec<&[QCol]> = Vec::with_capacity(prefix_schemas.len() + 1);
    right_prefix.extend_from_slice(&prefix_schemas);
    right_prefix.push(lschema);
    from_schema_item(
        &*q.eng,
        q.snap,
        q.own,
        q.session,
        right,
        &mut rdesc,
        &[],
        &q.ctes,
        &outer_schemas,
        &right_prefix,
    )?;
    let rschema: Vec<QCol> = rdesc.into_iter().flatten().collect();
    // Same merged layout as a regular join, so the describe path and
    // execution agree exactly.
    let layout = plan_join(
        lschema,
        &rschema,
        &using,
        natural,
        using_alias,
        alias,
        col_aliases,
    )?;
    let schema = layout.schema.clone();
    // USING keys become a merged-key equijoin predicate, like the
    // normal path; otherwise the explicit ON clause.
    let on_expr: Option<Expr> = if !layout.keys.is_empty() {
        let mut cond: Option<Expr> = None;
        for (li, ri) in &layout.keys {
            let lc = &lschema[*li];
            let rc = &rschema[*ri];
            let eq = Expr::Cmp {
                op: CmpOp::Eq,
                left: Box::new(Expr::Column {
                    table: Some(lc.qual.clone()),
                    name: lc.name.clone(),
                }),
                right: Box::new(Expr::Column {
                    table: Some(rc.qual.clone()),
                    name: rc.name.clone(),
                }),
            };
            cond = Some(match cond {
                None => eq,
                Some(c) => Expr::And(Box::new(c), Box::new(eq)),
            });
        }
        cond
    } else {
        on.clone()
    };
    let is_cross = kind == JoinKind::Cross;
    let on_pred: Option<&Expr> = if is_cross { None } else { on_expr.as_ref() };
    let preserve_left = matches!(kind, JoinKind::Left | JoinKind::Full);
    let preserve_right = matches!(kind, JoinKind::Right | JoinKind::Full);
    let null_l = QRow {
        cells: Row::new(vec![Value::Null; lschema.len()]),
        prov: Vec::new(),
    };
    let null_r = QRow {
        cells: Row::new(vec![Value::Null; rschema.len()]),
        prov: Vec::new(),
    };
    let mut rows = Vec::new();
    // v1.26: cross-nest LATERAL inheritance. The right subtree is rebuilt
    // once per left row with `prefix + [left row]` appended to `outer`;
    // a lateral item nested in that subtree (at the same `q.depth`)
    // extends its namespace marker over those trailing scopes. Published
    // for the whole row loop and restored afterwards; sibling lateral
    // items each read the same value. Non-lateral references in the
    // right subtree never consult it.
    let _lateral_inherit = LateralInheritGuard {
        prev: LATERAL_INHERIT.with(|s| s.borrow_mut().replace((prefix.len() + 1, q.depth))),
    };
    for l in lrows {
        let mut prefix2: Vec<Scope> = Vec::with_capacity(prefix.len() + 1);
        prefix2.extend_from_slice(prefix);
        prefix2.push(Scope {
            schema: lschema,
            row: &l.cells,
            prov: None,
        });
        let (_, rrows) = build_source(
            q, outer, right, None, need_prov, need_prov, need_prov, None, None, &prefix2,
        )?;
        let mut matched_right = vec![false; rrows.len()];
        let mut matched = false;
        for (ri, r) in rrows.iter().enumerate() {
            // The ON clause sees the merged pair, like the normal
            // path's slow path (ambiguity raises 42702 identically).
            let pair = combine_join_pair(l, r, &layout, kind);
            let keep = match &on_pred {
                None => true,
                Some(p) => {
                    let frame = Scope {
                        schema: &schema,
                        row: &pair.cells,
                        prov: None,
                    };
                    let mut pscopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                    pscopes.extend_from_slice(outer);
                    pscopes.push(frame);
                    check_bool(eval_expr(q, &pscopes, p)?, "join condition")?
                }
            };
            if keep {
                matched = true;
                matched_right[ri] = true;
                rows.push(pair);
            }
        }
        if !matched && preserve_left {
            rows.push(combine_join_pair(l, &null_r, &layout, kind));
        }
        // v0.20 semantics: right rows that never matched are emitted
        // with NULLs for the left columns — per left row, since each
        // rebuild's rows are that row's inner set.
        if preserve_right {
            for (ri, r) in rrows.iter().enumerate() {
                if !matched_right[ri] {
                    rows.push(combine_join_pair(&null_l, r, &layout, kind));
                }
            }
        }
    }
    Ok((schema, rows))
}

/// v1.10: evaluate a LATERAL right-hand item for one left row.
/// `scopes` is the enclosing scopes plus the left row as the innermost
/// frame (PG19's LATERAL rule). Returned rows are in `rschema` layout;
/// the schema itself was fixed up front.
pub(crate) fn eval_lateral_right(
    q: &mut Q,
    scopes: &[Scope],
    rschema: &[QCol],
    right: &LateralRight,
) -> Result<Vec<QRow>, ExecError> {
    match right {
        LateralRight::Func {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            json_table,
            xml_table,
            ordinality,
            rows_from,
        } => {
            let (_, frows) = eval_function_item(
                q,
                scopes,
                name,
                args,
                alias,
                col_aliases,
                col_defs,
                *json_table,
                *xml_table,
                *ordinality,
                rows_from,
            )?;
            Ok(frows)
        }
        LateralRight::Derived { sub, .. } => {
            // Same evaluation as a plain derived table, but the left
            // row's scope is visible (PG19 LATERAL). Rows are already
            // in the statically-computed layout.
            let out = {
                let mut sub_q = Q {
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
                    plan_fold_memo: q.plan_fold_memo.clone(),
                    hashed_in: q.hashed_in.clone(),
                    // v0.89: plain subqueries never see the UPDATE overlay.
                    pending_updates: None,
                    write: q.write.as_mut().map(QWrite::reborrow),
                };
                run_select(&mut sub_q, sub, scopes)?
            };
            Ok(out
                .rows
                .into_iter()
                .map(|cells| QRow {
                    cells,
                    prov: Vec::new(),
                })
                .collect())
        }
        LateralRight::Values { rows, .. } => {
            let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
            let mut eval_rows: Vec<Vec<Value>> = Vec::new();
            for row in *rows {
                // v0.54: ragged VALUES is a syntax error (42601), like
                // the non-LATERAL path.
                if row.len() != ncols {
                    return Err(exec_err(
                        "42601",
                        format!(
                            "VALUES lists must all be the same length ({} vs {})",
                            ncols,
                            row.len()
                        ),
                    ));
                }
                // v1.10: row expressions see the left row (LATERAL).
                eval_rows.extend(expand_values_srf_row(q, scopes, row)?);
            }
            // Coerce each cell to the statically-inferred column type,
            // like the non-LATERAL VALUES arm.
            let mut out = Vec::with_capacity(eval_rows.len());
            for vals in eval_rows {
                let mut cells: Vec<Value> = Vec::with_capacity(vals.len());
                for (i, v) in vals.into_iter().enumerate() {
                    let col = &rschema[i];
                    cells.push(coerce_value(v, &col.ty, &col.name)?);
                }
                out.push(QRow {
                    cells: Row::new(cells),
                    prov: Vec::new(),
                });
            }
            Ok(out)
        }
    }
}

/// v1.92: the named composite fields of a type name (CREATE TYPE
/// composite or table rowtype): (field, type, nested type name).
fn named_composite_fields(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    type_name: &str,
) -> Option<Vec<(String, ColType, Option<String>)>> {
    if let Some(st) = eng.db.find_type(type_name) {
        if let Some(fields) = &st.composite {
            return Some(fields.clone());
        }
    }
    let t = eng.db.find_table(type_name, snap, &[own], session)?;
    Some(
        t.columns
            .iter()
            .enumerate()
            .map(|(i, (n, c))| {
                (
                    n.clone(),
                    c.clone(),
                    t.domain_types.get(i).cloned().flatten(),
                )
            })
            .collect(),
    )
}

/// v1.92: the named type an expression statically carries, as
/// (type name, is-array-of-that-name). Covers the shapes whose
/// element type matters for unnest: casts to named types, SQL/JSON
/// query/value RETURNING specs, and field access into a named
/// composite (where the field's stored nested name is the
/// element type for array fields).
fn expr_named_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    e: &Expr,
) -> Option<(String, bool)> {
    match e {
        Expr::CastNamed { name, .. } => Some(match name.strip_suffix("[]") {
            Some(base) => (base.to_string(), true),
            None => (name.clone(), false),
        }),
        Expr::Func { name, args, .. } if name == "__sqljson_query" || name == "__sqljson_value" => {
            let slot = if name == "__sqljson_query" { 9 } else { 7 };
            let spec = match args.get(slot) {
                Some(Expr::Literal(Literal::Text(t))) => t.clone(),
                _ => return None,
            };
            Some(match spec.strip_suffix("[]") {
                Some(base) => (base.to_string(), true),
                None => (spec.to_string(), false),
            })
        }
        Expr::FieldAccess { expr: base, field } => {
            let (bn, _) = expr_named_type(eng, snap, own, session, base)?;
            let fields = named_composite_fields(eng, snap, own, session, &bn)?;
            let (_, ty, nested) = fields.iter().find(|(n, _, _)| n == field)?;
            let nested = nested.clone()?;
            Some((nested, matches!(ty, ColType::Array(_))))
        }
        _ => None,
    }
}

/// v1.92: for an unnest argument, the (name, type) field list of
/// its composite element type when the argument is an array of a
/// named composite (PG expands unnest of a record array to the
/// composite's columns).
/// v2.45: the field types of an evaluated array-of-records value
/// (first non-null record element), mirroring how
/// eval_table_function derives the column NAMES for unnest of a
/// record array. Fallback for when the argument expression's static
/// named-type lookup misses.
fn unnest_value_record_types(v: &Value) -> Option<Vec<ColType>> {
    let Value::Array(a) = v else {
        return None;
    };
    let rec = a.elems.iter().find_map(|e| match e {
        Value::Record(fs) => Some(fs),
        _ => None,
    })?;
    Some(rec.iter().map(|(_, fv)| fv.col_type()).collect())
}

fn unnest_record_elem_fields(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    arg: &Expr,
) -> Option<Vec<(String, ColType)>> {
    let (elem_name, is_array) = expr_named_type(eng, snap, own, session, arg)?;
    if !is_array {
        return None;
    }
    let fields = named_composite_fields(eng, snap, own, session, &elem_name)?;
    Some(fields.into_iter().map(|(n, t, _)| (n, t)).collect())
}

/// v1.92: for a field-access unnest argument, the field's declared
/// type (expr_type loses it, returning the record pseudo-type).
fn unnest_arg_field_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    arg: &Expr,
) -> Option<ColType> {
    let Expr::FieldAccess { expr: base, field } = arg else {
        return None;
    };
    let (bn, _) = expr_named_type(eng, snap, own, session, base)?;
    let fields = named_composite_fields(eng, snap, own, session, &bn)?;
    fields
        .into_iter()
        .find(|(n, _, _)| n == field)
        .map(|(_, t, _)| t)
}

/// v2.13: the static (names, types) of a named rowtype return —
/// a table's columns or a CREATE TYPE composite's fields. None
/// when the name is neither.
pub(crate) fn static_rowtype_fields(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    ret_type: &str,
) -> Option<(Vec<String>, Vec<ColType>)> {
    if let Some(t) = eng.db.find_table(ret_type, snap, &[own], session) {
        return Some((
            t.columns.iter().map(|(n, _)| n.clone()).collect(),
            t.columns.iter().map(|(_, c)| c.clone()).collect(),
        ));
    }
    if let Some(st) = eng.db.find_type(ret_type) {
        if let Some(fields) = &st.composite {
            return Some((
                fields.iter().map(|(n, _, _)| n.clone()).collect(),
                fields.iter().map(|(_, c, _)| c.clone()).collect(),
            ));
        }
    }
    // v2.35: a view's rowtype (RETURNS SETOF <view>) — the view's
    // output columns are the fields.
    if eng.db.find_view(ret_type, snap, own).is_some() {
        if let Ok(cols) =
            crate::exec::viewdml::view_columns_of_db(eng, snap, own, session, ret_type)
        {
            return Some((
                cols.iter().map(|(n, _)| n.clone()).collect(),
                cols.iter().map(|(_, c)| c.clone()).collect(),
            ));
        }
    }
    None
}

/// v2.13: static output columns of one unnest() argument (the
/// Describe-side counterpart of unnest_one_column_set).
#[allow(clippy::too_many_arguments)]
pub(crate) fn unnest_static_cols(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    arg: &Expr,
    left: &[QCol],
) -> Result<(Vec<String>, Vec<ColType>), ExecError> {
    // v1.92: an array of a named composite expands to the
    // composite's columns.
    if let Some(fields) = unnest_record_elem_fields(eng, snap, own, session, arg) {
        return Ok(fields.into_iter().unzip());
    }
    // v1.94: unnest(tsvector) — PG tsvector_unnest's OUT columns
    // (lexeme text, positions int2[], weights text[]).
    let ts_arg = matches!(
        unnest_arg_field_type(eng, snap, own, session, arg),
        Some(ColType::TsVector)
    ) || matches!(
        expr_type(eng, snap, own, session, &[left], &[], &[], arg),
        Ok(ColType::TsVector)
    );
    if ts_arg {
        return Ok((
            vec![
                "lexeme".to_string(),
                "positions".to_string(),
                "weights".to_string(),
            ],
            vec![
                ColType::Text,
                ColType::Array(crate::storage::ArrayElem::SmallInt),
                ColType::Array(crate::storage::ArrayElem::Text),
            ],
        ));
    }
    let schemas = [left];
    // v1.92: a field-access argument's type comes from the field
    // definition (expr_type returns the record pseudo-type for
    // field access).
    let ty = match unnest_arg_field_type(eng, snap, own, session, arg) {
        Some(ColType::Array(e)) => elem_scalar_type(e),
        _ => match expr_type(eng, snap, own, session, &schemas, &[], &[], arg)? {
            ColType::Array(e) => elem_scalar_type(e),
            ColType::Text if matches!(arg, Expr::Literal(_)) => ColType::Text,
            other => {
                return Err(exec_err(
                    "42883",
                    format!("function unnest({}) does not exist", other.sql_name()),
                ));
            }
        },
    };
    Ok((vec!["unnest".to_string()], vec![ty]))
}

/// v2.57: polymorphic type bindings for one call site, computed
/// from the argument expressions' static types (PG19 parse_func.c
/// `resolve_polymorphic_argtypes` / funcapi.c). Mirrors the
/// value-level rules of `check_polymorphic_args` (funcs.rs): the
/// strict family (anyelement/anyarray/anyrange/...) shares one
/// element type `se` and one range subtype `sr`; the anycompatible
/// family unifies to a common supertype `ce`, with
/// anycompatiblerange / anycompatiblemultirange contributing their
/// subtype as `cr` (a plain anycompatible type that widens
/// numerically to `cr` still binds; anything else is a mismatch the
/// executor's check rejects, so binding here never errors — it
/// just leaves the slot undetermined).
#[derive(Clone, Copy, Default)]
pub(crate) struct PolyBindings {
    pub(crate) se: Option<ColType>,
    pub(crate) sr: Option<ColType>,
    pub(crate) ce: Option<ColType>,
    pub(crate) cr: Option<ColType>,
}

fn poly_norm(ct: ColType) -> ColType {
    match ct {
        ColType::Numeric(_) => ColType::Numeric(None),
        ColType::Char(_) => ColType::Char(None),
        ColType::Varchar(_) => ColType::Varchar(None),
        other => other,
    }
}

fn poly_numeric_rank(ct: &ColType) -> Option<u8> {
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

/// v2.57: one step of PG19 `select_common_type` (mirrors the
/// value-level `common_step` in funcs.rs `check_polymorphic_args`).
fn poly_common_step(a: ColType, b: ColType) -> Option<ColType> {
    if a == b {
        return Some(a);
    }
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
    let preferred = |t: &ColType| matches!(t, ColType::Float | ColType::Text);
    if preferred(&a) {
        let same_cat = if a == ColType::Text {
            matches!(b, ColType::Char(_) | ColType::Varchar(_))
        } else {
            poly_numeric_rank(&b).is_some()
        };
        return if same_cat { Some(a) } else { None };
    }
    if preferred(&b) {
        let same_cat = if b == ColType::Text {
            matches!(a, ColType::Char(_) | ColType::Varchar(_))
        } else {
            poly_numeric_rank(&a).is_some()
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

fn range_elem_of(ct: ColType) -> Option<crate::storage::RangeElem> {
    use crate::storage::RangeElem as R;
    Some(match ct {
        ColType::Int => R::Int4,
        ColType::BigInt => R::Int8,
        ColType::SmallInt => R::Int2,
        ColType::Numeric(_) => R::Num,
        ColType::Date => R::Date,
        ColType::Timestamp => R::Ts,
        ColType::Timestamptz => R::Tstz,
        ColType::Text => R::Text,
        ColType::Float => R::Float8,
        _ => return None,
    })
}

/// v2.57: is `name` one of the polymorphic pseudo-type names whose
/// concrete type comes from the call-site bindings?
pub(crate) fn is_poly_type_name(name: &str) -> bool {
    matches!(
        name.rsplit('.')
            .next()
            .unwrap_or(name)
            .trim()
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
    )
}

/// v2.57: compute the polymorphic bindings of a call to `fdef`
/// from the static types of the argument expressions. Arguments
/// whose type cannot be determined statically contribute nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn polymorphic_bindings(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    fdef: &crate::storage::FuncDef,
    args: &[Expr],
    schemas: &[&[QCol]],
) -> PolyBindings {
    let mut b = PolyBindings::default();
    // Every anycompatible* contribution in declaration order (range
    // subtypes included), folded with select_common_type at the end.
    let mut compat_pool: Vec<ColType> = Vec::new();
    let bind_exact = |slot: &mut Option<ColType>, ct: ColType| {
        if slot.is_none() {
            *slot = Some(ct);
        }
    };
    let inputs: Vec<usize> = (0..fdef.arg_types.len())
        .filter(|i| fdef.arg_mode(*i).is_input())
        .collect();
    let mut ai = 0usize;
    for di in &inputs {
        let decl = fdef.arg_types[*di]
            .rsplit('.')
            .next()
            .unwrap_or(&fdef.arg_types[*di])
            .trim()
            .to_ascii_lowercase();
        let variadic = fdef.arg_mode(*di) == crate::sql::ArgMode::Variadic;
        // Static types feeding this parameter (a VARIADIC parameter
        // takes every remaining argument). `lits` marks bare text
        // literals (PG's unknown type) parallel to `tys`.
        let mut tys: Vec<Option<ColType>> = Vec::new();
        let mut lits: Vec<bool> = Vec::new();
        if variadic {
            while ai < args.len() {
                tys.push(
                    expr_type(eng, snap, own, session, schemas, &[], &[], &args[ai])
                        .ok()
                        .map(poly_norm),
                );
                lits.push(matches!(
                    &args[ai],
                    Expr::Literal(crate::sql::Literal::Text(_))
                ));
                ai += 1;
            }
        } else if ai < args.len() {
            tys.push(
                expr_type(eng, snap, own, session, schemas, &[], &[], &args[ai])
                    .ok()
                    .map(poly_norm),
            );
            lits.push(matches!(
                &args[ai],
                Expr::Literal(crate::sql::Literal::Text(_))
            ));
            ai += 1;
        }
        match decl.as_str() {
            "anyelement" | "anynonarray" | "anyenum" => {
                if let Some(Some(ct)) = tys.first() {
                    if !(decl == "anynonarray" && matches!(ct, ColType::Array(_))) {
                        bind_exact(&mut b.se, *ct);
                    }
                }
            }
            "anyarray" => {
                for t in &tys {
                    match t {
                        Some(ColType::Array(e)) => {
                            bind_exact(&mut b.se, poly_norm(elem_scalar_type(*e)))
                        }
                        // A VARIADIC anyarray's elements bind directly.
                        Some(ct) if variadic => bind_exact(&mut b.se, *ct),
                        _ => {}
                    }
                }
            }
            "anyrange" | "anymultirange" => {
                if let Some(Some(ct)) = tys.first() {
                    let sub = match ct {
                        ColType::Range(e) if decl == "anyrange" => {
                            Some(super::ranges::elem_coltype(*e))
                        }
                        ColType::Multirange(e) if decl == "anymultirange" => {
                            Some(super::ranges::elem_coltype(*e))
                        }
                        _ => None,
                    };
                    if let Some(sub) = sub {
                        bind_exact(&mut b.sr, sub);
                        bind_exact(&mut b.se, sub);
                    }
                }
            }
            "anycompatible" | "anycompatiblenonarray" => {
                if let Some(Some(ct)) = tys.first() {
                    if !(decl == "anycompatiblenonarray" && matches!(ct, ColType::Array(_))) {
                        compat_pool.push(*ct);
                    }
                }
            }
            "anycompatiblearray" => {
                for (j, t) in tys.iter().enumerate() {
                    match t {
                        Some(ColType::Array(e)) => {
                            compat_pool.push(poly_norm(elem_scalar_type(*e)))
                        }
                        // A VARIADIC element binds directly — except
                        // a bare text literal, which is unknown and
                        // adopts the determined type (PG19).
                        Some(ct)
                            if variadic
                                && !(*ct == ColType::Text
                                    && lits.get(j).copied().unwrap_or(false)) =>
                        {
                            compat_pool.push(*ct)
                        }
                        _ => {}
                    }
                }
            }
            "anycompatiblerange" | "anycompatiblemultirange" => {
                if let Some(Some(ct)) = tys.first() {
                    let sub = match ct {
                        ColType::Range(e) if decl == "anycompatiblerange" => {
                            Some(super::ranges::elem_coltype(*e))
                        }
                        ColType::Multirange(e) if decl == "anycompatiblemultirange" => {
                            Some(super::ranges::elem_coltype(*e))
                        }
                        _ => None,
                    };
                    if let Some(sub) = sub {
                        bind_exact(&mut b.cr, sub);
                        compat_pool.push(sub);
                    }
                }
            }
            _ => {}
        }
    }
    // The compatible type is the pool's common supertype. A failed
    // step keeps the running candidate (static typing never errors
    // here; the executor's check raises the real 42883).
    b.ce = compat_pool.iter().fold(None, |acc: Option<ColType>, ct| {
        Some(match acc {
            None => *ct,
            Some(prev) => poly_common_step(prev, *ct).unwrap_or(prev),
        })
    });
    b
}

/// v2.57: resolve a declared polymorphic type name (a return type,
/// an OUT/RETURNS TABLE type) to its concrete call-site type under
/// `bind`. None when the name is not polymorphic or the binding is
/// undetermined.
pub(crate) fn resolve_poly_type(bind: &PolyBindings, declared: &str) -> Option<ColType> {
    let bare = declared
        .rsplit('.')
        .next()
        .unwrap_or(declared)
        .trim()
        .to_ascii_lowercase();
    match bare.as_str() {
        "anyelement" | "anynonarray" | "anyenum" => bind.se,
        "anyarray" => bind
            .se
            .map(|e| ColType::Array(crate::storage::ArrayElem::of(&e))),
        "anyrange" => bind.sr.and_then(range_elem_of).map(ColType::Range),
        "anymultirange" => bind.sr.and_then(range_elem_of).map(ColType::Multirange),
        "anycompatible" | "anycompatiblenonarray" => bind.ce,
        "anycompatiblearray" => bind
            .ce
            .map(|e| ColType::Array(crate::storage::ArrayElem::of(&e))),
        "anycompatiblerange" => bind.cr.and_then(range_elem_of).map(ColType::Range),
        "anycompatiblemultirange" => bind.cr.and_then(range_elem_of).map(ColType::Multirange),
        _ => None,
    }
}

/// v2.13: the static schema of ONE SRF call (the Describe-side
/// counterpart of eval_srf_call): (names, types, authoritative).
/// Column definition list validation is shared with the executor
/// so both paths raise the same errors.
#[allow(clippy::too_many_arguments)]
pub(crate) fn srf_static_schema(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    name: &str,
    args: &[Expr],
    col_defs: &[(String, ColType, Option<String>)],
    left: &[QCol],
) -> Result<(Vec<String>, Vec<ColType>, bool), ExecError> {
    // v1.84: record-returning json functions: static schema from the
    // column definition list or the populate base's named type.
    if is_json_record_function(name) {
        let fields: Vec<(String, ColType)> = if !col_defs.is_empty() {
            col_defs
                .iter()
                .map(|(n, t, _)| (n.clone(), t.clone()))
                .collect()
        } else if name.contains("populate") {
            match args.first() {
                Some(Expr::CastNamed {
                    name: type_name, ..
                }) => pop_fields_static(eng, snap, own, session, type_name).ok_or_else(|| {
                    exec_err("42704", format!("type \"{type_name}\" does not exist"))
                })?,
                _ => {
                    return Err(coldef_required_err());
                }
            }
        } else {
            return Err(coldef_required_err());
        };
        let (names, types): (Vec<String>, Vec<ColType>) = fields.into_iter().unzip();
        return Ok((names, types, true));
    }
    // v2.13: multi-argument unnest() expands per argument.
    if name == "unnest" && args.len() > 1 {
        if !col_defs.is_empty() {
            return Err(exec_err(
                "42601",
                "UNNEST() with multiple arguments cannot have a column definition list".to_string(),
            ));
        }
        let mut names = Vec::new();
        let mut types = Vec::new();
        for a in args {
            let (n, t) = unnest_static_cols(eng, snap, own, session, a, left)?;
            names.extend(n);
            types.extend(t);
        }
        return Ok((names, types, false));
    }
    // v0.86: user-defined functions in FROM (Describe path).
    // v0.87: resolve overload by arity for the describe path.
    if let Some(fdef) = crate::exec::overload_for_argc(eng, name, args.len()) {
        validate_coldef_for_fdef(eng, snap, own, session, &fdef, col_defs)?;
        // v2.57: call-site polymorphic bindings (anycompatible*
        // included) — a polymorphic OUT / return type resolves to
        // its concrete type here, exactly as the scalar resolver
        // binds it (PG19 resolve_polymorphic_argtypes). Before
        // this, an anycompatible* return fell through to the
        // builtin tables and every FROM call raised 42883, and a
        // polymorphic OUT type degraded to text.
        // v2.57: VARIADIC markers unwrap to their inner array
        // expression for binding (the marker itself has no static
        // type, so a variadic anycompatiblearray return could not
        // resolve and the call fell through to the builtin tables'
        // 42883).
        let bind_args: Vec<Expr> = args
            .iter()
            .map(|a| match super::funcs::is_variadic_marker(a) {
                Some(inner) => inner.clone(),
                None => a.clone(),
            })
            .collect();
        let bind = polymorphic_bindings(eng, snap, own, session, &fdef, &bind_args, &[left]);
        // v2.12: output parameters (OUT/INOUT args, RETURNS TABLE
        // columns) name and type the FROM result columns.
        if fdef.has_outputs() {
            let defs = crate::exec::fdef_output_defs(&fdef);
            let names: Vec<String> = defs.iter().map(|o| o.name.clone()).collect();
            let tys: Vec<ColType> = defs
                .iter()
                .map(|o| {
                    resolve_poly_type(&bind, &o.type_name)
                        .or_else(|| crate::sql::coltype_by_name(&o.type_name).ok())
                        .unwrap_or(ColType::Text)
                })
                .collect();
            return Ok((names, tys, true));
        }
        // A scalar or SETOF function returning a named composite /
        // table rowtype expands to the rowtype's fields.
        if let Some((names, tys)) = static_rowtype_fields(eng, snap, own, session, &fdef.ret_type) {
            return Ok((names, tys, true));
        }
        // v2.13: RECORD return with a column definition list — the
        // list names/types the result (validate_coldef_for_fdef
        // already enforced that the list exists).
        if fdef.ret_type.eq_ignore_ascii_case("record") && !col_defs.is_empty() {
            return Ok((
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| t.clone()).collect(),
                true,
            ));
        }
        // RETURNS SETOF <scalar> or a plain scalar function — a
        // single column named for the function (PG names the output
        // column after the function), typed by the declaration.
        if let Ok(ct) = crate::sql::coltype_by_name(&fdef.ret_type) {
            return Ok((vec![name.to_string()], vec![ct], false));
        }
        // v2.57: a polymorphic return type (anyelement, anyarray,
        // anyrange, and the whole anycompatible* family) resolves
        // from the call-site bindings.
        if is_poly_type_name(&fdef.ret_type) {
            if let Some(ct) = resolve_poly_type(&bind, &fdef.ret_type) {
                return Ok((vec![name.to_string()], vec![ct], false));
            }
        }
        // v2.40: a polymorphic return (anyelement / anycompatible)
        // binds to the element type of the anyarray argument at
        // this call site (PG19 resolve_polymorphic_argtypes).
        if matches!(
            fdef.ret_type.to_ascii_lowercase().as_str(),
            "anyelement" | "anycompatible"
        ) {
            let pos = fdef.arg_types.iter().position(|t| {
                matches!(
                    t.to_ascii_lowercase().as_str(),
                    "anyarray" | "anycompatiblearray"
                )
            });
            if let Some(pos) = pos {
                if let Some(arg) = args.get(pos) {
                    let schemas = [left];
                    if let Ok(ColType::Array(elem)) =
                        expr_type(eng, snap, own, session, &schemas, &[], &[], arg)
                    {
                        let ct = crate::exec::eval::elem_scalar_type(elem);
                        return Ok((vec![name.to_string()], vec![ct], false));
                    }
                }
            }
        }
        // Unresolvable return type (e.g. a shell type): fall through
        // to the builtin tables, which will 42883 honestly.
    }
    // v2.04: pg_get_publication_tables (static schema by arity).
    if name == "pg_get_publication_tables" {
        validate_coldef_for_builtin(name, col_defs)?;
        return Ok((gpt_col_names(args.len()), gpt_col_types(args.len()), true));
    }
    validate_coldef_for_builtin(name, col_defs)?;
    // v2.13: single-argument unnest — names AND types come from the
    // argument's element shape (record elements and tsvector
    // expand to several columns, all named by PG's OUT list).
    if name == "unnest" {
        if args.len() != 1 {
            return Err(exec_err(
                "42883",
                "function unnest() does not exist".to_string(),
            ));
        }
        let (names, types) = unnest_static_cols(eng, snap, own, session, &args[0], left)?;
        return Ok((names, types, false));
    }
    let out_names = table_function_col_names(name)?;
    let col_types: Vec<ColType> = if name == "generate_series" {
        let schemas = [left];
        let mut tys = Vec::with_capacity(args.len());
        for a in args {
            tys.push(expr_type(eng, snap, own, session, &schemas, &[], &[], a)?);
        }
        let ty = if tys.iter().any(|t| matches!(t, ColType::Timestamptz)) {
            ColType::Timestamptz
        } else if tys.iter().any(|t| matches!(t, ColType::Timestamp)) {
            ColType::Timestamp
        } else if tys.iter().any(|t| matches!(t, ColType::Numeric(..))) {
            ColType::Numeric(None)
        } else if tys.iter().any(|t| matches!(t, ColType::BigInt)) {
            ColType::BigInt
        } else {
            ColType::Int
        };
        vec![ty]
    } else if name == "generate_subscripts" {
        // v2.40: generate_subscripts yields integer subscripts.
        vec![ColType::Int]
    } else if name == "pg_partition_tree" {
        // v2.48: pg_partition_tree (oid, oid, bool, int4).
        vec![ColType::Oid, ColType::Oid, ColType::Bool, ColType::Int]
    } else if is_json_expansion_srf(name) {
        json_srf_col_types(name)
    } else if crate::exec::is_pgstat_srf(name) {
        // v2.34: real OUT types, mirroring pgstat.rs schemas.
        match name {
            "pg_stat_get_backend_idset" => vec![ColType::Int],
            "pg_stat_get_backend_io" => crate::exec::IO_SPEC.iter().map(|(_, ty)| *ty).collect(),
            _ => vec![
                ColType::BigInt,
                ColType::BigInt,
                ColType::Numeric(None),
                ColType::BigInt,
                ColType::BigInt,
            ],
        }
    } else {
        vec![ColType::Text; out_names.len()]
    };
    let authoritative = is_json_expansion_srf(name)
        || name == "pg_input_error_info"
        || name == "pg_partition_tree"
        || crate::exec::is_pgstat_srf(name);
    Ok((out_names, col_types, authoritative))
}

/// v0.46: output schema of a table function in an implicit-LATERAL
/// position, inferred statically from the argument *types* against the
/// left input's schema. Row values aren't available (and must not
/// matter): like a declared return type, the schema is fixed per query,
/// so an empty left input still yields the right schema. Only
/// `generate_series` has a type-dependent schema — the same
/// int4/int8/numeric resolution as `table_function_col_types`; every
/// other table function is all-text. Shared by the executor and the
/// Describe path so wire OIDs agree with execution.
/// v2.13: WITH ORDINALITY appends the bigint `ordinality` column;
/// ROWS FROM(...) concatenates its parts' static schemas under the
/// same top-level coldef rules as the executor.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lateral_function_schema(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    name: &str,
    args: &[Expr],
    alias: &Option<String>,
    col_aliases: &[String],
    col_defs: &[(String, ColType, Option<String>)],
    json_table: Option<&JsonTableSpec>,
    xml_table: Option<&XmlTableSpec>,
    left: &[QCol],
    ordinality: bool,
    rows_from: &[RowsFromPart],
) -> Result<Vec<QCol>, ExecError> {
    // v1.89: JSON_TABLE's schema comes from its COLUMNS tree.
    if name == "json_table" {
        let spec = json_table.ok_or_else(|| {
            exec_err(
                "XX000",
                "json_table FROM item without a COLUMNS tree".to_string(),
            )
        })?;
        return super::jsontable::jt_schema(eng, snap, own, session, spec, alias, col_aliases);
    }
    // v2.42: XMLTABLE's schema comes from its COLUMNS list.
    if name == "xmltable" {
        let spec = xml_table.ok_or_else(|| {
            exec_err(
                "XX000",
                "xmltable FROM item without a COLUMNS spec".to_string(),
            )
        })?;
        return super::xmltable::xt_schema(spec, alias, col_aliases);
    }
    // v2.13: ROWS FROM(...) — per-part static schemas concatenated.
    if !rows_from.is_empty() {
        let mut top_defs: &[(String, ColType, Option<String>)] = &[];
        if !col_defs.is_empty() {
            if rows_from.len() != 1 {
                return Err(exec_err(
                    "42601",
                    "ROWS FROM() with multiple functions cannot have a column definition list"
                        .to_string(),
                ));
            }
            if ordinality {
                return Err(exec_err(
                    "42601",
                    "WITH ORDINALITY cannot be used with a column definition list".to_string(),
                ));
            }
            if !rows_from[0].col_defs.is_empty() {
                return Err(exec_err(
                    "42601",
                    "multiple column definition lists are not allowed for the same function"
                        .to_string(),
                ));
            }
            top_defs = col_defs;
        }
        let mut names: Vec<String> = Vec::new();
        let mut types: Vec<ColType> = Vec::new();
        for (i, part) in rows_from.iter().enumerate() {
            let defs = if i == 0 && !top_defs.is_empty() {
                top_defs
            } else {
                &part.col_defs
            };
            let (n, t, _auth) =
                srf_static_schema(eng, snap, own, session, &part.name, &part.args, defs, left)?;
            names.extend(
                n.into_iter()
                    .enumerate()
                    .map(|(i, nm)| part.col_aliases.get(i).cloned().unwrap_or(nm)),
            );
            types.extend(t);
        }
        if ordinality {
            names.push("ordinality".to_string());
            types.push(ColType::BigInt);
        }
        return function_item_schema_auth("rows_from", &names, &types, alias, col_aliases, true);
    }
    if ordinality && !col_defs.is_empty() {
        return Err(exec_err(
            "42601",
            "WITH ORDINALITY cannot be used with a column definition list".to_string(),
        ));
    }
    let (mut names, mut types, authoritative) =
        srf_static_schema(eng, snap, own, session, name, args, col_defs, left)?;
    if ordinality {
        names.push("ordinality".to_string());
        types.push(ColType::BigInt);
    }
    function_item_schema_auth(name, &names, &types, alias, col_aliases, authoritative)
}

/// v0.89: apply the statement-local UPDATE overlay to base-table scan
/// rows. Only volatile SQL function bodies carry a pending overlay;
/// every other scan gets `None` and returns `rows` untouched. Rows
/// already planned by the in-flight UPDATE are replaced by their new
/// cell values, matched by (table, row-version id) from the row
/// provenance (which the caller forces on whenever an overlay is
/// present). Nothing here touches storage — the overlay is a plan.
pub(crate) fn apply_pending_overlay(
    q: &Q<'_, '_>,
    scan_name: &str,
    schema: &[QCol],
    rows: Vec<QRow>,
) -> Vec<QRow> {
    let Some(pending) = q.pending_updates.as_ref() else {
        return rows;
    };
    let pending = pending.borrow();
    if pending.is_empty() {
        return rows;
    }
    // (table, row id) -> new cells in SCAN column order. Entries for a
    // partitioned leaf are remapped from leaf order to parent order;
    // non-partitioned entries already match the scan order.
    let mut map: std::collections::HashMap<(&str, u64), Row> = std::collections::HashMap::new();
    for (t, id, cells) in pending.iter() {
        let ordered = if t == scan_name {
            cells.clone()
        } else if let Some(lt) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
            Row::new(
                schema
                    .iter()
                    .map(|c| {
                        lt.columns
                            .iter()
                            .position(|(ln, _)| ln == &c.name)
                            .map(|i| cells[i].clone())
                            .unwrap_or(Value::Null)
                    })
                    .collect(),
            )
        } else {
            continue;
        };
        map.insert((t.as_str(), *id), ordered);
    }
    if map.is_empty() {
        return rows;
    }
    rows.into_iter()
        .map(|mut qr| {
            let hit = qr
                .prov
                .iter()
                .find_map(|e| map.get(&(e.table.as_str(), e.row_id)));
            if let Some(cells) = hit {
                qr.cells = cells.clone();
            }
            qr
        })
        .collect()
}

pub(crate) fn build_source(
    q: &mut Q,
    outer: &[Scope],
    item: &FromItem,
    where_: Option<&Expr>,
    // True when this statement is FOR UPDATE: base-table rows must carry
    // their (table, row-version id) provenance so the outer FOR UPDATE
    // pass can lock them. Otherwise provenance stays empty and costs
    // nothing per row.
    need_prov: bool,
    // v1.96: true only for an actual row-locking clause (FOR UPDATE /
    // FOR NO KEY UPDATE / FOR SHARE / FOR KEY SHARE). Provenance needs
    // (tableoid, xmin/xmax, pg_column_compression) set need_prov but
    // must NOT demand UPDATE privilege — only locking does (PG19).
    for_update: bool,
    // v1.96 finishing pass: any locking clause at all (incl. FOR
    // SHARE / FOR KEY SHARE, which leave for_update false).
    any_lock: bool,
    // v0.8: when the whole query is a plain single-table SELECT whose
    // ORDER BY matches an index, the table streams out of the index in
    // ORDER BY order and run_select skips the sort. Only ever set on the
    // fast path (single FROM item).
    order_hint: Option<&OrderHint>,
    // v0.8: row budget for early termination of the index-order scan.
    early_limit: Option<usize>,
    // v1.10: scopes of textually-preceding FROM-item rows at the same
    // query level (cross-nest LATERAL, PG19). Only LATERAL items may see
    // the prefix; every other FROM item ignores it, so non-LATERAL
    // sibling visibility is unchanged.
    prefix: &[Scope],
) -> Result<(Vec<QCol>, Vec<QRow>), ExecError> {
    match item {
        FromItem::Table {
            name,
            alias,
            col_aliases,
            only,
        } => {
            let qual = alias.clone().unwrap_or_else(|| name.clone());
            // v2.55: a pg_catalog.-qualified reference resolves to
            // the catalog relation of that name (PG19 namespace:
            // pg_catalog is a schema; the virtual catalogs register
            // under their bare names).
            let bare_owned: String;
            let name: &String = match name.strip_prefix("pg_catalog.") {
                Some(rest) => {
                    bare_owned = rest.to_string();
                    &bare_owned
                }
                None => name,
            };
            // v0.23: positional column aliases, with PostgreSQL's arity
            // rule (more aliases than columns is 42601).
            let apply_aliases = |schema: Vec<QCol>| -> Result<Vec<QCol>, ExecError> {
                apply_col_aliases(schema, &qual, col_aliases)
            };
            // v0.10: CTEs shadow everything (like Postgres).
            if let Some(b) = q.ctes.iter().rev().find(|b| b.name == *name) {
                // v2.01 (PG19 parse_relation.c): referencing a
                // data-modifying CTE that has no RETURNING clause.
                if b.dml_no_returning {
                    return Err(exec_err(
                        "0A000",
                        format!("WITH query \"{}\" does not have a RETURNING clause", b.name),
                    ));
                }
                let schema: Vec<QCol> = b
                    .schema
                    .iter()
                    .map(|c| QCol {
                        qual: qual.clone(),
                        name: c.name.clone(),
                        ty: c.ty.clone(),

                        hidden: false,
                        src_ord: c.src_ord,
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, b.rows.clone()));
            }
            // v0.9: information_schema virtual tables.
            if name == "information_schema.tables" {
                let (schema, rows) = info_tables_scan(q.eng, q.snap, q.own, q.session);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            if name == "information_schema.columns" {
                let (schema, rows) = info_columns_scan(q.eng, q.snap, q.own, q.session);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.56: information_schema.column_column_usage.
            if name == "information_schema.column_column_usage" {
                let (schema, rows) = info_column_column_usage_scan(q.eng, q.snap, q.own, q.session);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.18: information_schema.views.
            if name == "information_schema.views" {
                let (schema, rows) = info_views_scan(q.eng, q.snap, q.own, q.session);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.14: information_schema.triggers.
            if name == "information_schema.triggers" {
                let (schema, rows) = info_triggers_scan(&q.eng.db, q.snap, q.own, q.session);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.98: information_schema.sequences.
            if name == "information_schema.sequences" {
                let (schema, rows) = info_sequences_scan(&q.eng.db, q.snap, q.own);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.36: information_schema foreign-data views.
            if is_foreign_info_view(name) {
                let (schema, rows) =
                    info_foreign_scan(&q.eng.db, q.snap, q.own, q.session, &q.role, name);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v1.96: information_schema privilege views.
            if name == "information_schema.table_privileges"
                || name == "information_schema.role_table_grants"
                || name == "information_schema.column_privileges"
                || name == "information_schema.enabled_roles"
                || name == "information_schema.applicable_roles"
            {
                let (schema, rows) = match name.as_str() {
                    "information_schema.table_privileges" => {
                        info_table_privileges_scan(&q.eng.db, q.snap, q.own, &q.role, false)
                    }
                    "information_schema.role_table_grants" => {
                        info_table_privileges_scan(&q.eng.db, q.snap, q.own, &q.role, true)
                    }
                    "information_schema.column_privileges" => {
                        info_column_privileges_scan(&q.eng.db, q.snap, q.own, &q.role)
                    }
                    "information_schema.enabled_roles" => {
                        info_roles_scan(&q.eng.db, q.snap, q.own, &q.role, false)
                    }
                    _ => info_roles_scan(&q.eng.db, q.snap, q.own, &q.role, true),
                };
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.9: a view name expands to its stored SELECT. Views are
            // checked before tables (a table would have blocked CREATE VIEW).
            if let Some(view) = q.eng.db.find_view(name, q.snap, q.own).cloned() {
                // v2.65: restrict_nonsystem_relation_kind = 'view'
                // blocks the expansion (55000).
                crate::exec::views::check_view_access_restricted(name)?;
                // v1.96 finishing pass: PG19 execMain — a locking
                // clause (FOR UPDATE / FOR SHARE / ...) cannot target
                // a materialized view (42809).
                if any_lock && view.matview {
                    return Err(exec_err(
                        "42809",
                        format!("cannot lock rows in materialized view \"{}\"", name),
                    ));
                }
                // v1.96 finishing pass: the lock also reaches the
                // view's base relations — a matview anywhere in the
                // dependency closure errors the same way (PG19
                // CheckTableNotInUse-style recursion in execMain).
                if any_lock {
                    let mut stack: Vec<String> = view.deps.clone();
                    let mut seen: Vec<String> = Vec::new();
                    let mut culprit: Option<String> = None;
                    while let Some(d) = stack.pop() {
                        if seen.contains(&d) {
                            continue;
                        }
                        seen.push(d.clone());
                        if let Some(dv) = q.eng.db.find_view(&d, q.snap, q.own) {
                            if dv.matview {
                                culprit = Some(d);
                                break;
                            }
                            if seen.len() < 64 {
                                stack.extend(dv.deps.iter().cloned());
                            }
                        }
                    }
                    if let Some(c) = culprit {
                        return Err(exec_err(
                            "42809",
                            format!("cannot lock rows in materialized view \"{}\"", c),
                        ));
                    }
                }
                let stmt = q.eng.cached_view_parse(&view.query).map_err(sql_err)?;
                let select = match stmt {
                    Stmt::Select(s) => s,
                    _ => {
                        return Err(exec_err(
                            "0A000",
                            format!("view \"{}\" query is not a SELECT", name),
                        ));
                    }
                };
                // Guard against runaway recursion (e.g. a view recreated
                // over itself via OR REPLACE races).
                if q.depth > 16 {
                    return Err(exec_err(
                        "54001",
                        "view recursion limit exceeded".to_string(),
                    ));
                }
                q.depth += 1;
                // v1.96: definer rights — the view's internal
                // relations are privilege-checked as the view owner
                // (unless security_invoker).
                let saved_override = q.priv_role_override.clone();
                if !view.security_invoker {
                    q.priv_role_override = Some(view.owner.clone());
                }
                let out = run_select(q, &select, outer);
                q.priv_role_override = saved_override;
                q.depth -= 1;
                let mut out = out?;
                // v1.96: an unpopulated matview reads empty.
                if view.matview && !view.populated {
                    out.rows.clear();
                }
                let schema: Vec<QCol> = out
                    .columns
                    .into_iter()
                    .enumerate()
                    .map(|(i, (cn, ty))| QCol {
                        qual: qual.clone(),
                        name: view.col_aliases.get(i).cloned().unwrap_or(cn),
                        ty,

                        hidden: false,
                        src_ord: i as u32,
                    })
                    .collect();
                let rows: Vec<QRow> = out
                    .rows
                    .into_iter()
                    .map(|cells| QRow {
                        cells,
                        prov: Vec::new(),
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.8: the pg_stats system catalog is virtual — a real table
            // by that name takes precedence.
            if virt_catalog_name(&name) == "pg_stats"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_stats_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = {
                    let defs = crate::exec::catalog::visible_index_defs(
                        &q.eng.db, q.snap, q.own, q.session,
                    );
                    let oids = crate::exec::catalog::index_oid_map_from(&q.eng.db, &defs);
                    let (_, all_rows) = pg_stats_scan_with_oids(&q.eng.db, &oids);
                    // v2.63: PG19's pg_stats view definition filters
                    // rows (system_views.sql): a row shows only when
                    // the role has SELECT privilege on the column's
                    // table AND NOT (relrowsecurity AND
                    // row_security_active(rel)) — statistics must not
                    // leak data the role cannot read.
                    let role = q.priv_role_override.as_deref().unwrap_or(q.role);
                    let rows = all_rows
                        .into_iter()
                        .filter(|r| {
                            let (sch, tbl) = match (&r.cells[0], &r.cells[1]) {
                                (Value::Text(s), Value::Text(t)) => (s.to_string(), t.to_string()),
                                _ => return false,
                            };
                            let key = if sch == "public" {
                                tbl.clone()
                            } else {
                                format!("{}.{}", sch, tbl)
                            };
                            // Index expression-statistics rows carry
                            // the INDEX name in the tablename column:
                            // PG's has_column_privilege on an index
                            // resolves to the underlying table, and the
                            // view's RLS clause reads the index's own
                            // relrowsecurity (always false), so resolve
                            // to the table for the privilege check and
                            // exempt the row from the RLS clause.
                            let mut via_index = false;
                            let t = q
                                .eng
                                .db
                                .find_table(&key, q.snap, &q.all_xids, q.session)
                                .or_else(|| {
                                    q.eng.db.find_table(&tbl, q.snap, &q.all_xids, q.session)
                                })
                                .or_else(|| {
                                    let defs = crate::exec::catalog::visible_index_defs(
                                        &q.eng.db, q.snap, q.own, q.session,
                                    );
                                    let d = defs.iter().find(|d| d.name == tbl)?;
                                    via_index = true;
                                    q.eng
                                        .db
                                        .find_table(&d.table, q.snap, &q.all_xids, q.session)
                                });
                            let Some(t) = t else { return false };
                            let owner_like = t.owner == role
                                || crate::storage::is_superuser_snap(
                                    &q.eng.db, role, q.snap, q.own,
                                );
                            let have_select = owner_like
                                || crate::storage::table_privs(&q.eng.db, role, t, q.snap, q.own)
                                    & crate::storage::PRIV_SELECT
                                    != 0;
                            if !have_select {
                                return false;
                            }
                            let bypass =
                                crate::storage::role_bypassrls_snap(&q.eng.db, role, q.snap, q.own);
                            let rls_active = !via_index
                                && t.rls_enabled
                                && !bypass
                                && (t.owner != role || t.rls_forced);
                            !rls_active
                        })
                        .collect::<Vec<_>>();
                    ((), rows)
                };
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.17: extended-statistics catalogs are virtual.
            // v2.33: pg_statistic joins the family, and a pg_catalog.
            // qualifier is accepted for all of them.
            if matches!(
                virt_catalog_name(&name),
                "pg_statistic"
                    | "pg_statistic_ext"
                    | "pg_statistic_ext_data"
                    | "pg_stats_ext"
                    | "pg_stats_ext_exprs"
            ) && q
                .eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_none()
            {
                // v2.62: pg_statistic starelid must agree with
                // pg_class's index OIDs — build the shared map from
                // the visible defs, exactly as pg_class_scan does.
                let stat_index_oids = {
                    let defs = crate::exec::catalog::visible_index_defs(
                        &q.eng.db, q.snap, q.own, q.session,
                    );
                    crate::exec::catalog::index_oid_map_from(&q.eng.db, &defs)
                };
                let (raw_schema, rows) = match virt_catalog_name(&name) {
                    "pg_statistic" => crate::exec::statistic::pg_statistic_scan_with_oids(
                        &q.eng.db,
                        Some(&stat_index_oids),
                    ),
                    "pg_statistic_ext" => {
                        pg_statistic_ext_scan(&q.eng.db, q.snap, q.own, q.session)
                    }
                    "pg_statistic_ext_data" => pg_statistic_ext_data_scan(&q.eng.db),
                    "pg_stats_ext" => {
                        pg_stats_ext_scan(&q.eng.db, q.snap, q.own, q.session, q.role)
                    }
                    _ => pg_stats_ext_exprs_scan(&q.eng.db, q.snap, q.own, q.session, q.role),
                };
                let schema: Vec<QCol> = raw_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.34: the pg_stat_* monitoring views + pg_settings
            // are virtual (pgstat.rs), with pg_catalog. qualifiers
            // accepted like the statistic family.
            if is_pgstat_view(virt_catalog_name(&name))
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let (raw_schema, rows) =
                    pgstat_scan(q.eng, q.snap, q.own, q.session, virt_catalog_name(&name));
                let schema: Vec<QCol> = raw_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.36: the foreign-data catalogs are virtual.
            if matches!(
                virt_catalog_name(&name),
                "pg_foreign_data_wrapper"
                    | "pg_foreign_server"
                    | "pg_foreign_table"
                    | "pg_user_mapping"
                    | "pg_user_mappings"
            ) && q
                .eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_none()
            {
                let (raw_schema, rows) = match virt_catalog_name(&name) {
                    "pg_foreign_data_wrapper" => pg_foreign_data_wrapper_scan(&q.eng.db),
                    "pg_foreign_server" => pg_foreign_server_scan(&q.eng.db),
                    "pg_foreign_table" => {
                        pg_foreign_table_scan(&q.eng.db, q.snap, q.own, q.session)
                    }
                    "pg_user_mapping" => pg_user_mapping_scan(&q.eng.db),
                    _ => pg_user_mappings_scan(&q.eng.db, q.snap, q.own, q.role),
                };
                let schema: Vec<QCol> = raw_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.36: scanning a foreign table reaches the wrapper —
            // every wrapper here is handler-less (55000).
            if let Some(e) = foreign_scan_error(&q.eng.db, name) {
                return Err(e);
            }
            // v0.37: pg_class is virtual too (TOAST introspection).
            if name == "pg_class"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_class_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = pg_class_scan(&q.eng.db, q.snap, q.own, q.session);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.67: pg_locks is virtual (the lock-manager view over
            // the per-session registry in locks.rs).
            if name == "pg_locks"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let (schema, rows) = pg_locks_scan(q);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.06: pg_constraint is virtual too (bounded catalog subset).
            if name == "pg_constraint"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_constraint_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = pg_constraint_scan(&q.eng.db, q.snap, q.own, q.session);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.65: pg_views is virtual (PG19 system view over
            // pg_class relkind 'v').
            if name == "pg_views"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let (raw_schema, rows) = pg_views_scan(q.eng, q.snap, q.own, q.session);
                let schema: Vec<QCol> = raw_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.19: pg_rewrite / pg_rules are virtual too.
            if matches!(name.as_str(), "pg_rewrite" | "pg_rules")
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let (raw_schema, rows) = match name.as_str() {
                    "pg_rewrite" => pg_rewrite_scan(&q.eng.db, q.snap, q.own, q.session),
                    _ => pg_rules_scan(&q.eng.db, q.snap, q.own, q.session),
                };
                let schema: Vec<QCol> = raw_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.09: pg_trigger is virtual too.
            if name == "pg_trigger"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_trigger_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = pg_trigger_scan(&q.eng.db, q.snap, q.own, q.session);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.88: pg_attribute is virtual too (bounded catalog subset).
            if name == "pg_attribute"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_attribute_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = pg_attribute_scan(&q.eng.db, q.snap, q.own, q.session);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.96: pg_inherits is virtual too (inheritance catalog).
            if name == "pg_inherits"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_inherits_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = pg_inherits_scan(&q.eng.db, q.snap, q.own, q.session);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.29: pg_index / pg_indexes are virtual too (the
            // index catalog family).
            if matches!(name.as_str(), "pg_index" | "pg_indexes")
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let (schema0, rows) = if name == "pg_index" {
                    pg_index_scan(&q.eng.db, q.snap, q.own, q.session)
                } else {
                    pg_indexes_scan(&q.eng.db, q.snap, q.own, q.session)
                };
                let schema: Vec<QCol> = schema0
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.98: pg_sequences is virtual too (sequence catalog).
            if name == "pg_sequences"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_sequences_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let (_, rows) = pg_sequences_scan(&q.eng.db, q.snap, q.own);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v2.04: publication catalog views are virtual too.
            if matches!(
                name.as_str(),
                "pg_publication"
                    | "pg_publication_rel"
                    | "pg_publication_namespace"
                    | "pg_publication_tables"
                    | "pg_publication_sequences"
            ) && q
                .eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_none()
            {
                let (schema, rows) = match name.as_str() {
                    "pg_publication" => pg_publication_scan(&q.eng.db),
                    "pg_publication_rel" => {
                        pg_publication_rel_scan(&q.eng.db, q.snap, q.own, q.session)
                    }
                    "pg_publication_namespace" => pg_publication_namespace_scan(&q.eng.db),
                    "pg_publication_tables" => {
                        pg_publication_tables_scan(&q.eng.db, q.snap, q.own, q.session)
                    }
                    _ => pg_publication_sequences_scan(&q.eng.db, q.snap, q.own),
                };
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v1.95: pg_policies / pg_policy are virtual too.
            // v2.47: pg_depend / pg_shdepend likewise (policy edges).
            if matches!(
                name.as_str(),
                "pg_policies" | "pg_policy" | "pg_depend" | "pg_shdepend"
            ) && q
                .eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_none()
            {
                let (schema, rows) = match name.as_str() {
                    "pg_policies" => pg_policies_scan(&q.eng.db, q.snap, q.own, q.session),
                    "pg_depend" => pg_depend_scan(&q.eng.db, q.snap, q.own, q.session),
                    "pg_shdepend" => pg_shdepend_scan(&q.eng.db, q.snap, q.own, q.session),
                    _ => pg_policy_scan(&q.eng.db, q.snap, q.own, q.session),
                };
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.11: the role catalogs are virtual too.
            if matches!(
                name.as_str(),
                "pg_authid" | "pg_roles" | "pg_user" | "pg_auth_members"
            ) && q
                .eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_none()
            {
                let (schema, rows) = pg_auth_scan(&q.eng.db, q.snap, q.own, q.role, name);
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v1.96: pg_largeobject itself is NOT publicly readable
            // (PG: relacl grants nothing; only the metadata view is
            // public) — non-superusers get 42501 even for LIMIT 0.
            if name == "pg_largeobject"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let actor = q.priv_role_override.as_deref().unwrap_or(q.role);
                if !crate::storage::is_superuser_snap(&q.eng.db, actor, q.snap, q.own) {
                    return Err(exec_err(
                        "42501",
                        "permission denied for table pg_largeobject".to_string(),
                    ));
                }
            }
            // v1.96: large-object + namespace + default-ACL +
            // dependency virtual catalogs.
            if matches!(
                name.as_str(),
                "pg_largeobject"
                    | "pg_largeobject_metadata"
                    | "pg_namespace"
                    | "pg_default_acl"
                    | "pg_shdepend"
                    | "pg_depend"
                    | "pg_aios"
                    | "pg_backend_memory_contexts"
                    | "pg_shmem_allocations"
                    | "pg_stat_activity"
                    | "pg_database"
                    | "pg_collation"
                    | "pg_enum"
                    | "pg_type"
                    | "pg_aggregate"
                    | "pg_ts_dict"
                    | "pg_ts_config"
                    | "pg_ts_config_map"
                    | "pg_ts_parser"
                    | "pg_ts_template"
            ) && q
                .eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_none()
            {
                let (schema, rows) = match name.as_str() {
                    "pg_largeobject" | "pg_largeobject_metadata" => {
                        pg_largeobject_scan(&q.eng.db, &name)
                    }
                    "pg_database" => pg_database_scan(&q.eng.db),
                    "pg_collation" => pg_collation_scan(&q.eng.db),
                    "pg_aggregate" => pg_aggregate_scan(&q.eng.db),
                    "pg_ts_dict" | "pg_ts_config" | "pg_ts_config_map" | "pg_ts_parser"
                    | "pg_ts_template" => pg_ts_scan(&q.eng.db, name),
                    "pg_enum" => pg_enum_scan(&q.eng.db),
                    "pg_type" => pg_type_scan(&q.eng.db),
                    "pg_namespace" => pg_namespace_scan(&q.eng.db),
                    "pg_default_acl" => pg_default_acl_scan(&q.eng.db),
                    "pg_shdepend" => pg_shdepend_scan(&q.eng.db, q.snap, q.own, q.session),
                    "pg_depend" => pg_depend_scan(&q.eng.db, q.snap, q.own, q.session),
                    "pg_stat_activity" => pg_stat_activity_scan(&q.eng.db, q.role, q.session),
                    _ => pg_empty_stub_scan(&name),
                };
                let schema: Vec<QCol> = schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.13: pg_replication_slots is virtual too (cluster-global
            // slot map, not a table).
            if name.as_str() == "pg_replication_slots"
                && q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_none()
            {
                let schema: Vec<QCol> = pg_replication_slots_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                let rows = pg_replication_slots_rows(q.eng);
                return Ok((apply_aliases(schema)?, rows));
            }
            // v0.11: scanning a real table needs SELECT (and UPDATE when
            // the statement is FOR UPDATE, like PostgreSQL). Existence is
            // still reported as 42P01 when the table is missing.
            {
                // v1.96: the effective role honors view-owner /
                // SECURITY DEFINER overrides (definer rights inside
                // views and definer functions).
                let eff_role: &str = q.priv_role_override.as_deref().unwrap_or(q.role);
                let (eng, snap, own, role) = (&q.eng, q.snap, q.own, eff_role);
                if let Some(t) = eng.db.find_table(name, snap, &[own], q.session) {
                    let have = crate::storage::table_privs(&eng.db, role, t, snap, own);
                    // v0.11: table-level SELECT, or any column-level
                    // SELECT grant — the run_select pre-pass enforces
                    // the precise per-column rule.
                    let select_ok = have & crate::storage::PRIV_SELECT
                        == crate::storage::PRIV_SELECT
                        || crate::storage::has_col_priv(
                            &eng.db,
                            role,
                            t,
                            crate::storage::PRIV_SELECT,
                            snap,
                            own,
                        );
                    let update_ok = !for_update
                        || have & crate::storage::PRIV_UPDATE == crate::storage::PRIV_UPDATE;
                    if !select_ok || !update_ok {
                        return Err(exec_err(
                            "42501",
                            format!(
                                "permission denied for table \"{}\" (needs {})",
                                name,
                                if for_update {
                                    "SELECT, UPDATE"
                                } else {
                                    "SELECT"
                                },
                            ),
                        ));
                    }
                }
            }
            // Borrow ends before any recursive call below: everything is
            // cloned out of the table.
            // v0.89: a volatile function body's scan must carry row
            // provenance so the UPDATE overlay can match rows by
            // (table, row-version id), even when not FOR UPDATE.
            let prov_for_overlay = q.pending_updates.is_some();
            // v2.34: pg_stat scan counting — (table, index, rows)
            // per access path taken below, applied after the block
            // (PG19 pgstat counts executor scans; EXPLAIN without
            // ANALYZE never reaches build_source).
            let mut pgstat_scans: Vec<(String, Option<String>, i64)> = Vec::new();
            let mut pgstat_lock_excess: i64 = 0;
            let (schema, rows) = {
                let t = q
                    .eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .ok_or_else(|| {
                        exec_err("42P01", format!("relation \"{}\" does not exist", name))
                    })?;
                // v0.69: if this is a partitioned parent, scan all
                // descendant leaves instead (PG's Append plan). The schema
                // stays the parent's; rows are remapped to parent order.
                let is_partitioned_parent = t
                    .partition
                    .as_ref()
                    .map(|p| !p.children.is_empty())
                    .unwrap_or(false);
                // v1.95: when RLS will filter this scan, an index-order
                // scan's early LIMIT budget would truncate rows before
                // the policy qual runs (PG applies quals before
                // LIMIT). Drop the hint; the plain paths return the
                // full row set and the filter below applies.
                let order_hint = if t.rls_enabled { None } else { order_hint };
                let early_limit = if t.rls_enabled { None } else { early_limit };
                // v0.96: table inheritance — a plain `FROM t` scans t plus
                // all recursive inheritance descendants (PG's Append
                // plan); `FROM ONLY t` scans just t. Inheritance and
                // partitioning are mutually exclusive, so at most one of
                // these expansions applies.
                let inherit_children: Vec<String> = if *only || is_partitioned_parent {
                    Vec::new()
                } else {
                    q.eng
                        .db
                        .inheritance_descendants(name, q.snap, q.own, q.session)
                };
                let parent_cols: Vec<(String, ColType)> = t.columns.clone();
                let schema: Vec<QCol> = t
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, (n, ty))| QCol {
                        qual: qual.clone(),
                        name: n.clone(),
                        ty: *ty,

                        hidden: false,
                        // v0.23: source ordinal for `qual.*` ordering.
                        src_ord: i as u32,
                    })
                    .collect();
                // v0.8: the planner may replace the sequential scan with
                // an index scan (WHERE bounds on a leading index prefix)
                // or an index-order scan (ORDER BY). Either way the full
                // residual predicate and MVCC visibility are still
                // applied afterwards, so a plan only ever costs speed.
                // v0.69: partitioned parents never use the index path;
                // they scan all leaves.
                let db = &q.eng.db;
                let snap = q.snap;
                let own = q.own;
                // v1.21: clone the xid family for visibility (small vec).
                let all_xids = q.all_xids.clone();
                // v2.47: when this table's policy quals reference
                // system columns, the RLS filter below needs row
                // provenance to evaluate them (PG19 quals see the
                // full tuple) — populate it even when the statement
                // itself does not reference a system column.
                let need_prov = need_prov || (t.rls_enabled && table_policies_use_syscols(&t));
                let rows: Vec<QRow> = if is_partitioned_parent {
                    // Collect all leaves recursively.
                    let leaves = collect_partition_leaves(db, name, snap, own, q.session);
                    // v2.34: pg_stat_lock fastpath model — one
                    // statement locking more relations than the
                    // fastpath capacity (16) exceeds it by the
                    // remainder (applied after the scan below).
                    if leaves.len() > 16 {
                        pgstat_lock_excess = (leaves.len() - 16) as i64;
                    }
                    let mut all_rows = Vec::new();
                    for leaf_name in leaves {
                        let leaf_rows_before = all_rows.len();
                        let lt = db
                            .find_table(&leaf_name, snap, &[own], q.session)
                            .expect("leaf still visible");
                        let leaf_cols = lt.columns.clone();
                        for r in lt.rows.iter().filter(|r| row_visible(r, snap, &all_xids)) {
                            // Remap to parent column order.
                            let cells: Vec<Value> = parent_cols
                                .iter()
                                .map(|(pn, _)| {
                                    leaf_cols
                                        .iter()
                                        .position(|(ln, _)| ln == pn)
                                        .map(|i| r.values[i].clone())
                                        .unwrap_or(Value::Null)
                                })
                                .collect();
                            all_rows.push(QRow {
                                cells: Row::new(cells),
                                prov: if need_prov || prov_for_overlay {
                                    vec![RowProv {
                                        qual: qual.clone(),
                                        table: leaf_name.clone(),
                                        row_id: r.id,
                                    }]
                                } else {
                                    Vec::new()
                                },
                            });
                        }
                        pgstat_scans.push((
                            leaf_name.clone(),
                            None,
                            (all_rows.len() - leaf_rows_before) as i64,
                        ));
                    }
                    all_rows
                } else if !inherit_children.is_empty() {
                    // v0.96: inheritance expansion — the parent's own rows
                    // first, then each descendant in DFS order, remapped
                    // to the parent's column order. Provenance keeps the
                    // actual child table (like partitions keep the leaf).
                    // Index fast paths are disabled: the scan is an
                    // append across tables.
                    let mut all_rows = Vec::new();
                    let mut tables: Vec<&str> = vec![name.as_str()];
                    tables.extend(inherit_children.iter().map(|s| s.as_str()));
                    for tname in tables {
                        let tname_rows_before = all_rows.len();
                        let ct = db
                            .find_table(tname, snap, &[own], q.session)
                            .expect("inheritance child still visible");
                        let child_cols = ct.columns.clone();
                        for r in ct.rows.iter().filter(|r| row_visible(r, snap, &all_xids)) {
                            let cells: Vec<Value> = if tname == name.as_str() {
                                r.values.iter().cloned().collect()
                            } else {
                                parent_cols
                                    .iter()
                                    .map(|(pn, _)| {
                                        child_cols
                                            .iter()
                                            .position(|(ln, _)| ln == pn)
                                            .map(|i| r.values[i].clone())
                                            .unwrap_or(Value::Null)
                                    })
                                    .collect()
                            };
                            all_rows.push(QRow {
                                cells: Row::new(cells),
                                prov: if need_prov || prov_for_overlay {
                                    vec![RowProv {
                                        qual: qual.clone(),
                                        table: tname.to_string(),
                                        row_id: r.id,
                                    }]
                                } else {
                                    Vec::new()
                                },
                            });
                        }
                        pgstat_scans.push((
                            tname.to_string(),
                            None,
                            (all_rows.len() - tname_rows_before) as i64,
                        ));
                    }
                    all_rows
                } else if let Some(hint) = order_hint {
                    // v1.18: temp indexes live in the session-local map
                    // (same pattern as the IndexScan arm below); the global
                    // lookup alone panicked on temp tables, killing the
                    // connection for `SELECT ... ORDER BY` on a temp index.
                    // v2.55 fix round: the hint carries the bare
                    // def name; the permanent map key may be
                    // schema-qualified — resolve through find_index
                    // (the raw get panicked on schema-qualified
                    // tables, e.g. fast_default's T).
                    let ix = db
                        .temp_indexes
                        .get(&q.session)
                        .and_then(|m| m.get(&hint.index))
                        .or_else(|| db.find_index(&hint.index, snap, &[own]))
                        .expect("planned index still present; engine lock held throughout");
                    let rs = index_order_rows(
                        ix,
                        t,
                        name,
                        &qual,
                        hint.desc,
                        snap,
                        own,
                        need_prov || prov_for_overlay,
                        early_limit,
                    );
                    pgstat_scans.push((
                        name.to_string(),
                        Some(hint.index.clone()),
                        rs.len() as i64,
                    ));
                    rs
                } else {
                    match plan_access_path(db, t, name, &qual, where_, snap, own, q.session) {
                        AccessPath::SeqScan => {
                            let rs: Vec<QRow> = t
                                .rows
                                .iter()
                                .filter(|r| row_visible(r, snap, &all_xids))
                                .map(|r| QRow {
                                    cells: r.values.clone(),
                                    prov: if need_prov || prov_for_overlay {
                                        vec![RowProv {
                                            qual: qual.clone(),
                                            table: name.clone(),
                                            row_id: r.id,
                                        }]
                                    } else {
                                        Vec::new()
                                    },
                                })
                                .collect();
                            pgstat_scans.push((name.to_string(), None, rs.len() as i64));
                            rs
                        }
                        AccessPath::IndexScan {
                            index,
                            prefix,
                            lo,
                            hi,
                            ..
                        } => {
                            // v0.87: temp indexes live in the session-local map.
                            // v2.55 fix round: resolve the bare def
                            // name through find_index (see the
                            // order-hint arm above).
                            let ix = db
                                .temp_indexes
                                .get(&q.session)
                                .and_then(|m| m.get(&index))
                                .or_else(|| db.find_index(&index, snap, &[own]))
                                .expect("planned index still present; engine lock held throughout");
                            let ids = index_scan_ids(
                                ix,
                                &prefix,
                                lo.as_ref().map(|(v, b)| (v, *b)),
                                hi.as_ref().map(|(v, b)| (v, *b)),
                            );
                            let mut rows = Vec::with_capacity(ids.len());
                            for id in ids {
                                if let Some(pos) = t.row_pos(id) {
                                    let r = &t.rows[pos];
                                    if row_visible(r, snap, &all_xids) {
                                        rows.push(QRow {
                                            cells: r.values.clone(),
                                            prov: if need_prov || prov_for_overlay {
                                                vec![RowProv {
                                                    qual: qual.clone(),
                                                    table: name.clone(),
                                                    row_id: r.id,
                                                }]
                                            } else {
                                                Vec::new()
                                            },
                                        });
                                    }
                                }
                            }
                            pgstat_scans.push((
                                name.to_string(),
                                Some(index.clone()),
                                rows.len() as i64,
                            ));
                            rows
                        }
                    }
                };
                (schema, rows)
            };
            // v2.56 (item 5b): recompute VIRTUAL generated columns
            // on read — their stored cells are write-time
            // placeholders (PG computes them at scan time, so
            // evaluation errors such as 22003 surface on SELECT).
            // Every base-table access path funnels into `rows`
            // here with cells in table-column order (partition /
            // inheritance remapping already done), and the meta is
            // the scanned table's own, so parent scans use the
            // parent's expression and child scans the child's.
            let mut rows = rows;
            {
                // v2.56 perf: don't clone the whole `Table` (rows
                // included) just to check `gen_cols` and build a
                // `TableMeta` -- `TableMeta::of` only needs the small
                // per-column metadata, not `rows`, so take only that
                // while the table is still borrowed, then drop the
                // borrow before touching `q.eng` mutably below.
                let meta = q
                    .eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .filter(|t| t.gen_cols.iter().any(|g| matches!(g, Some((_, false)))))
                    .map(TableMeta::of);
                if let Some(meta) = meta {
                    for qrow in rows.iter_mut() {
                        let mut cells = std::mem::take(&mut qrow.cells).into_cells();
                        if cells.len() != meta.columns.len() {
                            qrow.cells = Row::new(cells);
                            continue;
                        }
                        compute_virtual_generated_columns(
                            q.eng, q.snap, q.own, q.session, q.role, &meta, &mut cells,
                        )?;
                        qrow.cells = Row::new(cells);
                    }
                }
            }
            if pgstat_lock_excess > 0 {
                record_lock_fastpath(q.eng, pgstat_lock_excess);
            }
            // v2.34: apply the pg_stat scan counts recorded above.
            for (tname, idx, n) in pgstat_scans {
                let key = rel_key(&q.eng.db, q.snap, q.own, q.session, &tname);
                let ikey = idx.as_ref().map(|i| {
                    if q.eng
                        .db
                        .temp_indexes
                        .get(&q.session)
                        .map(|m| m.contains_key(i))
                        .unwrap_or(false)
                    {
                        pgstat_temp_key(q.session, i)
                    } else {
                        i.clone()
                    }
                });
                record_scan(q.eng, q.session, q.own, &key, ikey.as_deref(), n);
            }
            // v1.95: row-level security — filter the base table's rows
            // through the SELECT USING group (plus the UPDATE group for
            // FOR UPDATE scans, rowsecurity.c). Applies to every access
            // path above (seq/index/partition/inheritance) because they
            // all funnel into `rows` here. Skipped entirely for CTE /
            // virtual-catalog names (handled by earlier returns).
            let rows = {
                // v2.56 perf: as above, check the cheap `bool` flag
                // through a borrow first and only clone the whole
                // `Table` (needed by `rls_filter_qrows`'s `&Table`
                // param) on the rare path where RLS is actually
                // enabled, instead of always cloning to check it.
                let rls_enabled = q
                    .eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_some_and(|t| t.rls_enabled);
                let t = if rls_enabled {
                    q.eng
                        .db
                        .find_table(name, q.snap, &q.all_xids, q.session)
                        .cloned()
                } else {
                    None
                };
                match t {
                    Some(t) if t.rls_enabled => {
                        let mut cmds = vec![PolicyCmd::Select];
                        // v2.47: the UPDATE group applies to LOCKING
                        // scans (FOR UPDATE / SHARE, rowsecurity.c),
                        // not to every provenance-carrying scan — a
                        // plain `SELECT ctid, * FROM t` must not be
                        // filtered by UPDATE policies (the v1.96
                        // need_prov/for_update distinction above).
                        if for_update || any_lock {
                            cmds.push(PolicyCmd::Update);
                        }
                        // Order-hint early termination may have cut the
                        // scan short; RLS filtering after a LIMIT budget
                        // is still correct PG-wise only if the full
                        // ordered stream is filtered first — the hint
                        // path is taken only for plain SELECTs, where
                        // an under-filled LIMIT is observable. PG
                        // applies quals before LIMIT, so re-run
                        // unfiltered is not possible here; the planner
                        // hint is disabled for RLS tables upstream
                        // (plan-time), making this a plain filter.
                        rls_filter_qrows(q, &t, name, &cmds, &schema, rows)?
                    }
                    _ => rows,
                }
            };
            // v0.89: volatile function bodies see the in-flight UPDATE's
            // already-planned rows instead of the statement snapshot.
            let rows = apply_pending_overlay(q, name, &schema, rows);
            Ok((apply_aliases(schema)?, rows))
        }
        // v2.65: FROM special forms (COALESCE / COLLATION FOR /
        // CURRENT_DATE / LOCALTIMESTAMP / CAST) — one-row scalar
        // expression RTEs.
        FromItem::Function {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            ..
        } if is_from_expr_function(name) => {
            eval_from_expr_function(q, outer, name, args, alias, col_aliases, col_defs)
        }
        // v0.32: set-returning table function (`regexp_split_to_table`).
        // v0.46: args may reference preceding FROM items (implicit
        // LATERAL); the caller selects the scope chain, so this arm just
        // evaluates against whatever scopes it is given, once per call.
        FromItem::Function {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            json_table,
            xml_table,
            ordinality,
            rows_from,
            ..
        } => eval_function_item(
            q,
            outer,
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            json_table.as_deref(),
            xml_table.as_deref(),
            *ordinality,
            rows_from,
        ),
        FromItem::Derived {
            sub,
            alias,
            col_aliases,
            ..
        } => {
            // v0.95: non-LATERAL derived tables see enclosing query
            // scopes (PG19), but not same-level FROM siblings (outer
            // excludes them; LATERAL sibling correlation remains
            // unsupported).
            let out = {
                let mut sub_q = Q {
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
                    plan_fold_memo: q.plan_fold_memo.clone(),
                    hashed_in: q.hashed_in.clone(),
                    // v0.89: plain subqueries never see the UPDATE overlay.
                    pending_updates: None,
                    write: q.write.as_mut().map(QWrite::reborrow),
                };
                run_select(&mut sub_q, sub, outer)?
            };
            // v0.23: more column aliases than output columns is 42601.
            check_col_alias_arity(alias, out.columns.len(), col_aliases)?;
            let schema: Vec<QCol> = out
                .columns
                .into_iter()
                .enumerate()
                .map(|(i, (n, ty))| QCol {
                    qual: alias.clone(),
                    // v0.23: `(SELECT ...) AS s(x, y)` positional renames.
                    name: col_aliases.get(i).cloned().unwrap_or(n),
                    ty,

                    hidden: false,
                    src_ord: 0,
                })
                .collect();
            let rows: Vec<QRow> = out
                .rows
                .into_iter()
                .map(|cells| QRow {
                    cells,
                    prov: Vec::new(),
                })
                .collect();
            Ok((schema, rows))
        }
        // v0.14: `(VALUES (e, ...) [, ...]) [AS] alias`. VALUES is
        // uncorrelated, so every row evaluates with no scopes. Columns
        // are named `column1`, `column2`, ... like PostgreSQL.
        FromItem::Values {
            rows,
            alias,
            col_aliases,
            ..
        } => {
            let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
            // v0.23: more column aliases than VALUES columns is 42601.
            check_col_alias_arity(alias, ncols, col_aliases)?;
            let mut eval_rows: Vec<Vec<Value>> = Vec::new();
            for row in rows {
                if row.len() != ncols {
                    return Err(exec_err(
                        "42601",
                        format!(
                            "VALUES lists must all be the same length ({} vs {})",
                            ncols,
                            row.len()
                        ),
                    ));
                }
                // v0.72: expand top-level set-returning calls (PG19 ROWS
                // FROM: `VALUES (generate_series(1,3))` is three rows).
                // v2.68: VALUES itself is uncorrelated (direct refs
                // keep the empty scope), but a SUBQUERY inside a row
                // is a new query level that correlates with the
                // levels outside the VALUES — e.g. MERGE RETURNING
                // `(SELECT new FROM (VALUES ((SELECT new))))`, whose
                // inner subquery reads the merge's new-row scope.
                // Rows containing a subquery therefore evaluate
                // with the outer scopes as the subquery's context.
                let row_scopes: &[Scope] = if row.iter().any(expr_has_subquery) {
                    outer
                } else {
                    &[]
                };
                eval_rows.extend(expand_values_srf_row(q, row_scopes, row)?);
            }
            let schema: Vec<QCol> = (0..ncols)
                .map(|i| {
                    // v0.21: pick the highest type among all non-NULL values
                    // (e.g. float8 wins over numeric when a float8 appears
                    // in the VALUES list, like PG's type coercion).
                    let ty = eval_rows
                        .iter()
                        .map(|r| &r[i])
                        .filter(|v| !matches!(v, Value::Null))
                        .map(value_coltype)
                        // v2.38: PG19 VALUES type resolution treats
                        // string literals as UNKNOWN — a column with
                        // any concrete typed value (e.g. a jsonb
                        // literal in one row) takes that type, and
                        // the bare literals coerce to it. Text only
                        // wins when nothing concrete is present.
                        .max_by_key(|t| {
                            if matches!(t, ColType::Text) {
                                -1
                            } else {
                                type_rank(t) as i32
                            }
                        })
                        .unwrap_or(ColType::Text);
                    QCol {
                        qual: alias.clone(),
                        // v0.21: explicit column aliases override column1, ...
                        name: col_aliases
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("column{}", i + 1)),
                        ty,
                        hidden: false,
                        src_ord: i as u32,
                    }
                })
                .collect();
            let rows = eval_rows
                .into_iter()
                .map(|cells| {
                    // v0.59: coerce every cell to the resolved column
                    // type, like PG's VALUES type resolution: unknown
                    // (text) literals take the resolved type ('1' ->
                    // numeric when another row is numeric), and genuinely
                    // incompatible values raise instead of flowing
                    // through untyped.
                    let cells = cells
                        .into_iter()
                        .enumerate()
                        .map(|(i, c)| coerce_value(c, &schema[i].ty, &schema[i].name))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(QRow {
                        cells: Row::new(cells),
                        prov: Vec::new(),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((schema, rows))
        }
        FromItem::Join {
            left,
            kind,
            right,
            on,
            using,
            natural,
            using_alias,
            alias,
            col_aliases,
        } => {
            // v2.52: WHERE pushdown must not cross an outer-join
            // boundary into the side that join null-extends. A conjunct
            // referencing only the left subtree is still pushed within
            // it when this join preserves the left side (INNER/CROSS/
            // LEFT), but under RIGHT/FULL the left rows can be replaced
            // by NULL extension, where a non-strict conjunct such as
            // `coalesce(t1.a, 0) % 5 != 3` evaluates differently than on
            // the real rows: filtering the subtree first would remove
            // rows the FULL JOIN must match against, and their partners
            // would reappear as null-extended rows that pass the
            // post-join WHERE (the plt1_adv/plt2_adv/plt3_adv FULL JOIN
            // returning 25 rows instead of 15). Symmetrically for the
            // right side under LEFT/FULL. The full WHERE still applies
            // after the join, so withholding it here is only a lost
            // optimization, never a changed result.
            let left_where = if matches!(kind, JoinKind::Right | JoinKind::Full) {
                None
            } else {
                where_
            };
            let right_where = if matches!(kind, JoinKind::Left | JoinKind::Full) {
                None
            } else {
                where_
            };
            let (lschema0, mut lrows0) = build_source(
                q, outer, left, left_where, need_prov, for_update, any_lock, None, None, prefix,
            )?;
            // v1.10: LATERAL evaluation. PG19 (`LATERAL_P
            // select_with_parens` / `LATERAL_P func_table`) evaluates a
            // LATERAL right-hand item once per left row, with the left
            // row's columns visible as the innermost scope; the item's
            // output rowtype is fixed at plan time. Covers:
            //  - explicit `LATERAL (SELECT ...)` / `LATERAL (VALUES ...)`
            //    on any join kind (comma, CROSS/INNER/LEFT/RIGHT/FULL
            //    JOIN ... ON/USING);
            //  - explicit `LATERAL func(...)` (a noise word in PG, legal
            //    on any join kind);
            //  - v0.46 implicit LATERAL: comma-separated FROM items
            //    parse into CROSS JOINs, so `FROM t, f(t.x)` arrives here
            //    with the function on the right; when its arguments
            //    reference the left side's columns PG re-evaluates once
            //    per left row. Only plain comma joins qualify for the
            //    implicit case: an explicit ON/USING/NATURAL (or a
            //    join-level alias) is a true join, not a comma.
            //  - cross-nest LATERAL (PG19): a LATERAL item may reference
            //    any FROM item that precedes it textually, even outside
            //    its own join nest (`FROM a, b JOIN LATERAL (SELECT a.x)
            //    ...`). When the right subtree contains a lateral item,
            //    it is rebuilt once per left row with the left row
            //    appended to the prefix.
            let is_comma = matches!((kind, on, using_alias), (JoinKind::Cross, None, None))
                && using.is_empty()
                && !natural
                && alias.is_none();
            let lateral_right: Option<LateralRight> = match right.as_ref() {
                FromItem::Function {
                    name,
                    args,
                    alias: falias,
                    col_aliases,
                    col_defs,
                    lateral,
                    json_table,
                    xml_table,
                    ordinality,
                    rows_from,
                } if *lateral
                    || (is_comma
                        && (function_args_lateral(args, &lschema0)
                            || rows_from
                                .iter()
                                .any(|part| function_args_lateral(&part.args, &lschema0)))) =>
                {
                    Some(LateralRight::Func {
                        name: name.as_str(),
                        args: args.as_slice(),
                        alias: falias,
                        col_aliases: col_aliases.as_slice(),
                        col_defs: col_defs.as_slice(),
                        json_table: json_table.as_deref(),
                        xml_table: xml_table.as_deref(),
                        ordinality: *ordinality,
                        rows_from: rows_from.as_slice(),
                    })
                }
                FromItem::Derived {
                    sub,
                    alias,
                    col_aliases,
                    lateral: true,
                } => Some(LateralRight::Derived {
                    sub,
                    alias: alias.as_str(),
                    col_aliases: col_aliases.as_slice(),
                }),
                FromItem::Values {
                    rows,
                    alias,
                    col_aliases,
                    lateral: true,
                } => Some(LateralRight::Values {
                    rows: rows.as_slice(),
                    alias: alias.as_str(),
                    col_aliases: col_aliases.as_slice(),
                }),
                _ => None,
            };
            // v2.35: PG19 pushes single-side WHERE quals below a
            // LATERAL join (the qual only references the left
            // relation), so the lateral item is never evaluated for
            // rows the qual rejects — observable when the item errors
            // on other rows' values (the stats_import pg_stats copy:
            // pg_restore_attribute_stats 42703s on attnames of
            // relations the WHERE excludes). For CROSS/INNER joins
            // pre-filtering the left side by left-only conjuncts is
            // result-identical; the full WHERE still applies after
            // the join as before.
            if lateral_right.is_some() && matches!(kind, JoinKind::Cross | JoinKind::Inner) {
                let quals: HashSet<String> = lschema0.iter().map(|c| c.qual.clone()).collect();
                let no_quals: HashSet<String> = HashSet::new();
                let push = pushdown_for(&q.eng.db, where_, &quals, &no_quals, &lschema0, &[]);
                if !push.is_empty() {
                    lrows0 = filter_rows(q, outer, &lschema0, lrows0, &push)?;
                }
            }
            if let Some(lr) = lateral_right {
                // v1.10: PG19 forbids a CORRELATED lateral reference on
                // RIGHT/FULL joins ("The combining JOIN type must be
                // INNER or LEFT for a LATERAL reference").
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    let outer_schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
                    let scope_schemas: Vec<&[QCol]> = prefix
                        .iter()
                        .map(|s| s.schema)
                        .chain(std::iter::once(lschema0.as_slice()))
                        .collect();
                    if lateral_is_correlated(
                        &*q.eng,
                        q.snap,
                        q.own,
                        q.session,
                        &q.ctes,
                        &outer_schemas,
                        &scope_schemas,
                        &lr,
                    ) {
                        return Err(exec_err(
                            "42P10",
                            "invalid reference to FROM-clause entry: \
                             the combining JOIN type must be INNER or LEFT \
                             for a LATERAL reference",
                        ));
                    }
                }
                return eval_lateral_join(
                    q,
                    outer,
                    prefix,
                    &lschema0,
                    &lrows0,
                    &lr,
                    *kind,
                    on,
                    using,
                    *natural,
                    using_alias.as_deref(),
                    alias.as_deref(),
                    col_aliases,
                );
            }
            // v1.10: cross-nest LATERAL — the right subtree contains a
            // lateral item (but is not itself a direct lateral right),
            // so it may reference the left row: rebuild per left row.
            if from_item_has_lateral(right) {
                return eval_cross_nest_join(
                    q,
                    outer,
                    prefix,
                    &lschema0,
                    &lrows0,
                    right,
                    *kind,
                    on,
                    using,
                    *natural,
                    using_alias.as_deref(),
                    alias.as_deref(),
                    col_aliases,
                    need_prov,
                );
            }
            let (rschema0, rrows0) = build_source(
                q,
                outer,
                right,
                right_where,
                need_prov,
                for_update,
                any_lock,
                None,
                None,
                prefix,
            )?;
            // v0.23: resolve merged columns and the output layout (shared
            // with the describe path so both agree exactly).
            let layout = plan_join(
                &lschema0,
                &rschema0,
                using,
                *natural,
                using_alias.as_deref(),
                alias.as_deref(),
                col_aliases,
            )?;
            // v0.20.1: native RIGHT/FULL support — no side swapping. Each
            // side keeps its original schema/rows/order; preservation is
            // driven directly by the join kind below. (The v0.20 swap
            // trick inverted preserve_left/preserve_right and broke
            // predicate pushdown for RIGHT.)
            let (lschema, lrows) = (lschema0.clone(), lrows0);
            let (rschema, rrows) = (rschema0.clone(), rrows0);
            // v0.20: USING (cols) — build `left.col = right.col AND ...`
            // from the resolved key positions (visible columns only, so a
            // nested join's hidden originals can never be picked).
            let on_expr: Option<Expr> = if !layout.keys.is_empty() {
                let mut cond: Option<Expr> = None;
                for (li, ri) in &layout.keys {
                    let lc = &lschema[*li];
                    let rc = &rschema[*ri];
                    let eq = Expr::Cmp {
                        op: CmpOp::Eq,
                        left: Box::new(Expr::Column {
                            table: Some(lc.qual.clone()),
                            name: lc.name.clone(),
                        }),
                        right: Box::new(Expr::Column {
                            table: Some(rc.qual.clone()),
                            name: rc.name.clone(),
                        }),
                    };
                    cond = Some(match cond {
                        None => eq,
                        Some(c) => Expr::And(Box::new(c), Box::new(eq)),
                    });
                }
                cond
            } else {
                on.clone()
            };
            // v0.23: output schema is the merged join layout (merged keys
            // first, then remaining left/right columns, then hidden
            // originals); the predicate scopes below still use the
            // pre-merge side schemas.
            let schema = layout.schema.clone();
            // Predicate pushdown, inner joins only below nested joins:
            // each side is filtered here only when it is a leaf source
            // (table or derived table), so a conjunct is never pushed at
            // two levels. Pushing a WHERE conjunct to the non-preserved
            // side of an outer join is unsound (e.g. `WHERE b.y IS NULL`
            // on a LEFT JOIN would turn non-matches into matches), so:
            // INNER/CROSS push both sides; LEFT pushes left only; RIGHT
            // pushes right only; FULL pushes neither. The full WHERE
            // still applies after the join, so this is purely an
            // optimization.
            let push_left = matches!(kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Left);
            let push_right = matches!(kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Right);
            let lquals: HashSet<String> = lschema.iter().map(|c| c.qual.clone()).collect();
            let rquals: HashSet<String> = rschema.iter().map(|c| c.qual.clone()).collect();
            let lrows = if push_left
                && matches!(
                    left.as_ref(),
                    FromItem::Table { .. } | FromItem::Derived { .. }
                ) {
                let push = pushdown_for(&q.eng.db, where_, &lquals, &rquals, &lschema, &rschema);
                filter_rows(q, outer, &lschema, lrows, &push)?
            } else {
                lrows
            };
            let rrows = if push_right
                && matches!(
                    right.as_ref(),
                    FromItem::Table { .. } | FromItem::Derived { .. }
                ) {
                let push = pushdown_for(&q.eng.db, where_, &rquals, &lquals, &rschema, &lschema);
                filter_rows(q, outer, &rschema, rrows, &push)?
            } else {
                rrows
            };
            // Three execution paths for the nested loop. Fast path: no ON
            // column ref is ambiguous across the two sides, so two
            // separate frames resolve exactly like the old single
            // combined frame (which could never raise 42702 here) — and
            // no combined row is built per pair. The slow path is the old
            // combined-frame code, unchanged; it only triggers for
            // ambiguous ON predicates (which raise 42702 on the first
            // pair) — correctness is never at risk.
            let mut rows = Vec::new();
            let is_cross = *kind == JoinKind::Cross;
            // v2.52: a comma join with no ON/USING of its own borrows
            // the both-sides WHERE conjuncts as a join predicate (see
            // `cross_join_pred`); the full WHERE is re-applied after
            // the join by the caller, so this only prunes pairs early
            // (and enables the hash path below for equi conjuncts).
            let cross_pred: Option<Expr> = if is_cross && on_expr.is_none() {
                cross_join_pred(&q.eng.db, where_, &lschema, &rschema)
            } else {
                None
            };
            let on_pred: Option<&Expr> = if is_cross {
                cross_pred.as_ref()
            } else {
                on_expr.as_ref()
            };
            // v0.20.1: native preservation flags — LEFT keeps unmatched
            // left rows, RIGHT keeps unmatched right rows, FULL keeps
            // both, INNER/CROSS keep neither.
            let preserve_left = matches!(kind, JoinKind::Left | JoinKind::Full);
            let preserve_right = matches!(kind, JoinKind::Right | JoinKind::Full);
            // v0.20: RIGHT/FULL JOIN track which right rows matched.
            let mut matched_right = vec![false; rrows.len()];
            let fast = if is_cross {
                // No borrowed predicate: every pair is kept, as before.
                // With one, it was already fast-path checked at
                // construction; re-checking is cheap insurance.
                cross_pred
                    .as_ref()
                    .map_or(true, |p| join_fast_path(p, &lschema, &rschema))
            } else {
                on_pred.map_or(false, |p| join_fast_path(p, &lschema, &rschema))
            };
            // Pre-resolve the ON predicate's column references once: the
            // scope shape is fixed for the whole loop, so per-pair name
            // resolution is pure overhead (~20% of join instructions per
            // Callgrind). The prototype schema order matches the runtime
            // scope order below (outer frames, then left, then right).
            // Only resolve when the loop would actually evaluate the
            // predicate (both sides non-empty): with an empty input the
            // loop body never runs, and per-row evaluation would never
            // have raised a resolution error either.
            let mut proto_schemas: Vec<&[QCol]> = Vec::with_capacity(outer.len() + 2);
            for s in outer {
                proto_schemas.push(s.schema);
            }
            proto_schemas.push(&lschema);
            proto_schemas.push(&rschema);
            let on_resolved: Option<Expr> = match on_pred {
                Some(p) if fast && !lrows.is_empty() && !rrows.is_empty() => {
                    Some(resolve_predicate_columns(p, &proto_schemas)?)
                }
                _ => None,
            };
            let on_fast: Option<&Expr> = on_resolved.as_ref().or(on_pred);
            // v0.93: hash equi-join for INNER joins. `fast` guarantees
            // the two-frame evaluation the hash path relies on, and
            // `on_fast` is the resolved predicate the key extractor
            // reads. A runtime `None` (unexpected value variant) falls
            // back to the nested loop below — correctness never depends
            // on the hash path succeeding.
            // v2.52: a CROSS join may also take the hash path, but only
            // on a borrowed WHERE predicate (`cross_pred`): a plain
            // Cartesian product has no predicate to hash on.
            let hash_keys: Option<Vec<(usize, usize, HashFam)>> =
                if fast && (*kind == JoinKind::Inner || cross_pred.is_some()) {
                    on_fast.and_then(|p| hash_join_keys(p, outer.len(), &lschema, &rschema))
                } else {
                    None
                };
            if let (Some(pred), Some(keys)) = (on_fast, hash_keys) {
                if let Some(joined) = exec_hash_join(
                    q, outer, &lschema, &lrows, &rschema, &rrows, &layout, *kind, pred, &keys,
                )? {
                    return Ok((schema, joined));
                }
            }
            // v0.23: null-extended sides, in side-schema layout; the
            // combiner projects them into the merged layout (COALESCE for
            // FULL, preserved side otherwise).
            let null_l = QRow {
                cells: Row::new(vec![Value::Null; lschema.len()]),
                prov: Vec::new(),
            };
            let null_r = QRow {
                cells: Row::new(vec![Value::Null; rschema.len()]),
                prov: Vec::new(),
            };
            if fast && outer.is_empty() {
                // Hot path: zero allocation per row pair. The two frames
                // live in a stack array; Scope is Copy.
                for l in &lrows {
                    let fl = Scope {
                        schema: &lschema,
                        row: &l.cells,
                        prov: None,
                    };
                    let mut matched = false;
                    for (ri, r) in rrows.iter().enumerate() {
                        let fr = Scope {
                            schema: &rschema,
                            row: &r.cells,
                            prov: None,
                        };
                        let scopes = [fl, fr];
                        let keep = match on_fast {
                            None => true,
                            Some(p) => check_bool(eval_expr(q, &scopes, p)?, "join condition")?,
                        };
                        if keep {
                            matched = true;
                            if preserve_right {
                                matched_right[ri] = true;
                            }
                            rows.push(combine_join_pair(l, r, &layout, *kind));
                        }
                    }
                    if !matched && preserve_left {
                        rows.push(combine_join_pair(l, &null_r, &layout, *kind));
                    }
                }
            } else if fast {
                // Correlated join (rare): one small scope Vec per pair.
                for l in &lrows {
                    let mut matched = false;
                    for (ri, r) in rrows.iter().enumerate() {
                        let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 2);
                        scopes.extend_from_slice(outer);
                        scopes.push(Scope {
                            schema: &lschema,
                            row: &l.cells,
                            prov: None,
                        });
                        scopes.push(Scope {
                            schema: &rschema,
                            row: &r.cells,
                            prov: None,
                        });
                        let keep = match on_fast {
                            None => true,
                            Some(p) => check_bool(eval_expr(q, &scopes, p)?, "join condition")?,
                        };
                        if keep {
                            matched = true;
                            if preserve_right {
                                matched_right[ri] = true;
                            }
                            rows.push(combine_join_pair(l, r, &layout, *kind));
                        }
                    }
                    if !matched && preserve_left {
                        rows.push(combine_join_pair(l, &null_r, &layout, *kind));
                    }
                }
            } else {
                // Slow path: original combined-frame evaluation.
                for l in &lrows {
                    let mut matched = false;
                    for (ri, r) in rrows.iter().enumerate() {
                        // v0.23: the pair is built in merged layout up
                        // front, so the combined frame matches `schema`.
                        let pair = combine_join_pair(l, r, &layout, *kind);
                        let keep = match on_pred {
                            None => true,
                            Some(p) => {
                                let frame = Scope {
                                    schema: &schema,
                                    row: &pair.cells,
                                    prov: None,
                                };
                                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                                scopes.extend_from_slice(outer);
                                scopes.push(frame);
                                check_bool(eval_expr(q, &scopes, p)?, "join condition")?
                            }
                        };
                        if keep {
                            matched = true;
                            if preserve_right {
                                matched_right[ri] = true;
                            }
                            rows.push(pair);
                        }
                    }
                    if !matched && preserve_left {
                        rows.push(combine_join_pair(l, &null_r, &layout, *kind));
                    }
                }
            }
            // v0.20: RIGHT/FULL JOIN — add right rows that never matched,
            // with NULLs for the left columns. Rows are already in
            // (left, right) order; no un-swapping needed.
            if preserve_right {
                for (ri, r) in rrows.iter().enumerate() {
                    if !matched_right[ri] {
                        rows.push(combine_join_pair(&null_l, r, &layout, *kind));
                    }
                }
            }
            Ok((schema, rows))
        }
    }
}

pub(crate) fn apply_where(
    q: &mut Q,
    outer: &[Scope],
    schema: &[QCol],
    rows: Vec<QRow>,
    pred: Option<&Expr>,
) -> Result<Vec<QRow>, ExecError> {
    let Some(pred) = pred else {
        return Ok(rows);
    };
    let mut out = Vec::new();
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
        let keep = check_bool(eval_expr(q, scopes, pred)?, "WHERE")?;
        if keep {
            out.push(row);
        }
    }
    Ok(out)
}

/// A predicate result keeps the row iff it is TRUE (NULL counts as false,
/// SQL three-valued logic); a non-boolean is 42804, like Postgres.
pub(crate) fn check_bool(v: Value, what: &str) -> Result<bool, ExecError> {
    match v {
        Value::Bool(b) => Ok(b),
        Value::Null => Ok(false),
        other => Err(exec_err(
            "42804",
            format!(
                "argument of {} must be type boolean, not type {}",
                what,
                other.type_name()
            ),
        )),
    }
}
