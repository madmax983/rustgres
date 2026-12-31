//! B-tree secondary indexes (v0.8).
//!
//! Design notes:
//! - One index = one ordered map `key -> [row-version ids]`. Entries are
//!   keyed by **row-version id**, never by heap position: an UPDATE
//!   appends a new version (new id, new entry) and marks the old one's
//!   `xmax`; the old entry stays until VACUUM, exactly like PostgreSQL's
//!   heap/index split. Visibility is always resolved through the version
//!   chain at scan time, so index entries need no MVCC metadata of their
//!   own — including uncommitted entries, which are invisible to everyone
//!   except their creator's snapshot.
//! - Entries are only ever *added* by DML. They are *removed* when a row
//!   version disappears entirely: ROLLBACK of an INSERT (via the write
//!   log's undo) and VACUUM of dead versions. DELETE/UPDATE never remove
//!   entries — the version chain still exists, just invisible.
//! - Canonical key ordering puts NULLs **high** (after every non-NULL),
//!   matching PostgreSQL's default btree: a forward scan yields
//!   NULLS LAST (ASC default) and a reverse scan NULLS FIRST (DESC
//!   default). Non-null comparison mirrors the executor's ORDER BY
//!   semantics; a total fallback on type tags keeps the ordering total
//!   even for values that could never share one column.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::storage::{Numeric, Value};

/// Canonical comparison for index keys: NULL sorts after every non-NULL;
/// non-NULL values compare exactly like the executor's ORDER BY.
pub fn index_key_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (x, y) if is_exact_numeric(x) && is_exact_numeric(y) => {
            match (exact_as_i64(x), exact_as_i64(y)) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => exact_numeric(x).cmp(&exact_numeric(y)),
            }
        }
        (Value::Float4(x), Value::Float4(y)) => (*x as f64).total_cmp(&(*y as f64)),
        (Value::Float4(x), Value::Float(y)) => (*x as f64).total_cmp(y),
        (Value::Float(x), Value::Float4(y)) => x.total_cmp(&(*y as f64)),
        (Value::Float(x), Value::Float(y)) => x.total_cmp(y),
        (x, y @ (Value::Float4(_) | Value::Float(_))) if is_exact_numeric(x) => {
            (exact_to_f64(x)).total_cmp(&float_val(y))
        }
        (x @ (Value::Float4(_) | Value::Float(_)), y) if is_exact_numeric(y) => {
            float_val(x).total_cmp(&exact_to_f64(y))
        }
        (Value::Text(x), Value::Text(y)) => x.cmp(y),
        // v0.35: bpchar keys compare trailing-space-insensitively, like
        // PG's bpchar btree opclass.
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
        (Value::Bytea(x), Value::Bytea(y)) => x.cmp(y),
        (Value::Uuid(x), Value::Uuid(y)) => x.cmp(y),
        // v0.36: PG's "char" btree opclass compares the single byte.
        (Value::SingleChar(x), Value::SingleChar(y)) => x.cmp(y),
        // v1.83: jsonb's btree opclass is PG's total order (semantic
        // equality: 1.0 and 1.00 are the same key).
        (Value::Jsonb(x), Value::Jsonb(y)) => {
            match (crate::exec::parse_jsonb(x), crate::exec::parse_jsonb(y)) {
                (Ok(va), Ok(vb)) => crate::exec::jsonb_cmp(&va, &vb),
                _ => x.cmp(y),
            }
        }
        // v1.91: range / multirange btree opclasses (PG range_cmp /
        // multirange_cmp). Without these arms every pair fell to the
        // type-tag fallback and compared Equal, so an index scan on a
        // range column returned heap order and ORDER BY trusted it.
        (Value::Range(x), Value::Range(y)) => crate::exec::ranges::range_cmp(x, y),
        // v2.40: the array btree opclass is PG19 array_cmp. Without
        // this arm every array key compared Equal, so a range index
        // scan on an array column skipped or stopped at the first
        // key (the arrays.sql arr_tbl case under enable_seqscan=off).
        (Value::Array(x), Value::Array(y)) => {
            crate::exec::array_ordering(x, y).unwrap_or(Ordering::Equal)
        }
        (Value::Multirange(x), Value::Multirange(y)) => crate::exec::ranges::multirange_cmp(x, y),
        // Total fallback: values of different types can never share one
        // indexed column, but the B-tree still needs a total order.
        _ => type_tag(a).cmp(&type_tag(b)),
    }
}

fn is_exact_numeric(v: &Value) -> bool {
    matches!(
        v,
        Value::SmallInt(_) | Value::Int(_) | Value::BigInt(_) | Value::Numeric(_)
    )
}

/// The i64 value of an exact numeric, when it is a plain integer type.
/// SmallInt/Int/BigInt all fit in i64, so same- and mixed-width integer
/// comparisons reduce to one integer compare instead of NUMERIC
/// normalization (which needs i128 checked arithmetic).
fn exact_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::SmallInt(i) => Some(*i as i64),
        Value::Int(i) => Some(*i as i64),
        Value::BigInt(i) => Some(*i),
        _ => None,
    }
}

fn exact_numeric(v: &Value) -> Numeric {
    match v {
        Value::SmallInt(i) => Numeric::new(*i as i128, 0),
        Value::Int(i) => Numeric::new(*i as i128, 0),
        Value::BigInt(i) => Numeric::new(*i as i128, 0),
        Value::Numeric(n) => n.clone(),
        _ => unreachable!("exact_numeric called on non-exact value"),
    }
}

fn exact_to_f64(v: &Value) -> f64 {
    match v {
        Value::SmallInt(i) => *i as f64,
        Value::Int(i) => *i as f64,
        Value::BigInt(i) => *i as f64,
        Value::Numeric(n) => n.to_f64(),
        _ => unreachable!("exact_to_f64 called on non-exact value"),
    }
}

fn float_val(v: &Value) -> f64 {
    match v {
        Value::Float4(f) => *f as f64,
        Value::Float(f) => *f,
        _ => unreachable!("float_val called on non-float value"),
    }
}

/// Stable per-type tag for the total-order fallback.
fn type_tag(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::SmallInt(_) => 1,
        Value::Int(_) => 2,
        Value::BigInt(_) => 3,
        Value::Float4(_) => 4,
        Value::Float(_) => 5,
        Value::Numeric(_) => 6,
        Value::Text(_) => 7,
        Value::BpChar(_) => 7, // v0.35: sorts with text in the fallback
        Value::Bool(_) => 8,
        Value::Date(_) => 9,
        Value::Timestamp(_) => 10,
        Value::Timestamptz(_) => 11,
        Value::Bytea(_) => 12,
        Value::Uuid(_) => 13,
        // v0.36: "char" gets its own tag after v0.35's (append-only).
        Value::SingleChar(_) => 14,
        // v0.64: pg_lsn gets its own tag (append-only).
        Value::PgLsn(_) => 15,
        // v0.73: records never index, but the total-order fallback must
        // stay total (append-only tag).
        Value::Record(_) => 16,
        // v0.79: arrays never index either, but stay total (append-only).
        Value::Array(_) => 17,
        // v1.39: bit strings never index either, but stay total
        // (append-only).
        Value::BitString(_) => 18,
        // v1.40: tids never index either, but stay total (append-only).
        Value::Tid(_, _) => 19,
        // v1.83: jsonb (append-only).
        Value::Jsonb(_) => 20,
        Value::Xml(_) => 30, // v2.42
        // v1.85: jsonpath (append-only).
        Value::Jsonpath(_) => 21,
        // v1.86: time/timetz/interval (append-only).
        Value::Time(_) => 22,
        Value::TimeTz(_, _) => 23,
        Value::Interval(_) => 24,
        // v1.88: ranges (append-only).
        Value::Range(_) => 25,
        Value::Multirange(_) => 26,
        // v1.94: text-search types (append-only).
        Value::TsVector(_) => 27,
        Value::TsQuery(_) => 28,
    }
}

/// One composite index key: the indexed column values in index-column
/// order. Ordered lexicographically with [`index_key_cmp`].
#[derive(Clone, Debug)]
pub struct IndexKey(pub Vec<Value>);

impl PartialEq for IndexKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for IndexKey {}

impl PartialOrd for IndexKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IndexKey {
    fn cmp(&self, other: &Self) -> Ordering {
        // Single-column indexes are the overwhelmingly common case (every
        // index in this benchmark's workloads, and most real ones), so
        // skip the Zip/map/find iterator chain — built and driven on
        // every B-tree comparison during both index maintenance and
        // scans — in favor of one direct index_key_cmp call. Composite
        // keys keep the general lexicographic path below unchanged.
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

/// DDL definition of one index. DDL is transactional: the definition
/// carries creator/deleter xids like a table version, and the planner
/// only considers definitions visible to the reading snapshot.
#[derive(Clone, Debug)]
pub struct IndexDef {
    pub name: String,
    pub table: String,
    pub cols: Vec<usize>,
    pub col_names: Vec<String>,
    pub unique: bool,
    /// v0.9: backing index for a PRIMARY KEY / UNIQUE constraint. Not
    /// droppable directly (use ALTER TABLE ... DROP CONSTRAINT); hidden
    /// from information_schema where appropriate.
    pub internal: bool,
    pub created_xmin: u64,
    pub dropped_xmax: u64,
    /// v0.88: per-key-column sort direction, parallel to `cols` /
    /// `col_names` (`CREATE INDEX ... (c DESC)`). The tree is always
    /// built in canonical ascending order (NULLs high); the flags are
    /// catalog fidelity for now — the ORDER BY fast path only trusts
    /// all-ascending indexes, so a wrong direction can never produce
    /// wrong row order (it just falls back to Sort).
    pub desc: Vec<bool>,
    /// v0.88: per-key-column NULL placement, parallel to `cols` /
    /// `col_names` (`... NULLS FIRST`). PG defaults: ASC → NULLS LAST
    /// (false), DESC → NULLS FIRST (true).
    pub nulls_first: Vec<bool>,
    /// v0.88: per-key-column expression source (`Some(src)`) vs plain
    /// column (`None`), parallel to `cols` / `col_names`. Expression
    /// columns carry `cols[i] == usize::MAX` (no single column position).
    pub exprs: Vec<Option<String>>,
    /// v1.99: per-key-column collation name from `COLLATE name`
    /// (PG19 IndexElem.collation), parallel to `cols` / `col_names`;
    /// `None` = the column's default collation. Catalog fidelity:
    /// consulted by ON CONFLICT arbiter inference (an inference
    /// element without COLLATE matches any key collation, and vice
    /// versa per PG19's liberal satisfaction rule).
    pub collates: Vec<Option<String>>,
    /// v1.99: per-key-column operator class, last name component
    /// (PG19 IndexElem.opclass), parallel to `cols` / `col_names`;
    /// `None` = the type's default operator class.
    pub opclasses: Vec<Option<String>>,
    /// v0.88: partial-index predicate source (`WHERE ...`), if any.
    pub predicate: Option<String>,
    /// v0.88: false for expression / partial indexes: accepted by DDL
    /// and stored in the catalog, but the planner cannot exploit them
    /// yet (no expression evaluation or predicate implication), so no
    /// entries are built or maintained and no scan path consults them.
    /// A wrong choice here would cost correctness, not just speed, so
    /// they stay invisible until the planner learns them.
    pub planner_usable: bool,
    /// v2.08: NULLS NOT DISTINCT (PG19 pg_index.indnullsnotdistinct).
    /// Only meaningful for unique indexes: NULL key parts compare
    /// EQUAL for uniqueness instead of never conflicting.
    pub nulls_not_distinct: bool,
    /// v2.29: name of the parent partitioned index this index is a
    /// physical child of (PG19 pg_inherits link between indexes), or
    /// `None` for a standalone index. Children are real Index objects
    /// created by CREATE INDEX / PARTITION OF / ATTACH propagation;
    /// DROP INDEX refuses them directly (2BP01) and dropping the
    /// parent drops the whole family.
    pub parent_index: Option<String>,
    /// v2.29: INCLUDE column names (PG19 CREATE INDEX ... INCLUDE),
    /// parallel to `include_cols`. Catalog/rendering only: included
    /// columns are never keys (uniqueness, ordering and the planner
    /// ignore them). Persisted by name; positions are re-derived.
    pub include_names: Vec<String>,
    /// v2.29: INCLUDE column positions in the indexed table, parallel
    /// to `include_names`.
    pub include_cols: Vec<usize>,
    /// v2.31: WITHOUT OVERLAPS backing index (PG19 GiST exclusion):
    /// unique in the exclusion sense (scalar equality + range &&),
    /// NOT a btree equality index. The tree is never built or
    /// consulted (planner_usable stays false); enforcement is the
    /// scan-based check in exec::indexes. Catalog renders it as
    /// USING gist with indisexclusion/indisunique true.
    pub without_overlaps: bool,
    /// v2.31: a standalone `USING gist` index: catalog-only in
    /// this engine (relam 783, pg_get_indexdef renders gist); no
    /// btree is built or maintained and the planner never uses it.
    pub gist: bool,
    /// v2.44: backing index of an EXCLUDE constraint (PG19
    /// pg_index.indisexclusion): catalog-only like the WO index
    /// (no tree is built; enforcement is the scan-based check in
    /// exec::indexes). `gist` carries the access method (false =
    /// btree, whose relam is 403).
    pub exclusion: bool,
    /// v2.44: per-key-column exclusion operator text (`=`, `&&`,
    /// ...), parallel to `cols` / `col_names`; empty for
    /// non-exclusion indexes. Needed to render
    /// pg_get_constraintdef's `WITH <op>` clauses and to compare
    /// definitions for ALTER INDEX ... ATTACH PARTITION.
    pub excl_ops: Vec<String>,
    /// v2.70 (cluster D2): PG19 pg_index.indisvalid=false leftover:
    /// a CREATE INDEX CONCURRENTLY that fails on a per-row data
    /// error leaves the index behind INVALID (REINDEX rebuilds it;
    /// ALTER INDEX ... ATTACH PARTITION may still link it).
    /// Runtime-only: the checkpoint/WAL serialization does not
    /// carry the flag (recorded in the v2.70 scope holds).
    pub invalid: bool,
}

impl IndexDef {
    /// v0.88: plain single- or multi-column ascending index, the
    /// pre-v0.88 shape. All new fields take their neutral defaults.
    pub fn plain(
        name: String,
        table: String,
        cols: Vec<usize>,
        col_names: Vec<String>,
        unique: bool,
        internal: bool,
        created_xmin: u64,
    ) -> Self {
        let n = cols.len();
        IndexDef {
            name,
            table,
            cols,
            col_names,
            unique,
            internal,
            created_xmin,
            dropped_xmax: 0,
            desc: vec![false; n],
            nulls_first: vec![false; n],
            exprs: vec![None; n],
            collates: vec![None; n],
            opclasses: vec![None; n],
            predicate: None,
            planner_usable: true,
            nulls_not_distinct: false,
            parent_index: None,
            include_names: Vec::new(),
            without_overlaps: false,
            gist: false,
            include_cols: Vec::new(),
            exclusion: false,
            excl_ops: Vec::new(),
            invalid: false,
        }
    }
}

/// One live index: its definition plus the ordered key -> row-version-id
/// map.
#[derive(Clone, Debug)]
pub struct Index {
    pub def: IndexDef,
    pub tree: BTreeMap<IndexKey, Vec<u64>>,
}

impl Index {
    pub fn new(def: IndexDef) -> Self {
        Index {
            def,
            tree: BTreeMap::new(),
        }
    }

    /// Build the key for a row's values under this index's column list.
    pub fn key_for(&self, values: &[Value]) -> IndexKey {
        IndexKey(self.def.cols.iter().map(|&c| values[c].clone()).collect())
    }

    pub fn insert(&mut self, key: IndexKey, row_id: u64) {
        self.tree.entry(key).or_default().push(row_id);
    }

    /// Remove one row-version id from a key's list; drop the key when its
    /// list empties.
    pub fn remove(&mut self, key: &IndexKey, row_id: u64) {
        if let Some(ids) = self.tree.get_mut(key) {
            if let Some(pos) = ids.iter().position(|&id| id == row_id) {
                ids.swap_remove(pos);
            }
            if ids.is_empty() {
                self.tree.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nulls_sort_high() {
        assert_eq!(
            index_key_cmp(&Value::Null, &Value::Int(1)),
            Ordering::Greater
        );
        assert_eq!(index_key_cmp(&Value::Int(1), &Value::Null), Ordering::Less);
        assert_eq!(index_key_cmp(&Value::Null, &Value::Null), Ordering::Equal);
    }

    #[test]
    fn mixed_exact_numerics_compare() {
        let a = Value::Int(5);
        let b = Value::Numeric(Numeric::new(50, 1));
        assert_eq!(index_key_cmp(&a, &b), Ordering::Equal);
        assert_eq!(
            index_key_cmp(&Value::SmallInt(1), &Value::BigInt(2)),
            Ordering::Less
        );
    }

    #[test]
    fn key_ord_is_lexicographic() {
        let a = IndexKey(vec![Value::Int(1), Value::text("z")]);
        let b = IndexKey(vec![Value::Int(2), Value::text("a")]);
        assert!(a < b);
        let c = IndexKey(vec![Value::Int(1), Value::text("a")]);
        assert!(c < a);
    }
}
