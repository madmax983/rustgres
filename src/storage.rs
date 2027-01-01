//! MVCC storage for rustgres (v0.5).
//!
//! Every row version carries `xmin`/`xmax` transaction ids. A version is
//! visible to a snapshot iff its creator committed before the snapshot was
//! taken and no visible deleter has removed it:
//!
//! ```text
//! visible(v, snap, own) =
//!     (v.xmin == own || (v.xmin < snap.next_xid && v.xmin ∉ snap.active))
//!     && (v.xmax == 0 ||
//!         !(v.xmax == own || (v.xmax < snap.next_xid && v.xmax ∉ snap.active)))
//! ```
//!
//! This works because aborted transactions physically undo their writes
//! (see `WriteOp`): any xid below `next_xid` that is not in any active set
//! is therefore committed. Table existence is versioned the same way
//! (`created_xmin`/`dropped_xmax`), so DDL stays transactional without a
//! separate overlay.
//!
//! Xids come from a global atomic counter (`TxnManager::next_xid`, first
//! xid is 1). Row versions additionally carry a globally unique `id`, used
//! by the WAL to name deleted versions and by undo/vacuum to find them.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::fxhash::FxBuildHasher;
use crate::index::{Index, IndexDef, IndexKey};
use crate::sql::{CheckDef, DefaultExpr, FkDef, TableDef, UniqueDef};

/// Column data types supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColType {
    Int,                         // INT4, OID 23
    BigInt,                      // INT8, OID 20 (v0.7)
    SmallInt,                    // INT2, OID 21 (v0.7)
    Float,                       // FLOAT8, OID 701
    Float4,                      // FLOAT4, OID 700 (v0.7)
    Numeric(Option<(u32, i32)>), // NUMERIC, OID 1700 (v0.7); v0.60: optional
    // (precision, scale) typmod, like PG19 `numeric(p,s)`.
    Text, // OID 25
    // v0.35: SQL character types with typmod (PG19 bpchar/varchar).
    // Char(Some(n)) is blank-padded `character(n)`; Char(None) is
    // `character`/`bpchar` with typmod -1 (no padding, no limit).
    // Varchar(Some(n)) is `character varying(n)`; Varchar(None) is
    // unlimited `character varying`.
    Char(Option<i32>),    // OID 1042
    Varchar(Option<i32>), // OID 1043
    // v0.36: PG's one-byte `"char"` type (OID 18), written double-quoted
    // to distinguish it from `character(1)`. A single byte, not a
    // character: multibyte UTF-8 input is rejected by charin.
    SingleChar,  // OID 18 ("char")
    Bool,        // OID 16
    Date,        // OID 1082 (v0.7)
    Timestamp,   // OID 1114 (v0.7)
    Timestamptz, // OID 1184 (v0.7)
    // v1.86: PG's time (OID 1083), timetz (OID 1266), and interval
    // (OID 1186) types — the datetime family the engine lacked.
    Time,     // OID 1083
    TimeTz,   // OID 1266
    Interval, // OID 1186
    Bytea,    // OID 17 (v0.7)
    // v1.39: PG's `bit` fixed-length bit-string type (OID 1560) — the
    // result type of `x'...'`/`b'...'` literals (PG19 `bit_in`). The
    // value's bit length is carried on the value itself (PG stores the
    // typmod on the VarBit datum); `ColType` stays `Copy`.
    Bit,  // OID 1560
    Uuid, // OID 2950 (v0.7)
    // v0.37: PG's regclass type (OID 2205) — an OID that displays as
    // the relation name. Used for pg_class.reltoastrelid::regclass.
    Regclass, // OID 2205
    // v2.14: PG's regproc type (OID 24) — a function OID that
    // displays as the function name. Values are represented by
    // their display text, like regclass.
    Regproc, // OID 24
    // v2.34: PG's regprocedure type (OID 2202) — a function OID
    // that displays as the full signature `name(argtypes)`.
    // Values ride as display text, like regproc.
    Regprocedure, // OID 2202
    // v2.35: PG's `regnamespace` type (OID 4089) — a schema OID.
    // Values ride as Value::Int holding the schema OID (the
    // catalog's schema_oid), like relnamespace itself.
    Regnamespace, // OID 4089
    // v2.15: PG's `oid` type (OID 26) — an unsigned 32-bit object
    // identifier; values carried as Value::Int like Xid.
    Oid, // OID 26
    // v2.15: PG's `inet` type (OID 869) — an IPv4/IPv6 host
    // address with optional prefix; values carried as Value::Text
    // holding the canonical inet_out form (full-length prefix
    // omitted), so equality is exact on canonical text.
    Inet, // OID 869
    // v2.54: PG's `cidr` type (OID 650) — a network address;
    // values carried as Value::Text holding the canonical cidr_out
    // form (host bits zeroed, prefix always shown), mirroring Inet.
    Cidr, // OID 650
    // v0.57: PG's `name` internal identifier type (OID 19,
    // NAMEDATALEN-1 = 63 bytes). Values are stored as text truncated
    // to 63 bytes on input (PG19 namein); comparison is plain byte
    // order on the truncated values, which is exactly PG's
    // strncmp(..., NAMEDATALEN) semantics since names hold no NULs.
    Name, // OID 19
    // v0.64: PG's `pg_lsn` type (OID 3220) — a 64-bit Log Sequence
    // Number displayed as HIGH/LOW in uppercase hex, LOW zero-padded
    // to 8 digits (e.g. `0/016AE7F8`).
    PgLsn, // OID 3220
    // v1.17: PG's `xid` transaction-id type (OID 28) — the type of the
    // `xmin`/`xmax` system columns. Values are carried as `Value::Int`
    // (engine xids fit in i64); display is unsigned decimal like PG's
    // xidout, and `=`/`xidin` equality is plain integer equality like
    // PG's xideq.
    Xid, // OID 28
    // v1.40: PG's `tid` tuple-identifier type (OID 27) — the type of the
    // `ctid` system column. Values are carried as `Value::Tid(block,
    // offset)`; display is PG's tidout `(b,o)`.
    Tid, // OID 27
    // v0.73: PG's `record` pseudo-type (OID 2249) — the type of a
    // whole-row value (`tbl` / `tbl.*` in expression position). The
    // engine does not track per-table rowtype OIDs (a documented gap);
    // 2249 is PG's genuine `record` pseudo-type OID.
    Record, // OID 2249
    // v0.81: named composite type marker (`CREATE TYPE name AS (...)`).
    // The type name is tracked alongside the ColType (in `Expr::CastNamed`,
    // table definitions, etc.) because `ColType` is `Copy` and cannot
    // hold a `String`; the definition is resolved from the type catalog
    // at execution time. Carries PG's `record` OID family semantics.
    Composite,
    // v2.50: named enum type marker (`CREATE TYPE name AS ENUM (...)`).
    // Like `Composite`, the type name travels in a parallel vec
    // (`TableDef::enum_types` / `Table::enum_types`) because `ColType`
    // is `Copy`; the ordered label list lives in the type catalog
    // (`ShellType::enum_labels`). Values are carried as `Value::Text`
    // holding the label; ordering is by label position (enumsortorder),
    // never lexical — the typed paths (comparisons, ORDER BY, min/max)
    // resolve the name and compare positions.
    Enum,
    // v0.73: PG's `json` type (OID 114) — the return type of
    // `row_to_json`. Values are carried as `Value::Text` holding the
    // JSON document text.
    Json, // OID 114
    // v1.83: PG's `jsonb` type (OID 3802). Values are carried as
    // `Value::Jsonb` holding the canonical jsonb text (exactly what
    // PG's `jsonb_out` renders: keys sorted by (length, bytewise) and
    // deduplicated last-wins, numbers as PG numerics).
    Jsonb, // OID 3802
    // v2.42: PG's `xml` type (OID 142). Values are carried as
    // `Value::Xml` holding the stored XML text (PG's xml storage is
    // the text form; well-formedness is validated at input per the
    // xmloption GUC).
    Xml, // OID 142
    // v1.85: PG's `jsonpath` type (OID 4072). Values are carried as
    // `Value::Jsonpath` holding the PG-rendered (jsonpath_out) text;
    // the engine re-parses that text on evaluation (it is valid
    // jsonpath input by construction).
    Jsonpath, // OID 4072
    // v1.88: PG's range types (pg_type.dat): int4range 3904, numrange
    // 3906, tsrange 3908, tstzrange 3910, daterange 3912, int8range 3926.
    // The subtype is a `RangeElem` so `ColType` stays `Copy`; user range
    // types over the non-builtin elems (int2/text/float8) never appear
    // as a bare `ColType` — they ride the named-type channel like
    // composites (OID 2249 fallback via `Composite` in DDL).
    Range(RangeElem),
    // v1.88: PG's multirange types: int4multirange 4451, nummultirange
    // 4532, tsmultirange 4533, tstzmultirange 4534, datemultirange 4535,
    // int8multirange 4536.
    Multirange(RangeElem),
    // v1.94: PG's text-search types (pg_type.dat): tsvector 3614,
    // tsquery 3615.
    TsVector, // OID 3614
    TsQuery,  // OID 3615
    // v2.44: PG's geometric types point (OID 600), box (OID 603),
    // circle (OID 718) — the minimal family the EXCLUDE-constraint
    // suites exercise. Values are carried as `Value::Text` holding
    // the canonical PG output form (`(x,y)`, `(x,y),(x,y)` with the
    // high corner first, `<(x,y),r>`), parsed and canonicalized at
    // input (assignment coercion / casts) in exec::geometry, exactly
    // like Inet's canonical-text discipline.
    Point,   // OID 600
    Polygon, // OID 604 (v2.49)
    BoxGeo,  // OID 603 (named BoxGeo: `Box` is taken by the prelude)
    Circle,  // OID 718
    // v2.58: the rest of PG's geometric family — lseg (OID 601),
    // path (OID 602), line (OID 628) — carried as canonical text
    // exactly like the types above.
    Lseg,    // OID 601
    PathGeo, // OID 602 (named PathGeo: `Path` may clash)
    Line,    // OID 628
    // v0.78: PG's array type — carries the element type. Arrays only
    // flow through expression evaluation (like Record/Json); table
    // columns cannot be arrays (no DDL support). Values are carried as
    // `Value::Text` holding PG's `{...}` array-literal text, which is
    // exactly what array_out produces on the wire. A `Value::Array`
    // variant with element-wise operations (subscript, array_length,
    // unnest) is future work. The element is a dedicated `Copy` enum
    // (not `Box<ColType>`) so `ColType` stays `Copy`; PG flattens
    // multidimensional arrays, so an array's element is never itself
    // an array.
    Array(ArrayElem),
}

/// v1.88: the subtype family of a range / multirange type. Bounds are
/// carried as plain `Value`s of the matching scalar kind, so all range
/// machinery is written once over `Value` comparisons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RangeElem {
    Int4,
    Int8,
    Int2,
    Num,
    Date,
    Ts,
    Tstz,
    Text,
    Float8,
}

impl RangeElem {
    /// Discrete subtypes have a canonical form `[lo, hi)` (PG's
    /// canonical functions step exclusive/inclusive bounds by one).
    pub fn discrete(self) -> bool {
        matches!(
            self,
            RangeElem::Int4 | RangeElem::Int8 | RangeElem::Int2 | RangeElem::Date
        )
    }
    /// The builtin range type name for this elem, when one exists
    /// (int2/text/float8 ranges exist only as user-defined types).
    pub fn range_name(self) -> Option<&'static str> {
        Some(match self {
            RangeElem::Int4 => "int4range",
            RangeElem::Int8 => "int8range",
            RangeElem::Num => "numrange",
            RangeElem::Date => "daterange",
            RangeElem::Ts => "tsrange",
            RangeElem::Tstz => "tstzrange",
            _ => return None,
        })
    }
    pub fn multirange_name(self) -> Option<&'static str> {
        Some(match self {
            RangeElem::Int4 => "int4multirange",
            RangeElem::Int8 => "int8multirange",
            RangeElem::Num => "nummultirange",
            RangeElem::Date => "datemultirange",
            RangeElem::Ts => "tsmultirange",
            RangeElem::Tstz => "tstzmultirange",
            _ => return None,
        })
    }
    /// PG `pg_type.typname` of the subtype, for error messages.
    pub fn elem_typname(self) -> &'static str {
        match self {
            RangeElem::Int4 => "integer",
            RangeElem::Int8 => "bigint",
            RangeElem::Int2 => "smallint",
            RangeElem::Num => "numeric",
            RangeElem::Date => "date",
            RangeElem::Ts => "timestamp without time zone",
            RangeElem::Tstz => "timestamp with time zone",
            RangeElem::Text => "text",
            RangeElem::Float8 => "double precision",
        }
    }
    /// WAL/stable code for the elem (append-only).
    pub fn code(self) -> u8 {
        match self {
            RangeElem::Int4 => 0,
            RangeElem::Int8 => 1,
            RangeElem::Num => 2,
            RangeElem::Date => 3,
            RangeElem::Ts => 4,
            RangeElem::Tstz => 5,
            RangeElem::Int2 => 6,
            RangeElem::Text => 7,
            RangeElem::Float8 => 8,
        }
    }
    pub fn from_code(c: u8) -> Option<RangeElem> {
        Some(match c {
            0 => RangeElem::Int4,
            1 => RangeElem::Int8,
            2 => RangeElem::Num,
            3 => RangeElem::Date,
            4 => RangeElem::Ts,
            5 => RangeElem::Tstz,
            6 => RangeElem::Int2,
            7 => RangeElem::Text,
            8 => RangeElem::Float8,
            _ => return None,
        })
    }
    /// Map a scalar `ColType` to its range elem (for CREATE TYPE AS
    /// RANGE subtype resolution and constructor result typing).
    pub fn of_coltype(ct: &ColType) -> Option<RangeElem> {
        Some(match ct {
            ColType::Int => RangeElem::Int4,
            ColType::BigInt => RangeElem::Int8,
            ColType::SmallInt => RangeElem::Int2,
            ColType::Numeric(..) => RangeElem::Num,
            ColType::Date => RangeElem::Date,
            ColType::Timestamp => RangeElem::Ts,
            ColType::Timestamptz => RangeElem::Tstz,
            ColType::Text | ColType::Char(_) | ColType::Varchar(_) => RangeElem::Text,
            ColType::Float => RangeElem::Float8,
            _ => return None,
        })
    }
}

/// v1.88: one range value (PG's RangeType, deserialized). Bounds are
/// scalar `Value`s of the elem kind; `None` is an infinite bound.
/// Discrete ranges are stored canonicalized to `[lo, hi)`; continuous
/// ranges keep their inclusivity. `empty` ranges have no bounds.
/// `name` is the user-defined type name for non-builtin range types
/// (builtins leave it `None` and report `elem`'s canonical name).
#[derive(Clone, Debug, PartialEq)]
pub struct RangeVal {
    pub elem: RangeElem,
    pub name: Option<String>,
    pub empty: bool,
    pub lo: Option<Value>,
    pub lo_inc: bool,
    pub hi: Option<Value>,
    pub hi_inc: bool,
}

/// v1.88: one multirange value (PG's MultirangeType): a normalized list
/// of non-empty, sorted, non-overlapping, non-adjacent ranges.
#[derive(Clone, Debug, PartialEq)]
pub struct MultiVal {
    pub elem: RangeElem,
    pub name: Option<String>,
    pub ranges: Vec<RangeVal>,
}

/// v1.94: one tsvector value (PG's TSVector, deserialized). Entries are
/// sorted by lexeme byte order (PG's `tsCompareString`); each entry's
/// positions are sorted by position and deduplicated (the highest
/// weight wins a position collision, like PG's `uniquePos`). A position
/// is `(pos, weight)` with `pos` in 1..=16383 (PG's MAXENTRYPOS-1) and
/// `weight` in 0..=3 (0=D, 1=C, 2=B, 3=A). An empty `positions` vec is
/// PG's positionless (stripped) entry.
#[derive(Clone, Debug, PartialEq)]
pub struct TsVectorVal {
    pub entries: Vec<(String, Vec<(u16, u8)>)>,
}

/// v1.94: one tsquery value (PG's TSQuery, deserialized): a query tree.
/// `root: None` is the empty query (PG's `size == 0`), which renders as
/// the empty string and matches nothing. Operand `id`s are assigned in
/// PG's polish (prefix) order — operator, then right subtree, then left
/// subtree — so ts_rank_cd can key per-operand data exactly like PG's
/// QueryRepresentation (which is indexed by QueryItem position).
#[derive(Clone, Debug, PartialEq)]
pub struct TsQueryVal {
    pub root: Option<TsQueryNode>,
}

/// v1.94: a tsquery tree node (PG's QueryItem tree form).
#[derive(Clone, Debug, PartialEq)]
pub enum TsQueryNode {
    /// A lexeme operand: `weight` is PG's bitmask (bit i set = weight
    /// i allowed; 0 = unrestricted), `prefix` is the `:*` flag.
    Val {
        text: String,
        weight: u8,
        prefix: bool,
        id: u32,
    },
    /// A stopword placeholder (PG's QI_VALSTOP). Only exists between
    /// the morph parse and stopword cleanup; a stored query never
    /// contains one (cleanup removes or empties the tree).
    Stop,
    Not(Box<TsQueryNode>),
    And(Box<TsQueryNode>, Box<TsQueryNode>),
    Or(Box<TsQueryNode>, Box<TsQueryNode>),
    /// Phrase operator with distance 0..=16384 (`<->` is distance 1).
    Phrase(Box<TsQueryNode>, Box<TsQueryNode>, u16),
}

impl TsQueryNode {
    /// Total node count (PG's `tsquery->size`, the `numnode` result).
    pub fn numnode(&self) -> i64 {
        match self {
            TsQueryNode::Val { .. } | TsQueryNode::Stop => 1,
            TsQueryNode::Not(c) => 1 + c.numnode(),
            TsQueryNode::And(l, r) | TsQueryNode::Or(l, r) => 1 + l.numnode() + r.numnode(),
            TsQueryNode::Phrase(l, r, _) => 1 + l.numnode() + r.numnode(),
        }
    }

    /// Collect the operands in polish (prefix) order: this node, then
    /// the right subtree, then the left subtree (PG's QueryItem array
    /// order for binary operators).
    pub fn operands_polish(&self, out: &mut Vec<(u32, String, u8, bool)>) {
        match self {
            TsQueryNode::Val {
                text,
                weight,
                prefix,
                id,
            } => out.push((*id, text.clone(), *weight, *prefix)),
            TsQueryNode::Stop => {}
            TsQueryNode::Not(c) => c.operands_polish(out),
            TsQueryNode::And(l, r) | TsQueryNode::Or(l, r) | TsQueryNode::Phrase(l, r, _) => {
                r.operands_polish(out);
                l.operands_polish(out);
            }
        }
    }
}

/// v0.78: the scalar element type of a `ColType::Array`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrayElem {
    Bool,
    Bytea,
    SingleChar,
    Name,
    SmallInt,
    Int,
    Text,
    Char,
    Varchar,
    BigInt,
    Float4,
    Float,
    Date,
    Timestamp,
    Timestamptz,
    Time,
    TimeTz,
    Interval,
    Numeric,
    Uuid,
    Regclass,
    Json,
    Record,
    PgLsn,
    Xid,
    // v1.39: `bit` arrays (`_bit`, OID 1561).
    Bit,
    // v1.40: `tid` arrays (`_tid`, OID 1010).
    Tid,
    // v1.94: `tsvector` arrays (`_tsvector`, OID 3616).
    TsVector,
    // v1.94: `tsquery` arrays (`_tsquery`, OID 3645).
    TsQuery,
    // v2.42: `xml` arrays (`_xml`, OID 143) — xpath() returns these.
    Xml,
}

impl ArrayElem {
    /// Build from a scalar `ColType`. A nested array flattens to its
    /// element (PG semantics: `integer[][]` is still `_int4`).
    pub fn of(ct: &ColType) -> Self {
        match ct {
            ColType::Array(e) => *e,
            ColType::Bool => ArrayElem::Bool,
            ColType::Bytea => ArrayElem::Bytea,
            ColType::Bit => ArrayElem::Bit,
            ColType::SingleChar => ArrayElem::SingleChar,
            ColType::Name => ArrayElem::Name,
            ColType::SmallInt => ArrayElem::SmallInt,
            ColType::Int => ArrayElem::Int,
            ColType::Text => ArrayElem::Text,
            ColType::Char(_) => ArrayElem::Char,
            ColType::Varchar(_) => ArrayElem::Varchar,
            ColType::BigInt => ArrayElem::BigInt,
            ColType::Float4 => ArrayElem::Float4,
            ColType::Float => ArrayElem::Float,
            ColType::Date => ArrayElem::Date,
            ColType::Timestamp => ArrayElem::Timestamp,
            ColType::Timestamptz => ArrayElem::Timestamptz,
            ColType::Time => ArrayElem::Time,
            ColType::TimeTz => ArrayElem::TimeTz,
            ColType::Interval => ArrayElem::Interval,
            ColType::Numeric(..) => ArrayElem::Numeric,
            ColType::Uuid => ArrayElem::Uuid,
            ColType::Regclass => ArrayElem::Regclass,
            // v2.14: regproc[] is not representable yet; degrade.
            ColType::Regproc => ArrayElem::Record,
            // v2.34: regprocedure[] degrades the same way.
            ColType::Regprocedure => ArrayElem::Record,
            ColType::Regnamespace => ArrayElem::Int,
            ColType::Oid => ArrayElem::Int,
            ColType::Inet => ArrayElem::Text,
            ColType::Cidr => ArrayElem::Text,
            // v2.44: geometric arrays degrade to the text element kind.
            ColType::Point
            | ColType::BoxGeo
            | ColType::Circle
            | ColType::Polygon
            | ColType::Lseg
            | ColType::PathGeo
            | ColType::Line => ArrayElem::Text,
            ColType::Json => ArrayElem::Json,
            // v1.83: jsonb[] (PG _jsonb, OID 3807) is not supported;
            // array-of-jsonb degrades to the json element kind.
            ColType::Jsonb => ArrayElem::Json,
            // v2.42: xml[] is a real element kind (xpath() result).
            ColType::Xml => ArrayElem::Xml,
            // v1.85: jsonpath[] (PG _jsonpath, OID 4073) is not
            // supported either; same degradation as jsonb.
            ColType::Jsonpath => ArrayElem::Json,
            ColType::Record => ArrayElem::Record,
            // v1.88: range/multirange arrays are not supported; degrade
            // like jsonb (element kind is not representable in ArrayElem).
            ColType::Range(_) | ColType::Multirange(_) => ArrayElem::Record,
            // v1.94: tsvector[]/tsquery[] (PG _tsvector 3616, _tsquery
            // 3645) are real element kinds (tsvector_to_array et al.
            // aside, plain arrays of the types are representable).
            ColType::TsVector => ArrayElem::TsVector,
            ColType::TsQuery => ArrayElem::TsQuery,
            // v0.81: named composites are not arrayable yet.
            ColType::Composite => ArrayElem::Record,
            // v2.50: enum arrays ride as text elements (labels are
            // text); the enum type name travels in the parallel
            // enum_types vec, not the element kind.
            ColType::Enum => ArrayElem::Text,
            ColType::PgLsn => ArrayElem::PgLsn,
            ColType::Xid => ArrayElem::Xid,
            ColType::Tid => ArrayElem::Tid, // v1.40
        }
    }

    /// PG's `_<elem>` array OID (pg_type.dat).
    pub fn array_oid(self) -> u32 {
        match self {
            ArrayElem::Bool => 1000,
            ArrayElem::Bytea => 1001,
            ArrayElem::SingleChar => 1002,
            ArrayElem::Name => 1003,
            ArrayElem::SmallInt => 1005,
            ArrayElem::Int => 1007,
            ArrayElem::Text => 1009,
            ArrayElem::Char => 1014,
            ArrayElem::Varchar => 1015,
            ArrayElem::BigInt => 1016,
            ArrayElem::Float4 => 1021,
            ArrayElem::Float => 1022,
            ArrayElem::Date => 1182,
            ArrayElem::Timestamp => 1115,
            ArrayElem::Timestamptz => 1185,
            ArrayElem::Time => 1183,
            ArrayElem::TimeTz => 1270,
            ArrayElem::Interval => 1187,
            ArrayElem::Numeric => 1231,
            ArrayElem::Uuid => 2951,
            ArrayElem::Regclass => 2206,
            ArrayElem::Json => 199,
            ArrayElem::Record => 2287,
            ArrayElem::PgLsn => 3221,
            ArrayElem::Xid => 1011,
            ArrayElem::Tid => 1010,      // v1.40: PG's `_tid` (pg_type.dat)
            ArrayElem::TsVector => 3616, // v1.94: PG's `_tsvector`
            ArrayElem::TsQuery => 3645,  // v1.94: PG's `_tsquery`
            ArrayElem::Xml => 143,       // v2.42: PG's `_xml`
            // v1.39: PG's `_bit` array OID (pg_type.dat).
            ArrayElem::Bit => 1561,
        }
    }

    /// The element's typmod-free SQL name, e.g. `integer`.
    pub fn sql_name(self) -> &'static str {
        match self {
            ArrayElem::Bool => "boolean",
            ArrayElem::Bytea => "bytea",
            ArrayElem::SingleChar => "\"char\"",
            ArrayElem::Name => "name",
            ArrayElem::SmallInt => "smallint",
            ArrayElem::Int => "integer",
            ArrayElem::Text => "text",
            ArrayElem::Char => "character",
            ArrayElem::Varchar => "character varying",
            ArrayElem::BigInt => "bigint",
            ArrayElem::Float4 => "real",
            ArrayElem::Float => "double precision",
            ArrayElem::Date => "date",
            ArrayElem::Timestamp => "timestamp without time zone",
            ArrayElem::Timestamptz => "timestamp with time zone",
            ArrayElem::Time => "time without time zone",
            ArrayElem::TimeTz => "time with time zone",
            ArrayElem::Interval => "interval",
            ArrayElem::Numeric => "numeric",
            ArrayElem::Uuid => "uuid",
            ArrayElem::Regclass => "regclass",
            ArrayElem::Json => "json",
            ArrayElem::Record => "record",
            ArrayElem::PgLsn => "pg_lsn",
            ArrayElem::Xid => "xid",
            ArrayElem::Bit => "bit",
            ArrayElem::Tid => "tid",           // v1.40
            ArrayElem::TsVector => "tsvector", // v1.94
            ArrayElem::TsQuery => "tsquery",   // v1.94
            ArrayElem::Xml => "xml",           // v2.42
        }
    }

    /// The element's `pg_type.typname`, e.g. `int4`.
    pub fn pg_typname(self) -> &'static str {
        match self {
            ArrayElem::Bool => "bool",
            ArrayElem::Bytea => "bytea",
            ArrayElem::SingleChar => "char",
            ArrayElem::Name => "name",
            ArrayElem::SmallInt => "int2",
            ArrayElem::Int => "int4",
            ArrayElem::Text => "text",
            ArrayElem::Char => "bpchar",
            ArrayElem::Varchar => "varchar",
            ArrayElem::BigInt => "int8",
            ArrayElem::Float4 => "float4",
            ArrayElem::Float => "float8",
            ArrayElem::Date => "date",
            ArrayElem::Timestamp => "timestamp",
            ArrayElem::Timestamptz => "timestamptz",
            ArrayElem::Time => "time",
            ArrayElem::TimeTz => "timetz",
            ArrayElem::Interval => "interval",
            ArrayElem::Numeric => "numeric",
            ArrayElem::Uuid => "uuid",
            ArrayElem::Regclass => "regclass",
            ArrayElem::Json => "json",
            ArrayElem::Record => "record",
            ArrayElem::PgLsn => "pg_lsn",
            ArrayElem::Xid => "xid",
            ArrayElem::Bit => "bit",
            ArrayElem::Tid => "tid",           // v1.40
            ArrayElem::TsVector => "tsvector", // v1.94
            ArrayElem::TsQuery => "tsquery",   // v1.94
            ArrayElem::Xml => "xml",           // v2.42
        }
    }
}

/// v1.39: a fixed-length bit string — the value of PG19's `bit` type
/// (OID 1560), produced by `x'...'`/`b'...'` literals via `bit_in`
/// semantics. Mirrors PG's `VarBit` layout: `bitlen` significant bits
/// stored big-endian in `bytes` (MSB first), with the unused low bits
/// of the last byte zeroed (`bytes.len() == (bitlen + 7) / 8`, except
/// `bitlen == 0` which stores no bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitString {
    pub bitlen: u32,
    pub bytes: Vec<u8>,
}

impl BitString {
    /// PG19 `bit_in` (varbit.c): `marker` is the normalized literal
    /// prefix (`'b'` or `'x'`, case-insensitive at the scanner). Binary
    /// digits must each be `0`/`1` (22P02 "not a valid binary digit");
    /// hex digits must each be valid hex (22P02 "not a valid hexadecimal
    /// digit"). A hex literal's bit length is 4x its digit count. The
    /// error is always SQLSTATE 22P02; only the message is returned.
    pub fn parse(marker: char, digits: &str) -> Result<BitString, String> {
        let mut bits: Vec<u8> = Vec::new();
        match marker {
            'b' | 'B' => {
                for ch in digits.chars() {
                    match ch {
                        '0' => bits.push(0),
                        '1' => bits.push(1),
                        // PG reports the offending character, e.g.
                        // `"2" is not a valid binary digit`.
                        _ => return Err(format!("\"{ch}\" is not a valid binary digit")),
                    }
                }
            }
            'x' | 'X' => {
                for ch in digits.chars() {
                    match ch.to_digit(16) {
                        Some(d) => {
                            bits.push((d >> 3) as u8 & 1);
                            bits.push((d >> 2) as u8 & 1);
                            bits.push((d >> 1) as u8 & 1);
                            bits.push(d as u8 & 1);
                        }
                        // PG: `"g" is not a valid hexadecimal digit`.
                        None => return Err(format!("\"{ch}\" is not a valid hexadecimal digit")),
                    }
                }
            }
            _ => return Err(format!("invalid bit-string prefix '{marker}'")),
        }
        let bitlen = bits.len() as u32;
        let mut bytes = vec![0u8; (bits.len() + 7) / 8];
        for (i, b) in bits.iter().enumerate() {
            if *b == 1 {
                bytes[i / 8] |= 1 << (7 - (i % 8));
            }
        }
        Ok(BitString { bitlen, bytes })
    }

    /// v1.39: PG19 `bit_in` on a raw input string (parameter values,
    /// casts from text). A leading `b`/`B`/`x`/`X` selects the digit
    /// base; otherwise the whole string is binary digits (varbit.c:
    /// "This allows things like cast('1001' as bit) to work
    /// transparently").
    pub fn parse_input(s: &str) -> Result<BitString, String> {
        let (marker, digits) = match s.chars().next() {
            Some('b') | Some('B') | Some('x') | Some('X') => (s.chars().next().unwrap(), &s[1..]),
            _ => ('b', s),
        };
        BitString::parse(marker, digits)
    }

    /// PG19 `bit_out`: the bit characters, MSB first.
    pub fn to_bit_chars(&self) -> String {
        let mut s = String::with_capacity(self.bitlen as usize);
        for i in 0..self.bitlen as usize {
            s.push(if self.bytes[i / 8] & (1 << (7 - (i % 8))) != 0 {
                '1'
            } else {
                '0'
            });
        }
        s
    }
}

impl ColType {
    /// PostgreSQL type OID used in RowDescription.
    pub fn oid(&self) -> i32 {
        match self {
            ColType::Int => 23,            // INT4
            ColType::BigInt => 20,         // INT8
            ColType::SmallInt => 21,       // INT2
            ColType::Text => 25,           // TEXT
            ColType::Char(_) => 1042,      // BPCHAR (v0.35)
            ColType::Varchar(_) => 1043,   // VARCHAR (v0.35)
            ColType::SingleChar => 18,     // "char" (v0.36)
            ColType::PgLsn => 3220,        // PG_LSN (v0.64)
            ColType::Xid => 28,            // XID (v1.17)
            ColType::Tid => 27,            // TID (v1.40)
            ColType::Bool => 16,           // BOOL
            ColType::Float => 701,         // FLOAT8
            ColType::Float4 => 700,        // FLOAT4
            ColType::Numeric(..) => 1700,  // NUMERIC
            ColType::Date => 1082,         // DATE
            ColType::Timestamp => 1114,    // TIMESTAMP
            ColType::Timestamptz => 1184,  // TIMESTAMPTZ
            ColType::Time => 1083,         // TIME (v1.86)
            ColType::TimeTz => 1266,       // TIMETZ (v1.86)
            ColType::Interval => 1186,     // INTERVAL (v1.86)
            ColType::Bytea => 17,          // BYTEA
            ColType::Bit => 1560,          // BIT (v1.39)
            ColType::Uuid => 2950,         // UUID
            ColType::Regclass => 2205,     // REGCLASS (v0.37)
            ColType::Regproc => 24,        // REGPROC (v2.14)
            ColType::Regprocedure => 2202, // REGPROCEDURE (v2.34)
            ColType::Regnamespace => 4089, // REGNAMESPACE (v2.35)
            ColType::Oid => 26,            // OID (v2.15)
            ColType::Inet => 869,          // INET (v2.15)
            ColType::Cidr => 650,          // CIDR (v2.54)
            ColType::Name => 19,           // NAME (v0.57)
            ColType::Record => 2249,       // RECORD (v0.73)
            // v0.81: named composite; PG uses the rowtype OID, we use record's.
            ColType::Composite => 2249,
            // v2.50: named enum; PG uses the type's own OID (the named
            // channel resolves it), we use record's as the fallback.
            ColType::Enum => 2249,
            ColType::Json => 114,      // JSON (v0.73)
            ColType::Jsonb => 3802,    // JSONB (v1.83)
            ColType::Xml => 142,       // XML (v2.42)
            ColType::Point => 600,     // POINT (v2.44)
            ColType::Polygon => 604,   // POLYGON (v2.49)
            ColType::BoxGeo => 603,    // BOX (v2.44)
            ColType::Circle => 718,    // CIRCLE (v2.44)
            ColType::Lseg => 601,      // LSEG (v2.58)
            ColType::PathGeo => 602,   // PATH (v2.58)
            ColType::Line => 628,      // LINE (v2.58)
            ColType::Jsonpath => 4072, // JSONPATH (v1.85)
            // v1.88: range / multirange OIDs (pg_type.dat). Non-builtin
            // elems have no builtin type; 2249 (record) is the fallback,
            // matching how user types surface (they normally ride the
            // named-type channel and never reach this as a bare type).
            ColType::Range(e) => match e {
                RangeElem::Int4 => 3904,
                RangeElem::Num => 3906,
                RangeElem::Ts => 3908,
                RangeElem::Tstz => 3910,
                RangeElem::Date => 3912,
                RangeElem::Int8 => 3926,
                _ => 2249,
            },
            ColType::Multirange(e) => match e {
                RangeElem::Int4 => 4451,
                RangeElem::Num => 4532,
                RangeElem::Ts => 4533,
                RangeElem::Tstz => 4534,
                RangeElem::Date => 4535,
                RangeElem::Int8 => 4536,
                _ => 2249,
            },
            ColType::TsVector => 3614, // TSVECTOR (v1.94)
            ColType::TsQuery => 3615,  // TSQUERY (v1.94)
            // v0.78: PG's _<elem> array OIDs (pg_type.dat).
            ColType::Array(e) => e.array_oid() as i32,
        }
    }

    pub fn sql_name(&self) -> String {
        // v0.78: arrays render like PG's format_type (`integer[]`), so
        // this returns an owned String now.
        if let ColType::Array(elem) = self {
            return format!("{}[]", elem.sql_name());
        }
        match self {
            ColType::Int => "integer",
            ColType::BigInt => "bigint",
            ColType::SmallInt => "smallint",
            ColType::Float => "double precision",
            ColType::Float4 => "real",
            ColType::Numeric(..) => "numeric",
            ColType::Text => "text",
            // v0.35: PG's format_type() shows the typmod; the harness and
            // wire column names only need the base name.
            ColType::Char(_) => "character",
            ColType::Varchar(_) => "character varying",
            // v0.36: PG's typname for OID 18 is `"char"` (with quotes).
            ColType::SingleChar => "\"char\"",
            ColType::Bool => "boolean",
            ColType::Date => "date",
            ColType::Timestamp => "timestamp without time zone",
            ColType::Timestamptz => "timestamp with time zone",
            ColType::Time => "time without time zone", // v1.86
            ColType::TimeTz => "time with time zone",  // v1.86
            ColType::Interval => "interval",           // v1.86
            ColType::Bytea => "bytea",
            ColType::Bit => "bit", // v1.39
            ColType::Uuid => "uuid",
            ColType::PgLsn => "pg_lsn", // v0.64
            ColType::Xid => "xid",      // v1.17
            ColType::Tid => "tid",      // v1.40
            ColType::Regclass => "regclass",
            ColType::Regproc => "regproc",
            ColType::Regprocedure => "regprocedure", // v2.34
            ColType::Regnamespace => "regnamespace", // v2.35
            ColType::Oid => "oid",                   // v2.15
            ColType::Inet => "inet",                 // v2.15
            ColType::Cidr => "cidr",                 // v2.54
            ColType::Name => "name",
            ColType::Record => "record", // v0.73
            // v0.81: resolved to the actual name at execution time.
            ColType::Composite => "record",
            // v2.50: resolved to the actual name at execution time.
            ColType::Enum => "record",
            ColType::Json => "json",         // v0.73
            ColType::Jsonb => "jsonb",       // v1.83
            ColType::Xml => "xml",           // v2.42
            ColType::Point => "point",       // v2.44
            ColType::Polygon => "polygon",   // v2.49
            ColType::BoxGeo => "box",        // v2.44
            ColType::Circle => "circle",     // v2.44
            ColType::Lseg => "lseg",         // v2.58
            ColType::PathGeo => "path",      // v2.58
            ColType::Line => "line",         // v2.58
            ColType::Jsonpath => "jsonpath", // v1.85
            // v1.88: range names double as SQL name and typname for the
            // builtin elems; user elems fall back to the elem-derived
            // spelling (values carry the real name when it matters).
            ColType::Range(e) => {
                return e
                    .range_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}range", e.elem_typname()));
            }
            ColType::Multirange(e) => {
                return e
                    .multirange_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}multirange", e.elem_typname()));
            }
            ColType::TsVector => "tsvector", // v1.94
            ColType::TsQuery => "tsquery",   // v1.94
            ColType::Array(_) => unreachable!("arrays return early above"),
        }
        .to_string()
    }

    /// PostgreSQL `pg_type.typname` (v0.14): used as the default column
    /// name for a bare `SELECT expr::type` cast, like Postgres.
    /// v0.78: returns an owned String; arrays are PG's `_<elem>` names.
    pub fn pg_typname(&self) -> String {
        if let ColType::Array(elem) = self {
            return format!("_{}", elem.pg_typname());
        }
        match self {
            ColType::Int => "int4",
            ColType::BigInt => "int8",
            ColType::SmallInt => "int2",
            ColType::Float => "float8",
            ColType::Float4 => "float4",
            ColType::Numeric(..) => "numeric",
            ColType::Text => "text",
            // v0.35: PG names `CAST(x AS char(n))` output columns `bpchar`
            // and `CAST(x AS varchar(n))` ones `varchar`.
            ColType::Char(_) => "bpchar",
            ColType::Varchar(_) => "varchar",
            // v0.36: PG labels `SELECT 'a'::"char"` columns bare `char`
            // (char.out), even though the catalog typname is `"char"`.
            ColType::SingleChar => "char",
            ColType::Bool => "bool",
            ColType::Date => "date",
            ColType::Timestamp => "timestamp",
            ColType::Timestamptz => "timestamptz",
            ColType::Time => "time",         // v1.86
            ColType::TimeTz => "timetz",     // v1.86
            ColType::Interval => "interval", // v1.86
            ColType::Bytea => "bytea",
            ColType::Bit => "bit", // v1.39
            ColType::Uuid => "uuid",
            ColType::PgLsn => "pg_lsn", // v0.64
            ColType::Xid => "xid",      // v1.17
            ColType::Tid => "tid",      // v1.40
            ColType::Regclass => "regclass",
            ColType::Regproc => "regproc",
            ColType::Regprocedure => "regprocedure", // v2.34
            ColType::Regnamespace => "regnamespace", // v2.35
            ColType::Oid => "oid",                   // v2.15
            ColType::Inet => "inet",                 // v2.15
            ColType::Cidr => "cidr",                 // v2.54
            ColType::Name => "name",
            ColType::Record => "record", // v0.73
            // v0.81: resolved to the actual name at execution time.
            ColType::Composite => "record",
            // v2.50: resolved to the actual name at execution time.
            ColType::Enum => "record",
            ColType::Json => "json",         // v0.73
            ColType::Jsonb => "jsonb",       // v1.83
            ColType::Xml => "xml",           // v2.42
            ColType::Point => "point",       // v2.44
            ColType::BoxGeo => "box",        // v2.44
            ColType::Circle => "circle",     // v2.44
            ColType::Polygon => "polygon",   // v2.49
            ColType::Lseg => "lseg",         // v2.58
            ColType::PathGeo => "path",      // v2.58
            ColType::Line => "line",         // v2.58
            ColType::Jsonpath => "jsonpath", // v1.85
            ColType::Range(e) => {
                return e
                    .range_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}range", e.elem_typname()));
            }
            ColType::Multirange(e) => {
                return e
                    .multirange_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}multirange", e.elem_typname()));
            }
            ColType::TsVector => "tsvector", // v1.94
            ColType::TsQuery => "tsquery",   // v1.94
            ColType::Array(_) => unreachable!("arrays return early above"),
        }
        .to_string()
    }

    /// v0.35: human-readable type with typmod, e.g. `character(4)` or
    /// `character varying`; used in error messages and display contexts.
    pub fn typmod_display(&self) -> String {
        match self {
            ColType::Char(Some(n)) => format!("character({})", n),
            ColType::Char(None) => "character".to_string(),
            ColType::Varchar(Some(n)) => format!("character varying({})", n),
            ColType::Varchar(None) => "character varying".to_string(),
            // v0.60: PG19's format_type shows the numeric typmod too.
            ColType::Numeric(Some((p, s))) => format!("numeric({},{})", p, s),
            ColType::Numeric(None) => "numeric".to_string(),
            other => other.sql_name(),
        }
    }

    /// v0.37: whether this type is TOAST-able (PG's `typlen == -1`,
    /// varlena types). Only these columns get non-PLAIN storage and a
    /// toast table.
    pub fn is_toastable(&self) -> bool {
        matches!(
            self,
            ColType::Text
                | ColType::Char(_)
                | ColType::Varchar(_)
                | ColType::Bytea
                | ColType::Numeric(..)
        )
    }

    /// v0.37: the type's default TOAST storage strategy (PG's
    /// `pg_type.typstorage`): `x` (extended) for most varlena types,
    /// `m` (main) for numeric, `p` (plain) for the rest.
    pub fn default_toast_storage(&self) -> u8 {
        if !self.is_toastable() {
            return toast_storage::PLAIN;
        }
        match self {
            ColType::Numeric(..) => toast_storage::MAIN,
            _ => toast_storage::EXTENDED,
        }
    }
}

/// v0.37: TOAST storage strategies — PG's `pg_attribute.attstorage`
/// single-character codes (`p`/`e`/`x`/`m`).
pub mod toast_storage {
    /// PLAIN: no compression, no out-of-line storage.
    pub const PLAIN: u8 = b'p';
    /// EXTERNAL: out-of-line storage, no compression.
    pub const EXTERNAL: u8 = b'e';
    /// EXTENDED: compression first, then out-of-line storage (default
    /// for most toastable types).
    pub const EXTENDED: u8 = b'x';
    /// MAIN: compression, out-of-line only as a last resort.
    pub const MAIN: u8 = b'm';

    /// Parse a `SET STORAGE` mode name (case-insensitive), like PG's
    /// `GetAttributeStorage`. Returns the `default` storage for
    /// `"default"`, or `None` for an invalid name (caller reports 22023).
    pub fn parse(name: &str, default: u8) -> Option<u8> {
        match name.to_ascii_lowercase().as_str() {
            "plain" => Some(PLAIN),
            "external" => Some(EXTERNAL),
            "extended" => Some(EXTENDED),
            "main" => Some(MAIN),
            "default" => Some(default),
            _ => None,
        }
    }
}

/// v0.37: per-value TOAST state for one toasted/compressed cell,
/// keyed by value id in `Table::toast_info`.
#[derive(Clone, Debug, Default)]
pub struct ToastInfo {
    /// The stored form is compressed.
    pub compressed: bool,
    /// v0.41: which compressor produced the stored bytes (PG19's
    /// `attcompression` method code). Meaningful only when
    /// `compressed` is true.
    pub method: ToastCompression,
}

/// v0.41: TOAST compression methods (PG19 `ToastCompressionId` /
/// `attcompression` codes in `toast_compression.h`). The `u8` code is
/// the on-wire/varlena method character: `b'p'` for PGLZ, `b'l'` for
/// LZ4. This is also which compressor TOAST uses for a column without
/// an explicit `COMPRESSION` method: PG19's `default_toast_compression`
/// defaults to `pglz` even in LZ4-enabled builds (`lz4` is opt-in per
/// column or via SET); we match that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastCompression {
    #[default]
    Pglz,
    Lz4,
}

impl ToastCompression {
    /// Method character, as PG stores it in `attcompression` and the
    /// compressed-varlena header.
    pub fn code(self) -> u8 {
        match self {
            ToastCompression::Pglz => b'p',
            ToastCompression::Lz4 => b'l',
        }
    }

    /// Method name, as `pg_column_compression()` reports it.
    pub fn name(self) -> &'static str {
        match self {
            ToastCompression::Pglz => "pglz",
            ToastCompression::Lz4 => "lz4",
        }
    }

    /// Parse a method name (case-insensitive), like PG's
    /// `CompressionNameToMethod`; `None` for unknown names.
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "pglz" => Some(ToastCompression::Pglz),
            "lz4" => Some(ToastCompression::Lz4),
            _ => None,
        }
    }

    /// Decode a stored method code; `None` for unknown codes.
    pub fn from_code(b: u8) -> Option<Self> {
        match b {
            b'p' => Some(ToastCompression::Pglz),
            b'l' => Some(ToastCompression::Lz4),
            _ => None,
        }
    }
}

/// v0.37: TOAST constants adapted from PG19 `access/heaptoast.h`.
/// PG's are page-derived (`MaximumBytesPerTuple(4)` with 8 KiB pages =
/// 2037); rustgres has no pages, so the numeric defaults are used
/// directly and documented here.
pub mod toast_consts {
    /// Row width (bytes of toastable data) above which the toaster runs.
    pub const TOAST_TUPLE_THRESHOLD: u32 = 2037;
    /// Default `toast_tuple_target`: row width the toaster aims for.
    pub const TOAST_TUPLE_TARGET: u32 = 2037;
    /// Minimum allowed `toast_tuple_target` (PG's reloption bound).
    pub const TOAST_TUPLE_TARGET_MIN: u32 = 128;
    /// Last-resort target for MAIN columns (PG's `TOAST_TUPLE_TARGET_MAIN`
    /// = `MaximumBytesPerTuple(1)` with 8 KiB pages = 8160).
    pub const TOAST_TUPLE_TARGET_MAIN: u32 = 8160;
    /// Maximum bytes per toast-table chunk (`TOAST_MAX_CHUNK_SIZE`,
    /// ~2 KiB so four chunk rows fit a page).
    pub const TOAST_MAX_CHUNK_SIZE: usize = 2001;
    /// First user-table OID, matching PG's `FirstNormalObjectId`.
    pub const FIRST_USER_OID: u32 = 16384;
}

/// Fixed-precision decimal (v0.7): value = `unscaled * 10^-scale`.
///
/// Always kept normalized (no trailing decimal zeros unless the value is
/// zero, which is `0/10^0`), so derived `PartialEq`/`Eq` compare
/// numerically. The `i128` mantissa holds ~38 significant digits;
/// operations that would exceed it fail with 22003 rather than silently
/// rounding — a deliberate v0.7 deviation from Postgres' arbitrary
/// precision (documented in the README).
///
/// v0.18: adds PostgreSQL's non-finite numerics. `special` distinguishes
/// `NaN`, `+Infinity`, `-Infinity` from finite values; the `unscaled` /
/// `scale` fields are always zero for non-finite values so derived
/// equality stays canonical.
///
/// v0.22: `scale` is signed. A negative scale means the value is an
/// integer multiple of a power of ten (`unscaled * 10^-scale`), which
/// lets huge magnitudes like `1.2345678901234e200` (from float8
/// conversion or `1e200`-style literals) be represented without
/// overflowing the i128 mantissa. Normalization still only strips
/// trailing zeros while `scale > 0`, so `new(1000, 0)` keeps scale 0
/// and prints as `1000`, never `1e+3`.
///
/// v0.61: equality is by *value* only — `dscale` is deliberately
/// ignored so `1.50 = 1.5` still holds. (`unscaled`/`scale` are kept
/// canonical by normalization, so field comparison is exact.)
///
/// v0.63: arbitrary-precision mantissa for values whose unscaled
/// magnitude exceeds 38 digits (i128 range), completing v0.62's
/// transcendental cluster (huge `exp`/`power`/`log` results, giant
/// literals, big `div`). When `big` is `Some(mag)`, `unscaled` holds
/// only the sign (-1, 0, 1 — never 0 with a nonzero magnitude) and
/// `mag` is the exact positive unscaled magnitude with no leading
/// zero limbs. All sign/zero tests on `unscaled` keep working
/// unchanged; magnitude reads must go through [`Numeric::mag`].
/// Invariants: `big = Some` implies `unscaled ∈ {-1, 1}`,
/// `mag > 0`, and no trailing zero limbs while `scale > 0`
/// (same normalization as `new`). Zero is always the plain
/// `unscaled = 0, big = None` form.
#[derive(Clone, Debug)]
pub struct Numeric {
    pub unscaled: i128,
    pub scale: i32,
    /// v0.61: PG19 `NUMERIC_DSCALE` — the display/declared scale, kept
    /// separate from `scale` (the stored minimal scale). PG retains the
    /// literal's declared fractional digits (`select 21.00` -> dscale 2)
    /// and pads output (`to_text`) with trailing zeros to `dscale`.
    /// Arithmetic propagates it per PG19's rules (add/sub: max;
    /// mul: sum; div/power: rscale; round: target scale). Always >= 0.
    pub dscale: i32,
    pub special: NumericSpecial,
    pub big: Option<Box<BigUint>>,
}

impl PartialEq for Numeric {
    fn eq(&self, other: &Self) -> bool {
        if self.special != other.special || self.scale != other.scale {
            return false;
        }
        match (&self.big, &other.big) {
            (None, None) => self.unscaled == other.unscaled,
            // Big values are normalized, so `unscaled` holds the sign
            // and `mag` the exact magnitude: field comparison is exact.
            _ => self.unscaled == other.unscaled && self.mag() == other.mag(),
        }
    }
}
impl Eq for Numeric {}

/// v0.61: failure mode of [`Numeric::power_int`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerError {
    /// PG19 SQLSTATE 22003 "value overflows numeric format".
    Overflow,
}

/// Non-finite numeric kinds (v0.18), mirroring PostgreSQL's
/// `NUMERIC_NAN` / `NUMERIC_PINF` / `NUMERIC_NINF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumericSpecial {
    Finite,
    NaN,
    PosInf,
    NegInf,
}

/// Outcome of [`Numeric::apply_typmod`]: PG19 raises
/// `ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE` (22003, "numeric field
/// overflow") in both cases, with a DETAIL naming the typmod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypmodError {
    /// +/-Infinity cannot be stored in a typmod-constrained column
    /// (PG19: "cannot hold an infinite value").
    Infinite,
    /// The value rounded to `scale` needs more than
    /// `precision - scale` digits left of the decimal point
    /// (PG19: "must round to an absolute value less than ...").
    Overflow,
}

impl Numeric {
    /// Build and normalize.
    pub fn new(unscaled: i128, scale: i32) -> Self {
        let mut n = Numeric {
            unscaled,
            scale,
            // v0.61: the display scale is the declared (pre-normalization)
            // scale — PG's dscale survives trailing-zero stripping, so
            // `new(150, 2)` ("1.50") keeps dscale 2 while storing (15, 1).
            dscale: scale.max(0),
            special: NumericSpecial::Finite,
            big: None,
        };
        n.normalize();
        n
    }

    /// v0.61: like [`Numeric::new`], but the display scale is set
    /// explicitly (PG19 operators that fix the result's display scale,
    /// e.g. `round(x, s)` -> dscale `s`, `x / y` -> rscale).
    pub fn with_dscale(mut self, dscale: i32) -> Self {
        self.dscale = dscale.max(0);
        self
    }

    /// NaN (v0.18).
    pub fn nan() -> Self {
        Numeric {
            unscaled: 0,
            scale: 0,
            dscale: 0,
            special: NumericSpecial::NaN,
            big: None,
        }
    }

    /// +Infinity (v0.18).
    pub fn infinity() -> Self {
        Numeric {
            unscaled: 0,
            scale: 0,
            dscale: 0,
            special: NumericSpecial::PosInf,
            big: None,
        }
    }

    /// -Infinity (v0.18).
    pub fn neg_infinity() -> Self {
        Numeric {
            unscaled: 0,
            scale: 0,
            dscale: 0,
            special: NumericSpecial::NegInf,
            big: None,
        }
    }

    /// True for NaN / +/-Infinity (v0.18).
    #[allow(dead_code)]
    pub fn is_special(&self) -> bool {
        self.special != NumericSpecial::Finite
    }

    /// True for NaN (v0.18).
    pub fn is_nan(&self) -> bool {
        self.special == NumericSpecial::NaN
    }

    /// Sign of the value: -1, 0, +1; NaN reports 0 (v0.18).
    fn signum(&self) -> i8 {
        match self.special {
            NumericSpecial::NaN => 0,
            NumericSpecial::PosInf => 1,
            NumericSpecial::NegInf => -1,
            NumericSpecial::Finite => {
                if self.unscaled < 0 {
                    -1
                } else if self.unscaled > 0 {
                    1
                } else {
                    0
                }
            }
        }
    }

    /// Arithmetic negation (v0.18); NaN stays NaN, infinities flip.
    /// v0.63: big-mantissa aware — under the sign convention, negating
    /// `unscaled` (±1) is exact; the magnitude is preserved.
    #[allow(dead_code)]
    pub fn neg(&self) -> Self {
        match self.special {
            NumericSpecial::NaN => Numeric::nan(),
            NumericSpecial::PosInf => Numeric::neg_infinity(),
            NumericSpecial::NegInf => Numeric::infinity(),
            NumericSpecial::Finite => {
                // `i128::MIN` is unreachable: parse() rejects magnitudes
                // that large and arithmetic is overflow-checked.
                // v0.61: negation preserves the display scale.
                let mut n = Numeric::new(self.unscaled.saturating_neg(), self.scale)
                    .with_dscale(self.dscale);
                if self.big.is_some() {
                    n.big = self.big.clone();
                }
                n
            }
        }
    }

    fn normalize(&mut self) {
        if self.special != NumericSpecial::Finite {
            self.unscaled = 0;
            self.scale = 0;
            self.big = None;
            return;
        }
        // v0.63: big values normalize the BigUint magnitude instead.
        // (All big constructors normalize at build time; this keeps
        // the invariant if a scale is ever adjusted in place.)
        if let Some(mag) = self.big.as_mut() {
            let ten = BigUint::from_u64(10);
            while self.scale > 0 {
                let (q, r) = mag.div_rem(&ten);
                if !r.is_zero() {
                    break;
                }
                **mag = q;
                self.scale -= 1;
            }
            debug_assert!(!mag.is_zero());
            return;
        }
        if self.unscaled == 0 {
            self.scale = 0;
            return;
        }
        while self.scale > 0 && self.unscaled % 10 == 0 {
            self.unscaled /= 10;
            self.scale -= 1;
        }
    }

    pub fn zero() -> Self {
        Numeric {
            unscaled: 0,
            scale: 0,
            dscale: 0,
            special: NumericSpecial::Finite,
            big: None,
        }
    }

    pub fn from_i64(i: i64) -> Self {
        Numeric::new(i as i128, 0)
    }

    /// v0.63: exact positive unscaled magnitude as a [`BigUint`].
    /// The only sanctioned way to read the magnitude of a value that
    /// may carry the big-mantissa extension.
    pub(crate) fn mag(&self) -> BigUint {
        match &self.big {
            Some(m) => (**m).clone(),
            None => BigUint::from_u128(self.unscaled.unsigned_abs()),
        }
    }

    /// v0.94: canonical `(special, negative, magnitude, scale)` for
    /// hash-join keys. Equal finite numerics (per [`Numeric::cmp`])
    /// must hash equal: `5`, `5.0`, `5.00`, and int4 `5` all reduce
    /// to `(Finite, false, 5, 0)` here. All constructors strip
    /// trailing zeros at build time, but PG19's own `hash_numeric`
    /// (src/backend/utils/adt/numeric.c) is deliberately "paranoid"
    /// about it — "Omit any leading or trailing zeros from the input
    /// to the hash" — so the strip is redone here defensively rather
    /// than trusting every construction site. Specials hash by
    /// discriminant alone (PG19 hashes every special to 0, but our
    /// `cmp` distinguishes NaN/+Inf/-Inf, so the discriminant keeps
    /// the key consistent with `=`).
    pub(crate) fn hash_key(&self) -> (u8, bool, NumKeyMag, i32) {
        if self.special != NumericSpecial::Finite {
            return (self.special as u8, false, NumKeyMag::Small(0), 0);
        }
        // Sign lives in `unscaled` on both paths (`from_big` stores
        // ±1 there when the big mantissa is present).
        let neg = self.unscaled < 0;
        let mut scale = self.scale.max(0);
        // v1.70: `big: None` (every int-sourced key, and any numeric
        // that fits in `i128`) strips trailing zeros on the `u128`
        // magnitude directly — no `BigUint` involved, so no allocation.
        // Only a genuine big-mantissa numeric takes the `mag()`/
        // `div_rem_small` path below, same as before this change.
        if self.big.is_none() {
            let mut mag = self.unscaled.unsigned_abs();
            while scale > 0 {
                let (q, r) = (mag / 10, mag % 10);
                if r != 0 {
                    break;
                }
                mag = q;
                scale -= 1;
            }
            return (
                NumericSpecial::Finite as u8,
                neg,
                NumKeyMag::Small(mag),
                scale,
            );
        }
        let mut mag = self.mag();
        while scale > 0 {
            let (q, r) = mag.div_rem_small(10);
            if r != 0 {
                break;
            }
            mag = q;
            scale -= 1;
        }
        // A big-mantissa magnitude that fits in `u128` after stripping
        // (or started out <= u128::MAX despite needing a `BigUint`
        // instead of `i128`, e.g. between i128::MAX and u128::MAX) must
        // still hash equal to the same value taking the `None` branch
        // above, so it canonicalizes to `Small` too whenever it fits.
        let mag = match mag.to_u128() {
            Some(v) => NumKeyMag::Small(v),
            None => NumKeyMag::Big(mag),
        };
        (NumericSpecial::Finite as u8, neg, mag, scale)
    }

    /// v0.63: true when the big-mantissa extension is in use.
    pub(crate) fn is_big(&self) -> bool {
        self.big.is_some()
    }

    /// v0.63: build from an exact decimal `(sign, magnitude, scale)`,
    /// normalizing trailing zeros while `scale > 0` (the same
    /// normalization [`Numeric::new`] applies to i128 values).
    /// Downgrades to the i128 fast path whenever the magnitude fits.
    /// `None` only past PostgreSQL's 131072-integer-digit numeric
    /// format limit (caller maps to 22003).
    pub(crate) fn from_big(
        neg: bool,
        mut mag: BigUint,
        mut scale: i32,
        dscale: i32,
    ) -> Option<Numeric> {
        if mag.is_zero() {
            return Some(Numeric::zero().with_dscale(dscale));
        }
        // Strip trailing zeros while scale > 0, exactly like
        // `normalize` does for the i128 representation.
        // v0.67: single-limb fast path (divisor 10); the bit-by-bit
        // div_rem hangs on 100k+-digit magnitudes.
        while scale > 0 {
            let (q, r) = mag.div_rem_small(10);
            if r != 0 {
                break;
            }
            mag = q;
            scale -= 1;
        }
        let int_digits = mag.decimal_digits() as i64 - scale as i64;
        if int_digits > 131_072 {
            return None;
        }
        if let Some(u) = mag.to_i128() {
            let unscaled = if neg { -u } else { u };
            return Some(Numeric::new(unscaled, scale).with_dscale(dscale));
        }
        Some(Numeric {
            unscaled: if neg { -1 } else { 1 },
            scale,
            dscale: dscale.max(0),
            special: NumericSpecial::Finite,
            big: Some(Box::new(mag)),
        })
    }

    /// v0.63: build from an exact [`BigDec`], keeping big magnitudes
    /// instead of failing like `to_numeric_narrowed`. `dscale` is the
    /// declared display scale (mirrors [`Numeric::new`]'s
    /// pre-normalization dscale).
    pub(crate) fn from_bigdec(d: &BigDec, dscale: i32) -> Option<Numeric> {
        Self::from_big(d.neg && !d.mag.is_zero(), d.mag.clone(), d.scale, dscale)
    }

    /// v0.63: like [`Numeric::from_bigdec`], but the display scale is
    /// the BigDec's own scale — mirrors [`BigDec::to_numeric`], for
    /// the transcendental producers (`sqrt`/`exp`/`ln`/`log`/`power`)
    /// whose results PG19 displays at the computed rscale
    /// (e.g. `sqrt(4)` -> `2.000000000000000`, 15 fractional digits).
    pub(crate) fn from_bigdec_exact(d: &BigDec) -> Option<Numeric> {
        Self::from_big(
            d.neg && !d.mag.is_zero(),
            d.mag.clone(),
            d.scale,
            d.scale.max(0),
        )
    }

    /// Parse a decimal literal: `[+-]digits[.digits][e[+-]digits]`.
    /// `Err(())` = not a number (caller maps to 22P02).
    /// `Err` with overflow is impossible here only if digits fit; too
    /// many digits yield `None` via the overflow flag (caller: 22003).
    /// v0.25: parse a non-decimal integer literal (`0b`/`0o`/`0x`, PG 16+)
    /// into a Numeric. `digits` is the part after the prefix; PG allows a
    /// single `_` right after the prefix, then underscores only between
    /// digits.
    fn parse_based(digits: &str, base: u32, neg: bool) -> Result<Self, NumericParseError> {
        let digits = digits.strip_prefix('_').unwrap_or(digits);
        let digit_ok = |c: u8| match base {
            2 => c == b'0' || c == b'1',
            8 => c.is_ascii_digit() && c < b'8',
            16 => c.is_ascii_hexdigit(),
            _ => false,
        };
        let mut saw_digit = false;
        let mut need_digit = true;
        let mut unscaled: i128 = 0;
        for &c in digits.as_bytes() {
            if c == b'_' {
                if need_digit {
                    return Err(NumericParseError::Syntax);
                }
                need_digit = true;
            } else if digit_ok(c) {
                saw_digit = true;
                need_digit = false;
                let d = (c as char).to_digit(base).unwrap() as i128;
                unscaled = unscaled
                    .checked_mul(base as i128)
                    .and_then(|v| v.checked_add(d))
                    .ok_or(NumericParseError::Overflow)?;
            } else {
                return Err(NumericParseError::Syntax);
            }
        }
        if !saw_digit || need_digit {
            return Err(NumericParseError::Syntax);
        }
        if neg {
            unscaled = -unscaled;
        }
        Ok(Numeric::new(unscaled, 0))
    }

    pub fn parse(s: &str) -> Result<Self, NumericParseError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(NumericParseError::Syntax);
        }
        let (neg, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        // v0.18: PostgreSQL's non-finite numerics, case-insensitive.
        // v0.25: a sign before NaN is rejected (PG 16: `'+NaN'` is
        // 22P02); signed infinities are fine.
        let lower: String = rest.to_lowercase();
        if lower == "nan" {
            if neg || s.starts_with('+') {
                return Err(NumericParseError::Syntax);
            }
            return Ok(Numeric::nan());
        }
        if lower == "inf" || lower == "infinity" {
            return Ok(if neg {
                Numeric::neg_infinity()
            } else {
                Numeric::infinity()
            });
        }
        // v0.25: PG 16 non-decimal integer syntax and `_` digit
        // separators. A base prefix means the whole literal is an
        // integer (no fraction/exponent); underscores are stripped
        // after validating placement.
        let (base, rest) =
            if let Some(d) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
                (2u32, d)
            } else if let Some(d) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
                (8u32, d)
            } else if let Some(d) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
                (16u32, d)
            } else {
                (10u32, rest)
            };
        if base != 10 {
            return Self::parse_based(rest, base, neg);
        }
        // Split off an exponent before underscore stripping (the
        // exponent carries its own optional sign, e.g. `1e-1_0`).
        let (mant_raw, exp_raw) = match rest.find(['e', 'E']) {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let exp: i32 = if exp_raw.is_empty() {
            0
        } else {
            // v0.59: PG19 requires the exponent's first char (after an
            // optional sign) to be a digit; `1.2e_34` is invalid.
            strip_underscores_strict(exp_raw)
                .ok_or(NumericParseError::Syntax)?
                .parse()
                .map_err(|_| NumericParseError::Syntax)?
        };
        // Split the mantissa on '.', then strip underscores from each
        // part (empty parts are fine: `.5`, `5.`). v0.59: PG19 rules —
        // `_123` and `123._456` are invalid syntax.
        let (int_raw, frac_raw) = match mant_raw.find('.') {
            Some(i) => (&mant_raw[..i], &mant_raw[i + 1..]),
            None => (mant_raw, ""),
        };
        let int_part = strip_underscores_opt_strict(int_raw).ok_or(NumericParseError::Syntax)?;
        let frac_part = strip_underscores_opt_strict(frac_raw).ok_or(NumericParseError::Syntax)?;
        let (int_part, frac_part) = (int_part.as_str(), frac_part.as_str());
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(NumericParseError::Syntax);
        }
        for c in int_part.chars().chain(frac_part.chars()) {
            if !c.is_ascii_digit() {
                return Err(NumericParseError::Syntax);
            }
        }
        // Assemble the unscaled integer from all digits.
        let mut unscaled: i128 = 0;
        let mut overflowed = false;
        for c in int_part.chars().chain(frac_part.chars()) {
            let d = (c as i128) - ('0' as i128);
            match unscaled.checked_mul(10).and_then(|v| v.checked_add(d)) {
                Some(v) => unscaled = v,
                None => {
                    overflowed = true;
                    break;
                }
            }
        }
        // scale = frac digits - exponent. v0.22: a negative scale is
        // kept as-is (value = unscaled * 10^-scale) instead of erroring,
        // so huge magnitudes like 1e200 survive in the i128 mantissa.
        // PostgreSQL allows up to 131072 digits before the decimal point
        // ("value overflows numeric format" beyond that); the fractional
        // side is capped symmetrically to keep every scale arithmetic
        // below in i32 range.
        let scale = frac_part.len() as i32 - exp;
        let int_digits = (int_part.len() + frac_part.len()) as i64 - scale as i64;
        if int_digits > 131072 || scale > 200_000 || scale < -200_000 {
            return Err(NumericParseError::Overflow);
        }

        if overflowed {
            // v0.63: magnitude past i128's 38 digits — parse exactly via
            // BigDec and keep the big mantissa (PG19 accepts up to
            // 131072 integer digits). `parse_decimal` re-validates the
            // already-checked literal; TooBig maps to Overflow (22003).
            let d = BigDec::parse_decimal(s).map_err(|_| NumericParseError::Overflow)?;
            return Self::from_bigdec(&d, scale.max(0)).ok_or(NumericParseError::Overflow);
        }
        if neg {
            unscaled = -unscaled;
        }
        Ok(Numeric::new(unscaled, scale))
    }

    /// Build from an f64's shortest round-trip representation, so
    /// `Numeric::from_f64(0.1)` is exactly 0.1. Non-finite and extreme
    /// magnitudes fail.
    pub fn from_f64(f: f64) -> Result<Self, NumericParseError> {
        // v0.25: PG's float->numeric cast maps non-finite floats to the
        // corresponding numeric special values (not an error).
        if f.is_nan() {
            return Ok(Numeric::nan());
        }
        if f.is_infinite() {
            return Ok(if f.is_sign_positive() {
                Numeric::infinity()
            } else {
                Numeric::neg_infinity()
            });
        }
        // Shortest round-trip text, then decimal parse. Rust's Display
        // for f64 already gives the shortest such string.
        let s = if f.abs() < 1e-6 || f.abs() >= 1e21 {
            format!("{:e}", f)
        } else {
            format!("{}", f)
        };
        Numeric::parse(&s)
    }

    /// v2.41: PG19 `float4_numeric` — build from the f32's OWN
    /// shortest round-trip representation ("7.8"), not the widened
    /// f64's (7.800000190734863). Widening first (the old
    /// `from_f64(f as f64)` call sites) fed the exact binary
    /// expansion into numeric aggregates over float4 columns.
    pub fn from_f32(f: f32) -> Result<Self, NumericParseError> {
        if f.is_nan() {
            return Ok(Numeric::nan());
        }
        if f.is_infinite() {
            return Ok(if f.is_sign_positive() {
                Numeric::infinity()
            } else {
                Numeric::neg_infinity()
            });
        }
        let s = if f.abs() < 1e-6 || f.abs() >= 1e21 {
            format!("{:e}", f)
        } else {
            format!("{}", f)
        };
        Numeric::parse(&s)
    }

    pub fn to_f64(&self) -> f64 {
        match self.special {
            NumericSpecial::NaN => f64::NAN,
            NumericSpecial::PosInf => f64::INFINITY,
            NumericSpecial::NegInf => f64::NEG_INFINITY,
            // v0.94: PG19 parity (numeric.c numeric_float8): the exact
            // decimal rendering parsed with a correctly-rounded float
            // parser (numeric_out -> float8in/strtod). The old
            // `unscaled as f64 * 10f64.powi(-scale)` double-rounds: e.g.
            // 1.000000000000000000001 became 0.9999999999999999 instead
            // of 1.0, so `1.000000000000000000001::numeric = 1::float8`
            // was false (PG: true). The BigDec leading-digits path had
            // the same flaw (truncation, not round-to-nearest).
            NumericSpecial::Finite => self.to_text().parse::<f64>().unwrap_or(f64::NAN),
        }
    }

    /// Round half away from zero to an integer; overflow or a special
    /// value -> None.
    /// v0.63: big-mantissa aware — exact via BigDec long division.
    pub fn to_i64(&self) -> Option<i64> {
        if self.special != NumericSpecial::Finite {
            return None;
        }
        if self.big.is_some() {
            // Exact: round half away from zero at scale 0.
            let d = BigDec::from_numeric(self)?;
            let r = d.round_to_scale(0);
            if r.int_digits() > 18 {
                return None;
            }
            let mag = r.mag.to_i128()?;
            let v = if r.neg { mag.checked_neg()? } else { mag };
            return i64::try_from(v).ok();
        }
        // v0.22: a non-positive scale means the value is already an
        // integer multiple of 10^-scale.
        if self.scale <= 0 {
            let mul = 10i128.checked_pow((-self.scale) as u32)?;
            return i64::try_from(self.unscaled.checked_mul(mul)?).ok();
        }
        let half = 10i128.checked_pow(self.scale as u32)? / 2;
        let div = 10i128.checked_pow(self.scale as u32)?;
        let rounded = if self.unscaled >= 0 {
            self.unscaled.checked_add(half)? / div
        } else {
            self.unscaled.checked_sub(half)? / div
        };
        i64::try_from(rounded).ok()
    }

    /// v0.18: true for finite zero (specials are never zero).
    #[allow(dead_code)]
    pub fn is_zero(&self) -> bool {
        self.special == NumericSpecial::Finite && self.unscaled == 0
    }

    /// Align `other` to our scale; used by add/sub. Overflow -> None.
    fn aligned(&self, other: &Numeric) -> Option<(i128, i128, i32)> {
        let scale = self.scale.max(other.scale);
        let up = |n: &Numeric| {
            n.unscaled
                .checked_mul(10i128.checked_pow((scale - n.scale) as u32)?)
        };
        // v0.64: None when the scales differ by more than i128 can
        // bridge — callers fall back to the exact BigDec path. (The old
        // lossy "coarse alignment" rounded e.g. 1.5e-1000 to zero in
        // `1 - 1.5e-1000`.)
        Some((up(self)?, up(other)?, scale))
    }

    /// Addition with PostgreSQL's non-finite semantics (v0.18): NaN
    /// propagates; `Inf + -Inf` is NaN; infinities otherwise dominate.
    /// v0.63: big-mantissa operands — or an i128 overflow on the fast
    /// path — fall back to exact BigDec addition instead of 22003.
    pub fn checked_add(&self, other: &Numeric) -> Option<Numeric> {
        match (self.special, other.special) {
            (NumericSpecial::NaN, _) | (_, NumericSpecial::NaN) => Some(Numeric::nan()),
            (NumericSpecial::Finite, NumericSpecial::Finite) => {
                // v0.61: PG's add_var keeps res_dscale = max(d1, d2).
                let dscale = self.dscale.max(other.dscale);
                if self.big.is_some() || other.big.is_some() {
                    let a = BigDec::from_numeric(self)?;
                    let b = BigDec::from_numeric(other)?;
                    return Self::from_bigdec(&a.add(&b), dscale);
                }
                let (a, b, scale) = match self.aligned(other) {
                    Some(t) => t,
                    // v0.64: scales differ by more than i128 can bridge
                    // (e.g. `1 - 1.5e-1000`) — exact BigDec add instead
                    // of erroring or rounding an operand away.
                    None => {
                        let x = BigDec::from_numeric(self)?;
                        let y = BigDec::from_numeric(other)?;
                        return Self::from_bigdec(&x.add(&y), dscale);
                    }
                };
                match a.checked_add(b) {
                    Some(s) => Some(Numeric::new(s, scale).with_dscale(dscale)),
                    None => {
                        // i128 overflow on the fast path: exact add.
                        let x = BigDec::from_numeric(self)?;
                        let y = BigDec::from_numeric(other)?;
                        Self::from_bigdec(&x.add(&y), dscale)
                    }
                }
            }
            (a, b) => {
                if (a == NumericSpecial::PosInf && b == NumericSpecial::NegInf)
                    || (a == NumericSpecial::NegInf && b == NumericSpecial::PosInf)
                {
                    return Some(Numeric::nan());
                }
                Some(
                    if a == NumericSpecial::PosInf || b == NumericSpecial::PosInf {
                        Numeric::infinity()
                    } else {
                        Numeric::neg_infinity()
                    },
                )
            }
        }
    }

    /// Subtraction via negation (v0.18 keeps PG's special-value rules).
    pub fn checked_sub(&self, other: &Numeric) -> Option<Numeric> {
        self.checked_add(&other.neg())
    }

    /// Multiplication with PostgreSQL's non-finite semantics (v0.18):
    /// NaN propagates; `0 * Inf` is NaN; infinities otherwise dominate
    /// with the product's sign.
    /// v0.63: big-mantissa operands — or an i128 overflow on the fast
    /// path — fall back to exact BigDec multiplication instead of 22003.
    pub fn checked_mul(&self, other: &Numeric) -> Option<Numeric> {
        match (self.special, other.special) {
            (NumericSpecial::NaN, _) | (_, NumericSpecial::NaN) => Some(Numeric::nan()),
            (NumericSpecial::Finite, NumericSpecial::Finite) => {
                // v0.61: PG's mul_var keeps res_dscale = d1 + d2.
                let dscale = self.dscale.saturating_add(other.dscale);
                // v0.64: PG19's numeric_mul rounds result dscale to
                // NUMERIC_DSCALE_MAX (16383) if it exceeds it. This is
                // what makes `trim_scale((0.1 - 2e-16383) *
                // (0.1 - 3e-16383))` yield `0.01`: the exact product
                // has dscale 32766, rounding to 16383 eliminates the
                // tiny 5e-16384 term.
                let dscale_capped = dscale.min(16383);
                let do_round = dscale > 16383;
                if self.big.is_some() || other.big.is_some() {
                    let a = BigDec::from_numeric(self)?;
                    let b = BigDec::from_numeric(other)?;
                    let p = a
                        .mul_exact(&b)
                        .and_then(|p| Self::from_bigdec(&p, dscale))?;
                    return if do_round { p.round_to(16383) } else { Some(p) };
                }
                let scale = self.scale.checked_add(other.scale)?;
                let result = match self.unscaled.checked_mul(other.unscaled) {
                    Some(p) => Some(Numeric::new(p, scale).with_dscale(dscale)),
                    None => {
                        // i128 overflow on the fast path: exact multiply.
                        let a = BigDec::from_numeric(self)?;
                        let b = BigDec::from_numeric(other)?;
                        a.mul_exact(&b).and_then(|p| Self::from_bigdec(&p, dscale))
                    }
                }?;
                Some(if do_round {
                    // Round value to 16383 fractional digits; keep
                    // display dscale capped as well.
                    result.round_to(16383)?.with_dscale(dscale_capped)
                } else {
                    result
                })
            }
            _ => {
                if self.is_zero() || other.is_zero() {
                    return Some(Numeric::nan());
                }
                let neg = (self.signum() < 0) != (other.signum() < 0);
                Some(if neg {
                    Numeric::neg_infinity()
                } else {
                    Numeric::infinity()
                })
            }
        }
    }

    /// Division with 10 guard digits after the decimal point
    /// (documented v0.7 fixed scale). Division by zero -> None with the
    /// `is_zero` flag distinguishable by the caller via `other.is_zero()`.
    /// v0.18: NaN propagates; `finite / Inf` is 0; `Inf / Inf` is NaN;
    /// `Inf / finite` is a signed infinity; division by zero stays None.
    /// v0.59: exact decimal division with PostgreSQL 19 display-scale and
    /// rounding semantics.
    ///
    /// Result scale (`rscale` fractional digits) follows PG19
    /// `select_div_scale()`: `rscale = max(max(16 - qweight * 4, max(dscale
    /// of either input)), 0)`, clamped to `NUMERIC_MAX_RESULT_SCALE`
    /// (1000). The quotient weight `qweight` is the normalized
    /// base-10000 weight of the quotient: `weight1 - weight2`, minus one
    /// when the dividend's leading digit group does not exceed the
    /// divisor's (exactly PG19's rule, in decimal-digit form).
    ///
    /// The quotient is computed exactly with `BigUint` long division at
    /// one guard digit past `rscale`; when `round` is true the guard digit
    /// rounds half-away-from-zero (PG's `div_var`), when false it is
    /// truncated (PG's `div()` SQL function calls the divider directly at
    /// rscale 0 with no rounding).
    fn div_impl(&self, other: &Numeric, rscale: i32, round: bool) -> Option<Numeric> {
        debug_assert!(self.special == NumericSpecial::Finite);
        debug_assert!(other.special == NumericSpecial::Finite);
        debug_assert!(!other.is_zero());
        // Signed unscaled magnitudes as BigUints.
        // v0.63: big-mantissa aware via the exact magnitude accessor.
        let a_mag = self.mag();
        let a_neg = self.unscaled < 0;
        let b_mag = other.mag();
        let b_neg = other.unscaled < 0;
        let neg = a_neg != b_neg;
        // rscale follows select_div_scale for the `/` operator; the SQL
        // div() function passes rscale 0 explicitly.
        let rscale = if round {
            Self::select_div_scale(self, other)
        } else {
            rscale
        };
        // v0.64: an exact power-of-10 divisor makes the quotient an
        // exact scale shift — skip the O(bits^2) bitwise long division
        // below, which never finishes for 10^131071-class divisors
        // (the huge-`generate_series` test divides by exactly that).
        if let Some(k) = b_mag.as_pow10() {
            let exact = BigDec {
                neg,
                mag: a_mag,
                scale: self.scale - other.scale,
            };
            let dec = exact.div_pow10(k, rscale, round)?;
            let dscale = rscale;
            return Self::from_bigdec(&dec, dscale);
        };
        // Quotient digits at rscale + 1 (guard) fractional digits, exact.
        // a/b = (a_mag/b_mag) * 10^(b.scale - a.scale), so to land the
        // quotient at scale rscale+1 we shift the numerator by
        // (b.scale - a.scale) + rscale + 1. When that shift is negative
        // we must scale the *denominator* up, never pre-truncate the
        // numerator: pre-truncation would discard the guard digit that
        // rounding needs.
        let shift = (other.scale - self.scale + rscale + 1) as i64;
        let (num, den) = if shift >= 0 {
            let mut n = a_mag;
            n.mul_pow10_assign(shift as u32);
            (n, b_mag)
        } else {
            let mut d = b_mag;
            d.mul_pow10_assign((-shift) as u32);
            (a_mag, d)
        };
        let (q, _rem) = num.div_rem(&den);
        // Drop the guard digit: exact division by 10. The guard digit
        // (q mod 10) decides rounding half away from zero; when
        // truncating it is simply discarded.
        let ten = BigUint::from_u64(10);
        let (mut q, guard) = q.div_rem(&ten);
        if round {
            let g = guard.to_u64().unwrap_or(0);
            if g >= 5 {
                q.add_small_assign(1);
            }
        }
        // v0.63: build through the big-aware constructor — quotients
        // past 38 digits keep their exact magnitude instead of 22003.
        let dscale = rscale;
        let dec = BigDec {
            neg,
            mag: q,
            scale: rscale,
        };
        // v0.61: PG's div_var sets the display scale to rscale
        // (the runner compares numerics, so trailing-zero padding is
        // harmless there but required for e.g. 10.0 ^ -2147483648).
        Self::from_bigdec(&dec, dscale)
    }

    /// v0.59: PG19 `select_div_scale()` faithfully, in decimal-digit
    /// form. PG works in base-10000 digits: for each operand it takes
    /// the normalized weight (base-10000 exponent of the leading digit
    /// group) and the leading group itself (`firstdigit`); then
    /// `qweight = weight1 - weight2 - (firstdigit1 <= firstdigit2)`,
    /// `rscale = max(16 - qweight*4, dscale1, dscale2, 0)`, clamped to
    /// 1000. Here weight = floor((int_digits-1)/4) and the leading group
    /// is the first 1-4 significant decimal digits (zero-padded on the
    /// right when the value is fractional).
    /// v0.64: PG19 takes the max with the operands' *display* scales
    /// (`var->dscale`), not the normalized value scales — e.g. the
    /// variance numerator (dscale 20) over N*(N-1) must divide at rscale
    /// 20. (The old code used `scale`; the two agree unless trailing
    /// zeros were stripped by normalization.)
    fn select_div_scale(a: &Numeric, b: &Numeric) -> i32 {
        const NUMERIC_MIN_SIG_DIGITS: i32 = 16;
        const NUMERIC_MAX_DISPLAY_SCALE: i32 = 1000;
        /// (normalized base-10000 weight, leading digit group) of a
        /// nonzero finite Numeric.
        /// v0.63: big-mantissa aware via the exact digit string.
        fn weight_firstdigit(n: &Numeric) -> (i32, u32) {
            if n.is_zero() {
                return (0, 0);
            }
            let digits = match &n.big {
                Some(mag) => mag.to_decimal_string(),
                None => n.unscaled.unsigned_abs().to_string(),
            };
            let d = digits.len() as i32;
            // Integer digits of the value (may be <= 0 for fractions).
            let int_d = d - n.scale;
            let weight = (int_d - 1).div_euclid(4);
            let k = ((int_d - 1).rem_euclid(4) + 1) as usize; // 1..=4
            let mut g = digits[..digits.len().min(k)].to_string();
            while g.len() < k {
                g.push('0');
            }
            (weight, g.parse::<u32>().unwrap_or(0))
        }
        let (w1, fd1) = weight_firstdigit(a);
        let (w2, fd2) = weight_firstdigit(b);
        let mut qweight = w1 - w2;
        if fd1 <= fd2 {
            qweight -= 1;
        }
        let rscale = NUMERIC_MIN_SIG_DIGITS - qweight * 4;
        let rscale = rscale.max(a.dscale.max(b.dscale)).max(0);
        rscale.min(NUMERIC_MAX_DISPLAY_SCALE)
    }

    /// v0.64: PG19's division scale selection as a crate-visible helper
    /// for the variance/stddev aggregates (`numeric_stddev_internal`
    /// divides the numerator by N*(N-1) at `select_div_scale`).
    pub(crate) fn div_scale_for(a: &Numeric, b: &Numeric) -> i32 {
        Self::select_div_scale(a, b)
    }

    /// SQL `div(y, x)` integer division toward zero: exact quotient at
    /// rscale 0 with truncation, like PG19 (which calls `div_var` with
    /// rscale 0 and no rounding).
    pub(crate) fn div_trunc(&self, other: &Numeric) -> Option<Numeric> {
        use NumericSpecial::*;
        match (self.special, other.special) {
            (NaN, _) | (_, NaN) => Some(Numeric::nan()),
            (_, Finite) if other.unscaled == 0 => None,
            (Finite, PosInf) | (Finite, NegInf) => Some(Numeric::zero()),
            (PosInf, Finite) | (NegInf, Finite) => {
                let neg = (self.special == NegInf) != (other.unscaled < 0);
                Some(if neg {
                    Numeric::neg_infinity()
                } else {
                    Numeric::infinity()
                })
            }
            (PosInf, PosInf) | (PosInf, NegInf) | (NegInf, PosInf) | (NegInf, NegInf) => {
                Some(Numeric::nan())
            }
            (Finite, Finite) => {
                if self.is_zero() {
                    return Some(Numeric::zero());
                }
                self.div_impl(other, 0, false)
            }
        }
    }

    pub fn checked_div(&self, other: &Numeric) -> Option<Numeric> {
        use NumericSpecial::*;
        match (self.special, other.special) {
            (NaN, _) | (_, NaN) => Some(Numeric::nan()),
            (_, Finite) if other.unscaled == 0 => None,
            (Finite, PosInf) | (Finite, NegInf) => Some(Numeric::zero()),
            (PosInf, Finite) | (NegInf, Finite) => {
                let neg = (self.special == NegInf) != (other.unscaled < 0);
                Some(if neg {
                    Numeric::neg_infinity()
                } else {
                    Numeric::infinity()
                })
            }
            (PosInf, PosInf) | (PosInf, NegInf) | (NegInf, PosInf) | (NegInf, NegInf) => {
                Some(Numeric::nan())
            }
            (Finite, Finite) => {
                if self.is_zero() {
                    return Some(Numeric::zero());
                }
                // v0.59: exact PG19 division (select_div_scale + exact
                // BigUint long division, rounded half away from zero).
                self.div_impl(other, 0, true)
            }
        }
    }

    /// v0.18: Divide at a specific output scale, rescaling inputs to avoid
    /// overflow. Returns None on overflow or division by zero.
    /// v0.22: `out_scale` is signed (callers pass non-negative scales).
    pub fn div_at_scale(&self, other: &Numeric, out_scale: i32) -> Option<Numeric> {
        use NumericSpecial::*;
        match (self.special, other.special) {
            (NaN, _) | (_, NaN) => Some(Numeric::nan()),
            (_, Finite) if other.unscaled == 0 => None,
            (Finite, PosInf) | (Finite, NegInf) => Some(Numeric::zero()),
            (PosInf, Finite) | (NegInf, Finite) => {
                let neg = (self.special == NegInf) != (other.unscaled < 0);
                Some(if neg {
                    Numeric::neg_infinity()
                } else {
                    Numeric::infinity()
                })
            }
            (PosInf, PosInf) | (PosInf, NegInf) | (NegInf, PosInf) | (NegInf, NegInf) => {
                Some(Numeric::nan())
            }
            (Finite, Finite) => {
                // v0.63: exact division at out_scale for every magnitude.
                // (The old f64 fast path silently saturated `as i128`
                // when the quotient exceeded i128, and read only the
                // sign of big-mantissa operands.)
                let a = BigDec::from_numeric(self)?;
                let b = BigDec::from_numeric(other)?;
                let q = a.div_round(&b, out_scale)?;
                Self::from_bigdec(&q, out_scale)
            }
        }
    }

    /// Remainder, sign follows the dividend (like Rust's `%` and PG's
    /// numeric mod). Division by zero -> None. v0.18: NaN propagates and
    /// any infinite operand yields NaN, like PostgreSQL.
    pub fn checked_rem(&self, other: &Numeric) -> Option<Numeric> {
        use NumericSpecial::*;
        match (self.special, other.special) {
            (NaN, _) | (_, NaN) => Some(Numeric::nan()),
            (_, Finite) if other.unscaled == 0 => None,
            // v0.64: PG's mod_var: finite x % ±Infinity is x itself.
            (Finite, PosInf) | (Finite, NegInf) => Some(self.clone()),
            (Finite, Finite) => {
                // v0.61: PG's mod_var keeps res_dscale = max(d1, d2).
                let dscale = self.dscale.max(other.dscale);
                // v0.63: big-mantissa aware — aligned() reads the
                // sign-only unscaled, so route big operands through the
                // exact BigDec remainder (sign follows the dividend).
                if self.big.is_some() || other.big.is_some() {
                    let a = BigDec::from_numeric(self)?;
                    let b = BigDec::from_numeric(other)?;
                    return Self::from_bigdec(&a.rem(&b), dscale);
                }
                let (a, b, scale) = match self.aligned(other) {
                    Some(t) => t,
                    // v0.64: scales differ by more than i128 can bridge
                    // — exact BigDec remainder (sign follows dividend).
                    None => {
                        let a = BigDec::from_numeric(self)?;
                        let b = BigDec::from_numeric(other)?;
                        return Self::from_bigdec(&a.rem(&b), dscale);
                    }
                };
                Some(Numeric::new(a.checked_rem(b)?, scale).with_dscale(dscale))
            }
            _ => Some(Numeric::nan()),
        }
    }

    /// Absolute value (v0.18): NaN stays NaN, -Infinity becomes +Infinity.
    /// v0.63: big-mantissa aware — flipping the sign bit on `unscaled`
    /// is exact under the sign convention.
    pub fn abs(&self) -> Numeric {
        match self.special {
            NumericSpecial::NaN => Numeric::nan(),
            NumericSpecial::NegInf => Numeric::infinity(),
            _ => {
                if self.special == NumericSpecial::Finite {
                    // v0.61: abs preserves the display scale.
                    let mut n =
                        Numeric::new(self.unscaled.abs(), self.scale).with_dscale(self.dscale);
                    // v0.63: keep a big magnitude big (its unscaled is
                    // already just the sign).
                    if self.big.is_some() {
                        n.unscaled = 1;
                        n.big = self.big.clone();
                    }
                    n
                } else {
                    Numeric::infinity()
                }
            }
        }
    }

    /// Round to `scale` fractional digits, half away from zero.
    /// v0.18: specials round to themselves (PostgreSQL).
    /// v0.22: `scale` is signed. Upscaling that would overflow the i128
    /// mantissa keeps the numerically-equal narrower representation
    /// (PostgreSQL would widen the scale; the value is identical, and
    /// this is what lets `round(1e200)` succeed).
    /// Digits before the decimal point (<= 0 when |value| < 1).
    /// Used to enforce the 131072-digit numeric format limit after
    /// operations that can carry into a new leading digit.
    /// v0.63: big-mantissa aware via the exact digit count.
    fn int_digits(&self) -> i64 {
        if self.unscaled == 0 {
            return 0;
        }
        let digits: i64 = match &self.big {
            Some(mag) => mag.decimal_digits() as i64,
            None => {
                let mut v = self.unscaled.unsigned_abs();
                let mut digits: i64 = 0;
                while v > 0 {
                    v /= 10;
                    digits += 1;
                }
                digits
            }
        };
        digits - self.scale as i64
    }

    pub fn round_to(&self, scale: i32) -> Option<Numeric> {
        if self.special != NumericSpecial::Finite {
            return Some(self.clone());
        }
        // v0.63: big-mantissa values round exactly via BigDec.
        if self.big.is_some() {
            let d = BigDec::from_numeric(self)?;
            let r = d.round_to_scale(scale);
            // v0.61: the rounded value carries the target display scale.
            let n = Self::from_bigdec(&r, scale.max(0))?.with_dscale(scale.max(0));
            if n.int_digits() > 131072 {
                return None;
            }
            return Some(n);
        }
        if scale >= self.scale {
            // v0.59: widening the scale (or a no-op) is value-identical;
            // PostgreSQL pads trailing zeros in the display scale, but
            // the value is unchanged. Never 22003 on zero-padding
            // (e.g. round(3.14, 40)): the old zero-pad multiply could
            // overflow i128 and wrongly error.
            // v0.61: PG's round_var sets the display scale to the target
            // (round(3.14, 40) prints 40 fractional digits).
            let mut n = self.clone();
            n.dscale = scale.max(0);
            return Some(n);
        }
        let drop = (self.scale - scale) as u32;
        // v0.22: if 10^drop overflows i128, then |unscaled| < 10^39/2 <=
        // div/2, so the value rounds to zero at any target scale.
        let div = match 10i128.checked_pow(drop) {
            Some(d) => d,
            None => return Some(Numeric::zero().with_dscale(scale)),
        };
        let half = div / 2;
        let adj = if self.unscaled >= 0 { half } else { -half };
        let r = Numeric::new(self.unscaled.checked_add(adj)?.checked_div(div)?, scale);
        // v0.22: rounding up can carry past the numeric format limit
        // (131072 digits before the point), e.g.
        // round(5.5e131071, -131072) = 1e131072. PostgreSQL raises
        // "value overflows numeric format"; we return None (-> 22003).
        if r.int_digits() > 131072 {
            return None;
        }
        // v0.61: the rounded value carries the target display scale.
        Some(r.with_dscale(scale))
    }

    /// v0.60: PG19 `apply_typmod` for `numeric(p, s)` assignment
    /// (src/backend/utils/adt/numeric.c): NaN passes through
    /// unchanged; infinities error; otherwise the value is rounded
    /// to `s` fractional digits (ties away from zero, like
    /// [`Numeric::round_to`]) and errors when the integer digits
    /// exceed `p - s`. Negative scales are allowed since PG15: the
    /// value rounds left of the decimal point.
    ///
    /// The stored result keeps a non-negative display scale: PG's
    /// own regression suite shows `scale()` returning 0 for values
    /// in a `numeric(3,-6)` column, and values print as plain
    /// integers.
    pub fn apply_typmod(&self, precision: u32, scale: i32) -> Result<Numeric, TypmodError> {
        if self.is_nan() {
            return Ok(self.clone());
        }
        if self.special != NumericSpecial::Finite {
            return Err(TypmodError::Infinite);
        }
        let rounded = self.round_to(scale).ok_or(TypmodError::Overflow)?;
        // PG's rule (numeric.out: "must round to an absolute value less
        // than 10^(precision-scale)"): overflow iff
        // |rounded| >= 10^(precision-scale). In unscaled terms with the
        // rounded value at scale rs, that is
        // |unscaled| >= 10^(precision - scale + rs).
        // v0.63: big-mantissa aware — compare exact digit counts.
        let limit_pow = precision as i64 - scale as i64 + rounded.scale as i64;
        let overflows = if rounded.unscaled == 0 {
            false
        } else {
            let mag_digits = match &rounded.big {
                Some(m) => m.decimal_digits() as i64,
                None => {
                    let mut v = rounded.unscaled.unsigned_abs();
                    let mut d: i64 = 0;
                    while v > 0 {
                        v /= 10;
                        d += 1;
                    }
                    d
                }
            };
            // |unscaled| >= 10^limit_pow  <=>  digits >= limit_pow + 1
            // (for limit_pow >= 0); limit_pow <= 0 overflows any nonzero.
            if limit_pow <= 0 {
                true
            } else {
                mag_digits > limit_pow
            }
        };
        if overflows {
            return Err(TypmodError::Overflow);
        }
        // Clamp a negative display scale up to 0: the value is an
        // exact integer multiple of 10^-scale by construction, so
        // shifting the point is value-identical. Checked multiply;
        // on overflow (absurd magnitudes only) the negative scale
        // is kept and the value stays numerically correct.
        // v0.63: big values shift the BigUint magnitude instead.
        let mut r = rounded;
        if r.big.is_some() {
            while r.scale < 0 {
                // Invariant: big is Some(mag) with unscaled = ±1 here.
                if let Some(mag) = r.big.as_mut() {
                    mag.mul_pow10_assign(1);
                }
                r.scale += 1;
            }
            return Ok(r);
        }
        while r.scale < 0 {
            match r.unscaled.checked_mul(10) {
                Some(m) => {
                    r.unscaled = m;
                    r.scale += 1;
                }
                None => break,
            }
        }
        Ok(r)
    }

    /// v0.18: specials are fixed points of floor/ceil.
    /// v0.22: a non-positive scale is already integral.
    /// v0.63: big-mantissa aware via exact BigUint division.
    pub fn floor(&self) -> Option<Numeric> {
        if self.special != NumericSpecial::Finite {
            return Some(self.clone());
        }
        if self.scale <= 0 {
            return Some(self.clone());
        }
        if self.big.is_some() {
            // |value| < 1 iff mag < 10^scale.
            let mut pow10 = BigUint::from_u64(1);
            pow10.mul_pow10_assign(self.scale as u32);
            let mag = self.mag();
            if mag.cmp(&pow10) == std::cmp::Ordering::Less {
                // -1 < value < 0 -> -1; 0 <= value < 1 -> 0.
                return Some(if self.unscaled < 0 {
                    Numeric::from_i64(-1)
                } else {
                    Numeric::zero()
                });
            }
            let (mut q, r) = mag.div_rem(&pow10);
            if !r.is_zero() && self.unscaled < 0 {
                q.add_small_assign(1);
            }
            let neg = self.unscaled < 0;
            return Self::from_big(neg, q, 0, 0);
        }
        // v0.22: if 10^scale overflows i128, |value| < 1.
        let div = match 10i128.checked_pow(self.scale as u32) {
            Some(d) => d,
            None => return Some(Numeric::new(if self.unscaled < 0 { -1 } else { 0 }, 0)),
        };
        let q = self.unscaled.checked_div(div)?;
        let r = self.unscaled.checked_rem(div)?;
        let q = if r != 0 && self.unscaled < 0 {
            q - 1
        } else {
            q
        };
        Some(Numeric::new(q, 0))
    }

    /// v0.18: specials are fixed points of floor/ceil.
    /// v0.22: a non-positive scale is already integral.
    /// v0.63: big-mantissa aware via exact BigUint division.
    pub fn ceil(&self) -> Option<Numeric> {
        if self.special != NumericSpecial::Finite {
            return Some(self.clone());
        }
        if self.scale <= 0 {
            return Some(self.clone());
        }
        if self.big.is_some() {
            let mut pow10 = BigUint::from_u64(1);
            pow10.mul_pow10_assign(self.scale as u32);
            let mag = self.mag();
            if mag.cmp(&pow10) == std::cmp::Ordering::Less {
                // 0 < value < 1 -> 1; -1 < value <= 0 -> 0.
                return Some(if self.unscaled > 0 {
                    Numeric::from_i64(1)
                } else {
                    Numeric::zero()
                });
            }
            let (mut q, r) = mag.div_rem(&pow10);
            if !r.is_zero() && self.unscaled > 0 {
                q.add_small_assign(1);
            }
            let neg = self.unscaled < 0;
            return Self::from_big(neg, q, 0, 0);
        }
        // v0.22: if 10^scale overflows i128, |value| < 1.
        let div = match 10i128.checked_pow(self.scale as u32) {
            Some(d) => d,
            None => return Some(Numeric::new(if self.unscaled > 0 { 1 } else { 0 }, 0)),
        };
        let q = self.unscaled.checked_div(div)?;
        let r = self.unscaled.checked_rem(div)?;
        let q = if r != 0 && self.unscaled > 0 {
            q + 1
        } else {
            q
        };
        Some(Numeric::new(q, 0))
    }

    /// Exact power for integer exponents (repeated squaring). `None`
    /// on overflow or absurd exponents (callers fall back to f64 or
    /// raise 22003). Negative exponents divide, with 10 guard digits.
    /// v0.18: NaN base -> NaN; infinite base follows PG's sign rules;
    /// `0^0` is 1 (PostgreSQL).
    /// v0.61: PG19 `power_var_int` — exact integer-exponent power with
    /// PG's adaptive working precision (`src/backend/utils/adt/numeric.c`,
    /// REL_19_STABLE). `exp` is the integer exponent value and
    /// `exp_dscale` the exponent literal's declared display scale (PG
    /// feeds `exp->dscale` into the result-scale computation).
    ///
    /// The caller handles specials, the `0 ^ negative` 2201F rule, and
    /// non-integral exponents; `self` is finite here.
    ///
    /// Result display scale follows PG19 exactly:
    /// `rscale = min(max(max(16 - int(f), base.dscale, exp.dscale), 0),
    /// 1000)` where `f = exp * log10(|base|)`.
    ///
    /// Overflow (`Err(PowerError::Overflow)`, SQLSTATE 22003) when `f`
    /// exceeds what our i128 mantissa can represent (PG's own bound is
    /// `f > 524288` for its wider storage; past ~10^45 no i128-based
    /// value can hold the result, so both agree on 22003).
    pub fn power_int(&self, exp: i64, exp_dscale: i32) -> Result<Numeric, PowerError> {
        debug_assert!(self.special == NumericSpecial::Finite);
        // PG: f = exp * (log10(leading digits) + weight*4); the
        // decimal-digit form is exp * log10(|unscaled| * 10^-scale).
        // v0.63: big-mantissa aware — log10 from the exact digit count
        // and leading digits instead of the i128 unscaled value.
        let f = if self.unscaled == 0 {
            0.0
        } else {
            let log10_abs = match &self.big {
                Some(mag) => {
                    let s = mag.to_decimal_string();
                    // v0.63: lead holds the first k digits, so its own
                    // log10 already counts (k - 1) of the decades; add
                    // only the remaining (len - k).
                    let k = s.len().min(19);
                    let lead: f64 = s[..k].parse().unwrap_or(0.0);
                    (s.len() as f64 - k as f64) + lead.log10() - self.scale as f64
                }
                None => (self.unscaled.unsigned_abs() as f64).log10() - self.scale as f64,
            };
            exp as f64 * log10_abs
        };
        // v0.63: the old `f > 45.0` early bail assumed an i128 mantissa;
        // with the big-mantissa extension the real bound is PG's own
        // (NUMERIC_WEIGHT_MAX+1)*4 = 524288, enforced per-iteration
        // below and by the 131072-digit format limit on the result.
        if f > 524_288.0 {
            return Err(PowerError::Overflow);
        }
        if f + 1.0 < -1000.0 {
            // PG: the true result is below 10^-1000, so it is zero at
            // the maximum display scale.
            return Ok(Numeric::zero().with_dscale(1000));
        }
        // PG: rscale = Max(16 - (int) f, Max(base->dscale, exp->dscale));
        // then clamped to [0, 1000]. Rust's `as` truncates toward zero
        // exactly like C's `(int)` cast for this range.
        let mut rscale = 16 - f as i32;
        rscale = rscale.max(self.dscale).max(exp_dscale).max(0).min(1000);
        if exp == 0 {
            // PG: result is exactly 1 with dscale rscale (no rounding).
            return Ok(Numeric::new(1, 0).with_dscale(rscale));
        }
        if exp == 1 {
            // PG: round_var(base, rscale).
            return self.round_to(rscale).ok_or(PowerError::Overflow);
        }
        if self.unscaled == 0 {
            // exp < 0 is rejected by the caller with 2201F
            // ("zero raised to a negative power is undefined").
            debug_assert!(exp > 0);
            return Ok(Numeric::zero().with_dscale(rscale));
        }
        let neg = exp < 0;
        // v0.64: exact power-of-10 fast path. Binary exponentiation
        // would do ~17 ever-larger O(n^2) schoolbook squarings for
        // 10^131071 (minutes in debug); (10^k)^exp is just a shifted
        // 1. The f checks above already bound |e| (f == e exactly for
        // a power-of-10 base), so the u32/i32 casts below cannot
        // overflow. The tail is identical to the slow path's.
        let pow10_k: Option<u32> = match &self.big {
            Some(mag) => mag.as_pow10(),
            None => BigUint::from_u128(self.unscaled.unsigned_abs()).as_pow10(),
        };
        if let Some(k) = pow10_k {
            let e = (k as i64 - self.scale as i64) * exp;
            // (-10^k)^exp takes the sign of (-1)^exp.
            let neg_res = self.unscaled < 0 && exp.unsigned_abs() & 1 == 1;
            let dec = if e >= 0 {
                let mut mag = BigUint::from_u64(1);
                mag.mul_pow10_assign(e as u32);
                BigDec {
                    neg: neg_res,
                    mag,
                    scale: 0,
                }
            } else {
                BigDec {
                    neg: neg_res,
                    mag: BigUint::from_u64(1),
                    scale: (-e) as i32,
                }
            };
            let dec = dec.round_to_scale(rscale);
            let mut n = Self::from_bigdec(&dec, rscale).ok_or(PowerError::Overflow)?;
            n.dscale = rscale;
            return Ok(n);
        }
        let mut mask: u64 = exp.unsigned_abs();
        // PG: sig_digits = 1 + rscale + (int) f
        //     + (int) log10(abs(exp)) + 8 — the working precision that
        // keeps every intermediate at enough significant digits.
        let sig_digits = 1i64 + rscale as i64 + f as i64 + (mask as f64).log10() as i64 + 8;
        let mut base_prod = BigDec::from_numeric(self).expect("power_int: finite base");
        let mut result = if mask & 1 == 1 {
            base_prod.clone()
        } else {
            BigDec::one()
        };
        mask >>= 1;
        while mask > 0 {
            // PG: local_rscale = Min(2*base_prod->dscale,
            //     sig_digits - 2*(int_digits(base_prod))), at least 0.
            let local = (sig_digits - 2 * base_prod.int_digits())
                .min(2 * base_prod.scale() as i64)
                .max(0)
                .min(i32::MAX as i64) as i32;
            base_prod = base_prod.mul_round(&base_prod, local);
            if mask & 1 == 1 {
                let local2 = (sig_digits - (base_prod.int_digits() + result.int_digits()))
                    .min((base_prod.scale() + result.scale()) as i64)
                    .max(0)
                    .min(i32::MAX as i64) as i32;
                result = base_prod.mul_round(&result, local2);
            }
            // PG: weight past NUMERIC_WEIGHT_MAX (131071 base-10000
            // digits = 524284 decimal digits) overflows, unless the
            // exponent is negative, in which case the result is zero.
            if base_prod.int_digits() > 524_284 || result.int_digits() > 524_284 {
                if !neg {
                    return Err(PowerError::Overflow);
                }
                return Ok(Numeric::zero().with_dscale(rscale));
            }
            mask >>= 1;
        }
        let dec = if neg {
            // PG: div_var(&const_one, result, result, rscale, true).
            result.recip_round(rscale).ok_or(PowerError::Overflow)?
        } else {
            // PG: round_var(result, rscale).
            result.round_to_scale(rscale)
        };
        // v0.63: big-mantissa results keep their exact magnitude
        // (PG19 allows 131072 integer digits); only past that is 22003.
        let mut n = Self::from_bigdec(&dec, rscale).ok_or(PowerError::Overflow)?;
        n.dscale = rscale;
        Ok(n)
    }

    /// Total order with PostgreSQL's non-finite rules (v0.18):
    /// `-Infinity < finite < +Infinity < NaN`; NaN equals NaN.
    pub fn cmp(&self, other: &Numeric) -> std::cmp::Ordering {
        use NumericSpecial::*;
        use std::cmp::Ordering;
        match (self.special, other.special) {
            (NaN, NaN) => return Ordering::Equal,
            (NaN, _) => return Ordering::Greater,
            (_, NaN) => return Ordering::Less,
            (NegInf, NegInf) | (PosInf, PosInf) => return Ordering::Equal,
            (NegInf, _) => return Ordering::Less,
            (_, NegInf) => return Ordering::Greater,
            (PosInf, _) => return Ordering::Greater,
            (_, PosInf) => return Ordering::Less,
            (Finite, Finite) => {}
        }
        if self.unscaled == 0 && other.unscaled == 0 {
            return Ordering::Equal;
        }
        let neg_a = self.unscaled < 0;
        let neg_b = other.unscaled < 0;
        if neg_a != neg_b {
            return if neg_a {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        // v0.64: exactly one side is zero — decide by the other's sign.
        // (The magnitude shortcut below assigned zero a bogus magnitude
        // of `-scale`, so `0.5 > 0` compared false.)
        if self.unscaled == 0 {
            return if neg_b {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        if other.unscaled == 0 {
            return if neg_a {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        // Compare by magnitude: digits(unscaled) - scale.
        // v0.63: big-mantissa aware via the exact digit count.
        let mag = |n: &Numeric| -> i64 {
            let digits: i64 = match &n.big {
                Some(m) => m.decimal_digits() as i64,
                None => {
                    let mut v = n.unscaled.unsigned_abs();
                    let mut digits: i64 = 0;
                    while v >= 10 {
                        v /= 10;
                        digits += 1;
                    }
                    digits
                }
            };
            digits - n.scale as i64
        };
        let (ma, mb) = (mag(self), mag(other));
        if ma != mb {
            return if neg_a { mb.cmp(&ma) } else { ma.cmp(&mb) };
        }
        // Same magnitude: align scales; on overflow fall back to f64.
        // v0.63: big values compare exactly through BigDec.
        let ord = if self.big.is_some() || other.big.is_some() {
            let (a, b) = (
                BigDec::from_numeric(self).expect("cmp: finite"),
                BigDec::from_numeric(other).expect("cmp: finite"),
            );
            a.cmp(&b)
        } else {
            match self.aligned(other) {
                Some((a, b, _)) => a.cmp(&b),
                // v0.64: scales differ by more than i128 can bridge —
                // exact BigDec compare instead of the lossy f64 fallback
                // (which called e.g. 1 and 1+1e-100 apart "equal").
                None => {
                    let (a, b) = (
                        BigDec::from_numeric(self).expect("cmp: finite"),
                        BigDec::from_numeric(other).expect("cmp: finite"),
                    );
                    a.cmp(&b)
                }
            }
        };
        ord
    }

    /// Canonical decimal text: no trailing fractional zeros.
    /// v0.18: specials render as PostgreSQL does (`NaN`, `Infinity`,
    /// `-Infinity`).
    /// v0.22: a negative scale (integer multiple of a power of ten)
    /// prints in plain notation while the integer part stays short,
    /// and switches to scientific notation for very large magnitudes
    /// v0.64: huge integer magnitudes (negative scale) always render
    /// in plain decimal notation, matching PostgreSQL (`1e340` prints
    /// all 341 digits).
    pub fn to_text(&self) -> String {
        match self.special {
            NumericSpecial::NaN => return "NaN".to_string(),
            NumericSpecial::PosInf => return "Infinity".to_string(),
            NumericSpecial::NegInf => return "-Infinity".to_string(),
            NumericSpecial::Finite => {}
        }
        if self.unscaled == 0 {
            // v0.61: PG pads zero to the display scale
            // (e.g. 10.0 ^ -2147483648 -> 0.000...0 with 1000 digits).
            if self.dscale > 0 {
                let mut out = String::from("0.");
                for _ in 0..self.dscale {
                    out.push('0');
                }
                return out;
            }
            return "0".to_string();
        }
        let neg = self.unscaled < 0;
        // v0.63: big-mantissa values render their exact magnitude.
        let digits = match &self.big {
            Some(mag) => mag.to_decimal_string(),
            None => self.unscaled.unsigned_abs().to_string(),
        };
        let mut out = String::new();
        if neg {
            out.push('-');
        }
        if self.scale < 0 {
            // Integer multiple of 10^-scale. v0.64: PostgreSQL's
            // numeric output always uses plain decimal notation here
            // (e.g. 1e340 renders as all 341 digits) — the old
            // scientific branch (for > 39 integer digits) was wrong;
            // the "1.2345678901234e+200" spelling it cited is float8
            // output, not numeric.
            out.push_str(&digits);
            for _ in 0..-self.scale {
                out.push('0');
            }
            return out;
        }
        if self.scale == 0 {
            out.push_str(&digits);
        } else if digits.len() > self.scale as usize {
            let at = digits.len() - self.scale as usize;
            out.push_str(&digits[..at]);
            out.push('.');
            out.push_str(&digits[at..]);
        } else {
            out.push_str("0.");
            for _ in 0..(self.scale as usize - digits.len()) {
                out.push('0');
            }
            out.push_str(&digits);
        }
        // v0.61: pad trailing zeros to the display scale (PG's dscale),
        // e.g. numeric '1.50' prints "1.50", not "1.5".
        if self.dscale > self.scale {
            if self.scale <= 0 {
                out.push('.');
            }
            for _ in self.scale.max(0)..self.dscale {
                out.push('0');
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumericParseError {
    Syntax,
    Overflow,
}

/// v0.59: validate and remove `_` digit separators with PostgreSQL 19
/// rules. The first character after an optional sign must be a digit, so
/// `_123`, `123._456`, and `1.2e_34` are invalid syntax, while `1_2`,
/// `1.2_5`, and `1e1_2` are fine. (Based literals like `0x_1F` are
/// handled separately in `parse_based`, which keeps PG's rule allowing
/// one underscore right after the base prefix.)
fn strip_underscores_strict(s: &str) -> Option<String> {
    let (neg, digits) = match s.strip_prefix('-') {
        Some(d) => (true, d),
        None => match s.strip_prefix('+') {
            Some(d) => (false, d),
            None => (false, s),
        },
    };
    let mut out = String::with_capacity(digits.len());
    let mut saw_digit = false;
    let mut need_digit = true; // leading underscore rejected
    for &c in digits.as_bytes() {
        if c == b'_' {
            if need_digit {
                return None;
            }
            need_digit = true;
        } else if c.is_ascii_digit() {
            saw_digit = true;
            need_digit = false;
            out.push(c as char);
        } else {
            return None;
        }
    }
    if !saw_digit || need_digit {
        return None;
    }
    if neg {
        out.insert(0, '-');
    }
    Some(out)
}

/// v0.59: `strip_underscores_strict`, but an empty part (as in `.5` or
/// `5.`) is allowed instead of rejected.
fn strip_underscores_opt_strict(s: &str) -> Option<String> {
    if s.is_empty() {
        return Some(String::new());
    }
    strip_underscores_strict(s)
}

impl Numeric {
    /// v0.18: Truncate toward zero to `new_scale` (no rounding).
    /// v0.22: `new_scale` is signed. If the divisor would overflow i128
    /// the truncated value is necessarily zero (|unscaled| < divisor).
    /// v0.56: use i64 arithmetic for the scale difference — with a very
    /// negative `new_scale` (e.g. `trunc(x, -2147483648)`) the i32
    /// subtraction `self.scale - new_scale` could overflow and panic in
    /// debug builds. |unscaled| < 10^39, so a divisor of 10^39 or more
    /// always truncates to zero.
    /// v0.63: big-mantissa aware via exact BigUint division.
    pub fn trunc_to_scale(&self, new_scale: i32) -> Numeric {
        if self.special != NumericSpecial::Finite {
            return self.clone();
        }
        if new_scale >= self.scale {
            return self.clone();
        }
        // v0.63: exact truncation of a big magnitude.
        if self.big.is_some() {
            let diff = self.scale as i64 - new_scale as i64;
            // v0.61: PG's trunc_var keeps dscale = min(dscale, rscale).
            let dscale = self.dscale.min(new_scale);
            if diff >= 1_000_000 {
                return Numeric::zero().with_dscale(dscale);
            }
            let mut pow10 = BigUint::from_u64(1);
            pow10.mul_pow10_assign(diff as u32);
            let (q, _) = self.mag().div_rem(&pow10);
            let neg = self.unscaled < 0;
            return Self::from_big(neg, q, new_scale, dscale)
                .unwrap_or_else(|| Numeric::zero().with_dscale(dscale));
        }
        let diff = self.scale as i64 - new_scale as i64;
        if diff >= 39 {
            // v0.61: PG's trunc_var keeps dscale = min(dscale, rscale).
            return Numeric::new(0, new_scale).with_dscale(self.dscale.min(new_scale));
        }
        let div = 10i128.pow(diff as u32);
        Numeric::new(self.unscaled / div, new_scale).with_dscale(self.dscale.min(new_scale))
    }

    /// v0.37: byte size of this numeric for TOAST accounting. Uses the
    /// binary encoding size (unscaled i128 + scale i32 + discriminant).
    /// v0.63: big-mantissa aware — a big value's magnitude rides along
    /// as decimal bytes (see [`Numeric::toast_bytes`]).
    pub fn toast_len(&self) -> usize {
        16 + 4
            + 1
            + self
                .big
                .as_ref()
                .map(|m| m.decimal_digits() as usize)
                .unwrap_or(0)
    }

    /// v0.37: raw bytes of this numeric for TOAST compression/chunking:
    /// big-endian unscaled + scale + special discriminant.
    /// v0.63: big-mantissa aware — for big values the exact magnitude
    /// follows as decimal bytes (`unscaled` alone holds only the sign).
    pub fn toast_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(self.toast_len());
        b.extend_from_slice(&self.unscaled.to_be_bytes());
        b.extend_from_slice(&self.scale.to_be_bytes());
        b.push(match self.special {
            NumericSpecial::Finite => 0,
            NumericSpecial::NaN => 1,
            NumericSpecial::PosInf => 2,
            NumericSpecial::NegInf => 3,
        });
        if let Some(mag) = &self.big {
            b.extend_from_slice(mag.to_decimal_string().as_bytes());
        }
        b
    }
}

impl PartialOrd for Numeric {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(Numeric::cmp(self, other))
    }
}

impl Ord for Numeric {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        Numeric::cmp(self, other)
    }
}

// ---------------------------------------------------------------------------
// v0.56: exact decimal arithmetic for `width_bucket` (PG19 semantics).
//
// PG's width_bucket computes the in-range bucket as
// floor((op - b1) / (b2 - b1) * count) + 1 exactly: the regression tests
// prove the float8 variant is not naive float64 arithmetic (e.g.
// width_bucket(0, -1e100::float8, 1, 10) = 10, where float64 would round
// 1e100/(1e100+1) to 1.0 and yield 11). Doing it in f64 also collapses
// huge numerics to infinity and i128 is too small for 1e100-scale
// values, so this section provides the minimal exact machinery: a
// base-1e9 unsigned bignum (`BigUint`) and a signed decimal (`BigDec`:
// sign + magnitude + decimal scale), with comparison, add/sub, small
// multiplication, multiply-by-10^k, schoolbook big multiplication, and
// exact floor division with a 2^31 quotient cap (width_bucket returns
// int4, so a larger quotient is PG's "integer out of range" anyway).
// The width_bucket orchestration itself lives in exec.rs.
// ---------------------------------------------------------------------------

/// v0.56: why `BigDec::parse_decimal` refused a literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecimalParseError {
    /// Not a decimal literal at all.
    Syntax,
    /// Syntactically valid but beyond the supported digit caps (PG also
    /// rejects these: "value overflows numeric format").
    TooBig,
}

/// v0.56: unsigned arbitrary-precision integer, base-1e9 limbs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BigUint {
    /// Little-endian base-1_000_000_000 limbs; canonical form has no
    /// leading zero limbs (zero is the empty vector).
    limbs: Vec<u32>,
}

// v0.93: Hash for the hash-join key. The limb vector is canonical (no
// leading zero limbs), so hashing it is consistent with the derived
// PartialEq — equal BigUints hash equal.
impl std::hash::Hash for BigUint {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.limbs.hash(state);
    }
}

/// v1.70: canonical magnitude for [`Numeric::hash_key`]. The overwhelming
/// majority of exact-numeric hash keys (every `smallint`/`int`/`bigint`,
/// and any `numeric` whose value fits in `i128`) never need a `BigUint`
/// at all — `Small` carries that magnitude as a plain `u128`, with no
/// heap allocation. `Big` is only reached by a `numeric` whose magnitude
/// genuinely exceeds `i128`'s range. `hash_key` guarantees the two never
/// represent the same value: a `Big` magnitude that fits in `u128` is
/// canonicalized down to `Small` before it is returned, so `Eq`/`Hash`
/// stay consistent across both int- and numeric-sourced keys.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NumKeyMag {
    Small(u128),
    Big(BigUint),
}

impl BigUint {
    /// The value zero.
    pub(crate) fn zero() -> Self {
        BigUint { limbs: Vec::new() }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    pub(crate) fn from_u64(mut v: u64) -> Self {
        let mut out = BigUint::zero();
        while v > 0 {
            out.limbs.push((v % 1_000_000_000) as u32);
            v /= 1_000_000_000;
        }
        out
    }

    pub(crate) fn from_u128(mut v: u128) -> Self {
        let mut out = BigUint::zero();
        while v > 0 {
            out.limbs.push((v % 1_000_000_000) as u32);
            v /= 1_000_000_000;
        }
        out
    }

    /// Parse an all-digit string (no sign, point, or exponent); leading
    /// zeros are fine. Linear time: each 9-digit chunk taken from the
    /// right end is exactly one limb.
    pub(crate) fn from_decimal_str(s: &str) -> Self {
        let bytes = s.as_bytes();
        let mut limbs = Vec::new();
        let mut end = bytes.len();
        while end > 0 {
            let start = end.saturating_sub(9);
            let mut v: u32 = 0;
            for &b in &bytes[start..end] {
                v = v * 10 + (b - b'0') as u32;
            }
            limbs.push(v);
            end = start;
        }
        let mut out = BigUint { limbs };
        out.normalize();
        out
    }

    pub(crate) fn cmp(&self, other: &BigUint) -> std::cmp::Ordering {
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for (a, b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
            if a != b {
                return a.cmp(b);
            }
        }
        std::cmp::Ordering::Equal
    }

    /// self += other.
    pub(crate) fn add_assign(&mut self, other: &BigUint) {
        if other.is_zero() {
            return;
        }
        if self.limbs.len() < other.limbs.len() {
            self.limbs.resize(other.limbs.len(), 0);
        }
        let mut carry: u64 = 0;
        for (i, &o) in other.limbs.iter().enumerate() {
            let cur = self.limbs[i] as u64 + o as u64 + carry;
            self.limbs[i] = (cur % 1_000_000_000) as u32;
            carry = cur / 1_000_000_000;
        }
        let mut i = other.limbs.len();
        while carry > 0 {
            if i == self.limbs.len() {
                self.limbs.push(0);
            }
            let cur = self.limbs[i] as u64 + carry;
            self.limbs[i] = (cur % 1_000_000_000) as u32;
            carry = cur / 1_000_000_000;
            i += 1;
        }
    }

    /// self -= other; requires self >= other.
    pub(crate) fn sub_assign(&mut self, other: &BigUint) {
        debug_assert!(self.cmp(other) != std::cmp::Ordering::Less);
        let mut borrow: i64 = 0;
        for i in 0..self.limbs.len() {
            let o = if i < other.limbs.len() {
                other.limbs[i] as i64
            } else {
                0
            };
            let cur = self.limbs[i] as i64 - o - borrow;
            if cur < 0 {
                self.limbs[i] = (cur + 1_000_000_000) as u32;
                borrow = 1;
            } else {
                self.limbs[i] = cur as u32;
                borrow = 0;
            }
        }
        debug_assert!(borrow == 0);
        self.normalize();
    }

    /// self *= m.
    pub(crate) fn mul_small_assign(&mut self, m: u64) {
        if m == 0 || self.is_zero() {
            self.limbs.clear();
            return;
        }
        if m == 1 {
            return;
        }
        let mut carry: u128 = 0;
        for limb in self.limbs.iter_mut() {
            let cur = *limb as u128 * m as u128 + carry;
            *limb = (cur % 1_000_000_000) as u32;
            carry = cur / 1_000_000_000;
        }
        while carry > 0 {
            self.limbs.push((carry % 1_000_000_000) as u32);
            carry /= 1_000_000_000;
        }
    }

    /// self *= 10^k.
    pub(crate) fn mul_pow10_assign(&mut self, k: u32) {
        if self.is_zero() || k == 0 {
            return;
        }
        let r = k % 9;
        if r > 0 {
            self.mul_small_assign(10u64.pow(r));
        }
        // A base-1e9 limb shift multiplies by 10^(9q).
        let q = (k / 9) as usize;
        if q > 0 {
            let mut limbs = vec![0u32; q];
            limbs.append(&mut self.limbs);
            self.limbs = limbs;
        }
    }

    /// self /= d, rounding down (d <= 1_000_000_000).
    pub(crate) fn div_small_assign(&mut self, d: u32) {
        debug_assert!(d > 0 && d <= 1_000_000_000);
        let mut rem: u64 = 0;
        for i in (0..self.limbs.len()).rev() {
            let cur = rem * 1_000_000_000 + self.limbs[i] as u64;
            self.limbs[i] = (cur / d as u64) as u32;
            rem = cur % d as u64;
        }
        self.normalize();
    }

    /// v0.63: exact decimal rendering of the magnitude (no leading
    /// zeros; `"0"` for zero). Repeated short division by 10^9,
    /// collecting 9-digit groups — quadratic in the digit count, but
    /// only used for display/serialization of big numerics.
    pub(crate) fn to_decimal_string(&self) -> String {
        if self.is_zero() {
            return "0".to_string();
        }
        // v0.64: limbs are already base-1e9, so decimal rendering is a
        // direct per-limb format (O(limbs)); the old repeated-division
        // loop was O(limbs^2) and took seconds for 10^131071-class
        // values.
        let mut out = String::new();
        let mut it = self.limbs.iter().rev();
        out.push_str(&it.next().unwrap_or(&0).to_string());
        for l in it {
            out.push_str(&format!("{:09}", l));
        }
        out
    }

    /// If self is an exact power of 10, return k with self == 10^k.
    /// Zero is not a power of 10. Base-1e9 limbs make this O(limbs):
    /// a power of 10 has exactly one nonzero limb, itself 10^r.
    /// v0.64: feeds `power_int`'s fast path for 10^131071-class inputs.
    pub(crate) fn as_pow10(&self) -> Option<u32> {
        let mut k = 0u32;
        let mut seen = false;
        for &l in &self.limbs {
            if l == 0 {
                k += 9;
                continue;
            }
            if seen {
                return None;
            }
            seen = true;
            k += match l {
                1 => 0,
                10 => 1,
                100 => 2,
                1000 => 3,
                10000 => 4,
                100000 => 5,
                1000000 => 6,
                10000000 => 7,
                100000000 => 8,
                _ => return None,
            };
        }
        if seen { Some(k) } else { None }
    }

    /// Divide by 10^k, returning (quotient, remainder), in O(limbs).
    /// v0.64: the bitwise `div_rem` never finishes for 10^131071-class
    /// divisors (the huge-`generate_series` test divides by exactly
    /// 10^131071); dividing by a power of ten is a digit shift.
    pub(crate) fn div_rem_pow10(&self, k: u32) -> (BigUint, BigUint) {
        if self.is_zero() || k == 0 {
            return (self.clone(), BigUint::zero());
        }
        let full = (k / 9) as usize;
        let part = k % 9;
        // Step 1: divide by 10^part with one exact top-down limb pass.
        let mut q = self.clone();
        let mut rem: u64 = 0;
        if part > 0 {
            let d = 10u32.pow(part);
            for i in (0..q.limbs.len()).rev() {
                let cur = rem * 1_000_000_000 + q.limbs[i] as u64;
                q.limbs[i] = (cur / d as u64) as u32;
                rem = cur % d as u64;
            }
            q.normalize();
        }
        // Step 2: split q's limbs at `full`; the low limbs are the
        // high part of the remainder, scaled back by 10^part.
        let (q_limbs, r_lo) = if full >= q.limbs.len() {
            (Vec::new(), q.limbs.clone())
        } else {
            (q.limbs[full..].to_vec(), q.limbs[..full].to_vec())
        };
        // remainder = r_lo * 10^part + rem
        let mut r_out = BigUint { limbs: r_lo };
        if part > 0 {
            r_out.mul_small_assign(10u32.pow(part) as u64);
        }
        if rem > 0 {
            r_out.add_small_assign(rem as u32);
        }
        r_out.normalize();
        (BigUint { limbs: q_limbs }, r_out)
    }

    /// Full product (schoolbook O(n*m)). The u128 accumulator is far
    /// wider than any entry can reach: each entry sums at most
    /// min(len) products below 1e18 plus carries.
    pub(crate) fn mul(&self, other: &BigUint) -> BigUint {
        if self.is_zero() || other.is_zero() {
            return BigUint::zero();
        }
        let mut acc = vec![0u128; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            for (j, &b) in other.limbs.iter().enumerate() {
                acc[i + j] += a as u128 * b as u128;
            }
        }
        let mut limbs = Vec::with_capacity(acc.len() + 1);
        let mut carry: u128 = 0;
        for v in acc {
            let cur = v + carry;
            limbs.push((cur % 1_000_000_000) as u32);
            carry = cur / 1_000_000_000;
        }
        while carry > 0 {
            limbs.push((carry % 1_000_000_000) as u32);
            carry /= 1_000_000_000;
        }
        let mut out = BigUint { limbs };
        out.normalize();
        out
    }

    /// Exact floor(self / other); requires other > 0. Returns None when
    /// the quotient reaches 2^31 — width_bucket returns int4, so the
    /// caller reports PG's "integer out of range" instead. At most 31
    /// halving steps, each one schoolbook multiply plus a comparison.
    pub(crate) fn floor_div_bounded(&self, other: &BigUint) -> Option<BigUint> {
        debug_assert!(!other.is_zero());
        // quotient >= 2^31  <=>  self >= other * 2^31.
        let mut limit = other.clone();
        limit.mul_small_assign(1u64 << 31);
        if self.cmp(&limit) != std::cmp::Ordering::Less {
            return None;
        }
        let mut lo = BigUint::zero();
        let mut hi = BigUint::from_u64(1u64 << 31);
        // Invariant: lo*other <= self < hi*other.
        for _ in 0..31 {
            let mut mid = lo.clone();
            mid.add_assign(&hi);
            mid.div_small_assign(2);
            if mid.mul(other).cmp(self) != std::cmp::Ordering::Greater {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some(lo)
    }

    /// Value as u64; None when it does not fit (only used on bounded
    /// quotients, which always fit).
    pub(crate) fn to_u64(&self) -> Option<u64> {
        let mut v: u64 = 0;
        for &limb in self.limbs.iter().rev() {
            v = v.checked_mul(1_000_000_000)?.checked_add(limb as u64)?;
        }
        Some(v)
    }

    /// Value as u128; None when it does not fit. Used by
    /// [`Numeric::hash_key`] to canonicalize a big-mantissa magnitude
    /// back down to [`NumKeyMag::Small`] whenever it fits, so it still
    /// hashes/compares equal to the same value represented without a
    /// `BigUint` (see that function).
    pub(crate) fn to_u128(&self) -> Option<u128> {
        let mut v: u128 = 0;
        for &limb in self.limbs.iter().rev() {
            v = v.checked_mul(1_000_000_000)?.checked_add(limb as u128)?;
        }
        Some(v)
    }

    /// Value as i128; None when it does not fit.
    pub(crate) fn to_i128(&self) -> Option<i128> {
        let mut v: i128 = 0;
        for &limb in self.limbs.iter().rev() {
            v = v.checked_mul(1_000_000_000)?.checked_add(limb as i128)?;
        }
        Some(v)
    }

    /// v0.61: decimal digit count of the value (0 for zero).
    pub(crate) fn decimal_digits(&self) -> u32 {
        let mut top_idx: Option<usize> = None;
        for (i, &l) in self.limbs.iter().enumerate() {
            if l != 0 {
                top_idx = Some(i);
            }
        }
        let i = match top_idx {
            Some(i) => i,
            None => return 0,
        };
        let mut d = 0u32;
        let mut t = self.limbs[i];
        while t > 0 {
            d += 1;
            t /= 10;
        }
        d + 9 * i as u32
    }

    /// self += v for a small v < 1_000_000_000.
    fn add_small_assign(&mut self, v: u32) {
        debug_assert!(v < 1_000_000_000);
        if v == 0 {
            return;
        }
        let mut carry = v as u64;
        let mut i = 0;
        while carry > 0 {
            if i == self.limbs.len() {
                self.limbs.push(0);
            }
            let cur = self.limbs[i] as u64 + carry;
            self.limbs[i] = (cur % 1_000_000_000) as u32;
            carry = cur / 1_000_000_000;
            i += 1;
        }
    }

    /// Quotient and remainder; requires other > 0. Binary long division:
    /// the dividend's bits are extracted MSB-first by repeated halving
    /// (base-1e9 limbs are not bit-addressable, so no per-bit indexing),
    /// then the classic shift-subtract loop runs on whole-BigUint
    /// doubling. O(bits^2) limb ops; dividends here are at most a few
    /// thousand bits.
    pub(crate) fn div_rem(&self, other: &BigUint) -> (BigUint, BigUint) {
        debug_assert!(!other.is_zero());
        if self.cmp(other) == std::cmp::Ordering::Less {
            return (BigUint::zero(), self.clone());
        }
        // v0.90: Knuth Algorithm D (TAOCP 4.3.1) in base 1e9. The old
        // bit-by-bit long division was O(bits^2) limb ops with a
        // per-bit allocation; Algorithm D is O(n*m) with a tiny
        // constant and no allocation in the inner loop (~1000x faster
        // on 200-digit numerics: the numeric LN range-reduction spent
        // ~1.6s per call in the old div_rem). Results are
        // bit-identical to the old implementation (differential test
        // `div_rem_knuth_matches_bitwise` below, plus the q*v+r==self
        // / r<other invariant on random inputs).
        const B: u64 = 1_000_000_000;
        // Single-limb divisor: the O(n) schoolbook path.
        if other.limbs.len() == 1 {
            let (q, r) = self.div_rem_small(other.limbs[0]);
            let rem = if r == 0 {
                BigUint::zero()
            } else {
                BigUint { limbs: vec![r] }
            };
            return (q, rem);
        }
        let n = other.limbs.len(); // >= 2
        let m = self.limbs.len() - n; // >= 0: self >= other, both normalized
        // D1: normalize. d = floor(B / (v[n-1] + 1)) >= 1; multiplying
        // u and v by d makes v[n-1] >= B/2 without growing v past n
        // limbs (d * (v[n-1] + 1) <= B).
        let d = B / (other.limbs[n - 1] as u64 + 1);
        debug_assert!(d >= 1);
        let mut v = vec![0u64; n];
        {
            let mut carry: u64 = 0;
            for (i, &limb) in other.limbs.iter().enumerate() {
                let t = limb as u64 * d + carry;
                v[i] = t % B;
                carry = t / B;
            }
            debug_assert!(carry == 0);
        }
        let mut u = vec![0u64; m + n + 1];
        {
            let mut carry: u64 = 0;
            for (i, &limb) in self.limbs.iter().enumerate() {
                let t = limb as u64 * d + carry;
                u[i] = t % B;
                carry = t / B;
            }
            u[self.limbs.len()] = carry;
        }
        debug_assert!(v[n - 1] >= B / 2);
        let mut q = vec![0u32; m + 1];
        // D2: j = m ..= 0.
        for j in (0..=m).rev() {
            // D3: qhat = (u[j+n]*B + u[j+n-1]) / v[n-1], corrected.
            // u[j+n] < B and v[n-1] >= B/2, so the numerator < B^2
            // and every product below < B^2 = 1e18 < 2^63.
            let num = u[j + n] * B + u[j + n - 1];
            let mut qhat = num / v[n - 1];
            let mut rhat = num % v[n - 1];
            while qhat >= B || qhat * v[n - 2] > B * rhat + u[j + n - 2] {
                qhat -= 1;
                rhat += v[n - 1];
                if rhat >= B {
                    break;
                }
            }
            // D4+D5: u[j..=j+n] -= qhat * v[0..n], unsigned base-B
            // subtract with borrow (all u64; p < B^2 + B + 2).
            let mut borrow: u64 = 0;
            for i in 0..n {
                let p = qhat * v[i] + borrow;
                let p_lo = p % B;
                let p_hi = p / B;
                let uj = u[j + i];
                // Base-B digit subtract (NOT wrapping_sub: the digit
                // base is 1e9, not 2^64).
                if uj >= p_lo {
                    u[j + i] = uj - p_lo;
                    borrow = p_hi;
                } else {
                    u[j + i] = uj + B - p_lo;
                    borrow = p_hi + 1;
                }
            }
            // D6: add back while the (n+1)-limb segment is negative.
            // qhat exceeds the true digit by at most 2 (Knuth Thm A),
            // so this runs at most twice; the loop form is bulletproof
            // regardless. On exit the top limb is exactly 0.
            let mut qq = qhat;
            let mut top = u[j + n] as i64 - borrow as i64;
            while top < 0 {
                let mut carry: u64 = 0;
                for i in 0..n {
                    let s = u[j + i] + v[i] + carry;
                    u[j + i] = s % B;
                    carry = s / B;
                }
                top += carry as i64;
                qq -= 1;
            }
            u[j + n] = top as u64;
            debug_assert!(qq < B);
            q[j] = qq as u32;
        }
        // D8: unnormalize the remainder: u[0..n] / d (exact).
        let mut rem = vec![0u32; n];
        {
            let mut carry: u64 = 0;
            for i in (0..n).rev() {
                let cur = carry * B + u[i];
                rem[i] = (cur / d) as u32;
                carry = cur % d;
            }
            debug_assert!(carry == 0);
        }
        let mut qout = BigUint { limbs: q };
        qout.normalize();
        let mut rout = BigUint { limbs: rem };
        rout.normalize();
        (qout, rout)
    }

    /// v0.67: exact value as u32; None when it does not fit. Used to
    /// select the O(n) single-limb division fast path.
    pub(crate) fn to_u32(&self) -> Option<u32> {
        if self.limbs.is_empty() {
            return Some(0);
        }
        if self.limbs.len() > 1 {
            return None;
        }
        Some(self.limbs[0])
    }

    /// v0.67: quotient and remainder for a small (u32) divisor; requires
    /// `d > 0`. Single most-significant-limb-first pass, O(limbs) —
    /// the bit-by-bit [`BigUint::div_rem`] is O(bits^2) limb ops and
    /// hangs on 100k+-digit dividends (e.g. the numeric `lcm` path's
    /// exact division by a tiny gcd). Results are bit-identical to
    /// `div_rem`.
    pub(crate) fn div_rem_small(&self, d: u32) -> (BigUint, u32) {
        debug_assert!(d > 0);
        let mut q_limbs = Vec::with_capacity(self.limbs.len());
        let mut rem: u64 = 0;
        for &limb in self.limbs.iter().rev() {
            let cur = rem * 1_000_000_000 + limb as u64;
            q_limbs.push((cur / d as u64) as u32);
            rem = cur % d as u64;
        }
        q_limbs.reverse();
        let mut q = BigUint { limbs: q_limbs };
        q.normalize();
        (q, rem as u32)
    }
}

/// v0.56: exact signed decimal: value = (-1)^neg * mag * 10^(-scale).
/// Zero is always non-negative with an empty magnitude.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BigDec {
    neg: bool,
    mag: BigUint,
    scale: i32,
}

impl BigDec {
    /// Digit caps for `parse_decimal`, mirroring `Numeric::parse`'s
    /// 131072-digit / 200000-scale limits so adversarial literals stay
    /// cheap (PG rejects them with "value overflows numeric format").
    const MAX_DIGITS: usize = 200_000;
    const MAX_SCALE: i32 = 200_000;

    pub(crate) fn zero() -> Self {
        BigDec {
            neg: false,
            mag: BigUint::zero(),
            scale: 0,
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.mag.is_zero()
    }

    /// Canonicalize (-0 becomes +0).
    fn normalize(mut self) -> Self {
        if self.mag.is_zero() {
            self.neg = false;
        }
        self
    }

    /// |self.scale - other.scale| as u32 for limb padding. All
    /// constructors cap |scale| (parse: 200000, f64: 1074), so this
    /// cannot overflow in practice; the expect documents the invariant.
    fn scale_pad(a: i32, b: i32) -> u32 {
        let d = (a as i64 - b as i64).unsigned_abs();
        u32::try_from(d).expect("width_bucket scale difference is bounded")
    }

    /// Exact conversion from i64.
    pub(crate) fn from_i64(v: i64) -> Self {
        BigDec {
            neg: v < 0,
            mag: BigUint::from_u64(v.unsigned_abs()),
            scale: 0,
        }
        .normalize()
    }

    /// Exact conversion from a finite Numeric; None for NaN/infinity.
    /// v0.63: big-mantissa aware — with the sign convention
    /// (`unscaled` holds the sign when `big` is `Some`), `neg` and
    /// [`Numeric::mag`] read the value exactly.
    pub(crate) fn from_numeric(n: &Numeric) -> Option<Self> {
        if n.special != NumericSpecial::Finite {
            return None;
        }
        Some(
            BigDec {
                neg: n.unscaled < 0,
                mag: n.mag(),
                scale: n.scale,
            }
            .normalize(),
        )
    }

    /// Parse `[+-]?digits[.digits][e[+-]digits]`. Fallback for literals
    /// `Numeric::parse` rejects with Overflow (huge digit counts); PG
    /// caps such inputs too, so anything beyond the caps is TooBig.
    pub(crate) fn parse_decimal(s: &str) -> Result<Self, DecimalParseError> {
        let s = s.trim();
        let (neg, s) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        let (mant_raw, exp_raw) = match s.find(['e', 'E']) {
            Some(i) => (&s[..i], Some(&s[i + 1..])),
            None => (s, None),
        };
        // v0.25-style `_` digit separators (PG 16+), validated per part
        // exactly like Numeric::parse.
        let exp_clean;
        let exp_str = match exp_raw {
            Some(e) => {
                // v0.59: PG19 underscore rules, like Numeric::parse.
                exp_clean = strip_underscores_strict(e).ok_or(DecimalParseError::Syntax)?;
                Some(exp_clean.as_str())
            }
            None => None,
        };
        let (int_raw, frac_raw) = match mant_raw.find('.') {
            Some(i) => (&mant_raw[..i], &mant_raw[i + 1..]),
            None => (mant_raw, ""),
        };
        let int_clean = strip_underscores_opt_strict(int_raw).ok_or(DecimalParseError::Syntax)?;
        let frac_clean = strip_underscores_opt_strict(frac_raw).ok_or(DecimalParseError::Syntax)?;
        let (int_part, frac_part) = (int_clean.as_str(), frac_clean.as_str());
        let exp: i32 = match exp_str {
            Some(e) => e.parse().map_err(|_| DecimalParseError::Syntax)?,
            None => 0,
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(DecimalParseError::Syntax);
        }
        if int_part.len() + frac_part.len() > Self::MAX_DIGITS {
            return Err(DecimalParseError::TooBig);
        }
        // value = digits * 10^(exp - frac_len)
        let scale = frac_part.len() as i64 - exp as i64;
        if scale.abs() > Self::MAX_SCALE as i64 {
            return Err(DecimalParseError::TooBig);
        }
        let mut digits = String::with_capacity(int_part.len() + frac_part.len());
        digits.push_str(int_part);
        digits.push_str(frac_part);
        let mut mag = BigUint::from_decimal_str(&digits);
        let scale = if scale < 0 {
            mag.mul_pow10_assign((-scale) as u32);
            0
        } else {
            scale as i32
        };
        Ok(BigDec { neg, mag, scale }.normalize())
    }

    /// Signed comparison.
    pub(crate) fn cmp(&self, other: &BigDec) -> std::cmp::Ordering {
        if self.is_zero() && other.is_zero() {
            return std::cmp::Ordering::Equal;
        }
        if self.neg != other.neg {
            return if self.neg {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        let ord = if self.scale == other.scale {
            self.mag.cmp(&other.mag)
        } else if self.scale > other.scale {
            let mut padded = other.mag.clone();
            padded.mul_pow10_assign(Self::scale_pad(self.scale, other.scale));
            self.mag.cmp(&padded)
        } else {
            let mut padded = self.mag.clone();
            padded.mul_pow10_assign(Self::scale_pad(other.scale, self.scale));
            padded.cmp(&other.mag)
        };
        if self.neg { ord.reverse() } else { ord }
    }

    /// Signed subtraction.
    pub(crate) fn sub(&self, other: &BigDec) -> BigDec {
        let (mut ma, mut mb) = (self.mag.clone(), other.mag.clone());
        let scale = if self.scale >= other.scale {
            mb.mul_pow10_assign(Self::scale_pad(self.scale, other.scale));
            self.scale
        } else {
            ma.mul_pow10_assign(Self::scale_pad(other.scale, self.scale));
            other.scale
        };
        if self.neg == other.neg {
            match ma.cmp(&mb) {
                std::cmp::Ordering::Equal => BigDec::zero(),
                std::cmp::Ordering::Greater => {
                    ma.sub_assign(&mb);
                    BigDec {
                        neg: self.neg,
                        mag: ma,
                        scale,
                    }
                    .normalize()
                }
                std::cmp::Ordering::Less => {
                    mb.sub_assign(&ma);
                    BigDec {
                        neg: !self.neg,
                        mag: mb,
                        scale,
                    }
                    .normalize()
                }
            }
        } else {
            ma.add_assign(&mb);
            BigDec {
                neg: self.neg,
                mag: ma,
                scale,
            }
            .normalize()
        }
    }

    /// Magnitude accessor for the bucket computation in exec.rs.
    pub(crate) fn mag(&self) -> &BigUint {
        &self.mag
    }

    /// Scale accessor for the bucket computation in exec.rs.
    pub(crate) fn scale(&self) -> i32 {
        self.scale
    }
}

// ---------------------------------------------------------------------------
// v0.61: BigDec helpers for PG19 `power_var_int` (exact integer-exponent
// power with adaptive working precision) and the numeric gcd/lcm
// Euclidean algorithm.
// ---------------------------------------------------------------------------

impl BigDec {
    /// The value one.
    pub(crate) fn one() -> Self {
        BigDec::from_i64(1)
    }

    /// Decimal-digit count of the integer part (`digits(mag) - scale`),
    /// mirroring PG's `weight * 4 + 4` bound in `power_var_int`.
    pub(crate) fn int_digits(&self) -> i64 {
        self.mag.decimal_digits() as i64 - self.scale as i64
    }

    /// Round to `rscale` fractional digits, half away from zero
    /// (PG's `round_var`). Widening (`rscale >= scale`) zero-pads and
    /// never fails.
    pub(crate) fn round_to_scale(mut self, rscale: i32) -> BigDec {
        if rscale >= self.scale {
            let pad = (rscale - self.scale) as u32;
            self.mag.mul_pow10_assign(pad);
            self.scale = rscale;
            return self.normalize();
        }
        let drop = self.scale as i64 - rscale as i64;
        // Defensive: a drop this large always rounds to zero at any
        // non-negative rscale; avoids building a gigantic 10^drop.
        if drop > 1_000_000 {
            return BigDec::zero();
        }
        let mut pow10 = BigUint::from_u64(1);
        pow10.mul_pow10_assign(drop as u32);
        let (mut q, r) = self.mag.div_rem(&pow10);
        // Half away from zero: 2*r >= pow10 rounds up.
        let mut twice = r.clone();
        twice.add_assign(&r);
        if twice.cmp(&pow10) != std::cmp::Ordering::Less {
            q.add_small_assign(1);
        }
        BigDec {
            neg: self.neg,
            mag: q,
            scale: rscale,
        }
        .normalize()
    }

    /// Exact product, then [`BigDec::round_to_scale`] to `rscale`
    /// (PG's `mul_var(..., rscale)`).
    pub(crate) fn mul_round(&self, other: &BigDec, rscale: i32) -> BigDec {
        let mag = self.mag.mul(&other.mag);
        let scale =
            (self.scale as i64 + other.scale as i64).clamp(i32::MIN as i64, i32::MAX as i64);
        BigDec {
            neg: self.neg != other.neg,
            mag,
            scale: scale as i32,
        }
        .normalize()
        .round_to_scale(rscale)
    }

    /// Exact product (no rounding).
    pub(crate) fn mul_exact(&self, other: &BigDec) -> Option<BigDec> {
        let mag = self.mag.mul(&other.mag);
        let scale =
            (self.scale as i64 + other.scale as i64).clamp(i32::MIN as i64, i32::MAX as i64);
        Some(
            BigDec {
                neg: self.neg != other.neg,
                mag,
                scale: scale as i32,
            }
            .normalize(),
        )
    }

    /// `1/self` rounded to `rscale` fractional digits, half away from
    /// zero (PG's `div_var(&const_one, x, rscale)`). None for zero.
    pub(crate) fn recip_round(&self, rscale: i32) -> Option<BigDec> {
        if self.mag.is_zero() {
            return None;
        }
        // Normalize a negative scale away: 1/(mag*10^-scale).
        let mut mag = self.mag.clone();
        let mut scale = self.scale;
        if scale < 0 {
            mag.mul_pow10_assign((-scale) as u32);
            scale = 0;
        }
        // 1/x = 10^scale / mag; want round(10^(scale+rscale) / mag).
        // Compute one extra digit, then round half away from zero.
        let t = scale as i64 + rscale as i64 + 1;
        debug_assert!(t >= 1);
        if t > 1_000_000 {
            return None;
        }
        let mut num = BigUint::from_u64(1);
        num.mul_pow10_assign(t as u32);
        let (q, _r) = num.div_rem(&mag);
        let ten = BigUint::from_u64(10);
        let (mut qi, digit) = q.div_rem(&ten);
        if digit.to_u64().unwrap_or(0) >= 5 {
            qi.add_small_assign(1);
        }
        Some(
            BigDec {
                neg: self.neg,
                mag: qi,
                scale: rscale,
            }
            .normalize(),
        )
    }

    /// Exact remainder (`self mod other`), result scale
    /// `max(self.scale, other.scale)` like PG's `mod_var`. The caller
    /// guarantees `other` is non-zero.
    /// v0.67: small divisors take the O(n) single-limb fast path —
    /// the bit-by-bit `div_rem` hangs on 100k+-digit dividends (the
    /// numeric `lcm`/`gcd` Euclidean loop hit this).
    pub(crate) fn rem(&self, other: &BigDec) -> BigDec {
        debug_assert!(!other.mag.is_zero());
        let s = self.scale.max(other.scale);
        let mut a = self.mag.clone();
        a.mul_pow10_assign((s - self.scale) as u32);
        let mut b = other.mag.clone();
        b.mul_pow10_assign((s - other.scale) as u32);
        let r = match b.to_u32() {
            Some(d) => BigUint::from_u64(a.div_rem_small(d).1 as u64),
            None => a.div_rem(&b).1,
        };
        BigDec {
            neg: self.neg,
            mag: r,
            scale: s,
        }
        .normalize()
    }

    /// Exact division; the caller guarantees `other` divides `self`
    /// (PG's `div_var(x, gcd, 0, exact=true)` in `numeric_lcm`).
    /// None on a zero divisor or an inexact result.
    /// v0.67: small divisors take the O(n) single-limb fast path (see
    /// `rem`); plus an exact digit-count short-circuit — the quotient
    /// has at most `digits(self) - digits(other) + 1` digits, so past
    /// PG's 131072-digit numeric format limit we return None (the
    /// caller raises 22003) without running the division at all.
    pub(crate) fn div_exact(&self, other: &BigDec) -> Option<BigDec> {
        if other.mag.is_zero() {
            return None;
        }
        // self/other = (ma/mb) * 10^(sb-sa).
        let (num, den) = if other.scale >= self.scale {
            let mut num = self.mag.clone();
            num.mul_pow10_assign((other.scale - self.scale) as u32);
            (num, other.mag.clone())
        } else {
            let mut den = other.mag.clone();
            den.mul_pow10_assign((self.scale - other.scale) as u32);
            (self.mag.clone(), den)
        };
        if num.decimal_digits() > den.decimal_digits() + 131_071 {
            // The exact quotient is guaranteed past PG's 131072-digit
            // format limit (PG19 `make_result` raises 22003 there).
            return None;
        }
        let (q, r) = match den.to_u32() {
            Some(d) => {
                let (qq, rr) = num.div_rem_small(d);
                (qq, BigUint::from_u64(rr as u64))
            }
            None => num.div_rem(&den),
        };
        if !r.is_zero() {
            return None;
        }
        Some(
            BigDec {
                neg: self.neg != other.neg,
                mag: q,
                scale: 0,
            }
            .normalize(),
        )
    }

    /// Convert to [`Numeric`]; None when the magnitude exceeds i128
    /// (PG raises 22003 "value overflows numeric format").
    /// v0.67: test-only now — production paths use the 131072-digit
    /// [`Numeric::from_bigdec_exact`] instead of the i128 narrowing.
    #[cfg(test)]
    pub(crate) fn to_numeric(&self) -> Option<Numeric> {
        let mag = self.mag.to_i128()?;
        let unscaled = if self.neg { mag.checked_neg()? } else { mag };
        Some(Numeric::new(unscaled, self.scale))
    }
}

// ---------------------------------------------------------------------------
// v0.62: PG19 transcendental numerics — `sqrt_var`, `exp_var`, `ln_var`,
// `log_var` and the fractional path of `power_var`.
//
// Implemented on the arbitrary-precision `BigDec` following PG19's own
// algorithms and result-scale selection:
//   sqrt: Newton iteration with ~20 guard digits, then PG half-away
//         rounding (agrees with PG's exact digit-by-digit `sqrt_var`).
//   exp:  argument halving to ~±0.01, Taylor series, repeated squaring.
//   ln:   repeated square-root reduction into (0.9, 1.1), then the
//         z + z^3/3 + z^5/5 + ... series with z = (x-1)/(x+1).
//   log:  two separately-scaled natural logarithms, divided.
//   power (fractional): exp(exp * ln(|base|)) with adaptive precision.
//
// The final value converts back to `Numeric` via the v0.63
// big-mantissa extension; only past PG's 131072-digit format limit
// is 22003 "value overflows numeric format".
// ---------------------------------------------------------------------------

/// v0.62: outcome of PG19 `exp_var` (and the exp step of `power_var`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExpOutcome {
    /// Finite result, rounded to the requested result scale.
    Finite(BigDec),
    /// Underflow: PG returns zero with dscale = rscale.
    Underflow,
    /// Overflow: PG raises 22003 "value overflows numeric format".
    Overflow,
}

/// v0.62: failure modes of PG19 `log_var`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogError {
    /// 22003 "value overflows numeric format".
    Overflow,
    /// 22012 "division by zero" (logarithm base 1).
    DivisionByZero,
}

/// v0.62: failure modes of the fractional path of PG19 `power_var`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerFracError {
    /// 22003 "value overflows numeric format".
    Overflow,
    /// 2201F "a negative number raised to a non-integer power yields a
    /// complex result".
    NegativeBase,
}

/// v0.62: PG19 `weight * DEC_DIGITS` (DEC_DIGITS = 4): the decimal
/// weight of the leading digit, rounded down to a multiple of 4.
/// Zero maps to 0, matching PG's normalized zero.
pub(crate) fn dec_w4(v: &BigDec) -> i64 {
    if v.mag.is_zero() {
        return 0;
    }
    let dec_w = v.mag.decimal_digits() as i64 - 1 - v.scale as i64;
    dec_w.div_euclid(4) * 4
}

/// v0.62: decimal digit count of a nonzero u32.
fn decimal_digits_u32(mut v: u32) -> u32 {
    debug_assert!(v > 0);
    let mut d = 0;
    while v > 0 {
        v /= 10;
        d += 1;
    }
    d
}

/// v0.62: leading `k` (1 <= k <= 8) decimal digits of a nonzero limb
/// slice, as a u64.
fn leading_decimal_digits(limbs: &[u32], k: u32) -> u64 {
    debug_assert!(k >= 1 && k <= 8 && !limbs.is_empty());
    let n = limbs.len();
    let d0 = decimal_digits_u32(limbs[n - 1]);
    if d0 >= k {
        (limbs[n - 1] / 10u32.pow(d0 - k)) as u64
    } else {
        // d0 < k <= 8 < d0 + 9, and d0 < k implies n >= 2.
        let need = k - d0;
        limbs[n - 1] as u64 * 10u64.pow(need) + (limbs[n - 2] / 10u32.pow(9 - need)) as u64
    }
}

/// v0.62: PG19 `estimate_ln_dweight` — the estimated decimal weight of
/// `ln(v)` for positive `v` (0 for non-positive input, which callers
/// reject separately). Uses the first two base-10000 digits as an f64,
/// exactly as PG does.
pub(crate) fn estimate_ln_dweight(v: &BigDec) -> i64 {
    if v.neg || v.mag.is_zero() {
        return 0;
    }
    // Near 1 (0.9 <= v <= 1.1), PG uses the decimal weight of (v - 1).
    let nine_tenths = BigDec::from_i64(9).div_small_round(10, 1);
    let eleven_tenths = BigDec::from_i64(11).div_small_round(10, 1);
    if let (Some(lo), Some(hi)) = (nine_tenths, eleven_tenths) {
        if v.cmp(&lo) != std::cmp::Ordering::Less && v.cmp(&hi) != std::cmp::Ordering::Greater {
            let x = v.sub(&BigDec::one());
            if x.mag.is_zero() {
                return 0;
            }
            return x.mag.decimal_digits() as i64 - 1 - x.scale as i64;
        }
    }
    // General case: v ~= D * 10^dweight with D holding PG's first two
    // base-10000 digits (d10 + 4 decimal digits); ln(v) ~= ln(D) +
    // dweight * ln(10). The C `(int)` truncates toward zero, as does
    // Rust's `as`.
    let t = v.mag.decimal_digits() as i64;
    let d10 = (t - 1) % 4 + 1;
    let k = t.min(d10 + 4) as u32;
    let d = leading_decimal_digits(&v.mag.limbs, k);
    let dweight = t - k as i64 - v.scale as i64;
    let ln_approx = (d as f64).ln() + dweight as f64 * 2.302585092994046;
    ln_approx.abs().log10() as i64
}

impl BigDec {
    /// v0.62: exact negation.
    pub(crate) fn neg(&self) -> BigDec {
        let mut r = self.clone();
        if !r.mag.is_zero() {
            r.neg = !r.neg;
        }
        r
    }

    /// v0.62: exact sum.
    pub(crate) fn add(&self, other: &BigDec) -> BigDec {
        self.sub(&other.neg())
    }

    /// v0.62: `self / other` rounded to `rscale` fractional digits,
    /// half away from zero (PG19 `div_var` with round=true).
    /// None on division by zero.
    /// v0.64: divide by the exact power of ten 10^k, rounding the
    /// quotient to `rscale` fractional digits (half away from zero),
    /// in O(limbs). `round=false` selects PG div()'s truncation toward
    /// zero instead. Avoids the O(bits^2) bitwise long division that
    /// never finishes for 10^131071-class divisors.
    pub(crate) fn div_pow10(&self, k: u32, rscale: i32, round: bool) -> Option<BigDec> {
        // quotient = mag * 10^shift at scale rscale.
        let shift = rscale as i64 - self.scale as i64 - k as i64;
        let mut q = self.mag.clone();
        if shift >= 0 {
            q.mul_pow10_assign(u32::try_from(shift).ok()?);
        } else {
            let d = u32::try_from(-shift).ok()?;
            let (qq, r) = q.div_rem_pow10(d);
            q = qq;
            if round && !r.is_zero() {
                // Half away from zero: round up iff 2r >= 10^d,
                // i.e. r >= 5 * 10^(d-1); d >= 1 on this branch.
                let mut half = BigUint::from_u64(5);
                half.mul_pow10_assign(d - 1);
                if r.cmp(&half) != std::cmp::Ordering::Less {
                    q.add_small_assign(1);
                }
            }
        }
        Some(
            BigDec {
                neg: self.neg && !q.is_zero(),
                mag: q,
                scale: rscale,
            }
            .normalize(),
        )
    }

    pub(crate) fn div_round(&self, other: &BigDec, rscale: i32) -> Option<BigDec> {
        if other.mag.is_zero() {
            return None;
        }
        if self.mag.is_zero() {
            return Some(BigDec::zero().round_to_scale(rscale));
        }
        let neg = self.neg != other.neg;
        // v0.64: exact power-of-10 divisor — O(limbs) scale shift.
        if let Some(k) = other.mag.as_pow10() {
            let me = BigDec {
                neg,
                mag: self.mag.clone(),
                scale: self.scale - other.scale,
            };
            return me.div_pow10(k, rscale, true);
        }
        // Round(|MA| * 10^P / |MB|) with P = rscale - sa + sb, keeping
        // one guard digit for the half-away-from-zero rounding.
        let p = rscale as i64 - self.scale as i64 + other.scale as i64;
        let mut num = self.mag.clone();
        let mut den = other.mag.clone();
        if p >= 0 {
            num.mul_pow10_assign(u32::try_from(p + 1).ok()?);
        } else {
            // Fold the negative power into the denominator exactly:
            // num/den = (MA/MB)·10^(1+p) = true·10^(rscale+1).
            num.mul_pow10_assign(1);
            den.mul_pow10_assign(u32::try_from(-p).ok()?);
        }
        let (t, _) = num.div_rem(&den);
        let ten = BigUint::from_u64(10);
        let (mut q, d) = t.div_rem(&ten);
        if d.cmp(&BigUint::from_u64(5)) != std::cmp::Ordering::Less {
            q.add_small_assign(1);
        }
        Some(
            BigDec {
                neg: neg && !q.is_zero(),
                mag: q,
                scale: rscale,
            }
            .normalize(),
        )
    }

    /// v0.62: `self / d` rounded to `rscale` fractional digits, half
    /// away from zero (PG19 `div_var_int` with round=true).
    pub(crate) fn div_small_round(&self, d: u32, rscale: i32) -> Option<BigDec> {
        if d == 0 {
            return None;
        }
        self.div_round(&BigDec::from_i64(d as i64), rscale)
    }

    /// v0.62: finite BigDec -> f64 with PG19
    /// `numericvar_to_double_no_overflow` semantics: overflow maps to
    /// ±infinity, underflow to 0; never NaN for finite input.
    pub(crate) fn to_f64(&self) -> f64 {
        if self.mag.is_zero() {
            return 0.0;
        }
        // Leading 15 decimal digits as an exact f64 (< 2^53).
        let limbs = &self.mag.limbs;
        let n = limbs.len();
        let mut d = limbs[n - 1] as u64;
        let mut dig = decimal_digits_u32(limbs[n - 1]) as i64;
        if n >= 2 {
            d = d * 1_000_000_000 + limbs[n - 2] as u64;
            dig += 9;
        }
        while dig > 15 {
            d /= 10;
            dig -= 1;
        }
        // value ~= d * 10^(dec_exp - (dig - 1)).
        let dec_exp = self.mag.decimal_digits() as i64 - 1 - self.scale as i64;
        let mut e = dec_exp - (dig - 1);
        let mut r = d as f64;
        while e > 300 {
            r *= 1e300;
            e -= 300;
        }
        while e < -300 {
            r *= 1e-300;
            e += 300;
        }
        r *= 10f64.powi(e as i32);
        if self.neg { -r } else { r }
    }

    /// v0.62: square root rounded to `rscale` fractional digits, half
    /// away from zero. Newton iteration on a decimal-scaled argument
    /// with ~20 guard digits; the final rounding is then the correctly
    /// rounded value (PG's exact digit-by-digit `sqrt_var` agrees).
    /// The caller rejects negative inputs (PG raises 2201F).
    pub(crate) fn sqrt_round(&self, rscale: i32) -> Option<BigDec> {
        debug_assert!(!self.neg && !self.mag.is_zero());
        // Scale by an even power of ten into [1, 100): the f64 seed is
        // then in range, and sqrt(a * 10^2k) = sqrt(a) * 10^k exactly.
        let e10 = self.mag.decimal_digits() as i64 - 1 - self.scale as i64;
        let two_k = e10.div_euclid(2) * 2;
        let mut xs = self.clone();
        xs.scale = xs.scale.checked_add(i32::try_from(two_k).ok()?)?;
        // The Newton error is relative; scaling the root back up by
        // 10^(two_k/2) scales the absolute error too, so the working
        // scale needs two_k/2 extra fractional digits for large results
        // (e.g. the 34-digit sqrt boundary pair in PG's numeric.out,
        // whose roots sit ~1e-18 from the rounding boundary).
        let wscale = rscale
            .checked_add(20)?
            .checked_add(i32::try_from((two_k / 2).max(0)).ok()?)?;
        let xf = xs.to_f64();
        if !xf.is_finite() || xf <= 0.0 {
            return None;
        }
        // f64 seed (~15 correct digits), widened to the working scale.
        let seed = BigDec::parse_decimal(&format!("{:.17}", xf.sqrt())).ok()?;
        let mut y = seed.round_to_scale(wscale);
        // Newton doubles correct digits per step; bound the iterations.
        let mut have = 15.0f64;
        let need = wscale as f64 + 12.0;
        let mut iters = 2u32;
        while have < need {
            have *= 2.0;
            iters += 1;
        }
        for _ in 0..iters {
            let q = xs.div_round(&y, wscale)?;
            let ny = y.add(&q).div_small_round(2, wscale)?;
            if ny.cmp(&y) == std::cmp::Ordering::Equal {
                y = ny;
                break;
            }
            y = ny;
        }
        // Scale back and round to the target.
        y.scale = y.scale.checked_sub(i32::try_from(two_k / 2).ok()?)?;
        Some(y.round_to_scale(rscale))
    }
}

/// v0.62: PG19 `ln_var` — natural logarithm rounded to `rscale`
/// fractional digits. `None` on arithmetic overflow (caller maps to
/// 22003); the caller rejects non-positive inputs.
pub(crate) fn ln_var_inner(x: &BigDec, rscale: i32) -> Option<BigDec> {
    debug_assert!(!x.neg && !x.mag.is_zero());
    // Reduce into (0.9, 1.1) with repeated square roots, keeping about
    // rscale + 8 significant digits at each step.
    let nine_tenths = BigDec::from_i64(9).div_small_round(10, 1)?;
    let eleven_tenths = BigDec::from_i64(11).div_small_round(10, 1)?;
    let mut xs = x.clone();
    let mut fact = BigDec::from_i64(2);
    let mut nsqrt: u32 = 0;
    while xs.cmp(&nine_tenths) != std::cmp::Ordering::Greater
        || xs.cmp(&eleven_tenths) != std::cmp::Ordering::Less
    {
        // PG: local_rscale = rscale - x.weight * DEC_DIGITS / 2 + 8
        // (exact here since DEC_DIGITS = 4 is even).
        let local = rscale as i64 - dec_w4(&xs) / 2 + 8;
        let local_i32 = local.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        xs = xs.sqrt_round(local_i32)?;
        nsqrt += 1;
        fact = fact.mul_exact(&BigDec::from_i64(2))?;
    }
    // z = (xs - 1) / (xs + 1); sum z + z^3/3 + z^5/5 + ...
    // The series result is scaled by 2^(nsqrt+1), whose decimal weight
    // is (nsqrt+1) * log10(2): work with that many extra digits.
    let local_rscale = (rscale as i64 + ((nsqrt + 1) as f64 * 0.301029995663981) as i64 + 8).max(0);
    let local_rscale = local_rscale.clamp(0, i32::MAX as i64) as i32;
    let num = xs.sub(&BigDec::one());
    let den = xs.add(&BigDec::one());
    let z = num.div_round(&den, local_rscale)?;
    let z2 = z.mul_round(&z, local_rscale);
    let mut res = z.clone();
    let mut xx = z;
    let mut ni: u32 = 1;
    loop {
        ni = ni.checked_add(2)?;
        xx = xx.mul_round(&z2, local_rscale);
        let elem = xx.div_small_round(ni, local_rscale)?;
        if elem.is_zero() {
            break;
        }
        res = res.add(&elem);
        // PG stops once the terms are too small to affect the result
        // at local_rscale (weights are base-10000, hence the factor 4).
        if dec_w4(&elem) < dec_w4(&res) - 4 * (local_rscale as i64 / 2) {
            break;
        }
    }
    // Compensate for the range reduction, rounding to rscale.
    Some(res.mul_round(&fact, rscale))
}

/// v0.62: PG19 `exp_var` — e^x rounded to `rscale` fractional digits.
/// `dscale` is the argument's display scale (only used for working
/// precision selection).
pub(crate) fn exp_var_inner(x: &BigDec, dscale: i32, rscale: i32) -> ExpOutcome {
    // PG converts via numericvar_to_double_no_overflow: overflow ->
    // ±infinity, underflow -> 0.
    let xf = x.to_f64();
    // v0.67: PG19's guard is |x| >= NUMERIC_MAX_RESULT_SCALE * 3 =
    // 6000 ("If you change this limit, see also power_var()'s
    // limit"); the old 3000 wrongly errored exp(3000..6000), which
    // PG19 computes (e.g. exp(1000) is a 435-digit value, not 22003).
    if xf.abs() >= 6000.0 {
        if xf > 0.0 {
            return ExpOutcome::Overflow;
        }
        return ExpOutcome::Underflow;
    }
    // Decimal weight of the result: log10(e^x) = x * log10(e).
    let dweight = (xf * 0.434294481903252) as i64;
    // Reduce x into ~±0.01 by dividing by 2^ndiv2.
    let mut xs = x.clone();
    let mut ndiv2: u32 = 0;
    let mut v = xf;
    if v.abs() > 0.01 {
        ndiv2 = 1;
        v /= 2.0;
        while v.abs() > 0.01 {
            ndiv2 += 1;
            v /= 2.0;
        }
        // |x| < 6000 here, so ndiv2 <= 20 and the shift cannot overflow
        // (PG19's own comment: "ndiv2 <= 20").
        debug_assert!(ndiv2 <= 20);
        let local = dscale + ndiv2 as i32;
        let div = 1u32 << ndiv2;
        match xs.div_small_round(div, local) {
            Some(q) => xs = q,
            None => return ExpOutcome::Overflow,
        }
    }
    // Working precision: the result has (dweight + rscale + 1)
    // significant digits, plus headroom for the squaring steps.
    let sig_digits =
        (1 + dweight + rscale as i64 + (ndiv2 as f64 * 0.301029995663981) as i64).max(0) + 8;
    let local_rscale = (sig_digits - 1).max(0).min(i32::MAX as i64) as i32;
    // exp(x) = 1 + x + x^2/2! + ...
    let mut elem = BigDec::one();
    let mut res = BigDec::one();
    let mut ni: u32 = 1;
    loop {
        elem = elem.mul_round(&xs, local_rscale);
        match elem.div_small_round(ni, local_rscale) {
            Some(q) => elem = q,
            None => return ExpOutcome::Overflow,
        }
        let nres = res.add(&elem);
        if nres.cmp(&res) == std::cmp::Ordering::Equal {
            res = nres;
            break;
        }
        res = nres;
        ni = match ni.checked_add(1) {
            Some(n) => n,
            None => return ExpOutcome::Overflow,
        };
    }
    // Compensate for the argument reduction by repeated squaring,
    // shrinking the working scale as the weight doubles (as PG does).
    let mut n = ndiv2;
    while n > 0 {
        n -= 1;
        let lr = (sig_digits - 2 * dec_w4(&res)).max(0).min(i32::MAX as i64) as i32;
        res = res.mul_round(&res, lr);
    }
    ExpOutcome::Finite(res.round_to_scale(rscale))
}

/// v0.62: PG19 `log_var` — logarithm of `num` in base `base`.
/// `dscale1`/`dscale2` are the inputs' display scales. Returns the
/// value and its result scale. `DivisionByZero` when `base` is 1
/// (PG raises 22012); `Overflow` when unrepresentable.
pub(crate) fn log_var_inner(
    base: &BigDec,
    num: &BigDec,
    dscale1: i32,
    dscale2: i32,
) -> Result<(BigDec, i32), LogError> {
    // Estimated dweights, exactly as PG19 computes them.
    let ln_base_dweight = estimate_ln_dweight(base);
    let ln_num_dweight = estimate_ln_dweight(num);
    let result_dweight = ln_num_dweight - ln_base_dweight;
    let rscale = (16 - result_dweight)
        .max(dscale1 as i64)
        .max(dscale2 as i64)
        .max(0)
        .min(1000) as i32;
    // Each logarithm gets more significant digits than the result.
    // (PG does not clamp these to 1000.)
    let ln_base_rscale = (rscale as i64 + result_dweight - ln_base_dweight + 8).max(0);
    let ln_num_rscale = (rscale as i64 + result_dweight - ln_num_dweight + 8).max(0);
    let ln_base = ln_var_inner(base, ln_base_rscale.clamp(0, i32::MAX as i64) as i32)
        .ok_or(LogError::Overflow)?;
    if ln_base.is_zero() {
        // log(1, x): PG's div_var raises 22012 division by zero.
        return Err(LogError::DivisionByZero);
    }
    let ln_num = ln_var_inner(num, ln_num_rscale.clamp(0, i32::MAX as i64) as i32)
        .ok_or(LogError::Overflow)?;
    let q = ln_num
        .div_round(&ln_base, rscale)
        .ok_or(LogError::Overflow)?;
    Ok((q, rscale))
}

/// v0.62: parity of an integral `Numeric` (true = odd); None when the
/// value is not an exact integer. Mirrors PG19 `power_var`'s
/// integral/odd tests on the exponent.
/// v0.63: big-mantissa aware — a big value's `unscaled` holds only the
/// sign, so parity comes from the magnitude's lowest bit.
pub(crate) fn integral_parity(n: &Numeric) -> Option<bool> {
    if n.special != NumericSpecial::Finite || n.unscaled == 0 {
        return Some(false);
    }
    if let Some(mag) = n.big.as_ref() {
        // Normalized: with scale > 0 there are no trailing zeros, so a
        // fractional big value is never integral; with scale <= 0 the
        // value is integral and parity is the magnitude's lowest bit.
        if n.scale > 0 {
            return Some(false);
        }
        return Some(mag.limbs.first().is_some_and(|l| l & 1 == 1));
    }
    if n.scale <= 0 {
        // value = unscaled * 10^-scale; a factor 10^k (k >= 1) is even.
        return Some(n.scale == 0 && (n.unscaled & 1) == 1);
    }
    // scale > 0: integral iff 10^scale divides unscaled.
    let p = 10i128.checked_pow(n.scale as u32)?;
    if n.unscaled % p != 0 {
        return None;
    }
    Some(((n.unscaled / p) & 1) == 1)
}

/// v0.62: PG19 `power_var` for exponents that do not fit the int32
/// fast path (fractional or huge integral exponents):
/// `exp(exp * ln(|base|))` with adaptive precision. The caller keeps
/// the int32-integral fast path and the SQL-level 2201F "zero raised
/// to a negative power" check.
pub(crate) fn power_var_frac(base: &Numeric, exp: &Numeric) -> Result<Numeric, PowerFracError> {
    let b = BigDec::from_numeric(base).ok_or(PowerFracError::Overflow)?;
    // 0 ^ x (for x != 0; 0^0 uses power_var_int) is zero, dscale 16.
    if b.is_zero() {
        return Ok(Numeric::zero().with_dscale(16));
    }
    // Negative base: the exponent must be an integer; the result is
    // negative for odd exponents. (Int32-integral exponents never
    // reach here.)
    let mut res_sign = false;
    let mut ab = b.clone();
    if b.neg {
        match integral_parity(exp) {
            None => return Err(PowerFracError::NegativeBase),
            Some(odd) => {
                res_sign = odd;
                ab.neg = false;
            }
        }
    }
    let e = BigDec::from_numeric(exp).ok_or(PowerFracError::Overflow)?;
    // Low-precision ln(base) (~8 significant digits) for scale
    // selection. (PG notes this scale may exceed 1000.)
    let ln_dweight = estimate_ln_dweight(&ab);
    let lo_rscale = (8 - ln_dweight).max(0);
    let lo_rscale_i32 = lo_rscale.clamp(0, i32::MAX as i64) as i32;
    let ln_base_lo = ln_var_inner(&ab, lo_rscale_i32).ok_or(PowerFracError::Overflow)?;
    let y_lo = ln_base_lo.mul_round(&e, lo_rscale_i32);
    let val = y_lo.to_f64();
    // Crude overflow/underflow test with a fuzz factor; exp_var
    // applies the exact threshold. Note PG's underflow zero carries
    // dscale 1000 here.
    if val.abs() > 3003.01 {
        if val > 0.0 {
            return Err(PowerFracError::Overflow);
        }
        return Ok(Numeric::zero().with_dscale(1000));
    }
    // Approximate decimal weight of the result.
    let vw = val * 0.434294481903252;
    // The C `(int)` truncates toward zero; Rust's `as` does the same and
    // saturates, so no clamp is needed (PG19 applies none here either).
    // |vw| <= 3003.01 * 0.4343 < 1305 after the fuzz-factor test above.
    let vw_i = vw as i64;
    // v0.63: PG19 uses the full declared dscales (no 50-cap); the
    // big-mantissa extension holds the resulting precision.
    let rscale = (16 - vw_i)
        .max(base.dscale as i64)
        .max(exp.dscale as i64)
        .max(0)
        .min(1000) as i32;
    // v0.62: PG's rscale is used uncapped for the BigDec computation
    // (BigUint handles arbitrary precision). v0.63: results keep
    // their exact magnitude via the big-mantissa extension.
    let sig_digits = (rscale as i64 + vw_i).max(0);
    let local_rscale = (sig_digits - ln_dweight + 8).max(0);
    // The real calculation.
    let local_rscale_i32 = local_rscale.clamp(0, i32::MAX as i64) as i32;
    let ln_base = ln_var_inner(&ab, local_rscale_i32).ok_or(PowerFracError::Overflow)?;
    let y = ln_base.mul_round(&e, local_rscale_i32);
    let mut res = match exp_var_inner(&y, local_rscale_i32, rscale) {
        ExpOutcome::Finite(d) => d,
        ExpOutcome::Underflow => BigDec::zero(),
        ExpOutcome::Overflow => return Err(PowerFracError::Overflow),
    };
    if res_sign && !res.is_zero() {
        res = res.neg();
    }
    // v0.63: big-mantissa results keep their exact magnitude
    // (e.g. 12.3 ^ 45.6) instead of 22003.
    Numeric::from_bigdec_exact(&res)
        .map(|n| {
            let nd = rscale.min(n.dscale);
            n.with_dscale(nd)
        })
        .ok_or(PowerFracError::Overflow)
}

impl Numeric {
    /// v0.62: PG19 `numeric_sqrt`. The result scale gives at least 16
    /// significant digits but is never less than the input dscale.
    /// None when the correctly-rounded result cannot be represented
    /// (PG raises 22003). The caller handles NaN/±Inf and negatives.
    pub(crate) fn sqrt_pg(&self) -> Option<Numeric> {
        debug_assert!(self.special == NumericSpecial::Finite);
        let x = BigDec::from_numeric(self)?;
        // sweight = arg.weight * DEC_DIGITS / 2 + 1 (exact: DEC_DIGITS
        // is even, so the C division needs no floor fixup).
        let sweight = dec_w4(&x) / 2 + 1;
        // v0.63: PG19 uses the full declared dscale (no 50-cap).
        let rscale = (16 - sweight).max(self.dscale as i64).max(0).min(1000) as i32;
        if x.is_zero() {
            return Some(Numeric::zero().with_dscale(rscale));
        }
        // v0.63: big-mantissa aware (no i128 narrowing).
        let r = x
            .sqrt_round(rscale)
            .and_then(|d| Self::from_bigdec_exact(&d))?;
        let d = rscale.min(r.dscale);
        Some(r.with_dscale(d))
    }

    /// v0.62: PG19 `numeric_exp`. None when the result cannot be
    /// represented (PG raises 22003). The caller handles NaN/±Inf.
    pub(crate) fn exp_pg(&self) -> Option<Numeric> {
        debug_assert!(self.special == NumericSpecial::Finite);
        // Result scale from the no-overflow float conversion, exactly
        // as PG19 computes it.
        let xf = BigDec::from_numeric(self)?.to_f64();
        let v = (xf * 0.434294481903252).clamp(-1000.0, 1000.0);
        // v0.63: PG19 uses the full declared dscale (no 50-cap).
        let rscale = (16 - v as i64).max(self.dscale as i64).max(0).min(1000) as i32;
        let x = BigDec::from_numeric(self)?;
        match exp_var_inner(&x, self.dscale, rscale) {
            ExpOutcome::Finite(d) => {
                // v0.63: big-mantissa aware (no i128 narrowing).
                let n = Self::from_bigdec_exact(&d)?;
                let nd = rscale.min(n.dscale);
                Some(n.with_dscale(nd))
            }
            ExpOutcome::Underflow => Some(Numeric::zero().with_dscale(rscale)),
            ExpOutcome::Overflow => None,
        }
    }

    /// v0.62: PG19 `numeric_ln`. None when unrepresentable (22003).
    /// The caller handles NaN/±Inf and non-positive inputs.
    pub(crate) fn ln_pg(&self) -> Option<Numeric> {
        debug_assert!(self.special == NumericSpecial::Finite);
        let x = BigDec::from_numeric(self)?;
        // v0.63: PG19 uses the full declared dscale (no 50-cap).
        let rscale = (16 - estimate_ln_dweight(&x))
            .max(self.dscale as i64)
            .max(0)
            .min(1000) as i32;
        // v0.63: big-mantissa aware (no i128 narrowing).
        let r = ln_var_inner(&x, rscale).and_then(|d| Self::from_bigdec_exact(&d))?;
        let rd = rscale.min(r.dscale);
        Some(r.with_dscale(rd))
    }

    /// v0.62: PG19 `log_var` for finite positive base/num.
    /// `DivisionByZero` when base is 1 (PG raises 22012).
    pub(crate) fn log_pg(base: &Numeric, num: &Numeric) -> Result<Numeric, LogError> {
        let b = BigDec::from_numeric(base).ok_or(LogError::Overflow)?;
        let n = BigDec::from_numeric(num).ok_or(LogError::Overflow)?;
        // v0.63: PG19 uses the full declared dscales (no 50-cap).
        let (r, rscale) = log_var_inner(&b, &n, base.dscale, num.dscale)?;
        // v0.63: big-mantissa results keep their exact magnitude
        // (e.g. log(1.234567e-89) needs ~100 fractional digits);
        // only past PG's 131072-digit format limit is 22003.
        let out = Self::from_bigdec_exact(&r).ok_or(LogError::Overflow)?;
        let od = rscale.min(out.dscale);
        Ok(out.with_dscale(od))
    }
}

// ------------------------------------------------------------------
// v0.69: declarative partitioning (PG19 partdef.c / partitioning.sgml).
// ------------------------------------------------------------------

/// Partitioning method (`PARTITION BY RANGE | LIST | HASH`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartMethod {
    Range,
    List,
    Hash,
}

/// One endpoint of a RANGE partition bound: `MINVALUE` (-infinity),
/// `MAXVALUE` (+infinity), or a concrete value.
#[derive(Clone, Debug, PartialEq)]
pub enum RangeBound {
    Min,
    Max,
    Val(Value),
}

/// The bound of a single partition relative to its parent.
#[derive(Clone, Debug, PartialEq)]
pub enum PartBound {
    /// `FOR VALUES IN (...)`: the value set. `has_null` tracks an
    /// explicit `NULL` in the list (PG stores it separately because
    /// NULL never equals anything, not even itself).
    List { values: Vec<Value>, has_null: bool },
    /// `FOR VALUES FROM (lo) TO (hi)`: half-open `[lower, upper)`.
    Range {
        lower: Vec<RangeBound>,
        upper: Vec<RangeBound>,
    },
    /// `FOR VALUES WITH (MODULUS m, REMAINDER r)`.
    Hash { modulus: u32, remainder: u32 },
}

/// One partition-key position: either a plain column or an expression
/// (e.g. `(a+0)`, `lower(a)`). `col` is the column index for a plain
/// key; for an expression key it is unused (usize::MAX).
#[derive(Clone, Debug, PartialEq)]
pub struct PartKey {
    pub col: usize,
    pub expr: Option<crate::sql::Expr>,
    /// v2.23: the operator class named in the PARTITION BY key
    /// (e.g. `a part_test_int4_ops`), as written (possibly
    /// schema-qualified). `None` = the type's default hash opclass.
    /// For HASH keys it selects the FUNCTION 2 extended hash used
    /// for routing; for RANGE/LIST keys it is recorded only.
    pub opclass: Option<String>,
}

/// v2.23: a user-defined operator class (CREATE OPERATOR CLASS).
/// One entry per (name, method); `name` is stored as written
/// (possibly schema-qualified, e.g. `alter1.ctype_hash_ops`).
#[derive(Clone, Debug, PartialEq)]
pub struct OpClassDef {
    /// Class name as written at CREATE (last component is the
    /// class name; a leading `schema.` is the owning schema).
    pub name: String,
    /// Owning schema (the qualifier of `name`, or "public").
    pub schema: String,
    /// The type the class is FOR (as written, e.g. `int4`,
    /// `alter1.ctype`).
    pub for_type: String,
    /// Access method: `hash` or `btree` (lowercase, as written).
    pub method: String,
    /// CREATE ... DEFAULT flag.
    pub is_default: bool,
    /// OPERATOR 1: the equality operator (name as written, e.g.
    /// `=`, `===`, `alter1.=`), with its argument types when the
    /// class item spelled them out.
    pub eq_operator: Option<String>,
    pub eq_leftarg: Option<String>,
    pub eq_rightarg: Option<String>,
    /// v2.50: the btree OPERATOR 3 (equality) operator name, as
    /// written (None for hash classes and for btree classes that
    /// spelled no strategy-3 item). RI validation resolves it to
    /// the equality operator's function for its EXECUTE check.
    pub btree_eq_operator: Option<String>,
    /// FUNCTION 2: the extended hash function (name as written)
    /// and its declared argument types, e.g.
    /// `part_hashint4_noop(int4, int8)`.
    pub hash_function: Option<String>,
    pub hash_arg_types: Vec<String>,
    /// Creating role.
    pub owner: String,
}

impl OpClassDef {
    /// The unqualified class name (last component of `name`).
    pub fn base_name(&self) -> &str {
        self.name.rsplit('.').next().unwrap_or(&self.name)
    }
}

/// v2.48: a user-defined operator family (PG19 pg_opfamily +
/// pg_amop/pg_amproc membership). Items added via ALTER OPERATOR
/// FAMILY are recorded so duplicate ADDs and DROP existence checks
/// validate like PG19's AlterOpFamilyStmt.
#[derive(Clone, Debug, PartialEq)]
pub struct OpFamilyDef {
    /// Family name as written at CREATE (possibly schema-qualified).
    pub name: String,
    /// Access method (lowercase, as written).
    pub method: String,
    /// Creating role.
    pub owner: String,
    /// (strategy, left type, right type) as written, lowercased.
    pub operators: Vec<(u32, String, String)>,
    /// (support number, function name, arg types) as written.
    pub functions: Vec<(u32, String, Vec<String>)>,
    /// Operator classes created with `FAMILY <this name>` (DROP
    /// dependency tracking).
    pub classes: Vec<String>,
}

/// Partition metadata for a table. A partitioned parent has `method` +
/// `key` + `children` and `bound: None`; a leaf partition has `parent` +
/// `bound`; an intermediate (sub-partitioned) table has both.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionInfo {
    pub method: PartMethod,
    pub key: Vec<PartKey>,
    /// Bound relative to the parent (`None` for a partition root).
    pub bound: Option<PartBound>,
    /// True for a `DEFAULT` partition.
    pub is_default: bool,
    /// Parent table name (`None` for a partition root).
    pub parent: Option<String>,
    /// Direct child (partition) names, in creation/attach order.
    pub children: Vec<String>,
    /// v0.72: true when this table is itself partitioned (a partition
    /// root, or an intermediate created `PARTITION OF` a parent with its
    /// own `PARTITION BY`). Distinguishes a partitioned table that
    /// currently has no children from a leaf partition: both have
    /// `children.is_empty()`, but only the former must reject direct
    /// inserts with 23514 ("no partition of relation ... found").
    pub is_partitioned: bool,
}

/// A single cell value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    SmallInt(i16),    // v0.7: INT2
    Int(i64),         // INT4 (kept as i64, like v0.1-v0.6)
    BigInt(i64),      // v0.7: INT8
    Float4(f32),      // v0.7: REAL
    Float(f64),       // FLOAT8
    Numeric(Numeric), // v0.7: NUMERIC
    /// A clone of this value shares the text bytes. Text cells do not
    /// change, so a shared buffer is safe. This removes one copy for
    /// each row. See issue #8.
    Text(Arc<str>),
    // v0.35: a blank-padded `character(n)` value, stored exactly as PG
    // stores bpchar (padded to n characters with ASCII spaces). Kept
    // distinct from Text so comparisons, octet_length, and output typing
    // can apply PG's trailing-space rules.
    BpChar(Arc<str>),
    // v0.36: PG's one-byte `"char"` value (OID 18): a raw byte 0-255.
    // A u8 (not char) so high-bit bytes and NUL round-trip exactly.
    SingleChar(u8),
    Bool(bool),
    Date(i32),        // v0.7: days since 1970-01-01
    Timestamp(i64),   // v0.7: micros since 1970-01-01 00:00:00 UTC
    Timestamptz(i64), // v0.7: micros since epoch, UTC
    // v1.86: time of day (micros since midnight, 0..=86_400_000_000).
    Time(i64),
    // v1.86: time of day with a fixed zone offset (micros, seconds
    // east of UTC), PG's TimeTzADT.
    TimeTz(i64, i32),
    // v1.86: PG's interval triple (months, days, micros).
    Interval(crate::datetime::Interval),
    Bytea(Vec<u8>), // v0.7
    Uuid([u8; 16]), // v0.7
    // v1.39: PG's `bit` fixed-length bit string (OID 1560) — the value
    // of `x'...'`/`b'...'` literals. The bit length rides on the value
    // (PG's VarBit datum carries its typmod); display is the bit
    // characters (`bit_out`).
    BitString(BitString),
    // v0.64: PG's pg_lsn (OID 3220), stored as the raw u64 value.
    // Displays as HIGH/LOW uppercase hex (LOW zero-padded to 8).
    PgLsn(u64),
    // v1.83: a jsonb value — the canonical jsonb text (what PG's
    // `jsonb_out` renders), in its own variant so casts, operators,
    // comparisons, and type inference can distinguish jsonb from both
    // `json` and plain `text` (both of which ride in `Value::Text`).
    // Operations parse the canonical text on demand, like v1.82's
    // json operators parse their document text.
    Jsonb(Arc<str>),
    // v2.42: an xml value — the stored XML text (xml_out renders it
    // verbatim), in its own variant like Jsonb so casts, operators,
    // and type inference can distinguish xml from plain text.
    Xml(Arc<str>),
    // v1.85: a jsonpath value — the PG-rendered text (jsonpath_out),
    // in its own variant like Jsonb so casts, operators, and type
    // inference can distinguish it from plain text.
    Jsonpath(Arc<str>),
    // v1.88: a range value (PG's RangeType, deserialized). Boxed like
    // Array: ranges are rare next to scalars.
    Range(Box<RangeVal>),
    // v1.88: a multirange value (PG's MultirangeType, normalized).
    Multirange(Box<MultiVal>),
    // v1.94: a tsvector value (PG's TSVector, deserialized).
    TsVector(Arc<TsVectorVal>),
    // v1.94: a tsquery value (PG's TSQuery, deserialized).
    TsQuery(Arc<TsQueryVal>),
    // v0.73: a whole-row (composite) value — PG19's whole-row Var
    // (varattno = 0). Field names travel with the value so `row_to_json`
    // can label its object keys; the text format `(f1,f2,...)` ignores
    // them, like PG's record_out. Never stored in a table (there are no
    // composite column types); only flows through expression evaluation.
    Record(Vec<(String, Value)>),
    // v0.79: a real array value — PG19's ArrayType, flattened like PG
    // (elements are always scalar; `integer[][]` is still `_int4` with
    // two dims). Elements are row-major; `Value::Null` marks SQL NULL
    // elements. `lower` holds PG's per-dimension lower bounds (default
    // 1; slices preserve the source bounds, e.g. `[2:3]`).
    //
    // Boxed: `ArrayVal` (3 Vecs inline) is the largest field any Value
    // variant carries, so embedding it by value forces every Value —
    // including the common scalar cases (Int, Bool, ...) that never
    // touch an array — to be sized and moved/cloned at ArrayVal's width.
    // One indirection here shrinks `size_of::<Value>()` for every Value
    // in the system; ArrayVal itself already owns 3 heap-allocated Vecs,
    // so one more pointer's worth of indirection for actual array values
    // is negligible.
    Array(Box<ArrayVal>),
    // v1.40: PG's `tid` tuple-identifier type (OID 27) — the type of the
    // `ctid` system column. Carried as (block, offset); rustgres has no
    // heap pages, so the block is always 0 and the offset is the row
    // version's position in its table (SELECT) or the post-DML version's
    // position (RETURNING). Displays as PG's tidout `(b,o)`.
    Tid(u32, u32),
    Null,
}

/// v0.79: a PostgreSQL array value (PG19 `ArrayType`, text-modelled).
/// The element type is always scalar — nested arrays flatten, exactly
/// like PG: `ARRAY[[1,2],[3,4]]` is `_int4` with dims `[2,2]`.
#[derive(Clone, Debug, PartialEq)]
pub struct ArrayVal {
    /// Scalar element type (never itself an array).
    pub elem: ArrayElem,
    /// Per-dimension element counts, row-major.
    pub dims: Vec<i32>,
    /// Per-dimension lower bounds (PG default: 1).
    pub lower: Vec<i32>,
    /// Elements in row-major order; `Value::Null` for SQL NULLs.
    pub elems: Vec<Value>,
}

impl ArrayVal {
    /// Number of dimensions (PG's `array_ndims`).
    pub fn ndim(&self) -> usize {
        self.dims.len()
    }

    /// PG's `pg_typeof` rendering for the array (`integer[]`, ...).
    pub fn type_name(&self) -> Cow<'static, str> {
        Cow::Owned(format!("{}[]", self.elem.sql_name()))
    }

    /// Total element count (PG's `cardinality`).
    pub fn nitems(&self) -> usize {
        self.elems.len()
    }

    /// `true` for the empty array (PG's `construct_empty_array`: no dims).
    pub fn is_empty(&self) -> bool {
        self.elems.is_empty()
    }

    /// PG19's `array_out` (arrayfuncs.c): `{...}` text, with the exact
    /// quoting rules — NULL elements render as bare `NULL`, empty or
    /// case-insensitive-`NULL` elements are forced into quotes, and any
    /// element containing `"`, `\`, `{`, `}`, `,` or whitespace is
    /// quoted (with `"`/`\` backslash-escaped). Arrays whose lower
    /// bounds differ from 1 print an explicit `[l:u]...=` dims prefix.
    pub fn to_literal(&self) -> String {
        if self.is_empty() {
            return "{}".to_string();
        }
        let ndim = self.ndim();
        let mut out = String::new();
        let need_dims = self.lower.iter().any(|&l| l != 1);
        if need_dims {
            for (d, l) in self.dims.iter().zip(self.lower.iter()) {
                out.push_str(&format!("[{}:{}]", l, l + d - 1));
            }
            out.push('=');
        }
        out.push('{');
        let mut idx = vec![0i32; ndim];
        let mut k = 0usize;
        // `j` is the dimension the closing loop stopped at (or -1 when
        // the whole array closed); the opening loop reopens braces for
        // `j..ndim-1`. This is PG's array_out do/while verbatim.
        let mut j: i32 = 0;
        loop {
            for _ in j..ndim as i32 - 1 {
                out.push('{');
            }
            match self.elems[k].to_text() {
                None => out.push_str("NULL"),
                Some(t) => {
                    let need_quote = t.is_empty()
                        || t.eq_ignore_ascii_case("null")
                        || t.bytes().any(|b| {
                            matches!(b, b'"' | b'\\' | b'{' | b'}' | b',')
                                || b.is_ascii_whitespace()
                        });
                    if need_quote {
                        out.push('"');
                        for ch in t.chars() {
                            if ch == '"' || ch == '\\' {
                                out.push('\\');
                            }
                            out.push(ch);
                        }
                        out.push('"');
                    } else {
                        out.push_str(&t);
                    }
                }
            }
            k += 1;
            let mut i = ndim as i32 - 1;
            while i >= 0 {
                idx[i as usize] += 1;
                if idx[i as usize] < self.dims[i as usize] {
                    out.push(',');
                    break;
                }
                idx[i as usize] = 0;
                out.push('}');
                i -= 1;
            }
            j = i;
            if j < 0 {
                break;
            }
        }
        out
    }
}

impl Value {
    /// Make a text value from `&str`, `String` or `Arc<str>`.
    /// Only the `Arc<str>` form does not copy the bytes: `String` copies
    /// too, because `Arc<str>` needs its own buffer. Give an `Arc<str>`
    /// on a path that runs for each row.
    /// (`&String` needs `.as_str()`. An `AsRef<str>` bound would accept
    /// it but would remove the free `Arc<str>` form.)
    pub fn text(s: impl Into<Arc<str>>) -> Value {
        Value::Text(s.into())
    }

    /// Make a blank-padded `character(n)` value (v0.35). `s` must already
    /// be padded to exactly `n` characters.
    pub fn bpchar(s: impl Into<Arc<str>>) -> Value {
        Value::BpChar(s.into())
    }

    /// Make a jsonb value from canonical jsonb text (v1.83). The caller
    /// must have canonicalized (see `exec::json::jsonb_canonical`).
    pub fn jsonb(s: impl Into<Arc<str>>) -> Value {
        Value::Jsonb(s.into())
    }

    /// v2.42: make an xml value from its stored text.
    pub fn xml(s: impl Into<Arc<str>>) -> Value {
        Value::Xml(s.into())
    }

    /// Make a jsonpath value from rendered jsonpath text (v1.85). The
    /// caller must have rendered it via the jsonpath engine.
    pub fn jsonpath(s: impl Into<Arc<str>>) -> Value {
        Value::Jsonpath(s.into())
    }

    /// v1.88: make a range value from its (already canonical) parts.
    pub fn range(r: RangeVal) -> Value {
        Value::Range(Box::new(r))
    }

    /// v1.88: make a multirange value from normalized parts.
    pub fn multirange(m: MultiVal) -> Value {
        Value::Multirange(Box::new(m))
    }

    /// v1.94: make a tsvector value from its normalized form.
    pub fn tsvector(v: TsVectorVal) -> Value {
        Value::TsVector(Arc::new(v))
    }

    /// v1.94: make a tsquery value from its tree form.
    pub fn tsquery(q: TsQueryVal) -> Value {
        Value::TsQuery(Arc::new(q))
    }

    /// Text-format encoding for the wire protocol (`None` = NULL).
    /// Matches what psql prints: ints/floats via Display, bools as t/f,
    /// bytea as `\x` hex, timestamps as ISO.
    pub fn to_text(&self) -> Option<String> {
        match self {
            Value::SmallInt(i) => Some(i.to_string()),
            Value::Int(i) => Some(i.to_string()),
            Value::BigInt(i) => Some(i.to_string()),
            Value::Float4(f) => Some(float4_text(*f)),
            Value::Float(f) => Some(float_text(*f)),
            Value::Numeric(n) => Some(n.to_text()),
            Value::Text(s) => Some(s.to_string()),
            // v1.83: jsonb_out — the stored text is already canonical.
            Value::Jsonb(s) => Some(s.to_string()),
            Value::Xml(s) => Some(s.to_string()), // v2.42
            // v1.85: jsonpath_out — the stored text is already rendered.
            Value::Jsonpath(s) => Some(s.to_string()),
            // v1.88: range_out / multirange_out (canonical text).
            Value::Range(r) => Some(crate::exec::ranges::range_to_text(r)),
            Value::Multirange(m) => Some(crate::exec::ranges::multirange_to_text(m)),
            // v1.94: tsvector_out / tsquery_out (canonical text).
            Value::TsVector(v) => Some(crate::exec::tsearch::tsvector_to_text(v)),
            Value::TsQuery(q) => Some(crate::exec::tsearch::tsquery_to_text(q)),
            // v0.35: bpchar is stored blank-padded; the wire shows the
            // padded bytes, like Postgres.
            Value::BpChar(s) => Some(s.to_string()),
            // v0.36: PG's charout: NUL renders empty, high-bit bytes as
            // `\ooo` octal escapes, other bytes as themselves.
            Value::SingleChar(b) => Some(char_out(*b)),
            Value::Bool(b) => Some(if *b { "t" } else { "f" }.to_string()),
            Value::Date(d) => Some(crate::datetime::format_date(*d)),
            Value::Timestamp(m) => Some(crate::datetime::format_timestamp(*m)),
            Value::Timestamptz(m) => Some(crate::datetime::format_timestamptz(*m)),
            // v1.86: time_out / timetz_out / interval_out.
            Value::Time(t) => Some(crate::datetime::format_time(*t)),
            Value::TimeTz(t, off) => Some(crate::datetime::format_timetz(*t, *off)),
            Value::Interval(iv) => Some(crate::datetime::format_interval(iv)),
            Value::Bytea(b) => Some(bytea_text(b)),
            // v1.39: PG19 `bit_out` — the bit characters.
            Value::BitString(b) => Some(b.to_bit_chars()),
            Value::Uuid(u) => Some(uuid_text(u)),
            // v0.64: pg_lsn displays as HIGH/LOW uppercase hex, LOW
            // zero-padded to 8 digits (e.g. `0/016AE7F8`).
            Value::PgLsn(lsn) => Some(format!("{:X}/{:08X}", lsn >> 32, lsn & 0xFFFF_FFFF)),
            // v0.73: PG19 record_out: `(f1,f2,...)`; NULL fields are
            // empty and unquoted.
            Value::Record(fields) => Some(record_text(fields)),
            // v0.79: PG19 array_out: `{...}` with PG's quoting rules.
            Value::Array(a) => Some(a.to_literal()),
            // v1.40: PG19 tidout: `(block,offset)`.
            Value::Tid(b, o) => Some(format!("({b},{o})")),
            Value::Null => None,
        }
    }

    /// Same encoding as `to_text`, but written straight into `out` instead
    /// of returned as an owned `String`. Returns `false` for NULL (nothing
    /// written) or `true` otherwise. Used by `send_data_row`'s per-row wire
    /// encoding, the hottest caller of the text format: for `Text` this
    /// avoids `to_text`'s `String::clone()` entirely (the bytes already
    /// live in `s`), and for the integer/bool arms it skips materializing
    /// an intermediate `String` just to copy its bytes and drop it. The
    /// less common variants fall back to `to_text()` — they are not on
    /// this hot path and formatting them (NUMERIC, dates, bytea, UUID)
    /// already goes through non-trivial `String`-returning helpers.
    pub fn write_text_into(&self, out: &mut Vec<u8>, bytea_output: ByteaOutput) -> bool {
        use std::io::Write;
        match self {
            Value::SmallInt(i) => {
                let _ = write!(out, "{i}");
                true
            }
            Value::Int(i) => {
                let _ = write!(out, "{i}");
                true
            }
            Value::BigInt(i) => {
                let _ = write!(out, "{i}");
                true
            }
            Value::Text(s) => {
                out.extend_from_slice(s.as_bytes());
                true
            }
            // v0.35: BpChar shares Text's zero-copy fast path (already
            // padded; the wire shows the padded bytes).
            Value::BpChar(s) => {
                out.extend_from_slice(s.as_bytes());
                true
            }
            // v0.36: PG's charout, written directly (usually 1 byte, or
            // 4 for a `\ooo` octal escape, or 0 for NUL).
            Value::SingleChar(b) => {
                char_out_into(*b, out);
                true
            }
            Value::Bool(b) => {
                out.push(if *b { b't' } else { b'f' });
                true
            }
            Value::Null => false,
            // v0.29: bytea rendering honors the bytea_output GUC.
            Value::Bytea(b) => {
                let s = match bytea_output {
                    ByteaOutput::Hex => bytea_text(b),
                    ByteaOutput::Escape => bytea_escape(b),
                };
                out.extend_from_slice(s.as_bytes());
                true
            }
            other => match other.to_text() {
                Some(s) => {
                    out.extend_from_slice(s.as_bytes());
                    true
                }
                None => false,
            },
        }
    }

    pub fn type_name(&self) -> Cow<'static, str> {
        match self {
            Value::SmallInt(_) => Cow::Borrowed("smallint"),
            Value::Int(_) => Cow::Borrowed("integer"),
            Value::BigInt(_) => Cow::Borrowed("bigint"),
            Value::Float4(_) => Cow::Borrowed("real"),
            Value::Float(_) => Cow::Borrowed("double precision"),
            Value::Numeric(_) => Cow::Borrowed("numeric"),
            Value::Text(_) => Cow::Borrowed("text"),
            Value::Jsonb(_) => Cow::Borrowed("jsonb"), // v1.83
            Value::Xml(_) => Cow::Borrowed("xml"),     // v2.42
            Value::Jsonpath(_) => Cow::Borrowed("jsonpath"), // v1.85
            // v1.88: pg_typeof names (user type name wins).
            Value::Range(r) => Cow::Owned(
                r.name
                    .clone()
                    .unwrap_or_else(|| r.elem.range_name().unwrap_or("range").to_string()),
            ),
            Value::Multirange(m) => {
                Cow::Owned(m.name.clone().unwrap_or_else(|| {
                    m.elem.multirange_name().unwrap_or("multirange").to_string()
                }))
            }
            Value::TsVector(_) => Cow::Borrowed("tsvector"), // v1.94
            Value::TsQuery(_) => Cow::Borrowed("tsquery"),   // v1.94
            Value::BpChar(_) => Cow::Borrowed("character"),  // v0.35
            // v0.36: PG's format_type(18) renders `"char"` (quoted).
            Value::SingleChar(_) => Cow::Borrowed("\"char\""),
            Value::Bool(_) => Cow::Borrowed("boolean"),
            Value::Date(_) => Cow::Borrowed("date"),
            Value::Timestamp(_) => Cow::Borrowed("timestamp without time zone"),
            Value::Timestamptz(_) => Cow::Borrowed("timestamp with time zone"),
            Value::Time(_) => Cow::Borrowed("time without time zone"), // v1.86
            Value::TimeTz(_, _) => Cow::Borrowed("time with time zone"), // v1.86
            Value::Interval(_) => Cow::Borrowed("interval"),           // v1.86
            Value::Bytea(_) => Cow::Borrowed("bytea"),
            Value::BitString(_) => Cow::Borrowed("bit"), // v1.39
            Value::Tid(_, _) => Cow::Borrowed("tid"),    // v1.40
            Value::Uuid(_) => Cow::Borrowed("uuid"),
            Value::PgLsn(_) => Cow::Borrowed("pg_lsn"), // v0.64
            Value::Record(_) => Cow::Borrowed("record"), // v0.73
            // v0.79: PG's pg_typeof on an array reports `integer[]` etc.
            Value::Array(a) => Cow::Owned(format!("{}[]", a.elem.sql_name())),
            Value::Null => Cow::Borrowed("unknown"),
        }
    }

    /// The column type this value reports as in RowDescription.
    pub fn col_type(&self) -> ColType {
        match self {
            Value::SmallInt(_) => ColType::SmallInt,
            Value::Int(_) => ColType::Int,
            Value::BigInt(_) => ColType::BigInt,
            Value::Float4(_) => ColType::Float4,
            Value::Float(_) => ColType::Float,
            Value::Numeric(_) => ColType::Numeric(None),
            Value::Text(_) => ColType::Text,
            Value::Jsonb(_) => ColType::Jsonb,       // v1.83
            Value::Xml(_) => ColType::Xml,           // v2.42
            Value::Jsonpath(_) => ColType::Jsonpath, // v1.85
            // v1.88: range / multirange values know their elem.
            Value::Range(r) => ColType::Range(r.elem),
            Value::Multirange(m) => ColType::Multirange(m.elem),
            Value::TsVector(_) => ColType::TsVector, // v1.94
            Value::TsQuery(_) => ColType::TsQuery,   // v1.94
            // v0.35: the value alone doesn't record the typmod; Char(None)
            // is the honest fallback (bare `character`).
            Value::BpChar(_) => ColType::Char(None),
            Value::SingleChar(_) => ColType::SingleChar, // v0.36
            Value::Bool(_) => ColType::Bool,
            Value::Date(_) => ColType::Date,
            Value::Timestamp(_) => ColType::Timestamp,
            Value::Timestamptz(_) => ColType::Timestamptz,
            Value::Time(_) => ColType::Time,         // v1.86
            Value::TimeTz(_, _) => ColType::TimeTz,  // v1.86
            Value::Interval(_) => ColType::Interval, // v1.86
            Value::Bytea(_) => ColType::Bytea,
            Value::BitString(_) => ColType::Bit, // v1.39
            Value::Tid(_, _) => ColType::Tid,    // v1.40
            Value::Uuid(_) => ColType::Uuid,
            Value::PgLsn(_) => ColType::PgLsn, // v0.64
            // v0.73: a whole-row value has composite (record) type.
            Value::Record(_) => ColType::Record,
            // v0.79: array values report their array type.
            Value::Array(a) => ColType::Array(a.elem),
            Value::Null => ColType::Text,
        }
    }
}

/// v0.29: `bytea_output` GUC values. `Hex` (`\xdeadbeef`) is the default;
/// `Escape` renders per PG docs Table 8.8 (printables literal, backslash
/// doubled, others as `\ooo` octal).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ByteaOutput {
    #[default]
    Hex,
    Escape,
}

/// v0.73: PG19 `record_out` composite literal: `(f1,f2,...)`. NULL
/// fields render as empty and unquoted; a field is double-quoted when it
/// is empty or contains `(`, `)`, `,`, `"`, `\`, or whitespace, with `"`
/// and `\` doubled inside the quotes (v1.92: PG19 rowtypes.c style).
/// Nested records render
/// recursively, so their parens trigger quoting (`("(1)")`).
pub fn record_text(fields: &[(String, Value)]) -> String {
    let mut out = String::from("(");
    for (i, (_, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if let Some(t) = v.to_text() {
            if record_field_needs_quote(&t) {
                out.push('"');
                // v1.92: PG19 record_out *doubles* `"` and `\`
                // inside a quoted field (it does not backslash-
                // escape; that is array_out's style).
                for ch in t.chars() {
                    if ch == '"' || ch == '\\' {
                        out.push(ch);
                    }
                    out.push(ch);
                }
                out.push('"');
            } else {
                out.push_str(&t);
            }
        }
        // NULL -> empty, unquoted.
    }
    out.push(')');
    out
}

fn record_field_needs_quote(t: &str) -> bool {
    t.is_empty()
        || t.chars()
            .any(|c| matches!(c, '(' | ')' | ',' | '"' | '\\') || c.is_whitespace())
}

/// v0.73: PG19 null test for whole-row values: a record is null iff every
/// field is null (so `count(t.*)` skips null-extended join rows and
/// `(t.*) IS NULL` matches PG). Plain `Value::Null` is null; every other
/// scalar is not.
pub fn value_is_null(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Record(fields) => fields.iter().all(|(_, f)| value_is_null(f)),
        _ => false,
    }
}

/// `\x` + lowercase hex, like Postgres' hex-format bytea output.
fn bytea_text(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + b.len() * 2);
    out.push_str("\\x");
    for &byte in b {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// v0.36: PG's `charout` for the one-byte `"char"` type: byte 0 renders
/// as the empty string (a C string can't hold NUL), bytes with the high
/// bit set render as `\ooo` octal escapes, every other byte renders as
/// itself. (char.out: `'\377'::"char"` -> `\377`, `'\000'` -> empty.)
pub(crate) fn char_out(b: u8) -> String {
    if b == 0 {
        String::new()
    } else if b >= 0x80 {
        format!("\\{:03o}", b)
    } else {
        (b as char).to_string()
    }
}

/// v0.36: `charout` writing UTF-8 bytes straight into `out` (the `\ooo`
/// escape is pure ASCII, so this is byte-exact).
pub(crate) fn char_out_into(b: u8, out: &mut Vec<u8>) {
    if b == 0 {
        // NUL renders as the empty string.
    } else if b >= 0x80 {
        const OCT: &[u8; 8] = b"01234567";
        out.push(b'\\');
        out.push(OCT[(b >> 6) as usize]);
        out.push(OCT[((b >> 3) & 7) as usize]);
        out.push(OCT[(b & 7) as usize]);
    } else {
        out.push(b);
    }
}

/// v0.36: PG's `charin` for the one-byte `"char"` type (char.c, PG19).
/// Exact rules:
/// - exactly 4 bytes `\ooo` (backslash + 3 octal digits) -> the byte value
/// - otherwise the FIRST byte, silently discarding the rest (a
///   backwards-compatibility provision, per the char.c comment); the empty
///   string is NUL (ch[0] of "" is '\0')
/// `charin` is total: it never errors.
pub(crate) fn char_in(s: &str) -> u8 {
    let b = s.as_bytes();
    if b.len() == 4
        && b[0] == b'\\'
        && (b'0'..=b'7').contains(&b[1])
        && (b'0'..=b'7').contains(&b[2])
        && (b'0'..=b'7').contains(&b[3])
    {
        ((b[1] - b'0') << 6) | ((b[2] - b'0') << 3) | (b[3] - b'0')
    } else {
        // First byte; empty input -> NUL.
        b.first().copied().unwrap_or(0)
    }
}

/// v0.57: PG19's `namein` truncation (name.c): inputs to the `name`
/// type are silently truncated at NAMEDATALEN-1 = 63 *bytes*. PG cuts
/// raw bytes (it can split a multibyte character); we cut at the last
/// UTF-8 char boundary at or below 63 bytes so the result stays valid
/// UTF-8 — identical to PG for all ASCII input, and never panics.
pub(crate) fn truncate_name(s: &str) -> &str {
    const MAX: usize = 63; // NAMEDATALEN - 1
    if s.len() <= MAX {
        return s;
    }
    let mut end = MAX;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// v0.29: PG bytea `escape` output format (docs Table 8.8): printable ASCII
/// as-is, backslash doubled, others as `\ooo` octal.
pub(crate) fn bytea_escape(data: &[u8]) -> String {
    let mut out = String::new();
    for &b in data {
        if b == b'\\' {
            out.push_str("\\\\");
        } else if b >= 32 && b < 127 {
            out.push(b as char);
        } else {
            out.push_str(&format!("\\{:03o}", b));
        }
    }
    out
}

/// Canonical `8-4-4-4-12` lowercase hex.
fn uuid_text(u: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (i, &byte) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Parse `\xdeadbeef` (or a bare even-length hex string) into bytes.
/// `Err(())` = malformed (caller maps to 22P02).
/// v0.29: rich bytea parse errors so callers can emit PG's exact messages.
/// Hex-format failures are 22023 with PG's specific texts; anything else
/// is the generic 22P02 `invalid input syntax for type bytea`.
#[derive(Debug, PartialEq, Eq)]
pub enum ByteaParseError {
    /// `\x` hex with an odd number of digits.
    OddHexDigits,
    /// `\x` hex with a non-hex digit (the offending char).
    BadHexDigit(char),
    /// Escape format or otherwise malformed.
    Invalid,
}

pub fn parse_bytea(s: &str) -> Result<Vec<u8>, ByteaParseError> {
    // Hex format: `\x` followed by hex digits. PG ignores whitespace
    // between the hex digits (e.g. '\x De Ad Be Ef ').
    if let Some(hex) = s.strip_prefix("\\x").or_else(|| s.strip_prefix("\\X")) {
        let digits: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        if digits.len() % 2 != 0 {
            return Err(ByteaParseError::OddHexDigits);
        }
        let mut out = Vec::with_capacity(digits.len() / 2);
        let mut i = 0;
        while i < digits.len() {
            let hi = (digits[i] as char)
                .to_digit(16)
                .ok_or(ByteaParseError::BadHexDigit(digits[i] as char))?;
            let lo = (digits[i + 1] as char)
                .to_digit(16)
                .ok_or(ByteaParseError::BadHexDigit(digits[i + 1] as char))?;
            out.push((hi * 16 + lo) as u8);
            i += 2;
        }
        return Ok(out);
    }
    // Escape format: literal bytes, with `\\` for a backslash and
    // `\ooo` (three octal digits) for an arbitrary byte — like Postgres.
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'\\' {
                out.push(b'\\');
                i += 1;
            } else if i + 2 < bytes.len()
                && (bytes[i] as char).is_digit(8)
                && (bytes[i + 1] as char).is_digit(8)
                && (bytes[i + 2] as char).is_digit(8)
            {
                let v = (bytes[i] - b'0') as u16 * 64
                    + (bytes[i + 1] - b'0') as u16 * 8
                    + (bytes[i + 2] - b'0') as u16;
                if v > 255 {
                    return Err(ByteaParseError::Invalid);
                }
                out.push(v as u8);
                i += 3;
            } else {
                return Err(ByteaParseError::Invalid);
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Parse a UUID in canonical `8-4-4-4-12` form (also accepts 32 bare hex
/// digits). `Err(())` = malformed (caller maps to 22P02).
pub fn parse_uuid(s: &str) -> Result<[u8; 16], ()> {
    let hex: String = s.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(());
    }
    // Dashes, when present, must be in the 8-4-4-4-12 positions.
    if s.contains('-') {
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() != 5
            || parts[0].len() != 8
            || parts[1].len() != 4
            || parts[2].len() != 4
            || parts[3].len() != 4
            || parts[4].len() != 12
        {
            return Err(());
        }
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 16];
    for i in 0..16 {
        let hi = (bytes[2 * i] as char).to_digit(16).ok_or(())?;
        let lo = (bytes[2 * i + 1] as char).to_digit(16).ok_or(())?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Ok(out)
}

thread_local! {
    /// Session `extra_float_digits` (PG19 float.c): > 0 selects the
    /// shortest round-trip rendering; <= 0 selects the legacy
    /// fixed-significant-digit rendering (FLT_DIG/DBL_DIG + efd
    /// digits via pg_strfromd). Installed per statement by the
    /// server, like the datetime session context.
    static EXTRA_FLOAT_DIGITS: std::cell::Cell<i32> = const { std::cell::Cell::new(1) };
}

pub fn set_extra_float_digits(v: i32) {
    EXTRA_FLOAT_DIGITS.with(|c| c.set(v));
}

thread_local! {
    /// v2.55: the session `search_path`, parsed to its schema list
    /// (PG19 namespace.c): `$user`, `pg_catalog` and `pg_temp` are
    /// dropped (the catalog is virtual in this engine and temp
    /// tables live in their own map, consulted before the path).
    /// Installed per statement by the server next to the other
    /// session-context values; empty means "never installed" and
    /// resolves as the PG default (`public` only, for this engine's
    /// bare-name storage of public relations).
    static SEARCH_PATH: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// v2.55: install the session search_path (raw GUC text) for the
/// statement about to run.
pub fn set_search_path(raw: Option<&str>) {
    let mut out: Vec<String> = Vec::new();
    if let Some(raw) = raw {
        for part in raw.split(',') {
            let e = part.trim().trim_matches('"');
            if e.is_empty() || e == "$user" || e == "pg_catalog" || e == "pg_temp" {
                continue;
            }
            out.push(e.to_string());
        }
    }
    SEARCH_PATH.with(|c| *c.borrow_mut() = out);
}

/// v2.55: the effective search_path schema list for name
/// resolution: the installed list, or `["public"]` when the server
/// never installed one (unit tests, WAL recovery).
pub(crate) fn search_path_schemas() -> Vec<String> {
    SEARCH_PATH.with(|c| {
        let v = c.borrow();
        if v.is_empty() {
            vec!["public".to_string()]
        } else {
            v.clone()
        }
    })
}

fn extra_float_digits() -> i32 {
    EXTRA_FLOAT_DIGITS.with(|c| c.get())
}

/// PG19 pg_strfromd rendering: `%.*g` with `ndig` significant
/// digits — scientific when the decimal exponent is < -4 or
/// >= ndig, trailing zeros stripped, exponent signed with at
/// least two digits.
fn float_g_text(f: f64, ndig: i32) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    let ndig = ndig.clamp(1, 17) as usize;
    let sci = format!("{:.*e}", ndig - 1, f);
    let epos = sci.find('e').unwrap();
    let (mant, exp_s) = sci.split_at(epos);
    let exp: i32 = exp_s[1..].parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    // %g: scientific if exp < -4 || exp >= ndig (exp is the power
    // of the leading digit, i.e. value = d.ddd * 10^exp).
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if exp < -4 || exp >= ndig as i32 {
        let mut m = String::new();
        m.push_str(&digits[..1]);
        let frac = digits[1..].trim_end_matches('0');
        if !frac.is_empty() {
            m.push('.');
            m.push_str(frac);
        }
        out.push_str(&m);
        out.push_str(&format!("e{:+03}", exp));
        return out;
    }
    if exp >= 0 {
        let int_len = (exp + 1) as usize;
        if digits.len() > int_len {
            out.push_str(&digits[..int_len]);
            let frac = digits[int_len..].trim_end_matches('0');
            if !frac.is_empty() {
                out.push('.');
                out.push_str(frac);
            }
        } else {
            out.push_str(&digits);
            for _ in 0..(int_len - digits.len()) {
                out.push('0');
            }
        }
    } else {
        out.push_str("0.");
        for _ in 0..(-exp - 1) {
            out.push('0');
        }
        out.push_str(digits.trim_end_matches('0'));
    }
    out
}

/// Shortest round-trip float rendering, Postgres-style.
fn float_text(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    // v1.94: extra_float_digits <= 0 -> pg_strfromd with
    // DBL_DIG + efd significant digits (PG19 float8out).
    let efd = extra_float_digits();
    if efd <= 0 {
        return float_g_text(f, 15 + efd);
    }
    // v0.22: `{}` on f64 never uses scientific notation, so huge
    // magnitudes explode into hundreds of digits. PostgreSQL's %g
    // (17 significant digits for float8) switches to scientific when
    // the decimal exponent is >= 17 or < -4; mirror that so e.g.
    // trunc('1e200'::numeric) prints "1e+200" like PG.
    if f != 0.0 {
        let a = f.abs();
        if a >= 1e17 || a < 1e-4 {
            return float_scientific(f);
        }
    }
    // `{}` on f64 already prints the shortest string that round-trips.
    format!("{}", f)
}

/// Scientific notation à la PostgreSQL float8out: shortest
/// significant digits, `e+NN`/`e-NN` with a sign and at least two
/// exponent digits (`1e+200`, `1.5e-07`).
fn float_scientific(f: f64) -> String {
    let s = format!("{:e}", f);
    let epos = s.find('e').unwrap_or(s.len());
    let (mant, exp) = s.split_at(epos);
    let exp: i32 = exp[1..].parse().unwrap_or(0);
    format!("{}e{:+03}", mant, exp)
}

/// Same for f32 (real): Rust's Display already prints the shortest
/// string that round-trips at f32 precision, so `1.1::real` prints
/// `1.1` rather than `1.100000023841858`. v0.22: huge magnitudes get
/// the same scientific treatment as float8 (threshold at 1e9 for
/// float4's 9 significant digits).
fn float4_text(f: f32) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    // v1.94: extra_float_digits <= 0 -> pg_strfromd with
    // FLT_DIG + efd significant digits (PG19 float4out).
    let efd = extra_float_digits();
    if efd <= 0 {
        return float_g_text(f as f64, 6 + efd);
    }
    if f != 0.0 {
        let a = f.abs();
        if a >= 1e9 || a < 1e-4 {
            return float_scientific(f as f64);
        }
    }
    format!("{}", f)
}

/// v0.35: strip trailing ASCII spaces, like PG19's `rtrim1` /
/// `bcTruelen` in varchar.c. bpchar blank-padding is always ASCII space
/// (0x20); only that byte is significant, never other whitespace.
pub fn rtrim_spaces(s: &str) -> &str {
    s.trim_end_matches(' ')
}

/// The cells of one row. A reference count controls the memory, thus a
/// clone increases the count and does not copy the cells.
///
/// An MVCC write adds a new [`RowVersion`]. It does not change the cells
/// of a row that is in the table. Thus a shared row is always safe. The
/// cells are behind a private `Arc`, so no code can get write access to
/// a row that it shares. This keeps the rule.
///
/// Note: a `Row` holds the cells only. For a row record, see
/// [`RowVersion`].
///
/// `Arc<Vec<Value>>` and not `Arc<[Value]>`: the second is one heap
/// block and not two, but its handle is 16 bytes and not 8, which makes
/// the large per-scan row buffers larger. See `benches/BASELINE.md`.
#[derive(Clone, Debug, PartialEq)]
pub struct Row(Arc<Vec<Value>>);

impl Row {
    /// Make a row from its cells. Clone the `Row` after this to share
    /// the cells.
    pub fn new(cells: Vec<Value>) -> Row {
        Row(Arc::new(cells))
    }

    /// Take the cells out. This copies them only if another handle
    /// shares them.
    pub fn into_cells(self) -> Vec<Value> {
        Arc::try_unwrap(self.0).unwrap_or_else(|c| (*c).clone())
    }
}

impl Default for Row {
    /// An empty row. All empty rows share one buffer, thus this function
    /// does not allocate. `Arc::default()` allocates for each call.
    fn default() -> Row {
        static EMPTY: std::sync::OnceLock<Row> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| Row(Arc::new(Vec::new()))).clone()
    }
}

impl std::ops::Deref for Row {
    type Target = [Value];

    fn deref(&self) -> &[Value] {
        &self.0
    }
}

impl From<Vec<Value>> for Row {
    fn from(cells: Vec<Value>) -> Row {
        Row::new(cells)
    }
}

/// One version of one row. UPDATE = mark the old version's `xmax` and
/// append a new version; DELETE = mark `xmax`.
#[derive(Clone, Debug)]
pub struct RowVersion {
    /// Globally unique, never reused (survives crashes via the WAL).
    pub id: u64,
    pub values: Row,
    /// Xid of the creating transaction.
    pub xmin: u64,
    /// Xid of the deleting/updating transaction; 0 = not deleted.
    pub xmax: u64,
    /// v0.37: per-cell toast value id, parallel to `values.values`;
    /// 0 = stored plain inline, otherwise a key into the owning
    /// table's `toast_info` (and, for out-of-line values, the
    /// `chunk_id` in the toast table).
    pub toast: Vec<u32>,
}

impl RowVersion {
    /// v0.37: build a row version with no toasted cells (`toast` all
    /// zero, parallel to `values`).
    pub fn plain(id: u64, values: Row, xmin: u64) -> Self {
        let n = values.len();
        RowVersion {
            id,
            values,
            xmin,
            xmax: 0,
            toast: vec![0; n],
        }
    }
}

/// One table version. Tables themselves are versioned so that
/// CREATE/DROP TABLE are transactional under MVCC.
#[derive(Clone, Debug)]
pub struct Table {
    pub columns: Vec<(String, ColType)>,
    /// v1.41: the real PostgreSQL attribute number per live column,
    /// parallel to `columns`. PG never reuses attnums: `ALTER TABLE ADD
    /// COLUMN` assigns `max(all attnums ever)+1`, so after DROP+ADD the
    /// numbers have gaps (unlike the 1-based position). Reported by the
    /// `pg_attribute` catalog view.
    pub attnums: Vec<i16>,
    /// v1.41: next attnum to assign (`max(attnums ever)+1`; 1-based).
    /// Never decremented — dropped columns' numbers are not reused.
    pub next_attnum: i16,
    /// v1.41: `fillfactor` storage parameter (10–100, default 100),
    /// from `WITH (fillfactor = N)` at CREATE TABLE. Drives the
    /// `pg_relation_size` heap page simulation (PG19
    /// `RelationGetTargetPageFreeSpace`).
    pub fillfactor: u8,
    /// v0.81: named composite type per column, parallel to `columns`
    /// (`Some(name)` iff the column's `ColType` is `Composite`).
    pub composite_types: Vec<Option<String>>,
    /// v0.85: domain name per column, parallel to `columns`
    /// (`Some(d)` iff the column was declared with domain type `d`,
    /// possibly as `d[]`).
    pub domain_types: Vec<Option<String>>,
    /// v2.50: enum type name per column, parallel to `columns`
    /// (`Some(t)` iff the column's `ColType` is `Enum` or
    /// `Array` of enums declared as `t` / `t[]`).
    pub enum_types: Vec<Option<String>>,
    /// v1.93: declared bit typmod per column, parallel to `columns`
    /// (`Some((n, varying))` for `bit(n)` / `bit varying(n)`; bare
    /// `bit` is `(1, false)`). Enforced on row writes (varbit.c).
    pub bit_typmods: Vec<Option<(i32, bool)>>,
    /// v2.53: declared timestamp precision per column, parallel
    /// to `columns` (`Some(p)` for `timestamp(p)` /
    /// `timestamptz(p)` columns). Enforced (rounding) on row
    /// writes (PG's AdjustTimestampForTypmod).
    pub ts_typmods: Vec<Option<i32>>,
    /// v0.85: iff `domain_types[i]` is `Some` and the column was
    /// declared as `d[]`: the domain applies per array element.
    pub domain_elem: Vec<bool>,
    pub rows: Vec<RowVersion>,
    /// Row-version id -> position in `rows`. Keeps id lookups O(1) so
    /// multi-row writes don't degrade to O(rows) per row. Hashed with
    /// `FxHasher` instead of the default `SipHash`: row-version ids are
    /// server-assigned counters, not attacker-controlled input, probed
    /// once per row on every INSERT/UPDATE/DELETE (same rationale as
    /// `Database`'s catalog maps, see `fxhash.rs`).
    row_index: HashMap<u64, usize, FxBuildHasher>,
    /// Xid of the CREATE TABLE transaction.
    pub created_xmin: u64,
    /// Xid of the DROP TABLE transaction; 0 = not dropped.
    pub dropped_xmax: u64,
    // --- v0.9: constraints ---
    /// Per-column NOT NULL flags (PRIMARY KEY implies NOT NULL).
    pub not_null: Vec<bool>,
    /// v2.27: per-column not-null locality, parallel to `not_null`
    /// (PG19 conislocal for the column's not-null constraint): true
    /// when this table locally declared/added the not-null, false
    /// when it exists only by inheritance. Maintained by the CREATE /
    /// ALTER paths that change either vec; `nn_is_local` tolerates a
    /// short vec. Persists via the constraints codec's (nnlocal ...)
    /// section.
    pub nn_local: Vec<bool>,
    /// v2.27: per-column attribute locality (pg_attribute.attislocal)
    /// parallel to `columns`: false = the column exists on this table
    /// only by inheritance. PG19 semantics: a locally redeclared
    /// (merged) INHERITS column stays local; partition children are
    /// never local; DETACH / NO INHERIT / ONLY-parent drops localize.
    pub att_local: Vec<bool>,
    /// Per-column DEFAULTs; None = no default.
    pub defaults: Vec<Option<DefaultExpr>>,
    pub checks: Vec<CheckDef>,
    pub uniques: Vec<UniqueDef>,
    pub pkey: Option<UniqueDef>,
    pub fks: Vec<FkDef>,
    /// v2.44: EXCLUDE constraints (PG19 contype 'x'). Versions,
    /// WAL-replays, and checkpoints with the table via the s-expr
    /// constraints codec's (excls ...) section.
    pub excls: Vec<crate::sql::ExclDef>,
    /// v0.11: role that owns the table (the creating role).
    pub owner: String,
    /// v0.11: explicit GRANT entries (owner and superusers bypass).
    pub acl: Vec<AclEntry>,
    /// v0.11: column-level GRANT entries (empty = none granted).
    pub col_acl: Vec<ColAclEntry>,
    // --- v0.37: TOAST ---
    /// Table OID (`pg_class.oid`), assigned from `Database::next_oid`.
    pub oid: u32,
    /// OID of this table's toast table (`pg_class.reltoastrelid`);
    /// 0 = no toast table (no toastable columns).
    pub toast_relid: u32,
    /// `toast_tuple_target` reloption (default `TOAST_TUPLE_TARGET`).
    pub toast_target: u32,
    /// Per-column TOAST storage strategy (`toast_storage::*`), parallel
    /// to `columns`.
    pub col_storage: Vec<u8>,
    /// v0.41: per-column TOAST compression method, parallel to
    /// `columns`; `None` = no explicit method (PG's invalid/default
    /// `attcompression`), resolved to the session's
    /// `default_toast_compression` at compression time.
    pub col_compression: Vec<Option<ToastCompression>>,
    /// Toast value id -> storage state, for cells recorded in
    /// `RowVersion::toast`.
    pub toast_info: HashMap<u32, ToastInfo>,
    /// Next toast value id to assign in this table (starts at 1; 0
    /// means "not toasted" in `RowVersion::toast`).
    pub next_value_id: u32,
    /// v0.69: declarative partitioning metadata (`None` = not partitioned).
    pub partition: Option<PartitionInfo>,
    /// v0.96: table inheritance parents (PG19 `pg_inherits`), in link
    /// order. Names are relation names as written at CREATE/ALTER time;
    /// resolved against the visible catalog on each use. Empty = no
    /// parents (ordinary table).
    pub inherits: Vec<String>,
    /// v1.00: triggers defined on this table, in creation order (PG19
    /// `pg_trigger`, simplified). Versions, WAL-replays, and
    /// checkpoints with the table, so CREATE/DROP TRIGGER are fully
    /// transactional. Only BEFORE INSERT FOR EACH ROW triggers fire
    /// in v1.00.
    pub triggers: Vec<crate::sql::TriggerDef>,
    /// v1.95: `pg_class.relrowsecurity` — RLS enabled by
    /// `ALTER TABLE ... ENABLE ROW LEVEL SECURITY`.
    pub rls_enabled: bool,
    /// v1.95: `pg_class.relforcerowsecurity` — the table owner is also
    /// subject to policies (`FORCE ROW LEVEL SECURITY`).
    pub rls_forced: bool,
    /// v1.95: row-level-security policies (PG19 `pg_policy`), in
    /// creation order. Versions, WAL-replays, and checkpoints with the
    /// table via the s-expr constraints codec.
    pub policies: Vec<crate::sql::PolicyDef>,
    /// v2.03: `pg_class.relreplident` — the table's replica identity
    /// (PG19 `ALTER TABLE ... REPLICA IDENTITY`). Versions and
    /// persists with the table via the constraints codec.
    pub replica_identity: ReplicaIdentity,
    /// v2.03: generated columns, parallel to `columns`:
    /// `Some((expr, stored))` for `GENERATED ALWAYS AS (expr)
    /// STORED|VIRTUAL`. Values are materialized on write for both
    /// kinds in this engine. Persists via the constraints codec.
    pub gen_cols: Vec<Option<(crate::sql::Expr, bool)>>,
    /// v2.28: identity columns, parallel to `columns`: 0 = not an
    /// identity column, b'a' = GENERATED ALWAYS AS IDENTITY,
    /// b'd' = GENERATED BY DEFAULT AS IDENTITY (PG19 pg_attribute
    /// attidentity). The backing sequence is an ordinary owned
    /// sequence (Sequence::owned_by) and the value supply is the
    /// column's `defaults` Nextval entry, exactly like serial.
    /// May be SHORTER than `columns` for tables built by paths that
    /// do not maintain it — readers use `Table::identity_at`.
    /// Persists via the constraints codec.
    pub identity: Vec<u8>,
    /// v2.21: per-column collation name, parallel to `columns`
    /// (`Some(name)` for a column with an explicit COLLATE, or a
    /// collation inherited from its domain; `None` = the database
    /// default collation). May be SHORTER than `columns` for tables
    /// built by paths that do not maintain it — readers must treat
    /// missing entries as `None` (see `Table::col_collation`).
    /// Runtime-only in v2.21 (not WAL-logged / checkpointed; same
    /// durability class as user-defined casts).
    pub col_collations: Vec<Option<String>>,
    /// v2.30: per-column statistics target (PG19 pg_attribute
    /// attstattarget), parallel to `columns`; -1 = default. May be
    /// SHORTER than `columns` — readers use `Table::col_stattarget_at`.
    /// Runtime-only like `col_collations` (the v2.16 SET STATISTICS
    /// action previously validated and discarded the value).
    pub col_stattarget: Vec<i32>,
}

/// v2.03: replica identity kind (PG19 `relreplident`).
#[derive(Clone, Debug, PartialEq, Default)]
pub enum ReplicaIdentity {
    #[default]
    Default,
    Full,
    Nothing,
    /// REPLICA IDENTITY USING INDEX <name>.
    Index(String),
}

impl Table {
    pub fn new(columns: Vec<(String, ColType)>, created_xmin: u64) -> Self {
        let n = columns.len();
        // v0.37: compute storage strategies before `columns` moves.
        let col_storage: Vec<u8> = columns
            .iter()
            .map(|(_, t)| t.default_toast_storage())
            .collect();
        Table {
            columns,
            // v1.41: fresh tables get sequential attnums 1..=n.
            attnums: (1..=n as i16).collect(),
            next_attnum: n as i16 + 1,
            // v1.41: default fillfactor 100 (`with_def` overrides from
            // reloptions).
            fillfactor: 100,
            // v0.81: no named composites by default.
            composite_types: vec![None; n],
            // v0.85: no domain-typed columns by default.
            domain_types: vec![None; n],
            // v2.50: no enum-typed columns by default.
            enum_types: vec![None; n],
            // v1.93: no declared bit typmods by default.
            bit_typmods: vec![None; n],
            // v2.53: no declared timestamp precisions by default.
            ts_typmods: vec![None; n],
            domain_elem: vec![false; n],
            rows: Vec::new(),
            row_index: HashMap::default(),
            created_xmin,
            dropped_xmax: 0,
            not_null: vec![false; n],
            nn_local: vec![true; n],
            att_local: vec![true; n],
            defaults: vec![None; n],
            checks: Vec::new(),
            uniques: Vec::new(),
            pkey: None,
            fks: Vec::new(),
            excls: Vec::new(),
            owner: "postgres".to_string(),
            acl: Vec::new(),
            col_acl: Vec::new(),
            // --- v0.37: TOAST (oid assigned by the caller via
            // `Database::alloc_oid`; toast table created on demand). ---
            oid: 0,
            toast_relid: 0,
            toast_target: toast_consts::TOAST_TUPLE_TARGET,
            col_storage,
            // v0.41: no explicit per-column compression methods.
            col_compression: vec![None; n],
            toast_info: HashMap::new(),
            next_value_id: 1,
            // v0.69: not partitioned by default.
            partition: None,
            // v0.96: no inheritance parents by default.
            inherits: Vec::new(),
            // v1.00: no triggers by default.
            triggers: Vec::new(),
            // v1.95: RLS off, no policies by default.
            rls_enabled: false,
            rls_forced: false,
            policies: Vec::new(),
            // v2.03: DEFAULT replica identity, no generated columns.
            replica_identity: ReplicaIdentity::Default,
            gen_cols: vec![None; n],
            identity: vec![0; n],
            // v2.21: no explicit column collations by default.
            col_collations: vec![None; n],
            // v2.30: default per-column statistics targets.
            col_stattarget: vec![-1; n],
        }
    }

    /// Build a table from a parsed v0.9 `TableDef` (constraints included).
    pub fn with_def(def: &TableDef, created_xmin: u64) -> Self {
        let mut t = Table::new(def.columns.clone(), created_xmin);
        // v1.41: `WITH (fillfactor = N)` (validated 10–100 at exec by
        // `validate_reloptions`; last wins, like PG).
        for (name, val) in &def.reloptions {
            if name == "fillfactor" {
                if let Ok(n) = val.parse::<u8>() {
                    t.fillfactor = n;
                }
            }
        }
        t.not_null = def.not_null.clone();
        // v2.27: the def's nn_local when the merge maintained it
        // (same length), else every not-null is local (plain CREATE).
        t.nn_local = if def.nn_local.len() == def.not_null.len() {
            def.nn_local.clone()
        } else {
            vec![true; def.not_null.len()]
        };
        // v2.27: same discipline for attribute locality.
        t.att_local = if def.att_local.len() == def.columns.len() {
            def.att_local.clone()
        } else {
            vec![true; def.columns.len()]
        };
        t.defaults = def.defaults.clone();
        // v2.03: generated columns (LIKE-expanded defs may be shorter).
        if def.gen_cols.len() == t.columns.len() {
            t.gen_cols = def.gen_cols.clone();
        }
        // v2.28: identity columns (same length discipline).
        if def.identity.len() == t.columns.len() {
            t.identity = def.identity.iter().map(|o| o.unwrap_or(0)).collect();
        }
        // v2.21: per-column collations (same length discipline).
        if def.collations.len() == t.columns.len() {
            t.col_collations = def.collations.clone();
        }
        t.checks = def.checks.clone();
        t.uniques = def.uniques.clone();
        t.pkey = def.pkey.clone();
        t.fks = def.fks.clone();
        t.excls = def.excls.clone();
        // v0.96: table inheritance links (pg_inherits equivalent).
        t.inherits = def.inherits.clone();
        // v0.81: named composite types per column.
        t.composite_types = def.composite_types.clone();
        // v2.50: enum type use per column (defensive resize: defs built
        // by older paths may be short).
        t.enum_types = def.enum_types.clone();
        t.enum_types.resize(t.columns.len(), None);
        // v0.85: domain type use per column.
        t.domain_types = def.domain_types.clone();
        t.domain_elem = def.domain_elem.clone();
        // v1.93: declared bit typmods per column.
        t.bit_typmods = def.bit_typmods.clone();
        // v2.53: declared timestamp precisions per column
        // (defensive resize like enum_types: older def paths may
        // be short).
        t.ts_typmods = def.ts_typmods.clone();
        t.ts_typmods.resize(t.columns.len(), None);
        // v0.72: per-column STORAGE overrides (LIKE ... INCLUDING
        // STORAGE); `None` keeps the type default from `Table::new`.
        for (i, s) in def.storage.iter().enumerate() {
            if let (Some(b), Some(slot)) = (s, t.col_storage.get_mut(i)) {
                *slot = *b;
            }
        }
        t
    }

    /// Index of a column by (already lowercased) name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|(n, _)| n == name)
    }

    /// v2.28: the identity kind of column `i`: 0 = none, b'a' =
    /// GENERATED ALWAYS, b'd' = GENERATED BY DEFAULT. Tolerant of a
    /// short `identity` vec.
    pub fn identity_at(&self, i: usize) -> u8 {
        self.identity.get(i).copied().unwrap_or(0)
    }

    /// v2.21: the collation of column `i` (`None` = database default).
    /// Tolerant of a short `col_collations` vec (paths that do not
    /// maintain it leave it empty).
    pub fn col_collation(&self, i: usize) -> Option<&str> {
        self.col_collations.get(i).and_then(|c| c.as_deref())
    }

    /// v2.21: set the collation of column `i`, growing the parallel
    /// vec with `None` padding as needed.
    pub fn set_col_collation(&mut self, i: usize, coll: Option<String>) {
        if self.col_collations.len() <= i {
            self.col_collations.resize(i + 1, None);
        }
        self.col_collations[i] = coll;
    }

    /// v2.30: the statistics target of column `i` (-1 = default).
    /// Tolerant of a short `col_stattarget` vec.
    pub fn col_stattarget_at(&self, i: usize) -> i32 {
        self.col_stattarget.get(i).copied().unwrap_or(-1)
    }

    /// v2.30: set the statistics target of column `i`, growing the
    /// parallel vec with -1 padding as needed.
    pub fn set_col_stattarget(&mut self, i: usize, target: i32) {
        if self.col_stattarget.len() <= i {
            self.col_stattarget.resize(i + 1, -1);
        }
        self.col_stattarget[i] = target;
    }

    /// v2.27: is column `i`'s not-null locally defined here?
    /// Tolerant of a short `nn_local` vec (paths that do not maintain
    /// it leave it empty): falls back to the not-null flag itself,
    /// i.e. an unmaintained not-null reads as local, matching the
    /// pre-v2.27 behaviour where inherited not-nulls could not be
    /// distinguished.
    pub fn nn_is_local(&self, i: usize) -> bool {
        self.nn_local
            .get(i)
            .copied()
            .unwrap_or_else(|| self.not_null.get(i).copied().unwrap_or(false))
    }

    /// v2.27: is column `i` locally defined (pg_attribute.attislocal)?
    /// Tolerant of a short vec: unmaintained columns read as local,
    /// matching pre-v2.27 behaviour.
    pub fn att_is_local(&self, i: usize) -> bool {
        self.att_local.get(i).copied().unwrap_or(true)
    }

    /// v2.27: set column `i`'s attribute locality, growing the vec
    /// (seeded all-local) as needed.
    pub fn set_att_local(&mut self, i: usize, local: bool) {
        if self.att_local.len() < self.columns.len() {
            self.att_local.resize(self.columns.len(), true);
        }
        if self.att_local.len() <= i {
            self.att_local.resize(i + 1, true);
        }
        self.att_local[i] = local;
    }

    /// v2.27: set column `i`'s not-null locality, growing the vec
    /// (seeded from the current flags) as needed.
    pub fn set_nn_local(&mut self, i: usize, local: bool) {
        if self.nn_local.len() < self.not_null.len() {
            let mut v: Vec<bool> = self
                .not_null
                .iter()
                .enumerate()
                .map(|(j, n)| {
                    if j < self.nn_local.len() {
                        self.nn_local[j]
                    } else {
                        *n
                    }
                })
                .collect();
            std::mem::swap(&mut v, &mut self.nn_local);
        }
        if self.nn_local.len() <= i {
            self.nn_local.resize(i + 1, true);
        }
        self.nn_local[i] = local;
    }

    /// Position of the row version with this id, if present (O(1)).
    pub fn row_pos(&self, id: u64) -> Option<usize> {
        let pos = self.row_index.get(&id).copied();
        debug_assert!(
            pos.map_or(true, |p| self.rows.get(p).is_some_and(|r| r.id == id)),
            "row_index out of sync with rows"
        );
        pos
    }

    /// Append a row version (O(1) amortized).
    pub fn push_version(&mut self, rv: RowVersion) {
        self.row_index.insert(rv.id, self.rows.len());
        self.rows.push(rv);
    }

    /// Remove the version at `pos` without preserving order; O(1).
    pub fn swap_remove_version(&mut self, pos: usize) -> RowVersion {
        let rv = self.rows.swap_remove(pos);
        self.row_index.remove(&rv.id);
        if pos < self.rows.len() {
            let moved_id = self.rows[pos].id;
            self.row_index.insert(moved_id, pos);
        }
        rv
    }

    /// Rebuild the id -> position index from scratch (O(rows)).
    pub fn rebuild_row_index(&mut self) {
        self.row_index.clear();
        for (i, r) in self.rows.iter().enumerate() {
            self.row_index.insert(r.id, i);
        }
    }
}

/// v0.22: bounded shell-type registry entry. PostgreSQL's
/// `CREATE TYPE name;` creates an undefined "shell" type that a later
/// `CREATE TYPE name (... LIKE = base)` completes. rustgres supports
/// only the shell + LIKE-completion forms (no I/O functions, no
/// composite/enum/range types): enough for the pg_regress float8
/// cluster, which builds a float8 alias this way.
/// v0.85: `CREATE DOMAIN` definition — a named type over a base type
/// with CHECK constraints (PG19 coerce_to_domain). Stored on
/// `ShellType`; WAL-logged and checkpointed like the composite
/// definition.
#[derive(Clone, Debug)]
pub struct DomainDef {
    /// The base type (builtins, `ColType::Array`, or `ColType::Composite`
    /// for a named composite base).
    pub base: ColType,
    /// Named base type (`Some(name)` when `base` is `Composite` or when
    /// the base is itself a domain); resolved at CREATE DOMAIN time.
    pub base_named: Option<String>,
    /// v0.85: domain-over-domain — the inner domain name. When set,
    /// `base`/`base_named` are the inner domain's resolved base; checks
    /// recurse into the inner domain first (PG19 checks innermost first).
    pub base_domain: Option<String>,
    pub checks: Vec<CheckDef>,
    pub not_null: bool,
    pub default: Option<DefaultExpr>,
    /// v1.92: bit typmod of the base when the domain is over
    /// bit(n)/bit varying(n) — (length, varying). ColType::Bit
    /// itself is typmod-free in this engine, so the domain carries
    /// it and check_domain_value enforces it. (Not yet carried by
    /// the WAL type record.)
    pub bit_typmod: Option<(i32, bool)>,
    /// v2.45: numeric(p,s) typmod of the base type — or of its
    /// element type when the domain is over `numeric(p,s)[]` (the
    /// array ColType is typmod-free, so the domain carries it and
    /// check_domain_value enforces it, like bit_typmod).
    /// Runtime-only (same durability class as `bit_typmod`).
    pub numeric_typmod: Option<(u32, i32)>,
    /// v2.54 fix round: char/varchar typmod of the base type — or of
    /// its element type when the domain is over `varchar(n)[...]` /
    /// `char(n)[...]` (the array ColType drops the element typmod,
    /// so the domain carries it and check_domain_value enforces it,
    /// like numeric_typmod). `(length, varying)`. Runtime-only (same
    /// durability class as `numeric_typmod`).
    pub char_typmod: Option<(i32, bool)>,
    /// v2.21: the domain's own collation (`CREATE DOMAIN ... AS text
    /// COLLATE name`); columns of this domain type inherit it unless
    /// they carry an explicit COLLATE. Runtime-only in v2.21 (same
    /// durability class as `bit_typmod`).
    pub collation: Option<String>,
    /// v2.40: the domain was declared over an array type
    /// (`CREATE DOMAIN d AS int[]`, including over another domain:
    /// `dposinta AS posint[]`). The domain-over-domain flattening
    /// above loses the array wrapper from `base`, so the declared
    /// shape is recorded separately for the array-of-domain
    /// element check in `check_domain_value`. Runtime-only (same
    /// durability class as `bit_typmod`).
    pub array_base: bool,
}

#[derive(Clone, Debug)]
pub struct ShellType {
    /// Base type name from LIKE = <base>; None while still a shell.
    pub like_base: Option<String>,
    /// v0.81: `CREATE TYPE name AS (field type, ...)` composite
    /// definition — ordered `(field_name, ColType,
    /// nested_composite_name)` triples. None for shell/LIKE types.
    /// v0.82: WAL-logged and checkpointed; committed definitions survive
    /// restart (pre-v0.82 this was a documented gap).
    pub composite: Option<Vec<(String, ColType, Option<String>)>>,
    /// v0.85: `CREATE DOMAIN` definition. None for shell/LIKE/composite
    /// types; a type is never both composite and domain.
    pub domain: Option<DomainDef>,
    /// v1.88: `CREATE TYPE ... AS RANGE` definition: `(elem, is_multi)`
    /// — a range type over `RangeElem`, or its auto-created multirange
    /// companion when `is_multi` is true.
    pub range: Option<(RangeElem, bool)>,
    /// v2.50: `CREATE TYPE ... AS ENUM` definition: ordered
    /// `(label, enumsortorder)` pairs, kept sorted by sortorder (PG19
    /// pg_enum rows; sortorders are float4 values assigned 1,2,3,...
    /// at CREATE and midpoint-split by ALTER TYPE ADD VALUE, with a
    /// renumber to 1..n when a midpoint is not representable). None
    /// for non-enum types; a type is never more than one of
    /// composite/domain/range/enum. WAL-logged (v40) and checkpointed
    /// (v38) like the composite definition.
    pub enum_labels: Option<Vec<(String, f32)>>,
}

/// v0.86: a user-defined function definition. `arg_types` / `ret_type`
/// are stored as written and resolved at call time (so a type created
/// after the function still resolves). `body` is the raw body string;
/// `parsed` is the body parsed once at CREATE time into its statement
/// list (v1.32: SQL bodies may hold multiple statements; the executor
/// runs them in order and takes the last statement's result).
/// Re-parsed from `body` after WAL replay / checkpoint restore.
/// v1.96: user-defined aggregate (CREATE AGGREGATE): a state
/// transition function folded over the input rows, optionally
/// finalized. Stored by (lowercased, possibly qualified) name.
#[derive(Debug, Clone)]
pub struct AggDef {
    pub sfunc: String,
    pub stype: String,
    pub finalfunc: Option<String>,
    pub initcond: Option<String>,
    pub arg_types: Vec<String>,
    /// v1.96: creating role (DROP AGGREGATE / privilege checks).
    pub owner: String,
    /// v2.41: ordered-set aggregate (aggkind 'o'/'h') and its
    /// sort-argument types.
    pub ordered_set: bool,
    pub hypothetical: bool,
    /// Recorded for catalog fidelity (pg_aggregate.aggsorttypes);
    /// call sites re-derive the sort keys from the call itself.
    #[allow(dead_code)]
    pub sort_types: Vec<String>,
    /// v2.59: combine/serialize/deserialize functions and the
    /// FINALFUNC_MODIFY code (pg_aggregate.aggcombinefn/aggserialfn/
    /// aggdeserialfn/aggfinalmodify: b'r' read-only default, b's'
    /// shareable, b'w' read-write). Before v2.59 these were validated
    /// at CREATE and discarded, so pg_aggregate could not be served.
    pub combinefunc: Option<String>,
    pub serialfunc: Option<String>,
    pub deserialfunc: Option<String>,
    pub finalfunc_modify: u8,
}

#[derive(Clone, Debug)]
pub struct FuncDef {
    pub name: String,
    pub arg_names: Vec<Option<String>>,
    pub arg_types: Vec<String>,
    pub ret_type: String,
    pub returns_set: bool,
    pub lang: crate::sql::FuncLang,
    pub body: String,
    pub parsed: Option<Vec<crate::sql::Stmt>>,
    /// v1.01: parsed multi-statement plpgsql body (statement sequences +
    /// EXCEPTION blocks). `Some` only when the v0.97 single-RETURN
    /// desugar did not apply; then `body` holds the original source and
    /// `parsed` is None. Rebuilt from `body` after WAL replay /
    /// checkpoint restore.
    pub plpgsql: Option<crate::sql::PlpgsqlBody>,
    pub volatility: crate::sql::FuncVolatility,
    pub strict: bool,
    /// v1.96: SECURITY DEFINER.
    pub security_definer: bool,
    /// v1.96: CREATE PROCEDURE (separate PG namespace from functions).
    pub is_procedure: bool,
    /// v2.04: RETURNS TABLE declared columns (name, type name);
    /// empty for other return shapes. PG names a table function's
    /// output columns from this list, not from the body's aliases.
    pub table_cols: Vec<(String, String)>,
    /// v2.12: argument modes parallel to `arg_types`
    /// (`crate::sql::ArgMode::code` bytes: 0 IN, 1 OUT, 2 INOUT,
    /// 3 VARIADIC). May be shorter than `arg_types` for definitions
    /// built by older code paths; missing entries mean IN.
    pub arg_modes: Vec<u8>,
    /// v2.45: COMMENT ON FUNCTION text (pg_description), read back
    /// via obj_description(oid, 'pg_proc'). In-memory like
    /// db_comment: COMMENT statements are not WAL-logged in this
    /// engine, so a comment does not survive a checkpoint.
    pub comment: Option<String>,
    /// v2.57: parameter DEFAULT expressions, parallel to
    /// `arg_types`, each stored as an `encode_expr` s-expr string
    /// (None = no default). Only input positions can carry one
    /// (validated at CREATE). Decoded on demand at call sites.
    pub arg_defaults: Vec<Option<String>>,
}

impl FuncDef {
    /// v2.12: the mode of argument `i` (IN when not recorded).
    pub fn arg_mode(&self, i: usize) -> crate::sql::ArgMode {
        crate::sql::ArgMode::from_code(self.arg_modes.get(i).copied().unwrap_or(0))
    }
    /// v2.12: the function's identity argument types: input
    /// arguments only (IN / INOUT / VARIADIC), PG19 proargtypes.
    pub fn input_arg_types(&self) -> Vec<String> {
        self.arg_types
            .iter()
            .enumerate()
            .filter(|(i, _)| self.arg_mode(*i).is_input())
            .map(|(_, t)| t.clone())
            .collect()
    }
    /// v2.57: the decoded DEFAULT expression for argument `i`, if
    /// the parameter declares one.
    pub fn default_expr(&self, i: usize) -> Option<crate::sql::Expr> {
        let s = self.arg_defaults.get(i)?.as_ref()?;
        crate::sql::decode_expr(s).ok()
    }

    /// v2.12: does the function declare any output parameters
    /// (OUT/INOUT args, or RETURNS TABLE columns)?
    pub fn has_outputs(&self) -> bool {
        !self.table_cols.is_empty()
            || self
                .arg_types
                .iter()
                .enumerate()
                .any(|(i, _)| self.arg_mode(i).is_output())
    }
}

/// v1.38: a user-defined cast definition, keyed by (source, target)
/// canonical type name in `Database::casts`. Only the binary method
/// (`WITHOUT FUNCTION`) is supported; the context records whether the
/// cast may be applied implicitly, on assignment, or explicitly only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastDef {
    pub context: crate::sql::CastContext,
    /// v2.50: the WITH FUNCTION cast function name, as written at
    /// CREATE CAST (None for WITHOUT FUNCTION / WITH INOUT). RI
    /// validation checks EXECUTE on it as the referenced table's
    /// owner (PG19 ri_triggers.c fast path).
    pub function: Option<String>,
}

/// v0.86: a user-defined operator definition: `name` (e.g. `=`, `?=`)
/// mapping to `procedure` for `(leftarg, rightarg)`.
#[derive(Clone, Debug)]
pub struct OperDef {
    pub name: String,
    pub procedure: String,
    pub leftarg: Option<String>,
    pub rightarg: Option<String>,
    pub commutator: Option<String>,
    pub negator: Option<String>,
    pub hashes: bool,
    pub merges: bool,
}

/// The whole database: table name -> versions of that table (usually one).
/// Multiple live versions of one name can only arise from concurrent
/// uncommitted CREATEs; the commit-time check in server.rs rejects the
/// second committer with 40001.
#[derive(Clone, Debug)]
pub struct Database {
    /// Keyed by table name — a short, trusted identifier (whoever is
    /// connected to this server chose it), looked up several times per
    /// query (`find_table`). Hashed with `FxHasher` instead of the
    /// default `SipHash`: SipHash's flooding resistance is wasted on a
    /// key that isn't attacker-controlled input from an untrusted
    /// boundary, and its fixed per-call mixing cost showed up at 6.75%
    /// of Callgrind `Ir` on an ordinary query (see `benches/BASELINE.md`,
    /// "catalog HashMap hasher"). Same rationale for the five maps below.
    pub tables: HashMap<String, Vec<Table>, FxBuildHasher>,
    /// v0.22: session-local temporary tables, keyed by session id then
    /// table name. A temp table shadows any permanent table of the same
    /// name *only within its owning session* (PostgreSQL semantics); the
    /// permanent table is never deleted by temp DDL. Temp tables are
    /// single-version (no MVCC history), never checkpointed, never
    /// WAL-logged, and are dropped automatically when the session ends.
    /// DDL on them is still statement-atomic via the txn undo log
    /// (`WriteOp::CreateTempTable` / `WriteOp::DropTempTable`).
    pub temp_tables: HashMap<u64, HashMap<String, Table, FxBuildHasher>, FxBuildHasher>,
    /// v2.49: ON COMMIT actions for temp tables, by session then
    /// table name: 2 = DELETE ROWS, 3 = DROP (PRESERVE ROWS and no
    /// clause are not recorded). Temp tables are session-local and
    /// never WAL-logged, so a side map is the whole state.
    pub temp_on_commit: HashMap<u64, HashMap<String, u8, FxBuildHasher>, FxBuildHasher>,
    /// v0.87: session-local temporary indexes, keyed by session id then
    /// index name. Like temp tables, these shadow nothing (index names
    /// are session-scoped for temp tables) and are dropped when the
    /// session ends. Never checkpointed, never WAL-logged.
    pub temp_indexes: HashMap<u64, HashMap<String, Index, FxBuildHasher>, FxBuildHasher>,
    /// v2.34: sessions that have created a temp object at least
    /// once. PG creates the backend's temp namespace (pg_temp_N)
    /// on first use and it persists for the session's life —
    /// current_schemas(true) lists it even after every temp
    /// table is dropped. Cleared when the session ends (the
    /// temp-state cleanup in storage.rs removes the entry).
    pub temp_schema_sessions: std::collections::HashSet<u64>,
    /// Secondary indexes by index name (v0.8). DDL is transactional: each
    /// definition carries creator/deleter xids, and entries for
    /// uncommitted row versions are filtered by visibility at scan time.
    pub indexes: HashMap<String, Index, FxBuildHasher>,
    /// ANALYZE statistics by table name (v0.8). Updated non-transactionally
    /// by ANALYZE, like PostgreSQL; never WAL-logged, rebuilt by ANALYZE.
    pub stats: HashMap<String, TableStats, FxBuildHasher>,
    /// v2.30: inherited ANALYZE statistics (pg_statistic stxdinherit
    /// rows / family estimates) by table name — computed over the
    /// union of a table's inheritance/partition family when ANALYZE
    /// runs on a table with descendants. Same durability model as
    /// `stats`.
    pub stats_inh: HashMap<String, TableStats, FxBuildHasher>,
    /// v2.33: pg_class statistics fields (relpages / reltuples /
    /// relallvisible / relallfrozen) by relation name — tables under
    /// their storage key, indexes under the index name. Same
    /// non-transactional durability model as `stats`.
    pub rel_stats: HashMap<String, RelStats, FxBuildHasher>,
    /// v2.34: pg_stat_* monitoring counters by relation storage key
    /// (temp tables under a `temp:<session>:<name>` key). Same
    /// in-memory durability model as `rel_stats`.
    pub pgstat_rel: HashMap<String, PgRelStat, FxBuildHasher>,
    /// v2.34: database-level + shared pg_stat_* counters.
    pub pgstat_shared: PgSharedStat,
    /// v2.34: committed function statistics by function name.
    pub pgstat_func: HashMap<String, PgFuncStat, FxBuildHasher>,
    /// v2.34: COMMENT ON DATABASE text (pg_shdescription for the
    /// one database this engine hosts; shobj_description reads it).
    pub db_comment: Option<String>,
    /// v2.54: pg_description texts for the object families
    /// obj_description / col_description read back (COMMENT ON
    /// TABLE / INDEX / COLUMN / CONSTRAINT). In-memory like
    /// db_comment (a rolled-back COMMENT leaks; documented
    /// divergence, same precedent). Keys: `rel:<oid>` for pg_class
    /// objects, `col:<rel_oid>:<attnum>` for columns,
    /// `con:<table storage key>:<constraint name>` for constraints
    /// (constraint OIDs are positional in this engine's pg_constraint
    /// scan, so they cannot key the store directly).
    pub obj_comments: std::collections::HashMap<String, String>,
    /// v2.62: per-index-column statistics targets set by
    /// `ALTER INDEX .. ALTER COLUMN n SET STATISTICS k`, keyed by
    /// index name (parallel-vec semantics like Table::col_stattarget:
    /// -1 / absent = default, displayed as NULL attstattarget).
    /// Runtime-only like obj_comments.
    pub index_stattargets: std::collections::HashMap<String, Vec<i32>>,
    /// v2.34: CREATE TABLESPACE registry (names only; tablespace
    /// placement is not modeled — SET TABLESPACE validates against
    /// this set plus the built-in pg_default / pg_global).
    /// In-memory like db_comment.
    pub tablespaces: std::collections::HashSet<String>,
    /// v2.34: per-index REINDEX generation. PG assigns a fresh
    /// OID on REINDEX; this engine's index OIDs are positional
    /// (40000 + name-sorted index), so the generation offsets
    /// them (see catalog::index_oid_map). In-memory only.
    pub index_oid_gen: HashMap<String, i64, FxBuildHasher>,
    /// v2.17: extended-statistics objects (CREATE STATISTICS). Like
    /// `stats`, kept in a non-transactional side registry: the objects
    /// are DDL in PG, but this engine's precedent for analyzer state
    /// (and casts) is an in-memory map; WAL/checkpoint durability is a
    /// recorded hold-back. Keyed by (schema, name).
    pub ext_stats: Vec<ExtStatObj>,
    /// Shell types by name (v0.22, bounded — see `ShellType`). Types are
    /// database-global and transactional via the statement undo log
    /// (`WriteOp::CreateType` / `WriteOp::DropType`). v0.82: type DDL is
    /// WAL-logged (`WalRecord::CreateType` / `DropType`) and the catalog
    /// is checkpointed, so committed types survive restart. (Pre-v0.82
    /// they vanished on restart.) Types carry no xid, so a checkpoint
    /// may snapshot an uncommitted CREATE TYPE — a known minor gap.
    pub types: HashMap<String, ShellType, FxBuildHasher>,
    /// v0.87: functions by name; each name maps to its overload list
    /// (same name, different argument signatures). DDL is transactional
    /// via WriteOp undo; committed definitions are WAL-logged and
    /// checkpointed.
    pub functions: HashMap<String, Vec<FuncDef>, FxBuildHasher>,
    /// v0.86: operators by name; each name maps to the (usually
    /// single) definitions for its arities. Transactional, WAL-logged
    /// and checkpointed like functions.
    pub operators: HashMap<String, Vec<OperDef>, FxBuildHasher>,
    /// v2.50: transactional enum-value safety (PG19's
    /// uncommitted_enum_values / uncommitted_enum_types in
    /// typcache.c): labels added by ALTER TYPE ADD VALUE in a
    /// transaction are unsafe to *use* (cast, enum_first/last/range)
    /// until that transaction commits — 55P03. Entries are
    /// `(xid, type_name, label)`; only entries whose xid equals the
    /// statement's own transaction id can fire, and a statement runs
    /// under a fresh xid per transaction (autocommit included), so
    /// stale entries from committed/aborted transactions are inert
    /// and pruned lazily. `enum_created` maps a type created in the
    /// current transaction to its creating xid: values added to such
    /// a type are safe immediately (the pg_dump binary-upgrade rule).
    /// Runtime-only (PG keeps the same state in backend-local memory).
    pub enum_unsafe: Vec<(u64, String, String)>,
    pub enum_created: HashMap<String, u64, FxBuildHasher>,
    /// v2.23: user-defined operator classes (CREATE OPERATOR
    /// CLASS). A Vec (not a map) because the identity is
    /// (name, method) and names may be schema-qualified.
    /// Transactional via the statement undo log
    /// (`WriteOp::OpClassSet` carries the previous entry);
    /// checkpointed at CHKPT_VERSION 32 and WAL-logged (record
    /// tag 35) — routing-critical state, see the WriteOp docs.
    pub opclasses: Vec<OpClassDef>,
    /// v2.48: user-defined operator families (PG19 pg_opfamily).
    /// Transactional via the statement undo log
    /// (`WriteOp::OpFamilySet` carries the previous entry).
    /// KNOWN GAP: not WAL-logged and not checkpointed (the `casts`
    /// precedent) — families only gate operator-family DDL
    /// validation, so a restart loses them without affecting data.
    pub opfamilies: Vec<OpFamilyDef>,
    /// v1.38: user-defined casts by (source, target) canonical type
    /// name. Only the binary (`WITHOUT FUNCTION`) method is supported.
    /// Transactional via the statement undo log (`WriteOp::CreateCast`).
    /// KNOWN GAP: not WAL-logged and not checkpointed (same precedent
    /// as `stats` / `temp_indexes`) — a restart drops user-defined
    /// casts. Full durability needs a new `WalRecord` variant plus a
    /// checkpoint-format bump (RGSWAL14), disproportionate for now.
    pub casts: HashMap<(String, String), CastDef, FxBuildHasher>,
    /// Views by name (v0.9). Versioned like tables so CREATE/DROP VIEW are
    /// transactional under MVCC.
    pub views: HashMap<String, Vec<ViewDef>, FxBuildHasher>,
    /// v2.65: explicitly-set view reloptions (pg_class.reloptions),
    /// keyed by view storage key, in written order — only options
    /// the user actually set (CREATE VIEW WITH / ALTER VIEW SET)
    /// appear; CREATE OR REPLACE resets the list. Runtime-only
    /// (the index_stattargets / obj_comments precedent): not
    /// WAL-logged, not checkpointed — a restart loses the recorded
    /// options, though the security_invoker flag itself persists
    /// on ViewDef.
    pub view_reloptions: HashMap<String, Vec<(String, String)>, FxBuildHasher>,
    /// v2.71: explicitly-set relation reloptions (pg_class.reloptions)
    /// for tables and indexes, keyed by relation storage key (index
    /// name for indexes), in PG transformRelOptions order — only
    /// options the user actually set (CREATE ... WITH / ALTER ...
    /// SET) appear. `toast.*` options ride the owning table's entry
    /// under their prefixed name and render, stripped, on the toast
    /// table's pg_class row. Runtime-only like view_reloptions:
    /// not WAL-logged, not checkpointed.
    pub rel_reloptions: HashMap<String, Vec<(String, String)>, FxBuildHasher>,
    /// v2.65: session temp sequence names (CREATE TEMP SEQUENCE),
    /// keyed by session id — a view whose query nextval()s one is
    /// itself temporary (PG: dependency on a temporary object).
    /// Runtime-only, dropped with the session's other temps.
    pub temp_sequences: HashMap<u64, std::collections::HashSet<String>, FxBuildHasher>,
    /// v2.65: creation-time eref snapshots for pg_get_viewdef,
    /// keyed by view storage key: for each relation the view's
    /// query references, its (attnum, column name, column type)
    /// list as of CREATE VIEW. Runtime-only like view_reloptions;
    /// after a restart the snapshot is absent and the deparser
    /// falls back to current catalog columns.
    pub view_erefs: HashMap<String, Vec<(String, Vec<(i32, String, ColType)>)>, FxBuildHasher>,
    /// v2.19: rewrite rules by event-relation base name (PG19
    /// pg_rewrite). Transactional via the statement undo log
    /// (`WriteOp::RulesSet` carries the previous list per relation);
    /// checkpointed (CHKPT 31, actions re-parsed from their stored
    /// source texts on load); not WAL-logged (same durability class
    /// as view column ACLs, v2.18 hold-back 12).
    pub rules: HashMap<String, Vec<crate::sql::RuleDef>, FxBuildHasher>,
    /// Sequences by name (v0.9). DDL is transactional; the sequence
    /// *value* (`current`) advances non-transactionally, like PostgreSQL.
    pub sequences: HashMap<String, Vec<Sequence>, FxBuildHasher>,
    /// Roles by name (v0.11). Versioned like tables so CREATE / DROP /
    /// ALTER ROLE are transactional under MVCC.
    pub roles: HashMap<String, Vec<Role>, FxBuildHasher>,
    /// v0.11: database-level GRANT entries (CONNECT). Empty = default
    /// allow, matching a fresh PostgreSQL install's PUBLIC grant.
    pub db_acl: Vec<AclEntry>,
    /// v1.96: the database's owning role (ALTER DATABASE ... OWNER
    /// TO). pg_database_owner's sole implicit member. Transactional
    /// via WriteOp::DbOwner; not checkpointed/WAL-logged in v1.96
    /// (resets to the bootstrap owner on recovery — documented
    /// hold-back, same class as ALTER DATABASE before this change,
    /// which did not store it at all).
    pub db_owner: String,
    /// v1.96: per-schema ACLs (GRANT ON SCHEMA), keyed by schema
    /// name. USAGE rides PRIV_USAGE, CREATE rides PRIV_REFERENCES
    /// (the grant-parser's bit for CREATE). Transactional via
    /// WriteOp::SchemaSet prev_acls; not checkpointed in v1.96.
    pub schema_acls: std::collections::HashMap<String, Vec<AclEntry>>,
    /// v1.96: ALTER DEFAULT PRIVILEGES entries for tables/sequences,
    /// applied at CREATE time. Keyed by the creating role.
    pub default_acls: Vec<DefaultAcl>,
    /// v1.96: function EXECUTE ACL overrides, keyed by function name.
    /// No entry = PG default (PUBLIC EXECUTE). Checkpointed (v22);
    /// not WAL-logged (same class as user-defined casts).
    pub fn_acls: HashMap<String, Vec<AclEntry>>,
    /// v1.96: type USAGE ACL overrides, keyed by type name.
    /// No entry = PG default (PUBLIC USAGE). Checkpointed (v22).
    pub type_acls: HashMap<String, Vec<AclEntry>>,
    /// v1.96: GRANT/REVOKE ON LANGUAGE (name -> ACL entries).
    pub lang_acls: HashMap<String, Vec<AclEntry>>,
    /// v1.96: function creator (DROP FUNCTION / GRANT permission).
    pub fn_owners: HashMap<String, String>,
    /// v1.96: user type/domain creator (GRANT ON TYPE permission).
    pub type_owners: HashMap<String, String>,
    /// v1.96: CREATE SCHEMA names (single-namespace engine; schemas
    /// gate CREATE/DROP SCHEMA and ALTER DEFAULT PRIVILEGES IN SCHEMA
    /// validation only).
    pub schemas: Vec<String>,
    /// v1.96: schema owners (pg_namespace.nspowner); absent = postgres.
    pub schema_owners: std::collections::HashMap<String, String>,
    /// v1.96 finishing pass: object -> schema attribution recorded at
    /// CREATE time. Storage keys are unqualified (single-namespace
    /// engine), so an object does not otherwise know which schema the
    /// creating session's search_path placed it in. Consulted ONLY by
    /// DROP SCHEMA CASCADE (which in PG removes the schema's
    /// contents). Transactional via WriteOp::ObjSchemaSet;
    /// checkpointed (CHKPT 23); not WAL-logged (same class as
    /// `schemas` itself).
    pub obj_schema: std::collections::HashMap<String, String>,
    /// v1.96 finishing pass: CLUSTER state (table -> index it was
    /// last clustered on) and typed-table associations (table ->
    /// OF type). Runtime-only catalog facts PG keeps in pg_class /
    /// pg_type; deliberately not WAL/checkpoint persisted (a restart
    /// forgets them, which only narrows DDL acceptance).
    pub cluster_marks: std::collections::HashMap<String, String>,
    /// v2.16: names of UNLOGGED tables (PG19 relpersistence 'u'),
    /// runtime state like cluster_marks; drives the ALTER TABLE
    /// SET LOGGED / SET UNLOGGED prep checks.
    pub unlogged_tables: std::collections::HashSet<String>,
    pub typed_tables: std::collections::HashMap<String, String>,
    /// v2.02: publications by name (CREATE PUBLICATION), consulted by
    /// the replica-identity guard (CheckCmdReplicaIdentity).
    /// Transactional via the statement undo log
    /// (`WriteOp::CreatePublication` & friends — object_address.sql
    /// relies on a rolled-back FOR ALL TABLES publication never
    /// becoming visible).
    /// v2.04: WAL-logged (full-image records, RGSWAL29) and
    /// checkpointed (CHKPT 25), so publications survive restart.
    pub publications: HashMap<String, Publication, FxBuildHasher>,
    /// v2.21: user-defined collations by (unqualified) name
    /// (CREATE COLLATION). Runtime-only in v2.21 — not WAL-logged
    /// or checkpointed (same durability class as user-defined
    /// casts); transactional visibility is likewise not modeled
    /// (a rolled-back CREATE COLLATION leaves the entry, like the
    /// ext_stats registry).
    pub collations: std::collections::HashMap<String, CollationDef>,
    /// v2.36: FOREIGN DATA registries (pg_foreign_data_wrapper /
    /// pg_foreign_server / pg_user_mapping). Runtime-only like
    /// `collations` — not WAL-logged or checkpointed, and
    /// transactional visibility is not modeled (a rolled-back CREATE
    /// leaves the entry, the ext_stats/collations precedent).
    /// Recorded as an explicit v2.36 hold-back. Foreign TABLES are
    /// ordinary entries in `tables` (fully transactional); their
    /// FDW metadata rides in `foreign_tables` below.
    pub fdws: Vec<FdwDef>,
    pub foreign_servers: Vec<ForeignServerDef>,
    pub user_mappings: Vec<UserMappingDef>,
    /// v2.36: foreign-table metadata by table storage key
    /// (pg_foreign_table + pg_attribute.attoptions). Runtime-only
    /// like the registries above; the Table itself is durable.
    pub foreign_tables: std::collections::HashMap<String, ForeignTableMeta>,
    /// v1.96: large object contents (oid -> bytes) and owners.
    /// v1.96: user-defined aggregates by name.
    pub aggregates: std::collections::HashMap<String, AggDef>,
    /// v2.60: user text-search dictionaries / configurations /
    /// parsers / templates (CREATE TEXT SEARCH ...). Runtime-only
    /// registries (the collations/FDW class — not WAL-logged or
    /// checkpointed; recorded as a v2.60 hold-back in
    /// hidden_files/v260/scope.md). Builtin objects are NOT stored
    /// here; exec::tsdict synthesizes them.
    pub ts_dicts: Vec<TsDictDef>,
    pub ts_configs: Vec<TsConfigDef>,
    pub ts_parsers: Vec<TsParserDef>,
    pub ts_templates: Vec<TsTemplateDef>,
    pub large_objects: std::collections::HashMap<i64, Vec<u8>>,
    pub lo_owners: std::collections::HashMap<i64, String>,
    /// v1.96: per-large-object ACL entries (SELECT/UPDATE bits).
    pub lo_acls: std::collections::HashMap<i64, Vec<AclEntry>>,

    /// v0.37: next table OID to assign (`pg_class.oid`). Starts at
    /// `FIRST_USER_OID` (16384), like PG's `FirstNormalObjectId`.
    pub next_oid: u32,
}

/// v2.36: a foreign-data wrapper (PG19 pg_foreign_data_wrapper).
/// `handler` / `validator` / `connection` are function names as
/// written (base name, lowercased); None = no function (oid 0).
#[derive(Clone, Debug)]
pub struct FdwDef {
    pub oid: u32,
    pub name: String,
    pub owner: String,
    pub handler: Option<String>,
    pub validator: Option<String>,
    pub connection: Option<String>,
    pub options: Vec<(String, String)>,
    pub acl: Vec<AclEntry>,
    pub comment: Option<String>,
}

/// v2.36: a foreign server (PG19 pg_foreign_server).
#[derive(Clone, Debug)]
pub struct ForeignServerDef {
    pub oid: u32,
    pub name: String,
    pub owner: String,
    /// Name of the owning FDW (FdwDef::name).
    pub fdw: String,
    pub srvtype: Option<String>,
    pub srvversion: Option<String>,
    pub options: Vec<(String, String)>,
    pub acl: Vec<AclEntry>,
    pub comment: Option<String>,
}

/// v2.36: a user mapping (PG19 pg_user_mapping). `user` is the role
/// name; the empty string is PUBLIC (umuser = 0).
#[derive(Clone, Debug)]
pub struct UserMappingDef {
    pub oid: u32,
    pub user: String,
    /// Name of the server (ForeignServerDef::name).
    pub server: String,
    pub options: Vec<(String, String)>,
}

/// v2.36: foreign-table metadata (PG19 pg_foreign_table row +
/// per-column pg_attribute.attoptions), keyed by table storage key.
#[derive(Clone, Debug)]
pub struct ForeignTableMeta {
    /// Server name (ForeignServerDef::name).
    pub server: String,
    pub options: Vec<(String, String)>,
    /// Per-column FDW options, parallel to Table::columns.
    pub col_options: Vec<Vec<(String, String)>>,
    pub comment: Option<String>,
    /// Per-column comments (pg_description objsubid), parallel.
    pub col_comments: Vec<Option<String>>,
}

/// v2.02: a logical-replication publication (pg_publication row,
/// reduced to what the replica-identity guard and the publication DDL
/// surface need). Table and schema names are stored as written
/// (schema-qualified when given); membership tests compare the
/// unqualified base name, matching the engine's single-namespace
/// storage keys, plus the schema attribution in `Database::obj_schema`
/// for TABLES IN SCHEMA entries.
#[derive(Clone, Debug)]
pub struct Publication {
    pub name: String,
    /// v2.04: pg_publication.oid, allocated from `Database::next_oid`
    /// at CREATE and preserved by ALTER/RENAME; carried by WAL and
    /// checkpoint so catalog views and obj_description are stable
    /// across restarts. 0 for records decoded from pre-v2.04 images
    /// (none can exist: the checkpoint version bump refuses them).
    pub oid: u32,
    /// v2.04: COMMENT ON PUBLICATION text (pg_description), read back
    /// via obj_description(oid, 'pg_publication').
    pub comment: Option<String>,
    pub owner: String,
    pub all_tables: bool,
    pub all_sequences: bool,
    /// FOR ALL TABLES EXCEPT (TABLE ...) exclusions (base names).
    pub except_tables: Vec<String>,
    /// Explicit FOR TABLE entries (names as written).
    pub tables: Vec<String>,
    /// FOR TABLES IN SCHEMA entries (schema names).
    pub schemas: Vec<String>,
    pub pubinsert: bool,
    pub pubupdate: bool,
    pub pubdelete: bool,
    pub pubtruncate: bool,
    pub via_partition_root: bool,
    /// v2.03: publish_generated_columns ('none' | 'stored').
    pub publish_generated_columns: String,
    /// v2.03: per-table specs keyed by lowercased unqualified table
    /// name: column list (None = all columns) and row filter.
    pub table_specs: std::collections::HashMap<String, PubTableSpec, FxBuildHasher>,
}

/// v2.03: one FOR TABLE entry's column list + row filter
/// (pg_publication_rel.prattrs / prqual).
#[derive(Clone, Debug, Default)]
pub struct PubTableSpec {
    /// None = no column list (all columns published).
    pub cols: Option<Vec<String>>,
    pub filter: Option<crate::sql::Expr>,
}

/// v0.13: a replication slot. Cluster-global (not per-database), and
/// non-transactional: CREATE/DROP take effect immediately and are
/// WAL-logged as ReplSlot* records, surviving checkpoint + recovery.
/// `active` is runtime-only (a connected walsender holds it) and is
/// never persisted.
#[derive(Clone, Debug)]
pub struct ReplSlot {
    pub name: String,
    /// Output plugin name, e.g. "rustgres_decoding" (v0.13's single
    /// built-in logical plugin). Empty for physical slots.
    pub plugin: String,
    /// "logical" or "physical".
    pub slot_type: String,
    /// Oldest LSN the slot still needs (WAL retention floor).
    pub restart_lsn: u64,
    /// Last LSN the downstream confirmed flushed.
    pub confirmed_flush_lsn: u64,
    pub active: bool,
}

/// v2.18: a view's WITH CHECK OPTION flavor (PG19
/// ViewStmt.check_option / pg_class relcheckoption: 'c' cascaded,
/// 'l' local). See ViewDef.check_option for the persisted encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CheckOption {
    #[default]
    None,
    Local,
    Cascaded,
}

impl CheckOption {
    pub fn present(self) -> bool {
        !matches!(self, CheckOption::None)
    }
    pub fn to_u8(self) -> u8 {
        match self {
            CheckOption::None => 0,
            CheckOption::Cascaded => 1,
            CheckOption::Local => 2,
        }
    }
    pub fn from_u8(b: u8) -> CheckOption {
        match b {
            0 => CheckOption::None,
            2 => CheckOption::Local,
            _ => CheckOption::Cascaded,
        }
    }
    /// PG19 information_schema.views.check_option rendering.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckOption::None => "NONE",
            CheckOption::Local => "LOCAL",
            CheckOption::Cascaded => "CASCADED",
        }
    }
}

/// A view definition (v0.9): the raw SELECT text plus dependency names.
#[derive(Clone, Debug)]
pub struct ViewDef {
    /// The raw SELECT text after AS (re-parsed at query time).
    pub query: String,
    /// Optional CREATE VIEW (col, ...) aliases.
    pub col_aliases: Vec<String>,
    /// Plain table names the query reads (for dependency tracking).
    pub deps: Vec<String>,
    /// Xid of the CREATE VIEW transaction.
    pub created_xmin: u64,
    /// Xid of the DROP VIEW transaction; 0 = not dropped.
    pub dropped_xmax: u64,
    /// v0.11: role that owns the view.
    pub owner: String,
    /// v1.95: WITH (security_invoker): RLS on underlying tables is
    /// evaluated as the querying role. (This engine evaluates view
    /// RLS as the querying role regardless; the flag is carried for
    /// catalog fidelity.)
    pub security_invoker: bool,
    /// v1.95: WITH [LOCAL|CASCADED] CHECK OPTION present.
    /// v2.18: tri-state (the v1.95 bool could not distinguish LOCAL
    /// from CASCADED, which the updatable_views suite tests
    /// distinctly). Encoded as one byte everywhere it is persisted:
    /// 0 = none, 1 = cascaded, 2 = local — the legacy bool byte
    /// (1 = present) decodes as Cascaded, which is PG's default
    /// flavor for an unspecified check option.
    pub check_option: CheckOption,
    /// v1.96: view ACL (GRANT SELECT/INSERT/... ON view). No default
    /// PUBLIC access for views in PG.
    pub acl: Vec<AclEntry>,
    /// v1.96: materialized view (pg_class relkind 'm').
    pub matview: bool,
    /// v1.96: a matview created WITH NO DATA reads empty until a
    /// REFRESH flips this.
    pub populated: bool,
    /// v2.14: triggers defined ON this view (INSTEAD OF row triggers
    /// and BEFORE/AFTER statement triggers; PG19 pg_trigger rows with
    /// tgrelid = the view). Tables carry theirs on Table.triggers;
    /// views version independently, so theirs ride here (WAL
    /// RGSWAL33 CreateView trailing field, checkpoint v29).
    pub triggers: Vec<crate::sql::TriggerDef>,
    /// v2.18 (checkpoint v30): column-level GRANTs on the view
    /// (GRANT UPDATE (bb) ON view). Checkpoint-only state, like
    /// `acl` (the v1.96 ViewState pattern).
    pub col_acl: Vec<ColAclEntry>,
    /// v2.18 (checkpoint v30): per-column defaults set by ALTER
    /// VIEW ... ALTER COLUMN c SET DEFAULT (PG stores these in
    /// pg_attrdef on the view); position-parallel to the view's
    /// output columns, empty = none set. Checkpoint-only.
    pub col_defaults: Vec<Option<crate::sql::DefaultExpr>>,
    /// v2.21: per-output-column collations computed at CREATE VIEW
    /// time (PG19 view.c: the rewritten query's target entries'
    /// exprCollation); `None` per column = default collation or a
    /// non-collatable type. Runtime-only in v2.21.
    pub col_collations: Vec<Option<String>>,
}

/// v2.21: a user-defined collation (CREATE COLLATION), the
/// pg_collation row reduced to what this engine enforces: the name
/// (map key), determinism (drives the LIKE/regex restrictions), the
/// provider, the locale text, and the owner.
#[derive(Clone, Debug)]
pub struct CollationDef {
    /// pg_collation.colldeterministic.
    pub deterministic: bool,
    /// pg_collation.collprovider: 'b' builtin, 'c' libc, 'i' icu,
    /// 'd' database default (never stored for user collations).
    pub provider: char,
    /// pg_collation.collcollate (the locale / lc_collate text).
    pub locale: Option<String>,
    /// Creating role.
    pub owner: String,
}

/// v2.60: a user text-search dictionary (pg_ts_dict row). `options`
/// are the CREATE/ALTER options with keys lowercased (PG stores the
/// option names as written-folded; values as text). The template name
/// is the bare (schema-stripped, lowercased) template.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TsDictDef {
    pub oid: u32,
    pub name: String,
    pub owner: String,
    pub template: String,
    /// (name, value, value_was_numeric) — the numeric flag drives
    /// dictinitoption rendering (PG renders numeric DefElem values
    /// bare, string values quoted).
    pub options: Vec<(String, String, bool)>,
    pub comment: Option<String>,
}

/// v2.60: one pg_ts_config_map row: token type id -> dictionary at
/// sequence position (implicit by Vec order within the config).
#[derive(Clone, Debug)]
pub struct TsMapEntry {
    pub tokid: i32,
    pub dict: String,
}

/// v2.60: a user text-search configuration (pg_ts_config row).
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TsConfigDef {
    pub oid: u32,
    pub name: String,
    pub owner: String,
    /// Bare parser name (e.g. "default").
    pub parser: String,
    pub mappings: Vec<TsMapEntry>,
    pub comment: Option<String>,
}

/// v2.60: a user text-search parser (pg_ts_parser row). Only the
/// `default` parser has an implementation in this engine; user
/// parsers are catalog objects whose function names are recorded
/// verbatim (PG stores OIDs; we store the name text).
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TsParserDef {
    pub oid: u32,
    pub name: String,
    pub owner: String,
    pub start: String,
    pub gettoken: String,
    pub end: String,
    pub lextypes: String,
    pub headline: Option<String>,
    pub comment: Option<String>,
}

/// v2.60: a user text-search template (pg_ts_template row).
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TsTemplateDef {
    pub oid: u32,
    pub name: String,
    pub owner: String,
    pub init: Option<String>,
    pub lexize: String,
    pub comment: Option<String>,
}

/// A sequence (v0.9). Bounds and parameters are transactional DDL;
/// `current` (last nextval result) advances outside transactions.
#[derive(Clone, Debug)]
pub struct Sequence {
    pub name: String,
    /// v0.99: explicit `AS` data type (PG19 seqtypid); default bigint.
    /// Stored (not inferred from bounds) so ALTER ... AS can reset
    /// bounds per PG19 init_params.
    pub seq_type: crate::sql::SeqType,
    pub start: i64,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cycle: bool,
    /// v0.98: CACHE size (PG19 `seqcache`; default 1). Stored for
    /// catalog fidelity (pg_sequences.cache_size); the engine hands
    /// out values one at a time.
    pub cache: i64,
    /// Last value returned by nextval; None = never called.
    pub current: Option<i64>,
    /// Postgres `is_called`: false after setval(v,false) means the next
    /// nextval returns `current` itself instead of advancing.
    pub is_called: bool,
    /// Xid of the CREATE SEQUENCE transaction.
    pub created_xmin: u64,
    /// Xid of the DROP SEQUENCE transaction; 0 = not dropped.
    pub dropped_xmax: u64,
    /// v0.11: role that owns the sequence.
    pub owner: String,
    /// v0.11: explicit GRANT entries for USAGE (owner/superuser bypass).
    pub acl: Vec<AclEntry>,
    /// v0.65: serial ownership, PG's DEPENDENCY_AUTO. `Some((table,
    /// column, temp_session))` for a serial column's backing sequence:
    /// DROP TABLE drops it. `temp_session` is `Some` for temp-table
    /// sequences (session-local namespace isolation), `None` for
    /// permanent tables. `None` = ordinary user sequence, which survives
    /// DROP TABLE even when referenced by `DEFAULT nextval(...)`.
    pub owned_by: Option<(String, String, Option<u64>)>,
}

impl Sequence {
    pub fn new(
        name: String,
        // v0.99: explicit sequence data type (PG19 `AS`); drives
        // default bounds and pg_sequences.data_type.
        seq_type: crate::sql::SeqType,
        start: i64,
        increment: i64,
        min_value: i64,
        max_value: i64,
        cycle: bool,
        cache: i64,
        created_xmin: u64,
    ) -> Self {
        Sequence {
            name,
            seq_type,
            start,
            increment,
            min_value,
            max_value,
            cycle,
            cache,
            current: None,
            is_called: false,
            created_xmin,
            dropped_xmax: 0,
            owner: "postgres".to_string(),
            acl: Vec::new(),
            // v0.65: set by create_serial_sequence for serial backing
            // sequences; None = ordinary user sequence.
            owned_by: None,
        }
    }
}

impl Database {
    /// v0.39: find a table's name by its OID (any live version), for
    /// resolving a main table's `toast_relid` to its toast table during
    /// vacuum. Returns the first match; OIDs are unique across live
    /// versions.
    pub fn table_name_by_oid(&self, oid: u32) -> Option<String> {
        self.tables
            .iter()
            .find_map(|(n, vs)| vs.iter().any(|v| v.oid == oid).then(|| n.clone()))
    }

    pub fn new() -> Self {
        let mut db = Database {
            tables: HashMap::default(),
            indexes: HashMap::default(),
            stats: HashMap::default(),
            stats_inh: HashMap::default(),
            rel_stats: HashMap::default(),
            pgstat_rel: HashMap::default(),
            pgstat_shared: PgSharedStat::default(),
            pgstat_func: HashMap::default(),
            db_comment: None,
            obj_comments: std::collections::HashMap::new(),
            index_stattargets: std::collections::HashMap::new(),
            tablespaces: std::collections::HashSet::new(),
            index_oid_gen: HashMap::default(),
            ext_stats: Vec::new(),
            views: HashMap::default(),
            view_reloptions: HashMap::default(),
            rel_reloptions: HashMap::default(),
            temp_sequences: HashMap::default(),
            view_erefs: HashMap::default(),
            rules: HashMap::default(),
            sequences: HashMap::default(),
            roles: HashMap::default(),
            db_acl: Vec::new(),
            db_owner: "postgres".to_string(),
            default_acls: Vec::new(),
            fn_acls: HashMap::default(),
            type_acls: HashMap::default(),
            lang_acls: HashMap::default(),
            fn_owners: HashMap::default(),
            type_owners: HashMap::default(),
            schemas: vec!["public".to_string(), "pg_catalog".to_string()],
            schema_owners: std::collections::HashMap::default(),
            obj_schema: std::collections::HashMap::default(),
            cluster_marks: std::collections::HashMap::default(),
            unlogged_tables: std::collections::HashSet::default(),
            typed_tables: std::collections::HashMap::default(),
            publications: HashMap::default(),
            schema_acls: HashMap::default(),
            // v2.21: no user-defined collations at bootstrap.
            collations: std::collections::HashMap::default(),
            // v2.36: no FDW objects at bootstrap (PG19 has none).
            fdws: Vec::new(),
            foreign_servers: Vec::new(),
            user_mappings: Vec::new(),
            foreign_tables: std::collections::HashMap::default(),
            aggregates: std::collections::HashMap::default(),
            // v2.60: no user text-search objects at bootstrap (the
            // builtins — english/simple configs, english_stem/simple
            // dicts, default parser, snowball/simple/synonym/
            // thesaurus/ispell templates — are synthesized by
            // exec::tsdict, not stored).
            ts_dicts: Vec::new(),
            ts_configs: Vec::new(),
            ts_parsers: Vec::new(),
            ts_templates: Vec::new(),
            large_objects: std::collections::HashMap::default(),
            lo_owners: std::collections::HashMap::default(),
            lo_acls: std::collections::HashMap::default(),
            // v0.22: session-local TEMP tables live here, keyed by session id.
            temp_tables: HashMap::default(),
            temp_on_commit: HashMap::default(),
            temp_indexes: HashMap::default(),
            temp_schema_sessions: std::collections::HashSet::new(),
            // v0.22: bounded shell-type registry.
            types: HashMap::default(),
            enum_unsafe: Vec::new(),
            enum_created: HashMap::default(),
            // v0.86: user-defined functions and operators.
            functions: HashMap::default(),
            operators: HashMap::default(),
            // v2.23: no user-defined operator classes at bootstrap.
            opclasses: Vec::new(),
            // v2.48: no user-defined operator families at bootstrap.
            opfamilies: Vec::new(),
            // v1.38: user-defined casts (in-memory; see the field docs).
            casts: HashMap::default(),
            // v0.37: table OIDs for pg_class.
            next_oid: toast_consts::FIRST_USER_OID,
        };
        // v0.11: the bootstrap superuser always exists.
        db.roles
            .insert("postgres".to_string(), vec![Role::bootstrap_postgres()]);
        // v1.96: seed the PG19 predefined roles (pg_authid.dat).
        for name in PREDEFINED_ROLES {
            let mut r = Role {
                name: name.to_string(),
                password: None,
                can_login: false,
                superuser: false,
                bypassrls: false,
                inherit: true,
                createrole: false,
                createdb: false,
                replication: false,
                connlimit: -1,
                memberships: Vec::new(),
                valid_until: None,
                created_xmin: 0,
                dropped_xmax: 0,
            };
            if *name == "pg_monitor" {
                for parent in [
                    "pg_read_all_settings",
                    "pg_read_all_stats",
                    "pg_stat_scan_tables",
                ] {
                    r.memberships.push(RoleMembership {
                        role: parent.to_string(),
                        grantor: "postgres".to_string(),
                        admin: false,
                        inherit: true,
                        set: true,
                    });
                }
            }
            db.roles.insert(name.to_string(), vec![r]);
        }
        db
    }

    /// v0.37: hand out the next table OID (`pg_class.oid`).
    pub fn alloc_oid(&mut self) -> u32 {
        let oid = self.next_oid;
        self.next_oid = oid.wrapping_add(1).max(toast_consts::FIRST_USER_OID);
        oid
    }

    /// First role version with `name` visible to (`snap`, `own`).
    pub fn find_role(&self, name: &str, snap: &Snapshot, own: u64) -> Option<&Role> {
        self.roles
            .get(name)
            .and_then(|vs| vs.iter().find(|r| role_visible(r, snap, own)))
    }

    /// Mutable variant of [`Database::find_role`].
    pub fn find_role_mut(&mut self, name: &str, snap: &Snapshot, own: u64) -> Option<&mut Role> {
        self.roles
            .get_mut(name)
            .and_then(|vs| vs.iter_mut().find(|r| role_visible(r, snap, own)))
    }

    /// v2.35: schema-tolerant type lookup — the find_table analogue
    /// for the type registry. Types are stored under the name as
    /// written at CREATE (dotted when qualified), while references
    /// historically arrived bare (the parser discarded the qualifier).
    /// Resolution order (PG19 namespace.c, single-namespace engine):
    /// exact key; a `pg_catalog.`/`pg_temp.` prefix strips to the bare
    /// key; a dotted name falls back to its bare suffix key; a bare
    /// name falls back to a UNIQUE dotted key with that suffix (two
    /// schemas holding the same bare type name is ambiguous and
    /// resolves to None, like a search_path miss in this engine).
    pub fn find_type(&self, name: &str) -> Option<&ShellType> {
        if let Some(st) = self.types.get(name) {
            return Some(st);
        }
        if let Some((sch, base)) = name.rsplit_once('.') {
            if sch == "pg_catalog" || sch == "pg_temp" {
                if let Some(st) = self.types.get(base) {
                    return Some(st);
                }
            }
            if let Some(st) = self.types.get(base) {
                // Dotted reference to a bare-stored type (e.g. a type
                // created unqualified, later moved by SET SCHEMA, or
                // recorded in obj_schema under that schema).
                if self.obj_schema.get(base).map(|s| s.as_str()) == Some(sch) {
                    return Some(st);
                }
                // In the single-namespace model a dotted reference to
                // the only bare type of that name is unambiguous when
                // no dotted key competes; accept it (this is the
                // pre-v2.35 stored form for most user types).
                return Some(st);
            }
            return None;
        }
        // Bare reference: unique dotted key with this suffix. Every
        // call that reaches here (no exact key, no dot in `name`) is
        // on the hot per-row cast-evaluation path once a schema-
        // qualified type is referenced by its bare name, so this scan
        // compares against `name` directly instead of building a
        // `format!(".{name}")` String per call: `k`'s last
        // `name.len()` bytes must equal `name`, with a `.` right
        // before them (same match as `k.ends_with(&format!(".{name}"))`,
        // zero allocations).
        let mut found: Option<&ShellType> = None;
        for (k, st) in self.types.iter() {
            let dotted_suffix_match = k.len() > name.len()
                && k.as_bytes()[k.len() - name.len() - 1] == b'.'
                && &k[k.len() - name.len()..] == name;
            if dotted_suffix_match {
                if found.is_some() {
                    return None; // ambiguous across schemas
                }
                found = Some(st);
            }
        }
        found
    }

    /// v2.35: the storage key `find_type` resolves `name` to, when it
    /// resolves at all (for callers that must record the canonical
    /// name, e.g. column domain/composite bookkeeping).
    pub fn type_key(&self, name: &str) -> Option<String> {
        if self.types.contains_key(name) {
            return Some(name.to_string());
        }
        if let Some((sch, base)) = name.rsplit_once('.') {
            if self.types.contains_key(base) {
                let _ = sch;
                return Some(base.to_string());
            }
            return None;
        }
        let suffix = format!(".{name}");
        let mut found: Option<String> = None;
        for k in self.types.keys() {
            if k.ends_with(&suffix) {
                if found.is_some() {
                    return None;
                }
                found = Some(k.clone());
            }
        }
        found
    }

    /// v2.55 finisher: candidate storage keys for a view reference,
    /// mirroring table_key_candidates — views created in a
    /// non-public schema are stored under `schema.name` (the
    /// create path canonicalizes), public views under the bare
    /// name, and pre-v2.55 views sit under the bare name with an
    /// obj_schema attribution (the dotted-reference fallback).
    fn view_key_candidates(&self, name: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some((sch, base)) = name.rsplit_once('.') {
            out.push(name.to_string());
            if self.obj_schema.get(base).map(|s| s.as_str()) == Some(sch)
                && self.views.contains_key(base)
            {
                out.push(base.to_string());
            }
            return out;
        }
        for s in search_path_schemas() {
            let cand = if s == "public" {
                name.to_string()
            } else {
                format!("{}.{}", s, name)
            };
            if !out.contains(&cand) {
                out.push(cand);
            }
        }
        if !out.iter().any(|c| c == name) {
            out.push(name.to_string());
        }
        out
    }

    /// v2.55 finisher: the unique dotted view key whose leaf is
    /// `name` (bare references only), mirroring table_suffix_key.
    pub(crate) fn view_suffix_key(&self, name: &str) -> Option<String> {
        if name.contains('.') {
            return None;
        }
        let suffix = format!(".{}", name);
        let mut found: Option<String> = None;
        for (k, vs) in self.views.iter() {
            if !k.contains('.') {
                continue;
            }
            if !vs.iter().any(|v| v.dropped_xmax == 0) {
                continue;
            }
            if k.len() > suffix.len() && k.ends_with(&suffix) {
                if found.is_some() {
                    return None;
                }
                found = Some(k.clone());
            }
        }
        found
    }

    /// v2.55 finisher: resolve a view reference to the storage key
    /// holding a VISIBLE version, or None. Callers that index
    /// `views` directly (drop/replace/undo paths) must go through
    /// here — the written name is not always the key.
    pub fn resolve_view_key(&self, name: &str, snap: &Snapshot, own: u64) -> Option<String> {
        for key in self.view_key_candidates(name) {
            if self
                .views
                .get(&key)
                .is_some_and(|vs| vs.iter().any(|v| view_visible(v, snap, own)))
            {
                return Some(key);
            }
        }
        if let Some(key) = self.view_suffix_key(name) {
            if self
                .views
                .get(&key)
                .is_some_and(|vs| vs.iter().any(|v| view_visible(v, snap, own)))
            {
                return Some(key);
            }
        }
        None
    }

    /// v2.55 finisher: contains-key variant of resolve_view_key,
    /// mirroring table_storage_key.
    pub fn view_storage_key(&self, name: &str) -> String {
        for key in self.view_key_candidates(name) {
            if self.views.contains_key(&key) {
                return key;
            }
        }
        if let Some(key) = self.view_suffix_key(name) {
            if self.views.contains_key(&key) {
                return key;
            }
        }
        name.to_string()
    }

    /// First view version with `name` visible to (`snap`, `own`).
    pub fn find_view(&self, name: &str, snap: &Snapshot, own: u64) -> Option<&ViewDef> {
        // v2.55 finisher: candidate resolution, mirroring find_table
        // (before this, find_view saw only the exact key plus the
        // dotted->bare attribution fallback, so a view created under
        // a non-default search_path was invisible to bare references
        // from other search_paths and collided with same-leaf views
        // in other schemas under the shared bare key).
        for key in self.view_key_candidates(name) {
            if let Some(v) = self
                .views
                .get(&key)
                .and_then(|vs| vs.iter().find(|v| view_visible(v, snap, own)))
            {
                return Some(v);
            }
        }
        if let Some(key) = self.view_suffix_key(name) {
            return self
                .views
                .get(&key)
                .and_then(|vs| vs.iter().find(|v| view_visible(v, snap, own)));
        }
        None
    }

    /// Mutable variant of [`Database::find_view`].
    pub fn find_view_mut(&mut self, name: &str, snap: &Snapshot, own: u64) -> Option<&mut ViewDef> {
        let key = self
            .resolve_view_key(name, snap, own)
            .unwrap_or_else(|| self.view_storage_key(name));
        self.views
            .get_mut(&key)
            .and_then(|vs| vs.iter_mut().find(|v| view_visible(v, snap, own)))
    }

    /// First sequence version with `name` visible to (`snap`, `own`).
    pub fn find_sequence(&self, name: &str, snap: &Snapshot, own: u64) -> Option<&Sequence> {
        self.sequences
            .get(name)
            .and_then(|vs| vs.iter().find(|s| seq_visible(s, snap, own)))
    }

    /// Mutable variant of [`Database::find_sequence`].
    pub fn find_sequence_mut(
        &mut self,
        name: &str,
        snap: &Snapshot,
        own: u64,
    ) -> Option<&mut Sequence> {
        self.sequences
            .get_mut(name)
            .and_then(|vs| vs.iter_mut().find(|s| seq_visible(s, snap, own)))
    }

    /// v2.55: candidate storage keys for a permanent-table
    /// reference, in resolution order (PG19 namespace.c, adapted to
    /// this engine's key model where public relations are stored
    /// under their bare name and other schemas' relations under
    /// `schema.name`):
    /// - a dotted reference tries its exact key, then the bare key
    ///   when `obj_schema` attributes the bare table to that schema
    ///   (the v2.16 fallback);
    /// - a bare reference tries each search_path schema's key in
    ///   order (`public` maps to the bare key), then the bare key
    ///   itself (the historical public fallback), then a UNIQUE
    ///   dotted key with this leaf (the find_type rule — a bare
    ///   reference to a relation created inside a CREATE SCHEMA
    ///   block or under an earlier search_path still resolves when
    ///   exactly one schema holds it).
    fn table_key_candidates(&self, name: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some((sch, base)) = name.rsplit_once('.') {
            out.push(name.to_string());
            if self.obj_schema.get(base).map(|s| s.as_str()) == Some(sch)
                && self.tables.contains_key(base)
            {
                out.push(base.to_string());
            }
            return out;
        }
        for s in search_path_schemas() {
            let cand = if s == "public" {
                name.to_string()
            } else {
                format!("{}.{}", s, name)
            };
            if !out.contains(&cand) {
                out.push(cand);
            }
        }
        if !out.iter().any(|c| c == name) {
            out.push(name.to_string());
        }
        out
    }

    /// v2.55: the unique dotted storage key whose leaf is `name`
    /// (bare references only), or None when zero or several schemas
    /// hold such a table. Computed lazily by the find paths — this
    /// scans the key set, so it only runs after the cheap
    /// candidates miss.
    fn table_suffix_key(&self, name: &str) -> Option<String> {
        if name.contains('.') {
            return None;
        }
        let suffix = format!(".{}", name);
        let mut found: Option<String> = None;
        for (k, vs) in self.tables.iter() {
            // v2.55 finisher: only dotted keys can match a dotted
            // suffix — skipping the (usually vast) bare-key majority
            // keeps this fallback from taxing every resolution miss
            // with a full catalog scan.
            if !k.contains('.') {
                continue;
            }
            // A key whose every version is dropped does not make
            // a live name ambiguous.
            if !vs.iter().any(|t| t.dropped_xmax == 0) {
                continue;
            }
            if k.len() > suffix.len() && k.ends_with(&suffix) {
                if found.is_some() {
                    return None;
                }
                found = Some(k.clone());
            }
        }
        found
    }

    /// First table version with `name` visible to (`snap`, `own`).
    pub fn find_table(
        &self,
        name: &str,
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Option<&Table> {
        // v0.22: a session-local temp table shadows the permanent one.
        if let Some(t) = self.temp_tables.get(&session).and_then(|m| m.get(name)) {
            return Some(t);
        }
        // v2.35: `pg_temp.<name>` is PG's alias for the session's own
        // temp schema — resolve it against the temp map under the
        // bare name (regclass input and qualified references use it).
        if let Some(base) = name.strip_prefix("pg_temp.") {
            if let Some(t) = self.temp_tables.get(&session).and_then(|m| m.get(base)) {
                return Some(t);
            }
        }
        for key in self.table_key_candidates(name) {
            if let Some(t) = self
                .tables
                .get(&key)
                .and_then(|vs| vs.iter().find(|t| table_visible(t, snap, owns)))
            {
                return Some(t);
            }
        }
        if let Some(key) = self.table_suffix_key(name) {
            return self
                .tables
                .get(&key)
                .and_then(|vs| vs.iter().find(|t| table_visible(t, snap, owns)));
        }
        None
    }

    /// v2.36: the storage key for a table reference — the exact key
    /// when present, else the bare key when the reference is
    /// schema-qualified and `obj_schema` attributes the bare table
    /// to that schema (the find_table schema fallback). Callers
    /// that index `tables` directly must resolve through here: the
    /// raw written name is not always a key (ALTER ... SET SCHEMA
    /// on an unqualified name keeps the bare key).
    /// v2.55: resolution now follows find_table's candidate order
    /// (search_path, then the unique dotted suffix).
    pub fn table_storage_key(&self, name: &str) -> String {
        for key in self.table_key_candidates(name) {
            if self.tables.contains_key(&key) {
                return key;
            }
        }
        if let Some(key) = self.table_suffix_key(name) {
            if self.tables.contains_key(&key) {
                return key;
            }
        }
        name.to_string()
    }

    /// v2.55 fix round 2: resolve a table reference to its storage
    /// key, requiring a version VISIBLE to (`snap`, `owns`) — the
    /// exact key find_table's permanent-table search would hit.
    /// table_storage_key alone is not sufficient for callers that
    /// index `tables` directly: it prefers `contains_key`, so a
    /// dropped-only entry under an earlier candidate (e.g. a bare
    /// key whose versions are all dropped) shadows the live dotted
    /// key find_table actually resolved via a later candidate or
    /// the suffix fallback — indexing the dropped entry then finds
    /// no visible version (the alter_swap "visible above" panic on
    /// GRANT ALL ON ALL TABLES IN SCHEMA, where roles.rs iterates
    /// raw map keys through this path).
    pub fn resolve_table_key(&self, name: &str, snap: &Snapshot, owns: &[u64]) -> Option<String> {
        for key in self.table_key_candidates(name) {
            if self
                .tables
                .get(&key)
                .is_some_and(|vs| vs.iter().any(|t| table_visible(t, snap, owns)))
            {
                return Some(key);
            }
        }
        if let Some(key) = self.table_suffix_key(name) {
            if self
                .tables
                .get(&key)
                .is_some_and(|vs| vs.iter().any(|t| table_visible(t, snap, owns)))
            {
                return Some(key);
            }
        }
        None
    }

    /// Mutable variant of [`Database::find_table`].
    pub fn find_table_mut(
        &mut self,
        name: &str,
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Option<&mut Table> {
        // v2.55: resolve the storage key first (find_table's
        // candidate order) so only one mutable borrow is live.
        // Fix round 2: prefer the visibility-aware resolution so a
        // dropped-only candidate cannot shadow the live key.
        let key = self
            .resolve_table_key(name, snap, owns)
            .unwrap_or_else(|| self.table_storage_key(name));
        // v0.22: a session-local temp table shadows the permanent one.
        if let Some(t) = self
            .temp_tables
            .get_mut(&session)
            .and_then(|m| m.get_mut(name))
        {
            return Some(t);
        }
        self.tables
            .get_mut(&key)
            .and_then(|vs| vs.iter_mut().find(|t| table_visible(t, snap, owns)))
    }

    /// v0.22: drop all of a session's temp tables (disconnect cleanup).
    /// Temp tables never own entries in the global index map — their
    /// PRIMARY KEY / UNIQUE constraints are enforced by a session-local
    /// scan, and CREATE INDEX on a temp table is rejected — so there is
    /// no index cleanup to do here. There MUST NOT be: an index whose
    /// `def.table` equals a temp table's name belongs to a same-named
    /// permanent table, and deleting it would corrupt that table.
    pub fn drop_session_temps(&mut self, session: u64) {
        self.temp_on_commit.remove(&session);
        self.temp_sequences.remove(&session);
        self.temp_schema_sessions.remove(&session);
        self.temp_tables.remove(&session);
        // v0.87: drop the session's temp indexes too.
        self.temp_indexes.remove(&session);
        // v2.19: drop the session's temp-table rules too (they are
        // keyed "pg_temp:<sid>:<name>" in the rule registry).
        let prefix = format!("pg_temp:{}:", session);
        self.rules.retain(|k, _| !k.starts_with(&prefix));
    }

    /// v2.49: fire this session's temp-table ON COMMIT actions
    /// (PG19 heap.c CommitSubCommand / PreCommit_on_commit_actions
    /// semantics, top-level commit only): DELETE ROWS truncates,
    /// DROP removes the table and its temp indexes.
    pub fn apply_temp_on_commit(&mut self, session: u64) {
        let actions: Vec<(String, u8)> = match self.temp_on_commit.get(&session) {
            Some(m) => m.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            None => return,
        };
        for (name, action) in actions {
            match action {
                2 => {
                    if let Some(t) = self
                        .temp_tables
                        .get_mut(&session)
                        .and_then(|m| m.get_mut(&name))
                    {
                        t.rows.clear();
                        t.rebuild_row_index();
                    }
                }
                3 => {
                    // v2.49: PG drops the whole temp subtree — a
                    // partitioned/inherited temp table's children go
                    // with the root at commit (the temp suite's
                    // temp_parted/temp_inh ON COMMIT DROP pg_class
                    // probes count the descendants too).
                    let mut drop_set: Vec<String> = vec![name.clone()];
                    if let Some(m) = self.temp_tables.get(&session) {
                        let mut grew = true;
                        while grew {
                            grew = false;
                            for (tname, t) in m.iter() {
                                if drop_set.contains(tname) {
                                    continue;
                                }
                                let parent_hit = t
                                    .partition
                                    .as_ref()
                                    .and_then(|p| p.parent.as_ref())
                                    .map(|p| drop_set.iter().any(|d| d == p))
                                    .unwrap_or(false);
                                let inherit_hit =
                                    t.inherits.iter().any(|p| drop_set.iter().any(|d| d == p));
                                if parent_hit || inherit_hit {
                                    drop_set.push(tname.clone());
                                    grew = true;
                                }
                            }
                        }
                    }
                    if let Some(m) = self.temp_tables.get_mut(&session) {
                        for d in &drop_set {
                            m.remove(d);
                        }
                    }
                    if let Some(m) = self.temp_indexes.get_mut(&session) {
                        m.retain(|_, ix| !drop_set.contains(&ix.def.table));
                    }
                    if let Some(m) = self.temp_on_commit.get_mut(&session) {
                        for d in &drop_set {
                            m.remove(d);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The table version created by `own` (for WAL logging of DDL).
    /// Any row version with this id, wherever it lives (ids are global).
    /// Used by undo and WAL replay; both run with the engine lock held.
    /// v0.22: also searches session-local temp tables — row ids are
    /// globally unique, so a match is unambiguous.
    pub fn find_row_version_mut(&mut self, id: u64) -> Option<&mut RowVersion> {
        for vs in self.tables.values_mut() {
            for t in vs {
                if let Some(pos) = t.row_pos(id) {
                    return Some(&mut t.rows[pos]);
                }
            }
        }
        for tmps in self.temp_tables.values_mut() {
            for t in tmps.values_mut() {
                if let Some(pos) = t.row_pos(id) {
                    return Some(&mut t.rows[pos]);
                }
            }
        }
        None
    }

    /// Immutable twin, for commit-time WAL record validation.
    /// v0.22: also searches session-local temp tables (see above).
    pub fn find_row_version(&self, id: u64) -> Option<&RowVersion> {
        for vs in self.tables.values() {
            for t in vs {
                if let Some(pos) = t.row_pos(id) {
                    return Some(&t.rows[pos]);
                }
            }
        }
        for tmps in self.temp_tables.values() {
            for t in tmps.values() {
                if let Some(pos) = t.row_pos(id) {
                    return Some(&t.rows[pos]);
                }
            }
        }
        None
    }

    /// v0.22: does `session` hold a temp table called `name`?
    pub fn is_temp_table(&self, session: u64, name: &str) -> bool {
        self.temp_tables
            .get(&session)
            .is_some_and(|m| m.contains_key(name))
    }

    /// v2.65: was this sequence created as TEMP in this session?
    pub fn is_temp_sequence(&self, session: u64, name: &str) -> bool {
        let leaf = name.rsplit('.').next().unwrap_or(name);
        self.temp_sequences
            .get(&session)
            .is_some_and(|m| m.contains(leaf))
    }

    /// v0.96: all visible tables that inherit (directly or transitively)
    /// from `parent`, in deterministic depth-first order (parent's own
    /// name is never included). Cycle-safe: DDL rejects circular links,
    /// but the visited set keeps a corrupt catalog from looping the
    /// executor. Both permanent tables and this session's temp tables
    /// are considered; other sessions' temp tables are invisible.
    pub fn inheritance_descendants(
        &self,
        parent: &str,
        snap: &Snapshot,
        own: u64,
        session: u64,
    ) -> Vec<String> {
        // Direct children of `name`, sorted for determinism.
        fn direct(
            db: &Database,
            name: &str,
            snap: &Snapshot,
            own: u64,
            session: u64,
        ) -> Vec<String> {
            let mut kids: Vec<String> = Vec::new();
            let mut consider = |tname: &String, t: &Table| {
                if t.inherits.iter().any(|p| p == name) && tname != name {
                    kids.push(tname.clone());
                }
            };
            for (tname, vs) in &db.tables {
                if let Some(t) = vs.iter().find(|t| table_visible(t, snap, &[own])) {
                    consider(tname, t);
                }
            }
            if let Some(tmps) = db.temp_tables.get(&session) {
                for (tname, t) in tmps {
                    consider(tname, t);
                }
            }
            kids.sort();
            kids.dedup();
            kids
        }
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.insert(parent.to_string());
        let mut stack: Vec<String> = direct(self, parent, snap, own, session)
            .into_iter()
            .rev()
            .collect();
        while let Some(name) = stack.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            out.push(name.clone());
            let mut kids = direct(self, &name, snap, own, session);
            kids.reverse();
            stack.extend(kids);
        }
        out
    }

    /// v0.22: is `row_id` held by any session's temp table? Row ids are
    /// globally unique, so this is unambiguous. Used to keep temp-table
    /// DML out of the WAL (PostgreSQL never WAL-logs temp-table data).
    pub fn row_id_in_temp(&self, row_id: u64) -> bool {
        self.temp_tables
            .values()
            .any(|tmps| tmps.values().any(|t| t.row_pos(row_id).is_some()))
    }

    /// v0.22: remove the row version `row_id` created by `own`, wherever
    /// it lives (permanent or temp table). Returns the removed values and
    /// whether the table was a session-local temp table — temp rows have
    /// no global index entries, so callers skip index cleanup for them.
    fn remove_own_version(&mut self, row_id: u64, owns: &[u64]) -> Option<(Row, bool)> {
        for vs in self.tables.values_mut() {
            for t in vs {
                if let Some(pos) = t.row_pos(row_id) {
                    // v1.21: a version is ours if its xmin is any xid
                    // owned by the transaction (top or sub-xid).
                    if owns.contains(&t.rows[pos].xmin) {
                        let values = t.rows[pos].values.clone();
                        t.swap_remove_version(pos);
                        return Some((values, false));
                    }
                    return None;
                }
            }
        }
        for tmps in self.temp_tables.values_mut() {
            for t in tmps.values_mut() {
                if let Some(pos) = t.row_pos(row_id) {
                    if owns.contains(&t.rows[pos].xmin) {
                        let values = t.rows[pos].values.clone();
                        t.swap_remove_version(pos);
                        return Some((values, true));
                    }
                    return None;
                }
            }
        }
        None
    }

    // -- v0.8: secondary index maintenance -------------------------------

    /// v2.55: the storage key for an index named `ix_name` on
    /// `table`. PG19 keeps index names in the owning table's
    /// schema namespace; this engine's index map is global, so an
    /// index on a schema-qualified table (storage key `s.t`) is
    /// keyed `s.<ix_name>` while its IndexDef.name stays the bare
    /// name (pg_class.relname). Indexes on bare (public) tables
    /// keep the historical bare key.
    pub fn index_storage_key(&self, table: &str, ix_name: &str) -> String {
        if ix_name.contains('.') {
            return ix_name.to_string();
        }
        let tkey = self.table_storage_key(table);
        if let Some((sch, _)) = tkey.split_once('.') {
            return format!("{}.{}", sch, ix_name);
        }
        ix_name.to_string()
    }

    /// v2.55: candidate storage keys for an index reference, in
    /// resolution order: the exact key; for a dotted reference the
    /// bare key when `obj_schema` attributes it to that schema; for
    /// a bare reference each search_path schema's key, then the
    /// bare key.
    fn index_key_candidates(&self, name: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some((sch, base)) = name.rsplit_once('.') {
            out.push(name.to_string());
            if self.obj_schema.get(base).map(|s| s.as_str()) == Some(sch)
                && self.indexes.contains_key(base)
            {
                out.push(base.to_string());
            }
            return out;
        }
        for s in search_path_schemas() {
            if s == "public" {
                continue;
            }
            let cand = format!("{}.{}", s, name);
            if !out.contains(&cand) {
                out.push(cand);
            }
        }
        out.push(name.to_string());
        out
    }

    /// v2.55: the unique dotted index key whose leaf is `name`
    /// (bare references only), or None when zero or several
    /// schemas hold such an index.
    fn index_suffix_key(&self, name: &str) -> Option<String> {
        if name.contains('.') {
            return None;
        }
        let suffix = format!(".{}", name);
        let mut found: Option<String> = None;
        for (k, ix) in self.indexes.iter() {
            // Dropped indexes stay in the map for MVCC; they do
            // not make a live name ambiguous.
            if ix.def.dropped_xmax != 0 {
                continue;
            }
            if k.len() > suffix.len() && k.ends_with(&suffix) {
                if found.is_some() {
                    return None;
                }
                found = Some(k.clone());
            }
        }
        found
    }

    /// v2.55: resolve an index reference to its storage key, when
    /// a visible index matches.
    pub fn resolve_index_key(&self, name: &str, snap: &Snapshot, owns: &[u64]) -> Option<String> {
        for key in self.index_key_candidates(name) {
            if self
                .indexes
                .get(&key)
                .is_some_and(|ix| index_visible(&ix.def, snap, owns))
            {
                return Some(key);
            }
        }
        if let Some(key) = self.index_suffix_key(name) {
            if self
                .indexes
                .get(&key)
                .is_some_and(|ix| index_visible(&ix.def, snap, owns))
            {
                return Some(key);
            }
        }
        None
    }

    /// Index definition visible to (`snap`, `own`), if any.
    pub fn find_index(&self, name: &str, snap: &Snapshot, owns: &[u64]) -> Option<&Index> {
        for key in self.index_key_candidates(name) {
            if let Some(ix) = self
                .indexes
                .get(&key)
                .filter(|ix| index_visible(&ix.def, snap, owns))
            {
                return Some(ix);
            }
        }
        if let Some(key) = self.index_suffix_key(name) {
            return self
                .indexes
                .get(&key)
                .filter(|ix| index_visible(&ix.def, snap, owns));
        }
        None
    }

    /// Mutable twin of [`Database::find_index`].
    pub fn find_index_mut(
        &mut self,
        name: &str,
        snap: &Snapshot,
        owns: &[u64],
    ) -> Option<&mut Index> {
        let key = self.resolve_index_key(name, snap, owns)?;
        self.indexes
            .get_mut(&key)
            .filter(|ix| index_visible(&ix.def, snap, owns))
    }

    /// All index definitions on `table` visible to (`snap`, `own`),
    /// sorted by name for determinism.

    /// v2.55 finisher: cheap index-ownership test for the per-row
    /// index-maintenance scans. The v2.55 key-space comparison
    /// resolved EVERY index's def.table through table_storage_key
    /// on EVERY row — and that resolution can fall into
    /// table_suffix_key, an O(#tables) scan, making bulk inserts
    /// O(rows x indexes x tables) (30s+ timeouts with ~1500 indexes
    /// present, vs ~2s on the pre-v2.55 exact compare). def.table
    /// realistically appears in one of three spellings of the same
    /// table: as written at DML time, its storage key, or the bare
    /// leaf of the key (the CREATE INDEX statement's spelling when
    /// the table lives under a qualified key) — string equality
    /// against that set is exact for those forms and O(1).
    #[inline(always)]
    fn index_table_matches(def_table: &str, table: &str, want: &str) -> bool {
        def_table == table
            || def_table == want
            || def_table == want.rsplit('.').next().unwrap_or(want)
    }

    pub fn visible_indexes_for(
        &self,
        table: &str,
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Vec<&Index> {
        // v0.87: temp tables use the session-local temp index map. A temp
        // table must never see a same-named permanent table's indexes.
        if self.is_temp_table(session, table) {
            let mut out: Vec<&Index> = self
                .temp_indexes
                .get(&session)
                .map(|m| {
                    m.values()
                        .filter(|ix| ix.def.table == table && index_visible(&ix.def, snap, owns))
                        .collect()
                })
                .unwrap_or_default();
            out.sort_by(|a, b| a.def.name.cmp(&b.def.name));
            return out;
        }
        // v2.55: compare in storage-key space — IndexDef.table is
        // recorded in whatever form the creating statement used,
        // while callers pass the name as written (DROP TABLE pt
        // under search_path=fkpart9 orphaned pt's PK index).
        // v2.55 finisher: via the cheap spelling set (see
        // index_table_matches) — this runs per statement, not per
        // row, but the same O(indexes x tables) hazard applies.
        let want = self.table_storage_key(table);
        let mut out: Vec<&Index> = self
            .indexes
            .values()
            .filter(|ix| {
                Self::index_table_matches(&ix.def.table, table, &want)
                    && index_visible(&ix.def, snap, owns)
            })
            .collect();
        out.sort_by(|a, b| a.def.name.cmp(&b.def.name));
        out
    }

    /// Insert entries for one row version into every live (not dropped)
    /// index on `table`. Called for INSERT and for the new version of an
    /// UPDATE — including uncommitted versions, whose entries are filtered
    /// by visibility at scan time (PostgreSQL does the same).
    /// v0.22: no-op for temp tables (see `visible_indexes_for`); without
    /// this a temp row would pollute a same-named permanent table's
    /// indexes with an entry no permanent-table scan could resolve.
    pub fn index_insert_row(&mut self, table: &str, row_id: u64, values: &[Value], session: u64) {
        if self.is_temp_table(session, table) {
            // v2.34: temp indexes are real maintained trees now
            // (constraint indexes on temp tables exist since the
            // pg_stat family needed them visible); the v0.22
            // no-op predates them. Constraint ENFORCEMENT stays
            // scan-based (temp_scan_constraint); the trees serve
            // planner index scans.
            let targets: Vec<(String, Vec<usize>)> = self
                .temp_indexes
                .get(&session)
                .map(|m| {
                    m.values()
                        .filter(|ix| {
                            ix.def.table == table
                                && ix.def.dropped_xmax == 0
                                && ix.def.planner_usable
                        })
                        .map(|ix| (ix.def.name.clone(), ix.def.cols.clone()))
                        .collect()
                })
                .unwrap_or_default();
            for (name, cols) in targets {
                let key = IndexKey(cols.iter().map(|&c| values[c].clone()).collect());
                if let Some(ix) = self
                    .temp_indexes
                    .get_mut(&session)
                    .and_then(|m| m.get_mut(&name))
                {
                    ix.insert(key, row_id);
                }
            }
            return;
        }
        // v2.55: iterate (key, index) pairs — the map key is the
        // authoritative handle (it may be schema-qualified while
        // def.name stays bare).
        // v2.55 fix round: compare def.table in storage-key space,
        // like visible_indexes_for — def.table records the creating
        // statement's spelling (qualified for tables created under a
        // non-public search_path) while callers pass the name as
        // written; the exact comparison silently maintained NO index
        // for schema-qualified tables (unique checks then saw empty
        // trees: rowsecurity's document_pkey leaks).
        let want = self.table_storage_key(table);
        let targets: Vec<(String, Vec<usize>)> = self
            .indexes
            .iter()
            // v0.88: expression / partial indexes are catalog-only (never
            // built or maintained).
            .filter(|(_, ix)| {
                Self::index_table_matches(&ix.def.table, table, &want)
                    && ix.def.dropped_xmax == 0
                    && ix.def.planner_usable
            })
            .map(|(k, ix)| (k.clone(), ix.def.cols.clone()))
            .collect();
        for (name, cols) in targets {
            let key = IndexKey(cols.iter().map(|&c| values[c].clone()).collect());
            if let Some(ix) = self.indexes.get_mut(&name) {
                ix.insert(key, row_id);
            }
        }
    }

    /// v2.55 finisher: batch form of [`Self::index_insert_row`] —
    /// the target-index list is computed ONCE for the whole batch
    /// instead of rescanning the index map per row (the scan is
    /// O(#indexes); a bulk INSERT...SELECT over N rows paid it N
    /// times, which in a fat catalog blew the 30s statement budget
    /// even with the cheap spelling-set compare).
    pub fn index_insert_batch(&mut self, table: &str, rows: &[(u64, Row)], session: u64) {
        if self.is_temp_table(session, table) {
            let targets: Vec<(String, Vec<usize>)> = self
                .temp_indexes
                .get(&session)
                .map(|m| {
                    m.values()
                        .filter(|ix| {
                            ix.def.table == table
                                && ix.def.dropped_xmax == 0
                                && ix.def.planner_usable
                        })
                        .map(|ix| (ix.def.name.clone(), ix.def.cols.clone()))
                        .collect()
                })
                .unwrap_or_default();
            for (row_id, values) in rows {
                for (name, cols) in &targets {
                    let key = IndexKey(cols.iter().map(|&c| values[c].clone()).collect());
                    if let Some(ix) = self
                        .temp_indexes
                        .get_mut(&session)
                        .and_then(|m| m.get_mut(name))
                    {
                        ix.insert(key, *row_id);
                    }
                }
            }
            return;
        }
        let want = self.table_storage_key(table);
        let targets: Vec<(String, Vec<usize>)> = self
            .indexes
            .iter()
            .filter(|(_, ix)| {
                Self::index_table_matches(&ix.def.table, table, &want)
                    && ix.def.dropped_xmax == 0
                    && ix.def.planner_usable
            })
            .map(|(k, ix)| (k.clone(), ix.def.cols.clone()))
            .collect();
        for (row_id, values) in rows {
            for (name, cols) in &targets {
                let key = IndexKey(cols.iter().map(|&c| values[c].clone()).collect());
                if let Some(ix) = self.indexes.get_mut(name) {
                    ix.insert(key, *row_id);
                }
            }
        }
    }

    /// WAL-replay variant of [`Self::index_insert_row`]. It skips any index
    /// definition whose column positions do not fit the replayed row.
    ///
    /// Such a definition can only be stale. Logs written by v1.79 and
    /// earlier record a DROP COLUMN as AlterTable -> InsertRows (rewritten,
    /// shorter rows) -> DropIndex -> CreateIndex (shifted positions). While
    /// the InsertRows record replays, the pre-drop index is still live.
    /// Indexing through it would read past the end of the row (the panic
    /// that left those data directories unopenable). Skipping it loses
    /// nothing: the same batch's CreateIndex rebuilds the index from the
    /// table's rows. Live execution keeps definitions in step with the
    /// table shape, so it keeps the strict variant, where a mismatch is a
    /// bug that should surface.
    pub fn index_insert_row_replay(&mut self, table: &str, row_id: u64, values: &[Value]) {
        // v2.55 fix round: storage-key comparison (see index_insert_row).
        let want = self.table_storage_key(table);
        let targets: Vec<(String, Vec<usize>)> = self
            .indexes
            .iter()
            .filter(|(_, ix)| {
                Self::index_table_matches(&ix.def.table, table, &want)
                    && ix.def.dropped_xmax == 0
                    && ix.def.planner_usable
            })
            .filter(|(_, ix)| ix.def.cols.iter().all(|&c| c < values.len()))
            .map(|(k, ix)| (k.clone(), ix.def.cols.clone()))
            .collect();
        for (name, cols) in targets {
            let key = IndexKey(cols.iter().map(|&c| values[c].clone()).collect());
            if let Some(ix) = self.indexes.get_mut(&name) {
                ix.insert(key, row_id);
            }
        }
    }

    /// Remove one row version's entries from every live index on `table`.
    /// Called when a version disappears entirely: ROLLBACK of an INSERT
    /// and VACUUM of dead versions. (DELETE/UPDATE keep the entry — the
    /// version still exists, just invisibly.)
    pub fn index_remove_row(&mut self, table: &str, row_id: u64, values: &[Value]) {
        // v2.55: iterate (key, index) pairs — the map key is the
        // authoritative handle (it may be schema-qualified while
        // def.name stays bare).
        // v2.55 fix round: storage-key comparison (see index_insert_row).
        let want = self.table_storage_key(table);
        let targets: Vec<(String, Vec<usize>)> = self
            .indexes
            .iter()
            // v0.88: expression / partial indexes are catalog-only (never
            // built or maintained).
            .filter(|(_, ix)| {
                Self::index_table_matches(&ix.def.table, table, &want)
                    && ix.def.dropped_xmax == 0
                    && ix.def.planner_usable
            })
            .map(|(k, ix)| (k.clone(), ix.def.cols.clone()))
            .collect();
        for (name, cols) in targets {
            let key = IndexKey(cols.iter().map(|&c| values[c].clone()).collect());
            if let Some(ix) = self.indexes.get_mut(&name) {
                ix.remove(&key, row_id);
            }
        }
    }

    /// Unique-violation check for an INSERT/UPDATE of `values` into
    /// `table`. Returns the name of the violated unique index, if any.
    /// A conflicting entry only counts when its row version is *alive*
    /// for us: our own uncommitted version, or a version visible in our
    /// snapshot. Deleted or invisible versions are ignored — like a
    /// Postgres unique check, which consults the heap. NULL key parts
    /// never conflict (PostgreSQL semantics). `exclude_row_id` skips one
    /// row id (the UPDATE old version, already marked deleted by us).
    pub fn unique_violation(
        &self,
        table: &str,
        values: &[Value],
        exclude_row_id: Option<u64>,
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Option<String> {
        let t = self.find_table(table, snap, owns, session)?;
        // v0.22: temp tables have no backing indexes; enforce their
        // PRIMARY KEY / UNIQUE constraints with a session-local scan.
        if self.is_temp_table(session, table) {
            return self
                .temp_scan_constraint(t, values, exclude_row_id, snap, owns, None)
                .map(|(name, _)| name);
        }
        for ix in self.visible_indexes_for(table, snap, owns, session) {
            if !ix.def.unique {
                continue;
            }
            // v0.88: expression / partial unique indexes are catalog-only
            // (never built); nothing to check against.
            if !ix.def.planner_usable {
                continue;
            }
            let key = ix.key_for(values);
            // v2.08: NULLs never conflict unless NULLS NOT DISTINCT.
            if !ix.def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue;
            }
            let Some(bucket) = ix.tree.get(&key) else {
                continue;
            };
            for &id in bucket {
                if Some(id) == exclude_row_id {
                    continue;
                }
                let alive = match t.row_pos(id) {
                    Some(pos) => {
                        let r = &t.rows[pos];
                        if owns.contains(&r.xmax) {
                            false // deleted by us: not a conflict
                        } else {
                            owns.contains(&r.xmin) || row_visible(r, snap, owns)
                        }
                    }
                    None => false, // vacuumed away: cannot conflict
                };
                if alive {
                    return Some(ix.def.name.clone());
                }
            }
        }
        None
    }

    /// v2.07: like [`Self::unique_violation`], but returns EVERY
    /// violated unique index's name (in index-name order). The
    /// deferred-unique DML paths need the full set: a violation on a
    /// currently-deferred constraint is queued, and it must not mask
    /// a violation on an immediate constraint of the same row.
    pub fn unique_violations_all(
        &self,
        table: &str,
        values: &[Value],
        exclude_row_id: Option<u64>,
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Vec<String> {
        match exclude_row_id {
            Some(id) => self.unique_violations_all_multi(table, values, &[id], snap, owns, session),
            None => self.unique_violations_all_multi(table, values, &[], snap, owns, session),
        }
    }

    /// v2.07: [`Self::unique_violations_all`] with a SET of excluded
    /// row ids. UPDATE statements pass every row id the statement
    /// itself is replacing: PG judges a statement's unique checks
    /// against its final image, so `UPDATE t SET i = i+1` must not
    /// conflict with the old versions of the very rows it moves.
    pub fn unique_violations_all_multi(
        &self,
        table: &str,
        values: &[Value],
        exclude: &[u64],
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Vec<String> {
        let Some(t) = self.find_table(table, snap, owns, session) else {
            return Vec::new();
        };
        if self.is_temp_table(session, table) {
            // Temp path: direct scan per constraint (mirrors
            // temp_scan_constraint, with a set-valued exclusion).
            let mut names: Vec<String> = Vec::new();
            let mut cons: Vec<&UniqueDef> = t.uniques.iter().collect();
            if let Some(pk) = &t.pkey {
                cons.push(pk);
            }
            for c in cons {
                let cols: Vec<usize> = c.cols.iter().filter_map(|n| t.column_index(n)).collect();
                if cols.len() != c.cols.len() {
                    continue;
                }
                if !c.nulls_not_distinct && cols.iter().any(|&p| matches!(values[p], Value::Null)) {
                    continue; // NULLs never conflict (NULLS DISTINCT)
                }
                let hit = t.rows.iter().any(|r| {
                    if exclude.contains(&r.id) {
                        return false;
                    }
                    let alive = if owns.contains(&r.xmax) {
                        false // deleted by us: not a conflict
                    } else {
                        owns.contains(&r.xmin) || row_visible(r, snap, owns)
                    };
                    alive
                        && cols.iter().all(|&p| {
                            (c.nulls_not_distinct || !matches!(r.values[p], Value::Null))
                                && r.values[p] == values[p]
                        })
                });
                if hit {
                    names.push(c.name.clone());
                }
            }
            return names;
        }
        let mut out = Vec::new();
        for ix in self.visible_indexes_for(table, snap, owns, session) {
            if !ix.def.unique || !ix.def.planner_usable {
                continue;
            }
            let key = ix.key_for(values);
            if !ix.def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue; // NULLs never conflict (NULLS DISTINCT)
            }
            let Some(bucket) = ix.tree.get(&key) else {
                continue;
            };
            let hit = bucket.iter().any(|&id| {
                if exclude.contains(&id) {
                    return false;
                }
                match t.row_pos(id) {
                    Some(pos) => {
                        let r = &t.rows[pos];
                        if owns.contains(&r.xmax) {
                            false // deleted by us: not a conflict
                        } else {
                            owns.contains(&r.xmin) || row_visible(r, snap, owns)
                        }
                    }
                    None => false, // vacuumed away: cannot conflict
                }
            });
            if hit {
                out.push(ix.def.name.clone());
            }
        }
        out
    }

    /// v0.22: scan a temp table's rows for a live row matching `values`
    /// on a PRIMARY KEY / UNIQUE constraint's columns. `only` restricts
    /// the scan to the named constraint (for ON CONFLICT arbiters);
    /// None scans every unique constraint. Returns the conflicting
    /// constraint's name and row id. NULL key parts never conflict
    /// (PostgreSQL semantics).
    fn temp_scan_constraint(
        &self,
        t: &Table,
        values: &[Value],
        exclude_row_id: Option<u64>,
        snap: &Snapshot,
        owns: &[u64],
        only: Option<&str>,
    ) -> Option<(String, u64)> {
        let mut constraints: Vec<&UniqueDef> = t.uniques.iter().collect();
        if let Some(pk) = &t.pkey {
            constraints.push(pk);
        }
        for c in constraints {
            if only.is_some_and(|name| name != c.name) {
                continue;
            }
            let cols: Vec<usize> = c.cols.iter().filter_map(|n| t.column_index(n)).collect();
            if cols.len() != c.cols.len() {
                continue; // schema changed under us; shouldn't happen
            }
            if !c.nulls_not_distinct && cols.iter().any(|&p| matches!(values[p], Value::Null)) {
                continue; // NULLs never conflict (NULLS DISTINCT)
            }
            for r in &t.rows {
                if Some(r.id) == exclude_row_id {
                    continue;
                }
                let alive = if owns.contains(&r.xmax) {
                    false // deleted by us: not a conflict
                } else {
                    owns.contains(&r.xmin) || row_visible(r, snap, owns)
                };
                if !alive {
                    continue;
                }
                // v2.08: under NULLS NOT DISTINCT a stored NULL
                // matches a candidate NULL (raw Value equality).
                let same = cols.iter().all(|&p| {
                    (c.nulls_not_distinct || !matches!(r.values[p], Value::Null))
                        && r.values[p] == values[p]
                });
                if same {
                    return Some((c.name.clone(), r.id));
                }
            }
        }
        None
    }

    /// v0.10: like `unique_violation`, but restricted to the named unique
    /// index and returning the conflicting row version's id instead of the
    /// index name. Used by `INSERT ... ON CONFLICT` to locate the row to
    /// update (DO UPDATE) or skip (DO NOTHING).
    pub fn unique_conflict_row(
        &self,
        table: &str,
        index_name: &str,
        values: &[Value],
        exclude_row_id: Option<u64>,
        snap: &Snapshot,
        owns: &[u64],
        session: u64,
    ) -> Option<u64> {
        let t = self.find_table(table, snap, owns, session)?;
        // v0.22: temp tables have no backing indexes; match the arbiter
        // against the table's constraint definitions and scan.
        if self.is_temp_table(session, table) {
            return self
                .temp_scan_constraint(t, values, exclude_row_id, snap, owns, Some(index_name))
                .map(|(_, id)| id);
        }
        let ix = self
            .visible_indexes_for(table, snap, owns, session)
            .into_iter()
            .find(|ix| ix.def.name == index_name && ix.def.unique)?;
        let key = ix.key_for(values);
        if !ix.def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
            return None; // NULLs never conflict (NULLS DISTINCT)
        }
        let bucket = ix.tree.get(&key)?;
        for &id in bucket {
            if Some(id) == exclude_row_id {
                continue;
            }
            let alive = match t.row_pos(id) {
                Some(pos) => {
                    let r = &t.rows[pos];
                    if owns.contains(&r.xmax) {
                        false // deleted by us: not a conflict
                    } else {
                        owns.contains(&r.xmin) || row_visible(r, snap, owns)
                    }
                }
                None => false, // vacuumed away: cannot conflict
            };
            if alive {
                return Some(id);
            }
        }
        None
    }

    /// v0.14: commit-time unique recheck. Like [`Self::unique_violation`],
    /// but against rows committed by OTHER transactions — i.e. visible to
    /// a fresh snapshot, not to our own (possibly stale) one. Catches the
    /// race where a concurrent transaction committed the same unique key
    /// after our statement-time check ran (see
    /// `tests/conformance/isolation_specs.py::insert-conflict-do-nothing`).
    /// Returns the conflicting index name. `own_row_id` (our inserted row)
    /// is excluded.
    pub fn committed_unique_violation(
        &self,
        txns: &TxnManager,
        table: &str,
        values: &[Value],
        own_row_id: u64,
        owns: &[u64],
        session: u64,
    ) -> Option<String> {
        // Fresh snapshot: everything committed as of now is visible.
        // `owns` are still in `active`; row_visible would accept our own
        // rows, so they are excluded explicitly by id below.
        let mut active: Vec<u64> = txns.active.iter().copied().collect();
        active.sort_unstable();
        let fresh = Snapshot {
            active,
            next_xid: txns.next_xid,
        };
        // v0.22: temp tables are session-local — no concurrent transaction
        // can write to them, so the commit-time recheck is vacuous.
        if self.is_temp_table(session, table) {
            return None;
        }
        let t = self.find_table(table, &fresh, owns, session)?;
        for ix in self.visible_indexes_for(table, &fresh, owns, session) {
            if !ix.def.unique {
                continue;
            }
            // v0.88: expression / partial unique indexes are catalog-only
            // (never built); nothing to check against.
            if !ix.def.planner_usable {
                continue;
            }
            let key = ix.key_for(values);
            if !ix.def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue; // NULLs never conflict (NULLS DISTINCT)
            }
            let Some(bucket) = ix.tree.get(&key) else {
                continue;
            };
            for &id in bucket {
                if id == own_row_id {
                    continue;
                }
                let Some(pos) = t.row_pos(id) else {
                    continue; // vacuumed away: cannot conflict
                };
                let r = &t.rows[pos];
                if !owns.contains(&r.xmin) && row_visible(r, &fresh, owns) {
                    return Some(ix.def.name.clone());
                }
            }
        }
        None
    }
}

/// Index DDL visibility: like a table version, but definitions are stored
/// flat (one live definition per name at a time — enforced at commit).
pub(crate) fn index_visible(def: &IndexDef, snap: &Snapshot, owns: &[u64]) -> bool {
    let created_ok = owns.contains(&def.created_xmin)
        || (def.created_xmin < snap.next_xid && !snap.is_active(def.created_xmin));
    if !created_ok {
        return false;
    }
    if def.dropped_xmax == 0 {
        return true;
    }
    if owns.contains(&def.dropped_xmax) {
        return false;
    }
    !(def.dropped_xmax < snap.next_xid && !snap.is_active(def.dropped_xmax))
}

/// Per-column statistics from ANALYZE (v0.8).
#[derive(Clone, Debug, Default)]
pub struct ColStats {
    /// Fraction of NULL values, 0.0..=1.0.
    pub null_frac: f64,
    /// Estimated number of distinct non-null values.
    pub n_distinct: f64,
    /// Most common values with their frequencies: (value, frac).
    pub mcv: Vec<(Value, f64)>,
    /// Sorted distinct-value bounds for range selectivity (a coarse
    /// histogram: consecutive pairs bracket ~equal row counts).
    pub hist_bounds: Vec<Value>,
    /// v2.33: PG19 pg_statistic.stawidth — average stored width of
    /// non-null values, in bytes.
    pub avg_width: i32,
    /// v2.33: PG19 pg_statistic.stadistinct in its raw stored form
    /// (0 = unknown, >0 = absolute count, <0 = -(fraction of rows)).
    /// The planner-facing count stays in `n_distinct`; the catalog
    /// surfaces (pg_statistic / pg_stats) render this raw value, and
    /// pg_restore_attribute_stats writes it verbatim.
    pub distinct_raw: f64,
    /// v2.33: PG19 STATISTIC_KIND_CORRELATION coefficient (physical
    /// vs logical order), when the column has a `<` operator and
    /// more than one non-null value was analyzed.
    pub correlation: Option<f64>,
    /// v2.33: PG19 STATISTIC_KIND_MCELEM for array / tsvector
    /// columns: (most common elements in element order, stanumbers —
    /// per-element frequencies followed by the trailing extras
    /// [minfreq, maxfreq, null-element frequency]).
    pub mcelem: Option<(Vec<Value>, Vec<f64>)>,
    /// v2.33: PG19 STATISTIC_KIND_DECHIST stanumbers: histogram
    /// bounds over per-row distinct-element counts, with the average
    /// distinct count appended as the last element.
    pub dechist: Option<Vec<f64>>,
    /// v2.33: PG19 STATISTIC_KIND_RANGE_LENGTH_HISTOGRAM stavalues:
    /// histogram bounds over non-empty range lengths (float8).
    pub range_length_hist: Option<Vec<f64>>,
    /// v2.33: PG19 STATISTIC_KIND_RANGE_LENGTH_HISTOGRAM
    /// stanumbers[1]: fraction of empty ranges.
    pub range_empty_frac: Option<f64>,
    /// v2.33: PG19 STATISTIC_KIND_BOUNDS_HISTOGRAM stavalues: range
    /// values whose lower bounds form the lower-bound histogram and
    /// whose upper bounds form the upper-bound histogram.
    pub bounds_hist: Option<Vec<Value>>,
}

/// v2.33: pg_class relpages / reltuples / relallvisible /
/// relallfrozen for one relation (table or index), as maintained by
/// ANALYZE / CREATE INDEX and the pg_restore_relation_stats /
/// pg_clear_relation_stats functions. Kept in the same
/// non-transactional side registry as `stats` (PG updates these
/// in-place in pg_class; this engine's stats durability model is
/// in-memory, see `stats`).
#[derive(Clone, Copy, Debug)]
pub struct RelStats {
    pub relpages: i64,
    pub reltuples: f32,
    pub relallvisible: i64,
    pub relallfrozen: i64,
}

impl Default for RelStats {
    /// PG19 defaults for a newly created heap relation.
    fn default() -> Self {
        RelStats {
            relpages: 0,
            reltuples: -1.0,
            relallvisible: 0,
            relallfrozen: 0,
        }
    }
}

/// v2.34: committed cumulative-statistics counters for one relation
/// (the pg_stat_* monitoring family; PG19 pgstat_relation.c shared
/// entries). One struct serves tables, indexes and sequences: tables
/// use the tuple/scan fields, indexes the idx_* fields, sequences
/// only the block fields. In-memory only, like `stats` (a restart
/// resets the counters — v2.34 hold-back, same class as v2.33's
/// statistics persistence hold-back).
#[derive(Clone, Debug)]
pub struct PgRelStat {
    /// v2.34: temp-relation local-buffer eviction high-water
    /// mark (estimated pages beyond temp_buffers already
    /// counted as evicted/written; see pgstat::temp_pressure).
    pub temp_evict_hwm: i64,
    pub n_tup_ins: i64,
    pub n_tup_upd: i64,
    pub n_tup_del: i64,
    pub n_tup_hot_upd: i64,
    pub n_tup_newpage_upd: i64,
    pub n_live_tup: i64,
    pub n_dead_tup: i64,
    pub seq_scan: i64,
    pub last_seq_scan: Option<i64>,
    pub seq_tup_read: i64,
    pub tup_fetched: i64,
    pub idx_scan: i64,
    pub last_idx_scan: Option<i64>,
    pub idx_tup_read: i64,
    pub idx_tup_fetch: i64,
    pub blks_read: i64,
    pub blks_hit: i64,
    pub n_mod_since_analyze: i64,
    pub n_ins_since_vacuum: i64,
    pub last_vacuum: Option<i64>,
    pub last_autovacuum: Option<i64>,
    pub last_analyze: Option<i64>,
    pub last_autoanalyze: Option<i64>,
    pub vacuum_count: i64,
    pub autovacuum_count: i64,
    pub analyze_count: i64,
    pub autoanalyze_count: i64,
    pub stats_reset: Option<i64>,
}

impl Default for PgRelStat {
    fn default() -> Self {
        PgRelStat {
            temp_evict_hwm: 0,
            n_tup_ins: 0,
            n_tup_upd: 0,
            n_tup_del: 0,
            n_tup_hot_upd: 0,
            n_tup_newpage_upd: 0,
            n_live_tup: 0,
            n_dead_tup: 0,
            seq_scan: 0,
            last_seq_scan: None,
            seq_tup_read: 0,
            tup_fetched: 0,
            idx_scan: 0,
            last_idx_scan: None,
            idx_tup_read: 0,
            idx_tup_fetch: 0,
            blks_read: 0,
            blks_hit: 0,
            n_mod_since_analyze: 0,
            n_ins_since_vacuum: 0,
            last_vacuum: None,
            last_autovacuum: None,
            last_analyze: None,
            last_autoanalyze: None,
            vacuum_count: 0,
            autovacuum_count: 0,
            analyze_count: 0,
            autoanalyze_count: 0,
            stats_reset: None,
        }
    }
}

/// v2.34: one generation of a transaction's relation counters
/// (PG19 pgstat_xact.c: a TRUNCATE starts a new generation; only
/// the current generation merges at commit, the first at abort).
#[derive(Clone, Debug, Default)]
pub struct PgGenCounts {
    pub ins: i64,
    pub upd: i64,
    pub del: i64,
    pub hot: i64,
    pub newpage: i64,
    /// Net live-tuple change inside this generation.
    pub live_delta: i64,
}

/// v2.34: a transaction's pending counters for one relation.
#[derive(Clone, Debug)]
pub struct PgXactRel {
    /// v2.34: DROP TABLE/INDEX executed in this transaction.
    /// The entry is kept (a rollback must be able to merge its
    /// counts, PG19-style) but xact accessors and the xact views
    /// treat it as gone until the transaction ends.
    pub dropped: bool,
    pub gens: Vec<PgGenCounts>,
    /// Live inserts rolled back by ROLLBACK TO SAVEPOINT; they
    /// become dead tuples when the transaction ends.
    pub dead_from_rollback: i64,
    pub seq_scan: i64,
    pub seq_tup_read: i64,
    pub idx_scan: i64,
    pub idx_tup_fetch: i64,
}

impl Default for PgXactRel {
    fn default() -> Self {
        PgXactRel {
            dropped: false,
            gens: vec![PgGenCounts::default()],
            dead_from_rollback: 0,
            seq_scan: 0,
            seq_tup_read: 0,
            idx_scan: 0,
            idx_tup_fetch: 0,
        }
    }
}

impl PgXactRel {
    pub fn cur(&mut self) -> &mut PgGenCounts {
        self.gens.last_mut().expect("gens never empty")
    }
    pub fn cur_ref(&self) -> &PgGenCounts {
        self.gens.last().expect("gens never empty")
    }
    /// Cumulative xact counts over all generations (the
    /// pg_stat_get_xact_* accessors sum the xact stack in PG for
    /// the current relfilenode generation; generations before a
    /// truncate belong to a dead filenode, so the accessors read
    /// the current generation — except that ROLLBACK TO keeps the
    /// pre-savepoint cumulative counts, which live in the same
    /// generation entry).
    pub fn xact_ins(&self) -> i64 {
        self.cur_ref().ins
    }
    pub fn xact_upd(&self) -> i64 {
        self.cur_ref().upd
    }
    pub fn xact_del(&self) -> i64 {
        self.cur_ref().del
    }
    pub fn xact_hot(&self) -> i64 {
        self.cur_ref().hot
    }
    pub fn xact_newpage(&self) -> i64 {
        self.cur_ref().newpage
    }
}

/// v2.34: committed function statistics for one function name
/// (PG19 pgstat_function.c; function stats are NOT transactional).
#[derive(Clone, Debug, Default)]
pub struct PgFuncStat {
    /// The regproc-scheme OID recorded at first call (40000 +
    /// name-sorted index), so oid accessors keep answering while
    /// a DROP is uncommitted.
    pub oid: i64,
    pub calls: i64,
    pub total_time: f64,
    pub self_time: f64,
    pub stats_reset: Option<i64>,
}

/// v2.34: one pg_stat_io counter cell (PG19 pgstat_io.c counts,
/// keyed by (backend_type, object, context) at scan time).
#[derive(Clone, Copy, Debug, Default)]
pub struct PgIoCounts {
    pub reads: i64,
    pub read_bytes: i64,
    pub writes: i64,
    pub write_bytes: i64,
    pub writebacks: i64,
    pub extends: i64,
    pub extend_bytes: i64,
    pub hits: i64,
    pub evictions: i64,
    pub reuses: i64,
    pub fsyncs: i64,
}

/// v2.34: database-level + shared cumulative statistics (the
/// pg_stat_database / pg_stat_wal / pg_stat_checkpointer /
/// pg_stat_bgwriter / pg_stat_archiver / pg_stat_slru /
/// pg_stat_lock / pg_stat_io singletons).
#[derive(Clone, Debug)]
pub struct PgSharedStat {
    pub sessions: i64,
    pub xact_commit: i64,
    pub xact_rollback: i64,
    pub deadlocks: i64,
    pub db_stats_reset: Option<i64>,
    pub wal_records: i64,
    pub wal_fpi: i64,
    pub wal_bytes: i64,
    pub wal_buffers_full: i64,
    pub wal_stats_reset: Option<i64>,
    pub ckpt_timed: i64,
    pub ckpt_requested: i64,
    pub ckpt_done: i64,
    pub ckpt_stats_reset: Option<i64>,
    pub bgwriter_clean: i64,
    pub bgwriter_maxwritten: i64,
    pub buf_alloc: i64,
    pub bgwriter_stats_reset: Option<i64>,
    pub archiver_count: i64,
    pub archiver_failed: i64,
    pub archiver_stats_reset: Option<i64>,
    pub recovery_prefetch_stats_reset: Option<i64>,
    pub lock_fastpath_exceeded: i64,
    /// v2.34: OIDs of functions whose DROP has committed. The
    /// name-sorted function-OID scheme would reassign a dead
    /// function's OID to a survivor; the pg_stat_get_function_*
    /// accessors answer NULL for retired OIDs (PG never
    /// reassigns OIDs).
    pub func_retired_oids: std::collections::HashSet<i64>,
    pub lock_stats_reset: Option<i64>,
    pub io_stats_reset: Option<i64>,
    /// Per-SLRU stats_reset (name -> micros); counters stay zero.
    pub slru_stats_reset: std::collections::HashMap<String, Option<i64>>,
    /// (backend_type, object, context) -> counts.
    pub io: std::collections::HashMap<(String, String, String), PgIoCounts>,
    /// Per-backend IO for the current client pid space: this
    /// engine serves one backend at a time per session; backend
    /// IO is tracked globally per session id.
    pub backend_io: std::collections::HashMap<
        u64,
        std::collections::HashMap<(String, String, String), PgIoCounts>,
    >,
    pub backend_wal_bytes: std::collections::HashMap<u64, i64>,
}

impl Default for PgSharedStat {
    fn default() -> Self {
        PgSharedStat {
            sessions: 0,
            xact_commit: 0,
            xact_rollback: 0,
            deadlocks: 0,
            db_stats_reset: None,
            wal_records: 0,
            wal_fpi: 0,
            wal_bytes: 0,
            wal_buffers_full: 0,
            wal_stats_reset: None,
            ckpt_timed: 0,
            ckpt_requested: 0,
            ckpt_done: 0,
            ckpt_stats_reset: None,
            bgwriter_clean: 0,
            bgwriter_maxwritten: 0,
            buf_alloc: 0,
            bgwriter_stats_reset: None,
            archiver_count: 0,
            archiver_failed: 0,
            archiver_stats_reset: None,
            recovery_prefetch_stats_reset: None,
            lock_fastpath_exceeded: 0,
            func_retired_oids: std::collections::HashSet::new(),
            lock_stats_reset: None,
            io_stats_reset: None,
            slru_stats_reset: std::collections::HashMap::new(),
            io: std::collections::HashMap::new(),
            backend_io: std::collections::HashMap::new(),
            backend_wal_bytes: std::collections::HashMap::new(),
        }
    }
}

/// v2.17: one item of a CREATE STATISTICS definition: a plain column
/// (attnum, 1-based) or an expression (source text + parsed form).
#[derive(Clone, Debug)]
pub enum ExtStatItem {
    Column(u16),
    Expr(String, crate::sql::Expr),
}

/// v2.17: built multivariate data for one statistics object
/// (pg_statistic_ext_data payload, text-rendered forms plus the raw
/// MCV rows the pg_stats_ext view aggregates).
#[derive(Clone, Debug, Default)]
pub struct ExtStatData {
    pub built: bool,
    /// pg_ndistinct text (PG19 pg_ndistinct_out format):
    /// [{"attributes": [1, 2], "ndistinct": 4}, ...] — subsets of
    /// size >= 2 only, combinations in lexicographic item order.
    pub ndistinct: Option<String>,
    /// pg_dependencies text: [{"attributes": [1], "dependency": 2, "degree": 1.000000}]
    pub dependencies: Option<String>,
    /// MCV items: (values per item incl. NULLs as None, frequency, base_frequency)
    pub mcv: Vec<(Vec<Option<Value>>, f64, f64)>,
    /// Per-expression single-column stats, parallel to the Expr items:
    /// (null_frac, n_distinct, mcv (value, freq) rendered pairs)
    pub expr_stats: Vec<ExtExprStat>,
    /// v2.30: structured ndistinct items for the planner:
    /// (attnum set incl. negative expression attnums, estimate).
    pub ndistinct_items: Vec<(Vec<i32>, f64)>,
    /// v2.30: structured dependencies for the planner:
    /// (implying attnums, implied attnum, degree).
    pub deps_items: Vec<(Vec<i32>, i32, f64)>,
}

#[derive(Clone, Debug, Default)]
pub struct ExtExprStat {
    pub null_frac: f64,
    pub avg_width: i32,
    pub n_distinct: f64,
    pub mcv: Vec<(Value, f64)>,
    /// v2.33: PG19 pg_statistic form of n_distinct (raw stadistinct)
    /// for the pg_stats_ext_exprs rendering; the planner-facing
    /// count stays in `n_distinct`.
    pub distinct_raw: f64,
    /// v2.33: histogram bounds (STATISTIC_KIND_HISTOGRAM stavalues).
    pub hist_bounds: Vec<Value>,
    /// v2.33: correlation coefficient, when computed.
    pub correlation: Option<f64>,
    /// v2.33: MCELEM payload, shaped like ColStats::mcelem.
    pub mcelem: Option<(Vec<Value>, Vec<f64>)>,
    /// v2.33: DECHIST stanumbers.
    pub dechist: Option<Vec<f64>>,
    /// v2.33: range-length histogram bounds (float8).
    pub range_length_hist: Option<Vec<f64>>,
    /// v2.33: fraction of empty ranges.
    pub range_empty_frac: Option<f64>,
    /// v2.33: bounds-histogram range values.
    pub bounds_hist: Option<Vec<Value>>,
}

/// v2.17: a CREATE STATISTICS object (pg_statistic_ext row + data).
#[derive(Clone, Debug)]
pub struct ExtStatObj {
    pub oid: u32,
    pub name: String,
    pub schema: String,
    pub owner: String,
    /// As-written table reference (may be schema-qualified).
    pub table: String,
    pub items: Vec<ExtStatItem>,
    /// Item source texts as written (deparse for pg_get_statisticsobjdef).
    pub item_texts: Vec<String>,
    /// Kind letters: 'd' ndistinct, 'f' dependencies, 'm' mcv,
    /// plus 'e' when the object has expression items (PG19 stxkind).
    pub kinds: Vec<char>,
    pub stattarget: Option<i32>,
    pub data: ExtStatData,
    /// v2.30: inherited build (pg_statistic_ext_data stxdinherit=true)
    /// over the table's whole inheritance/partition family, computed
    /// when ANALYZE runs on a table that has descendants.
    pub data_inh: Option<ExtStatData>,
}

#[derive(Clone, Debug, Default)]
pub struct TableStats {
    /// Estimated live row count.
    pub reltuples: f64,
    pub cols: HashMap<String, ColStats>,
}

/// A transaction's consistent view: the xids active when it was taken plus
/// the next xid to be assigned. A version created by an xid below
/// `next_xid` that is absent from `active` is committed.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub active: Vec<u64>,
    pub next_xid: u64,
}

impl Snapshot {
    /// Was `xid` active (BEGIN'd but not yet committed/aborted) when this
    /// snapshot was taken? `active` is kept sorted by every constructor
    /// below, so this is `O(log active.len())` instead of the `O(active.len())`
    /// a plain `active.contains(&xid)` scan costs on every visibility check
    /// (`row_visible`/`table_visible`/etc.) for every row — a cost that
    /// scales with the number of *other* connections currently idle in an
    /// open transaction (see benches/profile_snapshot_active.py).
    #[inline]
    fn is_active(&self, xid: u64) -> bool {
        self.active.binary_search(&xid).is_ok()
    }
}

/// Global transaction state, kept beside the database inside [`Engine`].
#[derive(Clone, Debug)]
pub struct TxnManager {
    /// Next xid to hand out. Starts at 1; 0 is never a real xid.
    pub next_xid: u64,
    /// Next row-version id to hand out. Starts at 1.
    pub next_row_id: u64,
    /// Xids of currently running transactions.
    pub active: HashSet<u64>,
    /// Current snapshot per active xid (for VACUUM's dead-to-all check).
    pub snapshots: HashMap<u64, Snapshot>,
    /// Row-version locks from `SELECT ... FOR UPDATE` (v0.6): row-version
    /// id -> holding xid. Locks are held to transaction end (commit,
    /// rollback, or disconnect) and are never waited on: a conflicting
    /// locker/writer fails fast with 40001 instead of blocking.
    pub row_locks: HashMap<u64, u64>,
    /// Acquisition order of the row locks above, per xid: xid -> row ids
    /// in the order they were taken. Lets `ROLLBACK TO SAVEPOINT` release
    /// exactly the locks taken after the savepoint.
    pub lock_order: HashMap<u64, Vec<u64>>,
}

/// Everything shared between connections: the versioned database plus
/// the transaction manager, behind a single mutex in main.rs. One lock
/// for the whole engine keeps the locking discipline trivial (engine ->
/// wal) at the cost of serializing statements — acceptable for v0.5.
#[derive(Debug)]
/// v2.06: one queued deferred FK check (PG19's after-trigger queue).
/// Child entries re-validate by KEY: at fire time, any visible child
/// row still carrying the key must find it in the parent (a row that
/// was updated away or deleted inside the transaction no longer
/// matches, mirroring PG's final-image semantics). Parent entries
/// carry the referenced row's id and its full pre-change image; at
/// fire time the row's current image decides the action.
#[derive(Clone)]
pub enum PendingFk {
    Child {
        child: String,
        fk_name: String,
        key: Vec<Value>,
    },
    Parent {
        parent: String,
        child: String,
        fk_name: String,
        row_id: u64,
        old_values: Row,
    },
    /// v2.07: one queued deferred UNIQUE/PK revalidation (PG19's
    /// deferred unique-index check). Unlike FK child entries this
    /// carries no key: at fire time the whole table (the partition
    /// root named here, plus its descendants) is rescanned and any
    /// surviving duplicate key violates — a conflict that was
    /// deleted or updated away before fire time is simply gone.
    Unique {
        /// Partition root (or the plain table) carrying the constraint.
        table: String,
        con_name: String,
    },
    /// v2.44: one queued deferred EXCLUDE-constraint revalidation.
    /// Like Unique, it carries no key: at fire time the whole table
    /// is rescanned pairwise and any surviving conflict violates.
    Excl { table: String, con_name: String },
}

/// v2.09: one queued deferred constraint-trigger firing (PG19
/// trigger.c's AfterTriggerEvent for a user constraint trigger).
/// Carries the full OLD/NEW images as queued; at fire time the body
/// runs against these images (PG re-fetches the row for RI triggers,
/// but user constraint triggers receive the queued transition — the
/// images here are the statement-time images, which is what the
/// suite's deferred bodies observe through NEW).
#[derive(Clone, Debug)]
pub struct PendingTrig {
    /// Table the trigger is DEFINED on (the SET CONSTRAINTS /
    /// mode-override key, and where the definition is read from).
    pub def_table: String,
    /// Table whose rows fired it (the leaf for routed rows); its
    /// column order is the images' order.
    pub fire_table: String,
    pub trigger_name: String,
    /// Single `trig_event::*` bit.
    pub event: u8,
    pub old_values: Option<Row>,
    pub new_values: Option<Row>,
}

/// v2.06: per-session deferred-FK state: the pending-trigger queue
/// plus SET CONSTRAINTS mode overrides, keyed by (child table,
/// constraint name). Lives for one transaction; the server clears it
/// at transaction end and truncates it at savepoint rollback.
#[derive(Clone, Debug, Default)]
pub struct DeferredFkState {
    pub queue: Vec<PendingFk>,
    pub modes: HashMap<(String, String), bool>,
    /// (child table, constraint) pairs currently being fired: their
    /// own cascade planning must run immediate, not re-queue.
    pub firing: HashSet<(String, String)>,
    /// v2.09: queued deferred constraint-trigger firings, in queue
    /// order (PG19 fires the after-trigger queue in order; FK/UNIQUE
    /// entries above and trigger entries here are fired FK-first —
    /// a documented ordering simplification vs PG's single queue).
    pub trig_queue: Vec<PendingTrig>,
}

pub struct Engine {
    pub db: Database,
    pub txns: TxnManager,
    /// v2.06: deferred FK queues by session id (interior-mutable:
    /// FK checks run under `&Engine` in several DML paths; every
    /// borrow is short and never held across a recursive call).
    pub deferred_fk: std::cell::RefCell<HashMap<u64, DeferredFkState>>,
    /// v0.9: session-local `currval` state: (session id, sequence name) ->
    /// last `nextval` result in that session. Cleared when... never
    /// automatically (Postgres keeps it for the session); keyed by the
    /// server-assigned session id.
    pub seq_currval: HashMap<(u64, String), i64>,
    /// v0.9: names of sequences advanced by the in-flight statement
    /// (nextval/setval). Drained into `WriteOp::SeqAdvance` markers by the
    /// server after a successful statement, for commit-time WAL logging.
    pub seq_advanced: Vec<String>,
    /// v0.98: session-local `lastval` state: session id -> most recent
    /// `nextval` result in that session (any sequence). Like
    /// `seq_currval`, kept for the session lifetime.
    pub seq_lastval: HashMap<u64, i64>,
    /// v0.13: replication slots by name. Cluster-global, non-transactional;
    /// WAL-logged (ReplSlot* records) and checkpointed for durability.
    pub repl_slots: HashMap<String, ReplSlot>,
    /// v0.81: catalog epoch, bumped by every successful DDL statement.
    /// Sessions cache parsed ASTs keyed by (query text, epoch); a bump
    /// invalidates all cached parses, mirroring PostgreSQL's plan-cache
    /// invalidation on catalog changes. The cached ASTs are purely
    /// syntactic (names, not resolved objects), so a stale entry would
    /// still parse — the epoch is conservative hygiene for the day
    /// parsing becomes catalog-sensitive, and it matches PG's
    /// architecture where the plan cache keys off catalog versions.
    pub catalog_epoch: u64,
    /// v2.19: rule-firing stack of (relation base name, event) for
    /// the statement currently executing on this engine (PG19
    /// rewriteHandler's rewrite_events): re-entering the same
    /// (relation, event) while its rules are being applied is
    /// 42P17 "infinite recursion detected in rules". Runtime-only.
    pub rule_stack: Vec<(String, u8)>,
    /// v2.34: per-transaction pg_stat_* counters, keyed by
    /// (session id, top-level xid) then relation key. Merged into
    /// `Database::pgstat_rel` by the server's transaction-end
    /// hooks (commit/abort), with savepoint snapshots taken by
    /// the SAVEPOINT hook. Runtime-only.
    pub pgstat_xact: HashMap<(u64, u64), HashMap<String, PgXactRel, FxBuildHasher>, FxBuildHasher>,
    /// v2.34: unflushed function-call counts by function name
    /// (PG: function stats are not transactional; they merge
    /// into `Database::pgstat_func` on pg_stat_force_next_flush).
    pub pgstat_func_pending: HashMap<String, i64, FxBuildHasher>,
    /// v2.34: per-transaction function-call counts, keyed like
    /// `pgstat_xact` (never decremented by subxact rollback).
    pub pgstat_func_xact: HashMap<(u64, u64), HashMap<String, i64, FxBuildHasher>, FxBuildHasher>,
    /// v2.34: stats snapshot timestamps, keyed like `pgstat_xact`
    /// (micros since epoch of the first stats access in the xact).
    pub pgstat_snapshot: HashMap<(u64, u64), i64, FxBuildHasher>,
    /// v2.34: relations / functions dropped by an open transaction
    /// (session, top xid, key-or-name). PG drops their stats
    /// entries only when the drop commits; the commit hook in
    /// pgstat.rs performs the removal, the abort hook just clears
    /// the marks.
    pub pgstat_dropped_rel: std::collections::HashSet<(u64, u64, String)>,
    pub pgstat_dropped_func: std::collections::HashSet<(u64, u64, String)>,
    /// Bolt: parsed-AST cache for *view bodies*, mirroring the
    /// session-level `parse_cache` in server.rs (same key: exact query
    /// text; same invalidation: `catalog_epoch`). A statement that
    /// reads through a view typically parses `view.query` more than
    /// once — once to describe its output schema, once to build the
    /// executable plan, more again per self-join or EXPLAIN branch —
    /// always producing the identical AST from the identical text.
    /// Content-addressed by `view.query` rather than by view identity,
    /// so there is no separate invalidation story: a `CREATE OR
    /// REPLACE VIEW` that changes the text is simply a different key,
    /// and the epoch bump on any catalog change still forces a fresh
    /// parse (conservative, matching the session cache). `&Engine` is
    /// shared across the describe pass and the execute pass of one
    /// statement without threading a cache handle through either's
    /// signature, so this lives on `Engine` (interior-mutable, like
    /// `deferred_fk`) rather than on `Q`.
    pub(crate) view_parse_cache: std::cell::RefCell<HashMap<String, (u64, crate::sql::Stmt)>>,
    pub(crate) view_parse_cache_order: std::cell::RefCell<std::collections::VecDeque<String>>,
}

/// Bolt: cap on `Engine::view_parse_cache`, mirroring `PARSE_CACHE_CAP`
/// in server.rs. View bodies are a small, catalog-bounded set of
/// distinct texts in practice; this is hygiene against unbounded growth
/// in a long-lived session that churns through many distinct view
/// definitions, not a cache expected to evict in normal use.
const VIEW_PARSE_CACHE_CAP: usize = 256;

impl Engine {
    pub fn new() -> Self {
        Engine {
            db: Database::new(),
            txns: TxnManager {
                next_xid: 1,
                next_row_id: 1,
                active: HashSet::new(),
                snapshots: HashMap::new(),
                row_locks: HashMap::new(),
                lock_order: HashMap::new(),
            },
            seq_currval: HashMap::new(),
            deferred_fk: std::cell::RefCell::new(HashMap::new()),
            seq_advanced: Vec::new(),
            seq_lastval: HashMap::new(),
            // v0.13: replication slots.
            repl_slots: HashMap::new(),
            // v0.81: catalog epoch for parse-cache invalidation.
            catalog_epoch: 0,
            // v2.19: rule-firing recursion stack.
            rule_stack: Vec::new(),
            pgstat_xact: HashMap::default(),
            pgstat_func_pending: HashMap::default(),
            pgstat_func_xact: HashMap::default(),
            pgstat_snapshot: HashMap::default(),
            pgstat_dropped_rel: std::collections::HashSet::new(),
            pgstat_dropped_func: std::collections::HashSet::new(),
            view_parse_cache: std::cell::RefCell::new(HashMap::new()),
            view_parse_cache_order: std::cell::RefCell::new(std::collections::VecDeque::new()),
        }
    }

    /// Bolt: parse a view's stored SQL text, or clone the cached `Stmt`
    /// from an earlier parse of the identical text in this engine
    /// (any statement, any session — the mapping from text to AST is
    /// pure, so sharing across statements is sound; `catalog_epoch`
    /// still forces a fresh parse after any DDL). Same shape as
    /// `Session::cached_parse` in server.rs, scoped to `Engine` so the
    /// describe pass and the execute pass of one statement — both of
    /// which call this on the same view text — share a hit without
    /// either one's call signature changing.
    pub(crate) fn cached_view_parse(
        &self,
        query: &str,
    ) -> Result<crate::sql::Stmt, crate::sql::SqlError> {
        let epoch = self.catalog_epoch;
        if let Some((cached_epoch, stmt)) = self.view_parse_cache.borrow().get(query)
            && *cached_epoch == epoch
        {
            return Ok(stmt.clone());
        }
        let stmt = crate::sql::parse_statement(query)?;
        {
            let mut cache = self.view_parse_cache.borrow_mut();
            if !cache.contains_key(query) {
                let mut order = self.view_parse_cache_order.borrow_mut();
                if cache.len() >= VIEW_PARSE_CACHE_CAP
                    && let Some(old) = order.pop_front()
                {
                    cache.remove(&old);
                }
                order.push_back(query.to_string());
            }
            cache.insert(query.to_string(), (epoch, stmt.clone()));
        }
        Ok(stmt)
    }

    pub fn alloc_xid(&mut self) -> u64 {
        let xid = self.txns.next_xid;
        self.txns.next_xid += 1;
        xid
    }

    /// Start a transaction: allocate an xid and register it active.
    pub fn begin_txn(&mut self) -> u64 {
        let xid = self.alloc_xid();
        self.txns.active.insert(xid);
        xid
    }

    /// End a transaction (commit or abort): unregister the xid and drop
    /// its registered snapshot, if any.
    pub fn end_txn(&mut self, xid: u64) {
        self.txns.active.remove(&xid);
        self.txns.snapshots.remove(&xid);
    }

    /// Register a long-lived snapshot (REPEATABLE READ / SERIALIZABLE).
    /// The snapshot pins the versions it can see against VACUUM until
    /// the transaction ends.
    pub fn register_snapshot(&mut self, xid: u64, snap: Snapshot) {
        self.txns.snapshots.insert(xid, snap);
    }

    pub fn alloc_row_id(&mut self) -> u64 {
        let id = self.txns.next_row_id;
        self.txns.next_row_id += 1;
        id
    }

    /// Try to take a `SELECT ... FOR UPDATE` lock on a row version for
    /// `xid`. Re-locking your own rows is a no-op. Returns the conflicting
    /// holder's xid when another *active* transaction holds the lock; a
    /// lock whose holder is gone (should not happen — locks release at
    /// txn end) is treated as stale and taken over.
    pub fn try_row_lock(&mut self, row_id: u64, xid: u64) -> Result<(), u64> {
        match self.txns.row_locks.get(&row_id) {
            Some(&h) if h == xid => Ok(()),
            Some(&h) if self.txns.active.contains(&h) => Err(h),
            _ => {
                self.txns.row_locks.insert(row_id, xid);
                self.txns.lock_order.entry(xid).or_default().push(row_id);
                Ok(())
            }
        }
    }

    /// Who holds the lock on this row version, if anyone.
    pub fn row_lock_holder(&self, row_id: u64) -> Option<u64> {
        self.txns.row_locks.get(&row_id).copied()
    }

    /// Release every row lock held by `xid`: commit, rollback, and the
    /// disconnect-abort path all funnel through here, so locks never leak
    /// past transaction end.
    pub fn release_txn_locks(&mut self, xid: u64) {
        self.txns.row_locks.retain(|_, h| *h != xid);
        self.txns.lock_order.remove(&xid);
    }

    /// Release the locks `xid` took most recently, keeping the first
    /// `keep` of them. Used by `ROLLBACK TO SAVEPOINT`, which records the
    /// lock count alongside the write-log position when the savepoint is
    /// established.
    pub fn release_locks_after(&mut self, xid: u64, keep: usize) {
        if let Some(order) = self.txns.lock_order.get_mut(&xid) {
            for row_id in order.drain(keep..) {
                // Only drop the lock if we still hold it (a stale entry
                // must never release someone else's lock).
                if self.txns.row_locks.get(&row_id) == Some(&xid) {
                    self.txns.row_locks.remove(&row_id);
                }
            }
        }
    }

    /// How many row locks `xid` currently holds (savepoint bookkeeping).
    pub fn txn_lock_count(&self, xid: u64) -> usize {
        self.txns.lock_order.get(&xid).map(|v| v.len()).unwrap_or(0)
    }

    /// A fresh snapshot of the currently active transactions.
    pub fn take_snapshot(&self) -> Snapshot {
        let mut active: Vec<u64> = self.txns.active.iter().copied().collect();
        active.sort_unstable();
        Snapshot {
            active,
            next_xid: self.txns.next_xid,
        }
    }

    /// Is `xid` a committed transaction from the engine's point of view?
    /// (Aborted transactions undo their writes, so anything below
    /// next_xid that is not active has committed.)
    pub fn xid_committed(&self, xid: u64) -> bool {
        xid < self.txns.next_xid && !self.txns.active.contains(&xid)
    }

    /// Physically remove dead versions from one table's versions.
    /// Returns the number of versions removed.
    pub fn vacuum_table(&mut self, name: &str) -> usize {
        let mut removed = 0;
        // Borrow the manager immutably for the dead-to-all test while the
        // table versions are borrowed mutably: the two are disjoint.
        let txns = &self.txns;
        // Collect (id, values, toast flags) of the dead versions first:
        // index cleanup needs each version's key (hence its values), and
        // the toast flags drive out-of-line chunk cleanup below.
        let mut dead: Vec<(u64, Row, Vec<u32>)> = Vec::new();
        if let Some(versions) = self.db.tables.get_mut(name) {
            for t in versions {
                for v in t.rows.iter().filter(|v| version_dead_to_all(txns, v)) {
                    dead.push((v.id, v.values.clone(), v.toast.clone()));
                }
                let before = t.rows.len();
                t.rows.retain(|v| !version_dead_to_all(txns, v));
                let gone = before - t.rows.len();
                if gone > 0 {
                    t.rebuild_row_index();
                }
                removed += gone;
            }
        }
        for (id, values, _) in &dead {
            self.db.index_remove_row(name, *id, values);
        }
        // v0.39: remove the dead versions' out-of-line toast chunks. A
        // dead main-table version can no longer be seen by any snapshot,
        // so its chunks are unreachable; leaving them would leak toast
        // rows (and their index entries) forever. Like the rest of
        // vacuum this is non-transactional surgery — but chunk rows are
        // only ever read through the flags of a live main version, so
        // removing a dead version's chunks cannot orphan live data.
        self.vacuum_toast_chunks(name, &dead);
        removed
    }

    /// v0.39: remove toast-table chunk rows for the value ids referenced
    /// by the given dead main-table versions' toast flags. No-op when the
    /// table has no toast table or no dead version was toasted.
    fn vacuum_toast_chunks(&mut self, name: &str, dead: &[(u64, Row, Vec<u32>)]) {
        let mut vids: Vec<u32> = dead
            .iter()
            .flat_map(|(_, _, toast)| toast.iter().copied())
            .filter(|v| *v != 0)
            .collect();
        if vids.is_empty() {
            return;
        }
        // v1.05: a surviving row version may still reference a dead
        // version's value id (unchanged toasted columns reuse the old
        // id — PG19's toast_tuple_init TOASTCOL_IGNORE). Only reap ids
        // no remaining row version references; anything else is live
        // data, and pruning its toast_info would corrupt
        // pg_column_compression for the surviving rows.
        if let Some(versions) = self.db.tables.get(name) {
            let live: std::collections::HashSet<u32> = versions
                .iter()
                .flat_map(|t| t.rows.iter())
                .flat_map(|v| v.toast.iter().copied())
                .collect();
            vids.retain(|v| !live.contains(v));
        }
        if vids.is_empty() {
            return;
        }
        // Resolve the toast table name from the main table's relid. The
        // borrow ends before the mutable work below.
        let toast_name: Option<String> = self
            .db
            .tables
            .get(name)
            .and_then(|versions| versions.last())
            .and_then(|t| {
                if t.toast_relid == 0 {
                    None
                } else {
                    self.db.table_name_by_oid(t.toast_relid)
                }
            });
        let Some(toast_name) = toast_name else {
            return;
        };
        let Some(versions) = self.db.tables.get_mut(&toast_name) else {
            return;
        };
        let mut gone: Vec<(u64, Row)> = Vec::new();
        for t in versions {
            t.rows.retain(|r| {
                let chunked = match r.values.first() {
                    Some(Value::Int(vid)) => vids.contains(&(*vid as u32)),
                    _ => false,
                };
                if chunked {
                    gone.push((r.id, r.values.clone()));
                    false
                } else {
                    true
                }
            });
            if !gone.is_empty() {
                t.rebuild_row_index();
            }
        }
        // The tables borrow ends here; index cleanup needs `&mut self`.
        for (id, values) in &gone {
            self.db.index_remove_row(&toast_name, *id, values);
        }
        // v1.05: prune the reaped value ids' provenance from the main
        // table's `toast_info`. Stale entries are unreachable through
        // live row flags, but they would otherwise accumulate forever
        // (every UPDATE/DELETE mints fresh value ids); pruning keeps
        // the metadata lifecycle tied to the chunks'. `vids` was already
        // filtered above to ids no surviving version references, so a
        // reused value's provenance survives vacuum with its chunks.
        if let Some(versions) = self.db.tables.get_mut(name) {
            for t in versions.iter_mut() {
                for vid in &vids {
                    t.toast_info.remove(vid);
                }
            }
        }
    }

    /// Vacuum every table. Returns (table, removed) per table touched.
    pub fn vacuum_all(&mut self) -> Vec<(String, usize)> {
        let names: Vec<String> = self.db.tables.keys().cloned().collect();
        let mut out = Vec::new();
        for name in names {
            let n = self.vacuum_table(&name);
            if n > 0 {
                out.push((name, n));
            }
        }
        out.sort();
        out
    }

    /// v0.85: vacuum a session-local temp table. Returns `Some(removed)`
    /// when the session owns a temp table by that name, `None` otherwise
    /// (the caller falls back to the permanent table). Temp tables are
    /// single-version, so this removes versions dead to all snapshots;
    /// index entries for removed versions are cleaned up like the
    /// permanent-table path.
    pub fn vacuum_temp_table(&mut self, session: u64, name: &str) -> Option<usize> {
        let txns = &self.txns;
        let mut dead: Vec<(u64, Row, Vec<u32>)> = Vec::new();
        let removed;
        {
            let tmps = self.db.temp_tables.get_mut(&session)?;
            let t = tmps.get_mut(name)?;
            for v in t.rows.iter().filter(|v| version_dead_to_all(txns, v)) {
                dead.push((v.id, v.values.clone(), v.toast.clone()));
            }
            let before = t.rows.len();
            t.rows.retain(|v| !version_dead_to_all(txns, v));
            removed = before - t.rows.len();
            if removed > 0 {
                t.rebuild_row_index();
            }
        }
        // Index cleanup needs `&mut self`; the temp-table borrow ends above.
        for (id, values, _) in &dead {
            self.db.index_remove_row(name, *id, values);
        }
        Some(removed)
    }
}

/// Free-function twin of [`Engine::version_dead_to_all`], so callers
/// that already hold a mutable borrow of the tables (VACUUM) can test
/// deadness against an immutably borrowed manager.
pub fn version_dead_to_all(txns: &TxnManager, v: &RowVersion) -> bool {
    if v.xmax == 0 {
        return false;
    }
    if txns.active.contains(&v.xmin) || txns.active.contains(&v.xmax) {
        return false;
    }
    // xmax committed (not active, below next_xid by construction of a
    // version that exists). Dead unless some active snapshot predates
    // the deleter's commit and could still see the old version.
    for snap in txns.snapshots.values() {
        if !(v.xmax < snap.next_xid && !snap.is_active(v.xmax)) {
            return false;
        }
    }
    true
}

/// Row-version visibility for (`snap`, `own`).
pub fn row_visible(v: &RowVersion, snap: &Snapshot, owns: &[u64]) -> bool {
    // v1.21: `owns` is every xid owned by the reading transaction (top +
    // sub-xids). A transaction sees its own sub-xid rows even when the
    // snapshot predates the sub-xid allocation (RepeatableRead).
    let xmin_ok = owns.contains(&v.xmin) || (v.xmin < snap.next_xid && !snap.is_active(v.xmin));
    if !xmin_ok {
        return false;
    }
    if v.xmax == 0 {
        return true;
    }
    if owns.contains(&v.xmax) {
        return false;
    }
    !(v.xmax < snap.next_xid && !snap.is_active(v.xmax))
}

/// Table-version visibility for (`snap`, `owns`).
pub fn table_visible(t: &Table, snap: &Snapshot, owns: &[u64]) -> bool {
    let created_ok = owns.contains(&t.created_xmin)
        || (t.created_xmin < snap.next_xid && !snap.is_active(t.created_xmin));
    if !created_ok {
        return false;
    }
    if t.dropped_xmax == 0 {
        return true;
    }
    if owns.contains(&t.dropped_xmax) {
        return false;
    }
    !(t.dropped_xmax < snap.next_xid && !snap.is_active(t.dropped_xmax))
}

/// Visibility for view versions (v0.9): same rules as tables.
pub fn view_visible(v: &ViewDef, snap: &Snapshot, own: u64) -> bool {
    let created_ok = v.created_xmin == own
        || (v.created_xmin < snap.next_xid && !snap.is_active(v.created_xmin));
    if !created_ok {
        return false;
    }
    if v.dropped_xmax == 0 {
        return true;
    }
    if v.dropped_xmax == own {
        return false;
    }
    !(v.dropped_xmax < snap.next_xid && !snap.is_active(v.dropped_xmax))
}

/// Visibility for sequence versions (v0.9): same rules as tables.
pub fn seq_visible(s: &Sequence, snap: &Snapshot, own: u64) -> bool {
    let created_ok = s.created_xmin == own
        || (s.created_xmin < snap.next_xid && !snap.is_active(s.created_xmin));
    if !created_ok {
        return false;
    }
    if s.dropped_xmax == 0 {
        return true;
    }
    if s.dropped_xmax == own {
        return false;
    }
    !(s.dropped_xmax < snap.next_xid && !snap.is_active(s.dropped_xmax))
}

/// Visibility for role versions (v0.11): same rules as tables.
pub fn role_visible(r: &Role, snap: &Snapshot, own: u64) -> bool {
    let created_ok = r.created_xmin == own
        || (r.created_xmin < snap.next_xid && !snap.is_active(r.created_xmin));
    if !created_ok {
        return false;
    }
    if r.dropped_xmax == 0 {
        return true;
    }
    if r.dropped_xmax == own {
        return false;
    }
    !(r.dropped_xmax < snap.next_xid && !snap.is_active(r.dropped_xmax))
}

// ---------------------------------------------------------------------------
// Roles, privileges, and access control (v0.11)
// ---------------------------------------------------------------------------

/// Table/sequence/database privilege bits (v0.11).
pub const PRIV_SELECT: u32 = 1;
pub const PRIV_INSERT: u32 = 2;
pub const PRIV_UPDATE: u32 = 4;
pub const PRIV_DELETE: u32 = 8;
pub const PRIV_TRUNCATE: u32 = 16;
pub const PRIV_REFERENCES: u32 = 32;
pub const PRIV_TRIGGER: u32 = 64;
pub const PRIV_USAGE: u32 = 128; // sequences
pub const PRIV_CONNECT: u32 = 256; // database
pub const PRIV_ALL_TABLE: u32 = PRIV_SELECT
    | PRIV_INSERT
    | PRIV_UPDATE
    | PRIV_DELETE
    | PRIV_TRUNCATE
    | PRIV_REFERENCES
    | PRIV_TRIGGER;

/// One GRANT entry: `role` holds `privs` on the object the entry is
/// attached to (a table's `acl`, a sequence's `acl`, or the database's
/// `db_acl`).
#[derive(Clone, Debug)]
pub struct AclEntry {
    pub role: String,
    pub privs: u32,
    /// v1.96: bits of `privs` held WITH GRANT OPTION.
    pub grant_option: u32,
    /// v1.96: role that made this grant (dependent-revoke checks).
    /// Empty string = the object owner (implicit).
    pub grantor: String,
}

impl AclEntry {
    pub(crate) fn new(role: &str, privs: u32) -> Self {
        AclEntry {
            role: role.to_string(),
            privs,
            grant_option: 0,
            grantor: String::new(),
        }
    }
}

/// v0.11: a column-level GRANT entry (`GRANT SELECT (a, b) ON t TO r`).
/// `privs` applies only to the named `columns`. Owner and superusers
/// bypass ACLs entirely, so they never need entries here.
#[derive(Clone, Debug)]
pub struct ColAclEntry {
    pub role: String,
    pub privs: u32,
    pub columns: Vec<String>,
    /// v1.96: bits of `privs` held WITH GRANT OPTION.
    pub grant_option: u32,
    /// v1.96: role that made this grant; empty = owner.
    pub grantor: String,
}

/// v1.96: one ALTER DEFAULT PRIVILEGES rule: objects of `kind`
/// ('r' table / 'S' sequence) created by `creator` get `privs` for
/// `grantee` merged into their ACL at CREATE time.
#[derive(Clone, Debug)]
pub struct DefaultAcl {
    pub creator: String,
    pub kind: char,
    pub grantee: String,
    pub privs: u32,
    /// v1.96: IN SCHEMA target ("" = global rule, PG defaclnamespace 0).
    pub schema: String,
}

/// A database role (v0.11). Versioned like tables so CREATE / DROP /
/// ALTER ROLE are transactional under MVCC.
///
/// Passwords are never stored: `password` holds the SCRAM-SHA-256
/// verifier (salt, iteration count, StoredKey, ServerKey). `None` means
/// the role has no password and can only connect via trust auth.
#[derive(Clone, Debug)]
pub struct Role {
    pub name: String,
    pub password: Option<crate::crypto::ScramVerifier>,
    pub can_login: bool,
    pub superuser: bool,
    /// v1.95: BYPASSRLS (PG19 `rolbypassrls`): the role bypasses every
    /// row-level-security policy. Superusers bypass regardless (PG19
    /// `has_bypassrls_privilege`).
    pub bypassrls: bool,
    /// v1.96: INHERIT attribute (PG19 `rolinherit`, default true): when
    /// false, membership privileges are not inherited automatically.
    pub inherit: bool,
    /// v1.96: CREATEROLE / CREATEDB attributes (for pg_roles fidelity).
    pub createrole: bool,
    pub createdb: bool,
    /// v1.96 (finishing pass): REPLICATION attribute (PG19
    /// `rolreplication`). Parsed and stored for the PG19 role
    /// permission rules and pg_roles fidelity.
    pub replication: bool,
    /// -1 = unlimited, like PostgreSQL.
    pub connlimit: i32,
    /// Group roles this role is a member of (`GRANT group TO member`).
    /// Membership confers the group's GRANTed privileges (transitively).
    pub memberships: Vec<RoleMembership>,
    /// Password expiry from VALID UNTIL, as the raw timestamp literal.
    /// None = never expires. Enforced at SCRAM authentication.
    pub valid_until: Option<String>,
    /// Xid of the CREATE ROLE transaction (0 = bootstrap role, always
    /// visible: `xid_committed(0)` is true).
    pub created_xmin: u64,
    /// Xid of the DROP ROLE transaction; 0 = not dropped.
    pub dropped_xmax: u64,
}

/// One `GRANT group_role TO member` edge: `member` inherits the
/// privileges granted to `group_role`.
#[derive(Clone, Debug, PartialEq)]
pub struct RoleMembership {
    /// The group role.
    pub role: String,
    /// The role that ran the GRANT (for pg_auth_members.grantor).
    pub grantor: String,
    /// v1.96: WITH ADMIN OPTION (pg_auth_members.admin_option).
    pub admin: bool,
    /// v1.96: WITH INHERIT (pg_auth_members.inherit_option); None in
    /// PG means "use the member's rolinherit" — we store the resolved
    /// value at grant time except that a plain GRANT stores `true`
    /// here and role_closure additionally ANDs the member's rolinherit.
    pub inherit: bool,
    /// v1.96: WITH SET (pg_auth_members.set_option): may SET ROLE.
    pub set: bool,
}

/// v1.96: PG19 predefined roles (pg_authid.dat), seeded in every new
/// database as non-login roles. `pg_monitor` is a default member of
/// the three roles marked in PG's catalog.
pub const PREDEFINED_ROLES: &[&str] = &[
    "pg_database_owner",
    "pg_read_all_data",
    "pg_write_all_data",
    "pg_monitor",
    "pg_read_all_settings",
    "pg_read_all_stats",
    "pg_stat_scan_tables",
    "pg_read_server_files",
    "pg_write_server_files",
    "pg_execute_server_program",
    "pg_signal_backend",
    "pg_checkpoint",
    "pg_maintain",
    "pg_use_reserved_connections",
    "pg_create_subscription",
    "pg_signal_autovacuum_worker",
];

pub fn is_predefined_role(name: &str) -> bool {
    PREDEFINED_ROLES.contains(&name)
}

impl Role {
    /// The bootstrap superuser. Always present (created by
    /// `Database::new`, re-serialized by checkpoints).
    pub fn bootstrap_postgres() -> Self {
        Role {
            name: "postgres".to_string(),
            password: None,
            can_login: true,
            superuser: true,
            // PG19: the bootstrap superuser's rolbypassrls is true.
            bypassrls: true,
            inherit: true,
            createrole: true,
            createdb: true,
            replication: true,
            connlimit: -1,
            memberships: Vec::new(),
            valid_until: None,
            created_xmin: 0,
            dropped_xmax: 0,
        }
    }
}

/// Validate a VALID UNTIL literal at DDL time. Accepts any timestamp the
/// datetime parser handles, plus 'infinity' (never expires, like
/// PostgreSQL).
pub fn check_valid_until(vu: &str) -> Result<(), String> {
    if vu.eq_ignore_ascii_case("infinity") {
        return Ok(());
    }
    crate::datetime::parse_timestamp(vu).map(|_| ())
}

pub fn normalize_valid_until(vu: &str) -> Option<String> {
    if vu.eq_ignore_ascii_case("infinity") {
        None
    } else {
        Some(vu.to_string())
    }
}

/// Whether the role's password has expired (VALID UNTIL passed).
/// Unparseable literals (impossible after DDL validation) are treated
/// as not expired.
pub fn password_expired(valid_until: &Option<String>) -> bool {
    match valid_until {
        None => false,
        Some(vu) => match crate::datetime::parse_timestamp(vu) {
            Ok(t) => crate::datetime::now_micros() >= t,
            Err(_) => false,
        },
    }
}

/// Transitive closure of `role` plus every group role it is (transitively)
/// a member of. Used for privilege inheritance: a GRANT to any role in
/// the closure counts. Owner and superuser status are NOT inherited
/// (PostgreSQL requires SET ROLE for those, which rustgres does not
/// implement yet).
pub fn role_closure(db: &Database, role: &str, snap: &Snapshot, own: u64) -> Vec<String> {
    // v1.96: privilege inheritance follows a membership edge only when
    // the EDGE has inherit_option (pg_auth_members.inherit_option).
    // The member role's rolinherit attribute is NOT consulted here:
    // in PG19 rolinherit is only the default applied when a new
    // membership grant omits the INHERIT option — ALTER ROLE
    // NOINHERIT does not retroactively disable existing edges
    // (privileges.sql: DELETE FROM atest3 still works right after
    // ALTER ROLE regress_priv_user1 NOINHERIT). The direct role
    // itself is always in the closure.
    let mut out = vec![role.to_string()];
    let mut i = 0;
    while i < out.len() {
        let name = out[i].clone();
        i += 1;
        if let Some(r) = db.find_role(&name, snap, own) {
            for m in &r.memberships {
                if !m.inherit {
                    continue;
                }
                if !out.iter().any(|n| n == &m.role) {
                    out.push(m.role.clone());
                }
            }
        }
    }
    out
}

/// v1.96: SET ROLE reachability (auth.c IsMemberOfRoleWithOption
/// with ROLEOPTION_SET): `target` is reachable from `role` by
/// following membership edges whose set_option is true.
pub fn member_can_set_role(
    db: &Database,
    role: &str,
    target: &str,
    snap: &Snapshot,
    own: u64,
) -> bool {
    let mut stack = vec![role.to_string()];
    let mut seen: Vec<String> = Vec::new();
    while let Some(cur) = stack.pop() {
        if cur == target {
            return true;
        }
        if seen.contains(&cur) {
            continue;
        }
        seen.push(cur.clone());
        if let Some(r) = db.find_role(&cur, snap, own) {
            for m in &r.memberships {
                if m.set {
                    stack.push(m.role.clone());
                }
            }
        }
    }
    false
}

/// v1.96: full membership closure ignoring inherit options (pg_has_role
/// MEMBER semantics: direct or transitive membership regardless of
/// inherit/set options).
pub fn membership_closure(db: &Database, role: &str, snap: &Snapshot, own: u64) -> Vec<String> {
    let mut out = vec![role.to_string()];
    let mut i = 0;
    while i < out.len() {
        let name = out[i].clone();
        i += 1;
        if let Some(r) = db.find_role(&name, snap, own) {
            for m in &r.memberships {
                if !out.iter().any(|n| n == &m.role) {
                    out.push(m.role.clone());
                }
            }
        }
    }
    out
}

/// Effective privilege bits `role` holds on table `t`: superusers and
/// the table owner implicitly hold everything; everyone else gets the
/// union of their GRANT entries, including entries granted to group
/// roles they are a member of.
pub fn table_privs(db: &Database, role: &str, t: &Table, snap: &Snapshot, own: u64) -> u32 {
    table_privs_in(db, role, t, &role_closure(db, role, snap, own), snap, own)
}

/// [`table_privs`] with a precomputed [`role_closure`]: the hot privilege
/// loops call this so the closure is built once per statement, not once
/// per column (callgrind showed the closure dominating SELECT checks).
pub fn table_privs_in(
    db: &Database,
    role: &str,
    t: &Table,
    closure: &[String],
    snap: &Snapshot,
    own: u64,
) -> u32 {
    if is_superuser_snap(db, role, snap, own) {
        return PRIV_ALL_TABLE;
    }
    if t.owner == role {
        // v1.99: the owner's own ACL item is authoritative once
        // materialized — the same rule sequence_privs has applied
        // since v1.96. GRANT/REVOKE (roles.rs) and CREATE-time
        // default-privilege application materialize the item from
        // acldefault (all table privileges), so a present item IS
        // the owner's full effective set: REVOKE INSERT ON t FROM
        // <owner>, or an ALTER DEFAULT PRIVILEGES rule revoking it,
        // must actually deny the owner. Absent item = acldefault.
        // (PG19 aclchk.c: owners hold privileges only through their
        // ACL item; there is no owner bypass. This was exposed when
        // v1.99 taught CTAS to materialize default-privilege ACLs —
        // select_into's owner-INSERT after a default-privileges
        // REVOKE had been passing only because the CTAS itself
        // failed first in the baseline trajectory.)
        let owner_item = t
            .acl
            .iter()
            .find(|e| e.role == t.owner && (e.grantor.is_empty() || e.grantor == t.owner));
        return match owner_item {
            Some(e) => e.privs,
            None => PRIV_ALL_TABLE,
        };
    }
    let mut privs = 0u32;
    // v1.96: a role that inherits the OWNING role holds the owner's
    // own ACL item (materialized at first GRANT/REVOKE; absent =
    // all privileges). pg_database_owner as owner resolves through
    // the database's owning role.
    {
        let eff_owner: &str = if t.owner == "pg_database_owner" {
            db.db_owner.as_str()
        } else {
            t.owner.as_str()
        };
        if closure.iter().any(|n| n == eff_owner) {
            let owner_item = t
                .acl
                .iter()
                .find(|e| e.role == t.owner && (e.grantor.is_empty() || e.grantor == t.owner));
            privs |= match owner_item {
                Some(e) => e.privs,
                None => PRIV_ALL_TABLE,
            };
        }
    }
    // v1.96: predefined data roles (PG19 aclchk.c IsCatalogNamespace
    // analogues): pg_read_all_data gets SELECT on every table,
    // pg_write_all_data gets INSERT/UPDATE/DELETE.
    if closure.iter().any(|n| n == "pg_read_all_data") {
        privs |= PRIV_SELECT;
    }
    if closure.iter().any(|n| n == "pg_write_all_data") {
        privs |= PRIV_INSERT | PRIV_UPDATE | PRIV_DELETE;
    }
    // v1.96: pg_maintain members hold MAINTAIN on every table
    // (aclchk.c ACL_MAINTAIN special case).
    if closure.iter().any(|n| n == "pg_maintain") {
        privs |= 512;
    }
    for e in &t.acl {
        // v1.95: grants TO PUBLIC (ACL_ID_PUBLIC) apply to every role.
        if e.role == "public" || closure.iter().any(|n| n == &e.role) {
            privs |= e.privs;
        }
    }
    privs
}

/// Effective privilege bits `role` holds on `column` of table `t`:
/// the table-level bits plus any column-level grant covering that
/// column (inherited through role memberships). Owners and superusers
/// get everything via [`table_privs`].
/// Effective privilege bits `role` holds on `column` of table `t`:
/// the table-level bits plus any column-level grant covering that
/// column (inherited through role memberships). Owners and superusers
/// get everything via [`table_privs_in`]. Takes a precomputed
/// [`role_closure`] so hot loops build it once per statement.
pub fn column_privs_in(
    db: &Database,
    role: &str,
    t: &Table,
    column: &str,
    closure: &[String],
    snap: &Snapshot,
    own: u64,
) -> u32 {
    let mut privs = table_privs_in(db, role, t, closure, snap, own);
    if privs == PRIV_ALL_TABLE {
        return privs;
    }
    for e in &t.col_acl {
        if (e.role == "public" || closure.iter().any(|n| n == &e.role))
            && e.columns.iter().any(|c| c == column)
        {
            privs |= e.privs;
        }
    }
    privs
}

/// Whether `role` holds any column-level grant containing `bit` on
/// table `t` (used as a coarse gate before the precise per-column
/// check).
pub fn has_col_priv(
    db: &Database,
    role: &str,
    t: &Table,
    bit: u32,
    snap: &Snapshot,
    own: u64,
) -> bool {
    if table_privs(db, role, t, snap, own) & bit == bit {
        return true;
    }
    let closure = role_closure(db, role, snap, own);
    t.col_acl
        .iter()
        .any(|e| closure.iter().any(|n| n == &e.role) && e.privs & bit == bit)
}

/// Effective USAGE bits `role` holds on sequence `s`.
pub fn sequence_privs(db: &Database, role: &str, s: &Sequence, snap: &Snapshot, own: u64) -> u32 {
    if is_superuser_snap(db, role, snap, own) {
        return PRIV_USAGE | PRIV_SELECT | PRIV_UPDATE;
    }
    if s.owner == role {
        // v1.96 finishing pass: the owner's own ACL item is
        // authoritative once materialized (acldefault gives
        // USAGE|SELECT|UPDATE before any GRANT/REVOKE touches it;
        // REVOKE ALL ... FROM owner must actually deny setval).
        let mut found = false;
        let mut p = 0u32;
        for e in &s.acl {
            if e.role == role {
                found = true;
                p |= e.privs;
            }
        }
        if found {
            return p;
        }
        return PRIV_USAGE | PRIV_SELECT | PRIV_UPDATE;
    }
    let closure = role_closure(db, role, snap, own);
    let mut privs = 0u32;
    if closure.iter().any(|n| n == "pg_read_all_data") {
        privs |= PRIV_SELECT;
    }
    if closure.iter().any(|n| n == "pg_write_all_data") {
        privs |= PRIV_UPDATE;
    }
    for e in &s.acl {
        if e.role == "public" || closure.iter().any(|n| n == &e.role) {
            privs |= e.privs;
        }
    }
    privs
}

/// Whether `role` may open a session at all (database CONNECT).
/// Default: everyone may connect (matches a fresh PostgreSQL
/// install where PUBLIC has CONNECT); REVOKE CONNECT takes it away.
pub fn db_connect_allowed(db: &Database, role: &str, snap: &Snapshot, own: u64) -> bool {
    if is_superuser_snap(db, role, snap, own) {
        return true;
    }
    // No explicit ACL = default allow (PostgreSQL's PUBLIC grant).
    let closure = role_closure(db, role, snap, own);
    let mut denied = false;
    let mut allowed = false;
    for e in &db.db_acl {
        if closure.iter().any(|n| n == &e.role) {
            if e.privs & PRIV_CONNECT != 0 {
                allowed = true;
            } else {
                // An entry without CONNECT for this role counts as an
                // explicit revoke.
                denied = true;
            }
        }
    }
    if denied && !allowed {
        return false;
    }
    true
}

/// v1.95: whether `role` bypasses row-level security under
/// (`snap`, `own`) — PG19 `has_bypassrls_privilege`: superusers always
/// qualify, plus roles created/altered with BYPASSRLS.
pub fn role_bypassrls_snap(db: &Database, role: &str, snap: &Snapshot, own: u64) -> bool {
    db.find_role(role, snap, own)
        .map(|r| r.superuser || r.bypassrls)
        .unwrap_or(false)
}

/// Whether `role` is a superuser under (`snap`, `own`). Unknown roles
/// are not superusers.
pub fn is_superuser_snap(db: &Database, role: &str, snap: &Snapshot, own: u64) -> bool {
    db.find_role(role, snap, own)
        .map(|r| r.superuser)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Write log: per-transaction undo + commit-time WAL records
// ---------------------------------------------------------------------------

/// One uncommitted change, enough to undo it (abort / ROLLBACK TO /
/// failed statement) and, at commit, to derive the WAL records.
#[derive(Clone, Debug)]
pub enum WriteOp {
    InsertRow {
        table: String,
        row_id: u64,
    },
    DeleteRow {
        table: String,
        row_id: u64,
        prev_xmax: u64,
    },
    // --- v0.13: an UPDATE is a first-class op (delete old version +
    // insert new version), not an adjacent DeleteRow/InsertRow pair.
    // Exec-time pairing is exact — unlike pairing at commit/decode time,
    // it cannot mislabel `DELETE; INSERT` in one transaction as UPDATE —
    // and it carries the old values the logical decoder needs.
    UpdateRow {
        table: String,
        old_id: u64,
        new_id: u64,
        prev_xmax: u64,
        old_values: Row,
    },
    CreateTable {
        name: String,
    },
    DropTable {
        name: String,
        prev_xmax: u64,
    },
    // --- v0.22: temp-table DDL. Temp tables live in
    // `Database::temp_tables[session]` (not the versioned catalog), so
    // their undo ops carry the whole previous `Table` (or None) and the
    // owning session id. They are never WAL-logged.
    CreateTempTable {
        session: u64,
        name: String,
    },
    DropTempTable {
        session: u64,
        name: String,
        prev: Option<Table>,
    },
    // --- v0.77: ALTER TABLE on a temp table. Like the v0.22 temp DDL
    // ops above, temp tables are single-version and session-local, so
    // the op carries the whole previous `Table` (schema and rows) and
    // the owning session id; undo swaps it back in place. `renamed_to`
    // is Some when the alter renamed the table: the altered version
    // lives under the new name and `prev` is restored under `name`.
    // Never WAL-logged (temp tables are session-local).
    AlterTempTable {
        session: u64,
        name: String,
        prev: Table,
        renamed_to: Option<String>,
    },
    // --- v0.22: CREATE/DROP TYPE. Types live in `Database::types` (not
    // the versioned catalog); the op carries the previous entry (or
    // None) so undo restores it exactly. v0.82: type DDL is WAL-logged
    // (`WalRecord::CreateType` / `DropType`) and checkpointed.
    CreateType {
        name: String,
        prev: Option<ShellType>,
    },
    DropType {
        name: String,
        prev: Option<ShellType>,
    },
    // --- v0.86: CREATE/DROP FUNCTION and CREATE/DROP OPERATOR.
    // Functions/operators live in `Database::functions` /
    // `Database::operators` (not the versioned catalog); the op
    // carries the previous entry so undo restores it exactly.
    // Committed DDL is WAL-logged and checkpointed.
    CreateFunction {
        name: String,
        /// v0.87: the specific overload that was added (for precise undo).
        added: FuncDef,
        prev: Option<FuncDef>,
    },
    DropFunction {
        name: String,
        prev: Option<FuncDef>,
    },
    CreateOperator {
        name: String,
        prev: Vec<OperDef>,
    },
    // --- v2.59: CREATE/DROP AGGREGATE. Aggregates live in
    // `Database::aggregates` keyed by registry key; the op carries the
    // previous entry under that key so undo restores it exactly.
    // Committed DDL is WAL-logged (RGSWAL42) and checkpointed.
    CreateAggregate {
        key: String,
        prev: Option<AggDef>,
    },
    DropAggregate {
        key: String,
        prev: Option<AggDef>,
    },
    DropOperator {
        name: String,
        prev: Vec<OperDef>,
    },
    // --- v2.23: CREATE/DROP/ALTER OPERATOR CLASS. Operator
    // classes live in `Database::opclasses` (not the versioned
    // catalog); the op carries the previous entry for the
    // (name, method) identity so undo restores it exactly.
    // Checkpointed (CHKPT 32) AND WAL-logged (record tag 35):
    // the registry is routing-critical, so a checkpoint-only
    // copy lost across a crash restart would silently degrade
    // custom-opclass hash routing to the default hash.
    OpClassSet {
        name: String,
        method: String,
        prev: Option<OpClassDef>,
    },
    // --- v2.48: operator-family registry mutation (CREATE/DROP
    // OPERATOR FAMILY, ALTER ... ADD/DROP, class-driven family
    // creation). Carries the previous entry for the (name, method)
    // identity so undo restores it exactly. Like `casts`, the
    // registry is not WAL-logged or checkpointed (documented gap,
    // same precedent) — families only gate DDL validation.
    OpFamilySet {
        name: String,
        method: String,
        prev: Option<OpFamilyDef>,
    },
    // --- v1.38: CREATE CAST. Casts live in `Database::casts` (not the
    // versioned catalog and not WAL-logged — see the field docs); the
    // op carries the previous entry so statement-undo / ROLLBACK
    // restores it exactly.
    CreateCast {
        src: String,
        dst: String,
        prev: Option<CastDef>,
    },
    // --- v2.02: publication DDL. Publications live in
    // `Database::publications` (not the versioned catalog and not
    // WAL-logged — see the field docs); the op carries the previous
    // entry so statement-undo / ROLLBACK restores it exactly. This
    // matters observably: object_address.sql creates a FOR ALL TABLES
    // publication inside a rolled-back transaction precisely so it
    // never becomes visible, and the replica-identity guard reads the
    // live catalog.
    CreatePublication {
        name: String,
        prev: Option<Publication>,
    },
    DropPublication {
        name: String,
        prev: Option<Publication>,
    },
    AlterPublication {
        name: String,
        prev: Option<Publication>,
    },
    // --- v0.8: index DDL. DropIndex carries the whole index so undo can
    // restore the definition and its entries exactly.
    CreateIndex {
        name: String,
    },
    DropIndex {
        name: String,
        index: Index,
    },
    /// v0.87: temp index DDL (session-local). Like temp tables, these are
    /// never WAL-logged and vanish with the session.
    CreateTempIndex {
        session: u64,
        name: String,
    },
    DropTempIndex {
        session: u64,
        name: String,
        index: Index,
    },
    // --- v0.9: ALTER TABLE carries the whole previous table (schema and
    // rows) so undo restores it exactly. `renamed_to` is Some when the
    // alter renamed the table: the altered version lives under the new
    // name and the previous one is restored under `name`.
    AlterTable {
        name: String,
        prev: Table,
        renamed_to: Option<String>,
        /// True when ADD/DROP COLUMN rewrote the rows (new ids, logged as
        /// InsertRow ops); false for pure-metadata alters.
        rewrite_rows: bool,
    },
    CreateView {
        name: String,
    },
    // --- v2.19: CREATE/DROP/ALTER RULE on one relation. The op
    // carries the relation's whole previous rule list (or None when
    // the relation had no rules entry) so undo restores it exactly.
    RulesSet {
        rel: String,
        prev: Option<Vec<crate::sql::RuleDef>>,
    },
    DropView {
        name: String,
        view: ViewDef,
    },
    CreateSequence {
        name: String,
    },
    DropSequence {
        name: String,
        seq: Sequence,
    },
    AlterSequence {
        name: String,
        prev: Sequence,
    },
    /// A non-transactional sequence advance (Postgres semantics): abort
    /// never rolls it back; the op is only a commit-time WAL marker.
    SeqAdvance {
        name: String,
    },
    // --- v0.11: role DDL. DropRole / AlterRole carry the previous role
    // version so undo restores it exactly.
    CreateRole {
        name: String,
    },
    DropRole {
        name: String,
        prev: Role,
    },
    AlterRole {
        name: String,
        prev: Role,
    },
    /// v0.11: database-level GRANT/REVOKE CONNECT. Carries the previous
    /// ACL for undo; the record logs the new full ACL.
    DbAcl {
        prev: Vec<AclEntry>,
    },
    /// v1.96: ALTER DEFAULT PRIVILEGES. Undo carries the previous rules.
    DefaultAcls {
        prev: Vec<DefaultAcl>,
    },
    /// v1.96: GRANT/REVOKE ON FUNCTION / ON TYPE (fn_acls/type_acls
    /// maps replaced wholesale; checkpointed, not WAL-logged).
    FnTypeAcls {
        prev_fn: std::collections::HashMap<String, Vec<AclEntry>>,
        prev_type: std::collections::HashMap<String, Vec<AclEntry>>,
        prev_lang: std::collections::HashMap<String, Vec<AclEntry>>,
        prev_fn_owners: std::collections::HashMap<String, String>,
        prev_type_owners: std::collections::HashMap<String, String>,
    },
    /// v1.96 finishing pass: obj_schema map replaced wholesale.
    ObjSchemaSet {
        prev: std::collections::HashMap<String, String>,
    },
    /// v1.96: CREATE/DROP SCHEMA (schema name list replaced wholesale).
    SchemaSet {
        prev: Vec<String>,
        /// v1.96: previous schema-owner map.
        prev_owners: std::collections::HashMap<String, String>,
        /// v1.96: previous schema-ACL map.
        prev_acls: std::collections::HashMap<String, Vec<AclEntry>>,
    },
    /// v1.96: ALTER DATABASE ... OWNER TO (previous owning role).
    DbOwner {
        prev: String,
    },
    /// v1.96: large object create/write/unlink (maps replaced
    /// wholesale; LOs are small in the parity workloads).
    LargeObjects {
        prev: std::collections::HashMap<i64, Vec<u8>>,
        prev_owners: std::collections::HashMap<i64, String>,
        /// v1.96: previous LO ACL map.
        prev_acls: std::collections::HashMap<i64, Vec<AclEntry>>,
    },
    /// v1.96: GRANT/REVOKE on a view + REFRESH MATERIALIZED VIEW
    /// populated flag (the live ViewDef's acl/populated replaced).
    ViewState {
        name: String,
        prev_acl: Vec<AclEntry>,
        prev_populated: bool,
        /// v1.96: previous owner (empty = leave owner unchanged).
        prev_owner: String,
        /// v2.18: previous column ACL / column defaults (undo for
        /// GRANT (cols) ON view and ALTER VIEW SET DEFAULT).
        prev_col_acl: Vec<ColAclEntry>,
        prev_col_defaults: Vec<Option<crate::sql::DefaultExpr>>,
    },
    /// v2.14: a view's trigger list changed in place (CREATE / DROP /
    /// ALTER TRIGGER on a view). Undo restores the previous list;
    /// the commit conversion emits WalRecord::AlterViewTriggers.
    ViewTriggers {
        name: String,
        prev_triggers: Vec<crate::sql::TriggerDef>,
    },
    // --- v1.05: the lazy toast-table safety net links the new toast
    // table OID onto the main table (`pg_class.reltoastrelid`). The
    // link is a catalog mutation: it is staged as a write op so
    // ROLLBACK restores the previous link and the WAL replays it
    // (`WalRecord::SetToastRelid`, RGSWAL19). `prev` is the link the
    // table had before (0 when the table had no toast table).
    SetToastRelid {
        table: String,
        toast_relid: u32,
        prev: u32,
    },
}

/// Undo a single write op. Each undo is conditional on the version still
/// being ours: a concurrent transaction may have overwritten xmax after
/// us (last-writer-wins, no row locking in v0.5), in which case their
/// op owns the version now and ours must not clobber it.
///
/// v1.05: drop `toast_info` entries for value ids that no row version
/// of `table` references anymore. Called when rolling back an INSERT or
/// UPDATE: the aborted row version (and its chunks) are physically
/// removed, and without this the freshly minted value ids would linger
/// in `toast_info` as unreachable orphans (commit-time vacuum only sees
/// dead versions, never aborted ones). A vid referenced by ANY remaining
/// version — live, dead, or still-xmax'd — is kept; vacuum reaps the
/// dead ones' ids later.
fn prune_orphan_toast_info(eng: &mut Engine, table: &str, vids: &[u32]) {
    let mut uniq: Vec<u32> = vids.to_vec();
    uniq.sort_unstable();
    uniq.dedup();
    uniq.retain(|v| *v != 0);
    if uniq.is_empty() {
        return;
    }
    let Some(versions) = eng.db.tables.get(table) else {
        return;
    };
    // Toast tables never carry toast_info; only main tables do.
    if versions.iter().all(|t| t.toast_info.is_empty()) {
        return;
    }
    let referenced: std::collections::HashSet<u32> = versions
        .iter()
        .flat_map(|t| t.rows.iter())
        .flat_map(|v| v.toast.iter().copied())
        .collect();
    let orphans: Vec<u32> = uniq
        .into_iter()
        .filter(|v| !referenced.contains(v))
        .collect();
    if orphans.is_empty() {
        return;
    }
    if let Some(versions) = eng.db.tables.get_mut(table) {
        for t in versions.iter_mut() {
            for v in &orphans {
                t.toast_info.remove(v);
            }
        }
    }
}

pub fn undo_write_op(eng: &mut Engine, owns: &[u64], op: &WriteOp) {
    match op {
        WriteOp::InsertRow { table, row_id } => {
            // v0.22: the row may live in a session-local temp table
            // (`remove_own_version` searches both). Only permanent-table
            // rows have global index entries to clean up.
            // v1.05: capture the toast flags before removal so the
            // orphan-metadata prune below knows which value ids died
            // with this version.
            let doomed: Vec<u32> = eng
                .db
                .find_row_version(*row_id)
                .map(|v| v.toast.clone())
                .unwrap_or_default();
            if let Some((values, is_temp)) = eng.db.remove_own_version(*row_id, owns) {
                if !is_temp {
                    eng.db.index_remove_row(table, *row_id, &values);
                }
            }
            // v1.05: an aborted INSERT must not leave its fresh value
            // ids in toast_info as orphans.
            prune_orphan_toast_info(eng, table, &doomed);
        }
        WriteOp::DeleteRow {
            table: _,
            row_id,
            prev_xmax,
        } => {
            if let Some(v) = eng.db.find_row_version_mut(*row_id) {
                if owns.contains(&v.xmax) {
                    v.xmax = *prev_xmax;
                }
            }
        }
        // v0.13: undo an UPDATE = remove the new version (exactly the
        // InsertRow undo) and restore the old version's xmax (exactly
        // the DeleteRow undo). v0.22: both halves are temp-aware —
        // `remove_own_version` and `find_row_version_mut` search session
        // temp tables too, and temp rows have no index entries to clean.
        WriteOp::UpdateRow {
            table,
            old_id,
            new_id,
            prev_xmax,
            old_values: _,
        } => {
            // v1.05: capture the new version's toast flags before
            // removal for the orphan-metadata prune below.
            let doomed: Vec<u32> = eng
                .db
                .find_row_version(*new_id)
                .map(|v| v.toast.clone())
                .unwrap_or_default();
            if let Some((values, is_temp)) = eng.db.remove_own_version(*new_id, owns) {
                if !is_temp {
                    eng.db.index_remove_row(table, *new_id, &values);
                }
            }
            if let Some(v) = eng.db.find_row_version_mut(*old_id) {
                if owns.contains(&v.xmax) {
                    v.xmax = *prev_xmax;
                }
            }
            // v1.05: an aborted UPDATE must not leave its fresh value
            // ids in toast_info as orphans. (A reused old id is still
            // referenced by the restored old version, so it is kept.)
            prune_orphan_toast_info(eng, table, &doomed);
        }
        WriteOp::CreateTable { name } => {
            if let Some(versions) = eng.db.tables.get_mut(name) {
                if let Some(pos) = versions.iter().position(|t| owns.contains(&t.created_xmin)) {
                    versions.swap_remove(pos);
                }
                if versions.is_empty() {
                    eng.db.tables.remove(name);
                }
            }
        }
        WriteOp::DropTable { name, prev_xmax } => {
            if let Some(versions) = eng.db.tables.get_mut(name) {
                // v2.55: reset the LAST version dropped by us — the
                // one live at drop time. Earlier versions may also
                // carry our dropped_xmax (a partitioned parent's
                // child-unlink ALTERs during the same DROP); reviving
                // the first match resurrects a stale duplicate that
                // shadows later commits (see the AlterTable undo).
                if let Some(t) = versions
                    .iter_mut()
                    .rev()
                    .find(|t| owns.contains(&t.dropped_xmax))
                {
                    t.dropped_xmax = *prev_xmax;
                }
            }
        }
        // --- v0.22: temp-table undos. Temp tables are single-version and
        // session-local; undo simply removes a created temp table or
        // restores a dropped one.
        WriteOp::CreateTempTable { session, name } => {
            if let Some(tmps) = eng.db.temp_tables.get_mut(session) {
                tmps.remove(name);
                if tmps.is_empty() {
                    eng.db.temp_tables.remove(session);
                }
            }
        }
        WriteOp::DropTempTable {
            session,
            name,
            prev,
        } => {
            let tmps = eng.db.temp_tables.entry(*session).or_default();
            match prev {
                Some(t) => {
                    tmps.insert(name.clone(), t.clone());
                }
                None => {
                    tmps.remove(name);
                }
            }
            if tmps.is_empty() {
                eng.db.temp_tables.remove(session);
            }
        }
        // --- v0.77: undo an ALTER on a temp table. Temp tables are
        // single-version: remove the altered version (under the new
        // name when renamed) and restore the previous table whole.
        // Runs newest-first, so InsertRow undos for a row-rewriting
        // ALTER's fresh row ids already ran; temp rows have no global
        // index entries to rebuild (v0.22).
        WriteOp::AlterTempTable {
            session,
            name,
            prev,
            renamed_to,
        } => {
            let target = renamed_to.as_deref().unwrap_or(name);
            let tmps = eng.db.temp_tables.entry(*session).or_default();
            tmps.remove(target);
            tmps.insert(name.clone(), prev.clone());
            if tmps.is_empty() {
                eng.db.temp_tables.remove(session);
            }
        }
        // --- v0.22: type DDL undos. Restore the previous entry, or
        // remove the type when there was none.
        WriteOp::CreateType { name, prev } | WriteOp::DropType { name, prev } => match prev {
            Some(t) => {
                eng.db.types.insert(name.clone(), t.clone());
            }
            None => {
                eng.db.types.remove(name);
            }
        },
        // --- v0.86: function/operator DDL undos. Restore the previous
        // entry, or remove the name when there was none.
        // v0.87: function DDL undo is overload-aware. `prev` is the
        // specific overload that was replaced (CREATE OR REPLACE) or
        // dropped (DROP).
        WriteOp::CreateFunction { name, added, prev } => {
            let overloads = eng.db.functions.entry(name.clone()).or_default();
            // Remove the specific overload that was added, by signature.
            overloads.retain(|e| {
                !(e.arg_types.len() == added.arg_types.len()
                    && e.arg_types
                        .iter()
                        .zip(added.arg_types.iter())
                        .all(|(a, b)| a == b))
            });
            // Restore the replaced overload, if any.
            if let Some(f) = prev {
                overloads.push(f.clone());
            }
            if overloads.is_empty() {
                eng.db.functions.remove(name);
            }
        }
        WriteOp::DropFunction { name, prev } => match prev {
            Some(f) => {
                // Re-insert the dropped overload.
                eng.db
                    .functions
                    .entry(name.clone())
                    .or_default()
                    .push(f.clone());
            }
            None => {}
        },
        // --- v2.59: aggregate DDL undos.
        WriteOp::CreateAggregate { key, prev } | WriteOp::DropAggregate { key, prev } => match prev
        {
            Some(d) => {
                eng.db.aggregates.insert(key.clone(), d.clone());
            }
            None => {
                eng.db.aggregates.remove(key);
            }
        },
        WriteOp::CreateOperator { name, prev } | WriteOp::DropOperator { name, prev } => {
            if prev.is_empty() {
                eng.db.operators.remove(name);
            } else {
                eng.db.operators.insert(name.clone(), prev.clone());
            }
        }
        // --- v2.23: operator-class DDL undo. Restore the previous
        // (name, method) entry, or remove it when there was none.
        WriteOp::OpClassSet { name, method, prev } => {
            eng.db
                .opclasses
                .retain(|c| !(c.name == *name && c.method == *method));
            if let Some(def) = prev {
                eng.db.opclasses.push(def.clone());
            }
        }
        // --- v2.48: operator-family DDL undo (OpClassSet pattern).
        WriteOp::OpFamilySet { name, method, prev } => {
            eng.db
                .opfamilies
                .retain(|f| !(f.name == *name && f.method == *method));
            if let Some(def) = prev {
                eng.db.opfamilies.push(def.clone());
            }
        }
        // --- v1.38: cast DDL undo. Restore the previous entry, or
        // remove the key when there was none.
        WriteOp::CreateCast { src, dst, prev } => {
            let key = (src.clone(), dst.clone());
            match prev {
                Some(def) => {
                    eng.db.casts.insert(key, def.clone());
                }
                None => {
                    eng.db.casts.remove(&key);
                }
            }
        }
        // --- v2.02: publication DDL undo. Restore the previous entry,
        // or remove the publication when there was none.
        WriteOp::CreatePublication { name, prev }
        | WriteOp::DropPublication { name, prev }
        | WriteOp::AlterPublication { name, prev } => match prev {
            Some(p) => {
                eng.db.publications.insert(name.clone(), p.clone());
            }
            None => {
                eng.db.publications.remove(name);
            }
        },
        WriteOp::CreateIndex { name } => {
            // Undo a CREATE INDEX: drop the definition (and its entries)
            // iff it is still ours — a concurrent DROP INDEX of the same
            // name owns it now.
            let ours = eng
                .db
                .indexes
                .get(name)
                .map(|ix| owns.contains(&ix.def.created_xmin))
                .unwrap_or(false);
            if ours {
                eng.db.indexes.remove(name);
            }
        }
        WriteOp::DropIndex { name, index } => {
            // Undo a DROP INDEX: restore the definition and entries iff
            // the drop is still ours.
            let ours = eng
                .db
                .indexes
                .get(name)
                .map(|ix| owns.contains(&ix.def.dropped_xmax))
                .unwrap_or(false);
            if ours {
                eng.db.indexes.insert(name.clone(), index.clone());
            }
        }
        WriteOp::CreateTempIndex { session, name } => {
            // Undo a CREATE INDEX on a temp table: drop iff still ours.
            let ours = eng
                .db
                .temp_indexes
                .get(session)
                .and_then(|m| m.get(name))
                .map(|ix| owns.contains(&ix.def.created_xmin))
                .unwrap_or(false);
            if ours {
                if let Some(m) = eng.db.temp_indexes.get_mut(session) {
                    m.remove(name);
                }
            }
        }
        WriteOp::DropTempIndex {
            session,
            name,
            index,
        } => {
            // Undo a DROP INDEX on a temp table: restore iff still ours.
            let ours = eng
                .db
                .temp_indexes
                .get(session)
                .and_then(|m| m.get(name))
                .map(|ix| owns.contains(&ix.def.dropped_xmax))
                .unwrap_or(false);
            if ours {
                eng.db
                    .temp_indexes
                    .entry(*session)
                    .or_default()
                    .insert(name.clone(), index.clone());
            }
        }
        // --- v0.9 undos ---
        WriteOp::AlterTable {
            name,
            prev,
            renamed_to,
            rewrite_rows,
        } => {
            // Remove our altered version (under the new name if renamed),
            // then restore the previous table under its original name.
            // v2.55: restore AT the position the altered-away version
            // occupied, not at the end of the list. find_table takes
            // the FIRST visible version; when a later DropTable undo
            // has already resurrected the original in place (DROP of
            // a partitioned parent inside a txn first ALTERs it via
            // child unlinking), an appended restored copy duplicates
            // it, and every subsequent version commit lands AFTER
            // the stale copy and is shadowed by it — ALTERs and
            // ATTACHes on the parent silently lost their effect
            // (foreign_key.sql fk_partitioned_fk_4 detach).
            let target = renamed_to.as_deref().unwrap_or(name);
            let pos = eng.db.tables.get(target).and_then(|versions| {
                versions.iter().position(|t| {
                    t.created_xmin == prev.created_xmin && owns.contains(&t.dropped_xmax)
                })
            });
            if let Some(versions) = eng.db.tables.get_mut(target) {
                versions.retain(|t| !owns.contains(&t.created_xmin));
                if versions.is_empty() {
                    eng.db.tables.remove(target);
                }
            }
            let versions = eng.db.tables.entry(name.clone()).or_default();
            match pos {
                Some(p) if p <= versions.len() => {
                    versions.insert(p.min(versions.len()), prev.clone())
                }
                _ => versions.push(prev.clone()),
            }
            // v0.42: a row-rewriting ALTER (ADD/DROP COLUMN) mints fresh
            // row ids and migrates index entries at exec time, so rolling
            // back must restore the old id->key mapping or index scans
            // would miss the restored rows. Rebuild every live index on
            // the table from the restored version's rows. Undo runs in
            // reverse, so indexes created after the ALTER are already
            // gone and dropped ones already restored — the defs present
            // match the restored column positions.
            if *rewrite_rows {
                let rows: Vec<(Row, u64)> =
                    prev.rows.iter().map(|r| (r.values.clone(), r.id)).collect();
                for ix in eng.db.indexes.values_mut() {
                    let ours = ix.def.table == *name
                        || renamed_to.as_deref().is_some_and(|rt| ix.def.table == rt);
                    // v0.88: expression / partial indexes are catalog-only
                    // (never built); their trees are always empty.
                    if ours && ix.def.dropped_xmax == 0 && ix.def.planner_usable {
                        ix.tree.clear();
                        for (values, id) in &rows {
                            let key = ix.key_for(values);
                            ix.insert(key, *id);
                        }
                    }
                }
            }
        }
        WriteOp::CreateView { name } => {
            if let Some(versions) = eng.db.views.get_mut(name) {
                versions.retain(|v| !owns.contains(&v.created_xmin));
                if versions.is_empty() {
                    eng.db.views.remove(name);
                }
            }
        }
        WriteOp::DropView { name, view } => {
            let ours = eng
                .db
                .views
                .get(name)
                .map(|vs| {
                    vs.iter().any(|v| {
                        v.created_xmin == view.created_xmin && owns.contains(&v.dropped_xmax)
                    })
                })
                .unwrap_or(false);
            if ours {
                let mut restored = view.clone();
                restored.dropped_xmax = 0;
                if let Some(versions) = eng.db.views.get_mut(name) {
                    for v in versions.iter_mut() {
                        if v.created_xmin == view.created_xmin {
                            *v = restored;
                            break;
                        }
                    }
                }
            }
        }
        WriteOp::CreateSequence { name } => {
            if let Some(versions) = eng.db.sequences.get_mut(name) {
                versions.retain(|s| !owns.contains(&s.created_xmin));
                if versions.is_empty() {
                    eng.db.sequences.remove(name);
                }
            }
        }
        WriteOp::DropSequence { name, seq } => {
            let ours = eng
                .db
                .sequences
                .get(name)
                .map(|vs| {
                    vs.iter().any(|s| {
                        s.created_xmin == seq.created_xmin && owns.contains(&s.dropped_xmax)
                    })
                })
                .unwrap_or(false);
            if ours {
                let mut restored = seq.clone();
                restored.dropped_xmax = 0;
                if let Some(versions) = eng.db.sequences.get_mut(name) {
                    for s in versions.iter_mut() {
                        if s.created_xmin == seq.created_xmin {
                            *s = restored;
                            break;
                        }
                    }
                }
            }
        }
        WriteOp::AlterSequence { name, prev } => {
            if let Some(versions) = eng.db.sequences.get_mut(name) {
                // v1.96: remove our pushed version first (see
                // AlterRole undo), then restore prev — pushing it
                // back when it was itself this txn's version.
                versions.retain(|s| !owns.contains(&s.created_xmin));
                let mut restored = false;
                for s in versions.iter_mut() {
                    if s.created_xmin == prev.created_xmin {
                        *s = prev.clone();
                        restored = true;
                        break;
                    }
                }
                if !restored {
                    versions.push(prev.clone());
                }
            }
        }
        WriteOp::SeqAdvance { name, .. } => {
            // Postgres semantics: nextval/setval advances are NOT rolled
            // back on abort. The op is only a commit-time WAL marker, so
            // undo is a deliberate no-op. (If the sequence itself was
            // created by this transaction, the CreateSequence undo drops
            // it, taking the advance with it.)
            let _ = name;
        }
        // --- v0.11: role DDL undo. Conditional on the version still
        // being ours, like the table/version cases above.
        WriteOp::CreateRole { name } => {
            if let Some(versions) = eng.db.roles.get_mut(name) {
                versions.retain(|r| !owns.contains(&r.created_xmin));
                if versions.is_empty() {
                    eng.db.roles.remove(name);
                }
            }
        }
        WriteOp::DropRole { name, prev } => {
            let ours = eng
                .db
                .roles
                .get(name)
                .map(|vs| {
                    vs.iter().any(|r| {
                        r.created_xmin == prev.created_xmin && owns.contains(&r.dropped_xmax)
                    })
                })
                .unwrap_or(false);
            if ours {
                let mut restored = prev.clone();
                restored.dropped_xmax = 0;
                if let Some(versions) = eng.db.roles.get_mut(name) {
                    for r in versions.iter_mut() {
                        if r.created_xmin == prev.created_xmin {
                            *r = restored;
                            break;
                        }
                    }
                }
            }
        }
        WriteOp::AlterRole { name, prev } => {
            if let Some(versions) = eng.db.roles.get_mut(name) {
                // v1.96: drop the version this transaction pushed
                // first (like AlterTable) — otherwise it stays
                // "visible" to later snapshots, whose active set no
                // longer contains the aborted xid, and rollback of
                // a role swap (e.g. REVOKE ... in a txn) leaks.
                versions.retain(|r| !owns.contains(&r.created_xmin));
                // v1.96: prev may itself be an uncommitted version
                // of THIS transaction (role altered twice in one
                // txn, savepoint rollback): retain just removed it,
                // so push it back when no survivor carries its xmin
                // (the AlterTable undo shape) — otherwise the role
                // vanishes entirely ("role does not exist").
                let mut restored = false;
                for r in versions.iter_mut() {
                    if r.created_xmin == prev.created_xmin {
                        *r = prev.clone();
                        restored = true;
                        break;
                    }
                }
                if !restored {
                    versions.push(prev.clone());
                }
            }
        }
        WriteOp::DbAcl { prev } => {
            eng.db.db_acl = prev.clone();
        }
        WriteOp::DefaultAcls { prev } => {
            eng.db.default_acls = prev.clone();
        }
        WriteOp::FnTypeAcls {
            prev_fn,
            prev_type,
            prev_lang,
            prev_fn_owners,
            prev_type_owners,
        } => {
            eng.db.fn_acls = prev_fn.clone();
            eng.db.type_acls = prev_type.clone();
            eng.db.lang_acls = prev_lang.clone();
            eng.db.fn_owners = prev_fn_owners.clone();
            eng.db.type_owners = prev_type_owners.clone();
        }
        WriteOp::SchemaSet {
            prev,
            prev_owners,
            prev_acls,
        } => {
            eng.db.schemas = prev.clone();
            eng.db.schema_owners = prev_owners.clone();
            eng.db.schema_acls = prev_acls.clone();
        }
        WriteOp::ObjSchemaSet { prev } => {
            eng.db.obj_schema = prev.clone();
        }
        WriteOp::DbOwner { prev } => {
            eng.db.db_owner = prev.clone();
        }
        WriteOp::LargeObjects {
            prev,
            prev_owners,
            prev_acls,
        } => {
            eng.db.large_objects = prev.clone();
            eng.db.lo_owners = prev_owners.clone();
            eng.db.lo_acls = prev_acls.clone();
        }
        WriteOp::ViewState {
            name,
            prev_acl,
            prev_populated,
            prev_owner,
            prev_col_acl,
            prev_col_defaults,
        } => {
            if let Some(vs) = eng.db.views.get_mut(name) {
                for v in vs.iter_mut() {
                    v.acl = prev_acl.clone();
                    v.populated = *prev_populated;
                    v.col_acl = prev_col_acl.clone();
                    v.col_defaults = prev_col_defaults.clone();
                    if !prev_owner.is_empty() {
                        v.owner = prev_owner.clone();
                    }
                }
            }
        }
        WriteOp::RulesSet { rel, prev } => match prev {
            Some(prev) => {
                eng.db.rules.insert(rel.clone(), prev.clone());
            }
            None => {
                eng.db.rules.remove(rel);
            }
        },
        WriteOp::ViewTriggers {
            name,
            prev_triggers,
        } => {
            if let Some(vs) = eng.db.views.get_mut(name) {
                for v in vs.iter_mut() {
                    v.triggers = prev_triggers.clone();
                }
            }
        }
        // --- v1.05: undo the lazy reltoastrelid link, but only if the
        // version still carries the value we set (conditional like the
        // other undos; only the lazy path writes this field, so in
        // practice the guard always holds).
        WriteOp::SetToastRelid {
            table,
            toast_relid,
            prev,
        } => {
            if let Some(versions) = eng.db.tables.get_mut(table) {
                for t in versions.iter_mut() {
                    if t.toast_relid == *toast_relid {
                        t.toast_relid = *prev;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v0.94: `Numeric::to_f64` is correctly rounded (PG19 numeric_float8
    /// does numeric_out -> float8in/strtod). The old
    /// `unscaled as f64 * 10f64.powi(-scale)` double-rounded, so
    /// 1.000000000000000000001 became 0.9999999999999999 instead of 1.0.
    #[test]
    fn numeric_to_f64_correctly_rounded() {
        let n = Numeric::parse("1.000000000000000000001").unwrap();
        assert_eq!(n.to_f64(), 1.0);
        let n = Numeric::parse("0.1").unwrap();
        assert_eq!(n.to_f64(), 0.1);
        let n = Numeric::parse("123456789012345678901234567890").unwrap();
        assert_eq!(n.to_f64(), 1.2345678901234568e29);
        assert_eq!(Numeric::parse("NaN").unwrap().to_f64().is_nan(), true);
        assert_eq!(Numeric::parse("Infinity").unwrap().to_f64(), f64::INFINITY);
        assert_eq!(
            Numeric::parse("-Infinity").unwrap().to_f64(),
            f64::NEG_INFINITY
        );
        assert_eq!(Numeric::parse("0").unwrap().to_f64(), 0.0);
        assert_eq!(Numeric::parse("-0.0").unwrap().to_f64(), 0.0);
    }

    /// v0.57: `namein` truncates at 63 bytes (NAMEDATALEN-1) without
    /// error, staying on a UTF-8 char boundary.
    #[test]
    fn truncate_name_at_63_bytes() {
        assert_eq!(truncate_name("abc"), "abc");
        assert_eq!(truncate_name(""), "");
        let s63: String = "x".repeat(63);
        assert_eq!(truncate_name(&s63), s63);
        let s64: String = "y".repeat(64);
        assert_eq!(truncate_name(&s64).len(), 63);
        // Multibyte: 32 two-byte chars = 64 bytes -> cut to 31 chars (62
        // bytes), not a split UTF-8 sequence.
        let mb: String = "é".repeat(32);
        let t = truncate_name(&mb);
        assert_eq!(t.chars().count(), 31);
        assert_eq!(t.len(), 62);
        // 63 ASCII + one multibyte char = 65 bytes -> keep the 63 ASCII.
        let mixed = format!("{}é", "z".repeat(63));
        assert_eq!(truncate_name(&mixed), "z".repeat(63));
        // 62 ASCII + multibyte char: the char starts at byte 62, adding
        // it would exceed 63, so it is dropped.
        let mixed2 = format!("{}é", "z".repeat(62));
        assert_eq!(truncate_name(&mixed2), "z".repeat(62));
    }

    /// A clone of a `Value::Text` must share the text bytes. It must not
    /// copy them. See issue #8.
    #[test]
    fn text_clone_shares_one_buffer() {
        let a = Value::text("a text long enough to need the heap");
        let b = a.clone();
        let (Value::Text(x), Value::Text(y)) = (&a, &b) else {
            panic!("both values are Text");
        };
        assert_eq!(
            x.as_ptr(),
            y.as_ptr(),
            "Value::Text clone must share the buffer, not copy it"
        );
        assert_eq!(&**x, "a text long enough to need the heap");
    }

    /// A shared buffer must not change equality or order. Two equal
    /// texts must compare equal. Two different texts must not.
    #[test]
    fn text_equality_and_order_ignore_sharing() {
        use crate::index::IndexKey;
        let a = Value::text("abc");
        let b = Value::text("abc");
        let c = a.clone();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_ne!(a, Value::text("abd"));
        // Order comes from IndexKey; `Value` has no `Ord`.
        let key = |v: &Value| IndexKey(vec![v.clone()]);
        assert!(key(&a) < key(&Value::text("abd")));
        assert!(key(&Value::text("ab")) < key(&a));
        assert_eq!(key(&a).cmp(&key(&c)), std::cmp::Ordering::Equal);
    }

    fn engine_with_table() -> Engine {
        let mut eng = Engine::new();
        eng.db.tables.insert(
            "t".to_string(),
            vec![{
                let mut t = Table::new(vec![("a".to_string(), ColType::Int)], 1);
                t.push_version(RowVersion {
                    id: 1,
                    values: Row::new(vec![Value::Int(1)]),
                    xmin: 1,
                    xmax: 0,
                    toast: Vec::new(),
                });
                t
            }],
        );
        eng.txns.next_xid = 10;
        eng.txns.next_row_id = 2;
        eng
    }

    fn snap(active: &[u64], next_xid: u64) -> Snapshot {
        let mut active = active.to_vec();
        active.sort_unstable();
        Snapshot { active, next_xid }
    }

    #[test]
    fn committed_version_visible_to_later_snapshot() {
        let eng = engine_with_table();
        let v = &eng.db.tables["t"][0].rows[0];
        // xid 1 committed (below next_xid=10, not active).
        assert!(row_visible(v, &snap(&[], 10), &[99]));
    }

    #[test]
    fn uncommitted_version_invisible_to_others() {
        let eng = engine_with_table();
        let mut v = eng.db.tables["t"][0].rows[0].clone();
        v.xmin = 7;
        // xid 7 still active: invisible to everyone else...
        assert!(!row_visible(&v, &snap(&[7], 10), &[99]));
        // ...but visible to its owner.
        assert!(row_visible(&v, &snap(&[7], 10), &[7]));
    }

    #[test]
    fn deleted_version_hidden_once_deleter_commits() {
        let eng = engine_with_table();
        let mut v = eng.db.tables["t"][0].rows[0].clone();
        v.xmax = 8; // deleter still active: delete not yet visible
        assert!(row_visible(&v, &snap(&[8], 10), &[99]));
        // Deleter committed (gone from active): version invisible.
        assert!(!row_visible(&v, &snap(&[], 10), &[99]));
        // But a snapshot taken while the deleter was active still sees it.
        assert!(row_visible(&v, &snap(&[8], 10), &[99]));
    }

    #[test]
    fn own_delete_hides_from_self() {
        let eng = engine_with_table();
        let mut v = eng.db.tables["t"][0].rows[0].clone();
        v.xmax = 7;
        assert!(!row_visible(&v, &snap(&[7], 10), &[7]));
    }

    #[test]
    fn version_dead_to_all_respects_snapshots() {
        let mut eng = engine_with_table();
        eng.txns.active.insert(20);
        // Snapshot taken while deleter 8 was still active.
        eng.txns.snapshots.insert(20, snap(&[8, 20], 10));
        let mut v = eng.db.tables["t"][0].rows[0].clone();
        v.xmax = 8;
        // Deleter 8 has committed since, but txn 20's old snapshot could
        // still see the version: not dead.
        assert!(!version_dead_to_all(&eng.txns, &v));
        // Once txn 20 goes away, the version is dead.
        eng.txns.snapshots.remove(&20);
        eng.txns.active.remove(&20);
        assert!(version_dead_to_all(&eng.txns, &v));
    }

    #[test]
    fn vacuum_table_removes_only_dead_versions() {
        let mut eng = engine_with_table();
        // Add a dead version (deleted by committed xid 8) and a live one.
        let t = &mut eng.db.tables.get_mut("t").unwrap()[0];
        t.push_version(RowVersion {
            id: 2,
            values: Row::new(vec![Value::Int(2)]),
            xmin: 1,
            xmax: 8,
            toast: Vec::new(),
        });
        t.push_version(RowVersion {
            id: 3,
            values: Row::new(vec![Value::Int(3)]),
            xmin: 1,
            xmax: 0,
            toast: Vec::new(),
        });
        assert_eq!(eng.vacuum_table("t"), 1);
        let ids: Vec<u64> = eng.db.tables["t"][0].rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 3]);
    }

    #[test]
    fn undo_insert_removes_version() {
        let mut eng = engine_with_table();
        eng.db.tables.get_mut("t").unwrap()[0].push_version(RowVersion {
            id: 9,
            values: Row::new(vec![Value::Int(9)]),
            xmin: 7,
            xmax: 0,
            toast: Vec::new(),
        });
        undo_write_op(
            &mut eng,
            &[7],
            &WriteOp::InsertRow {
                table: "t".to_string(),
                row_id: 9,
            },
        );
        assert_eq!(eng.db.tables["t"][0].rows.len(), 1);
    }

    #[test]
    fn undo_delete_restores_xmax_only_if_still_ours() {
        let mut eng = engine_with_table();
        eng.db.tables.get_mut("t").unwrap()[0].rows[0].xmax = 7;
        let op = WriteOp::DeleteRow {
            table: "t".to_string(),
            row_id: 1,
            prev_xmax: 0,
        };
        // Someone else overwrote xmax after us: our undo must not clobber.
        eng.db.tables.get_mut("t").unwrap()[0].rows[0].xmax = 8;
        undo_write_op(&mut eng, &[7], &op);
        assert_eq!(eng.db.tables.get_mut("t").unwrap()[0].rows[0].xmax, 8);
        // Still ours: restore.
        eng.db.tables.get_mut("t").unwrap()[0].rows[0].xmax = 7;
        undo_write_op(&mut eng, &[7], &op);
        assert_eq!(eng.db.tables.get_mut("t").unwrap()[0].rows[0].xmax, 0);
    }

    // v0.18: numeric special values (NaN, Infinity, -Infinity).
    // v0.25: PG rejects a sign before NaN (`'+NaN'`/`'-NaN'` are 22P02).
    #[test]
    fn numeric_special_parse_case_insensitive() {
        for (s, expect) in [
            ("NaN", NumericSpecial::NaN),
            ("nan", NumericSpecial::NaN),
            ("NAN", NumericSpecial::NaN),
            ("Inf", NumericSpecial::PosInf),
            ("inf", NumericSpecial::PosInf),
            ("INF", NumericSpecial::PosInf),
            ("Infinity", NumericSpecial::PosInf),
            ("infinity", NumericSpecial::PosInf),
            ("-Infinity", NumericSpecial::NegInf),
            ("-inf", NumericSpecial::NegInf),
            ("+Inf", NumericSpecial::PosInf),
        ] {
            let n = Numeric::parse(s).expect(s);
            assert_eq!(n.special, expect, "parse {}", s);
        }
    }

    // v0.25: signed NaN is a syntax error (PG 16).
    #[test]
    fn numeric_signed_nan_rejected() {
        for s in ["+NaN", "-NaN", "+nan", "-nan", " +NaN ", " -NAN "] {
            assert_eq!(
                Numeric::parse(s),
                Err(NumericParseError::Syntax),
                "parse {}",
                s
            );
        }
        // Unsigned NaN still parses.
        assert_eq!(Numeric::parse("NaN").unwrap().special, NumericSpecial::NaN);
        assert_eq!(
            Numeric::parse(" nan ").unwrap().special,
            NumericSpecial::NaN
        );
    }

    #[test]
    fn numeric_special_canonical_output() {
        assert_eq!(Numeric::nan().to_text(), "NaN");
        assert_eq!(Numeric::infinity().to_text(), "Infinity");
        assert_eq!(Numeric::neg_infinity().to_text(), "-Infinity");
    }

    #[test]
    fn numeric_special_arithmetic() {
        let nan = Numeric::nan();
        let inf = Numeric::infinity();
        let neg_inf = Numeric::neg_infinity();
        let one = Numeric::from_i64(1);
        let zero = Numeric::from_i64(0);

        // NaN propagates
        assert_eq!(nan.checked_add(&one).unwrap().special, NumericSpecial::NaN);
        assert_eq!(
            inf.checked_add(&neg_inf).unwrap().special,
            NumericSpecial::NaN
        );
        assert_eq!(inf.checked_mul(&zero).unwrap().special, NumericSpecial::NaN);

        // Infinity arithmetic
        assert_eq!(
            inf.checked_add(&one).unwrap().special,
            NumericSpecial::PosInf
        );
        assert_eq!(
            neg_inf.checked_mul(&one).unwrap().special,
            NumericSpecial::NegInf
        );
    }

    #[test]
    fn numeric_special_ordering() {
        // -Inf < finite < Inf < NaN
        let neg_inf = Numeric::neg_infinity();
        let one = Numeric::from_i64(1);
        let inf = Numeric::infinity();
        let nan = Numeric::nan();

        assert!(neg_inf < one);
        assert!(one < inf);
        assert!(inf < nan);
        assert!(neg_inf < nan);
    }

    /// v0.56: exact-decimal support behind width_bucket. The classic
    /// hazard is 1e100/(1e100+1) rounding to 1.0 in float64, so the
    /// bucket math must be exact on 300+ digit integers.
    #[test]
    fn biguint_exact_arithmetic() {
        use std::cmp::Ordering;
        // 10^100 + 1, then back down: add/sub round-trip.
        let a = BigUint::from_decimal_str(&format!("1{}", "0".repeat(100)));
        let mut b = a.clone();
        b.add_assign(&BigUint::from_u64(1));
        assert_eq!(b.cmp(&a), Ordering::Greater);
        b.sub_assign(&BigUint::from_u64(1));
        assert_eq!(b.cmp(&a), Ordering::Equal);
        // Bounded floor division: floor(10 * 1e100 / (1e100+1)) = 9,
        // the bucket-quotient heart of width_bucket.
        let mut num = a.clone();
        num.mul_small_assign(10);
        let mut den = a.clone();
        den.add_assign(&BigUint::from_u64(1));
        let q = BigUint::floor_div_bounded(&num, &den).expect("quotient < 2^31");
        assert_eq!(q.to_u64(), Some(9));
        // A quotient at or above 2^31 is reported as None, not wrapped.
        let big = BigUint::from_decimal_str("4294967296");
        assert!(BigUint::floor_div_bounded(&big, &BigUint::from_u64(1)).is_none());
        // Schoolbook mul: 10^18 * 10^18 = 10^36 exactly.
        let e18 = BigUint::from_decimal_str(&format!("1{}", "0".repeat(18)));
        let e36 = e18.mul(&e18);
        let want36 = BigUint::from_decimal_str(&format!("1{}", "0".repeat(36)));
        assert_eq!(e36.cmp(&want36), Ordering::Equal);
    }

    #[test]
    fn bigdec_parse_compare_sub() {
        use std::cmp::Ordering;
        let n = Numeric::parse("123.450").unwrap();
        let d = BigDec::from_numeric(&n).unwrap();
        assert_eq!(
            d.cmp(&BigDec::parse_decimal("123.450").unwrap()),
            Ordering::Equal
        );
        assert_eq!(
            d.cmp(&BigDec::parse_decimal("123.45").unwrap()),
            Ordering::Equal
        );
        // Underscore separators validate like the numeric parser.
        assert!(BigDec::parse_decimal("1_0.5").is_ok());
        assert!(BigDec::parse_decimal("1__0").is_err());
        assert!(BigDec::parse_decimal("1.5_").is_err());
        assert!(BigDec::parse_decimal("abc").is_err());
        // Comparison across scales: -1e100 < 1.
        let lo = BigDec::parse_decimal(&format!("-1{}", "0".repeat(100))).unwrap();
        let one = BigDec::parse_decimal("1").unwrap();
        assert_eq!(lo.cmp(&one), Ordering::Less);
        // 1 - (-1e100) = 1e100 + 1 exactly: magnitude has 101 digits.
        let hi = one.sub(&lo);
        assert!(!hi.is_zero());
        let mut want = BigUint::from_decimal_str(&format!("1{}", "0".repeat(100)));
        want.add_assign(&BigUint::from_u64(1));
        assert_eq!(hi.mag().cmp(&want), Ordering::Equal);
        assert_eq!(hi.scale(), 0);
        // from_i64 extremes order sanely.
        assert_eq!(
            BigDec::from_i64(i64::MIN).cmp(&BigDec::from_i64(-1)),
            Ordering::Less
        );
        // Scale alignment in sub: 5.0000000000001 - 5 = 1e-13.
        let a = BigDec::parse_decimal("5.0000000000001").unwrap();
        let b = BigDec::parse_decimal("5").unwrap();
        let diff = a.sub(&b);
        let tiny = BigDec::parse_decimal("0.0000000000001").unwrap();
        assert_eq!(diff.cmp(&tiny), Ordering::Equal);
    }

    // --- v1.05: TOAST lifecycle ---
    #[test]
    fn v105_rollback_prunes_orphan_toast_info() {
        // Rolling back an INSERT removes the row and its chunks; the
        // fresh value id must not linger in toast_info as an orphan.
        // A value id still referenced by a surviving version is kept.
        let mut eng = Engine::new();
        let mut t = Table::new(vec![("a".to_string(), ColType::Text)], 1);
        t.oid = 16384;
        t.toast_relid = 16385;
        for vid in [5u32, 6u32] {
            t.toast_info.insert(
                vid,
                ToastInfo {
                    compressed: false,
                    method: ToastCompression::Pglz,
                },
            );
        }
        // Live version referencing vid 6.
        t.push_version(RowVersion {
            id: 1,
            values: Row::new(vec![Value::Text("live".into())]),
            xmin: 1,
            xmax: 0,
            toast: vec![6],
        });
        // Aborted insert's version referencing vid 5 (xmin = our xid).
        t.push_version(RowVersion {
            id: 2,
            values: Row::new(vec![Value::Text("doomed".into())]),
            xmin: 9,
            xmax: 0,
            toast: vec![5],
        });
        eng.db.tables.insert("t".into(), vec![t]);
        undo_write_op(
            &mut eng,
            &[9],
            &WriteOp::InsertRow {
                table: "t".into(),
                row_id: 2,
            },
        );
        let t = &eng.db.tables["t"][0];
        assert_eq!(t.rows.len(), 1);
        assert!(!t.toast_info.contains_key(&5), "orphan vid 5 pruned");
        assert!(t.toast_info.contains_key(&6), "live vid 6 kept");
    }

    #[test]
    fn v105_rollback_update_keeps_reused_vid_info() {
        // Rolling back an UPDATE that reused the old value id (unchanged
        // column) must keep that id's toast_info: the restored old
        // version still references it.
        let mut eng = Engine::new();
        let mut t = Table::new(vec![("a".to_string(), ColType::Text)], 1);
        t.oid = 16384;
        t.toast_relid = 16385;
        t.toast_info.insert(
            7u32,
            ToastInfo {
                compressed: false,
                method: ToastCompression::Pglz,
            },
        );
        // Old version (xmax'd by our update), new version (reused vid).
        t.push_version(RowVersion {
            id: 1,
            values: Row::new(vec![Value::Text("v".into())]),
            xmin: 1,
            xmax: 9,
            toast: vec![7],
        });
        t.push_version(RowVersion {
            id: 2,
            values: Row::new(vec![Value::Text("v".into())]),
            xmin: 9,
            xmax: 0,
            toast: vec![7],
        });
        eng.db.tables.insert("t".into(), vec![t]);
        undo_write_op(
            &mut eng,
            &[9],
            &WriteOp::UpdateRow {
                table: "t".into(),
                old_id: 1,
                new_id: 2,
                prev_xmax: 0,
                old_values: Row::new(vec![Value::Text("v".into())]),
            },
        );
        let t = &eng.db.tables["t"][0];
        assert_eq!(t.rows.len(), 1);
        assert_eq!(t.rows[0].xmax, 0);
        assert!(t.toast_info.contains_key(&7), "reused vid 7 kept");
    }

    #[test]
    fn v105_undo_set_toast_relid_restores_prev() {
        // Undoing the lazy reltoastrelid link restores the previous
        // link; a version that no longer carries our value is left
        // alone (conditional like the other undos).
        let mut eng = Engine::new();
        let mut t = Table::new(vec![("a".to_string(), ColType::Text)], 1);
        t.toast_relid = 16385;
        eng.db.tables.insert("t".into(), vec![t]);
        let op = WriteOp::SetToastRelid {
            table: "t".into(),
            toast_relid: 16385,
            prev: 0,
        };
        undo_write_op(&mut eng, &[9], &op);
        assert_eq!(eng.db.tables["t"][0].toast_relid, 0);
        // Conditional: a changed link is not clobbered.
        eng.db.tables.get_mut("t").unwrap()[0].toast_relid = 17000;
        undo_write_op(&mut eng, &[9], &op);
        assert_eq!(eng.db.tables["t"][0].toast_relid, 17000);
    }

    #[test]
    fn v105_vacuum_prunes_toast_info_of_reaped_chunks() {
        // vacuum_toast_chunks removes the dead versions' chunk rows AND
        // prunes their value ids from the main table's toast_info, so
        // the metadata lifecycle tracks the chunks'.
        let mut eng = Engine::new();
        // Main table with a toast table linked.
        let mut t = Table::new(vec![("a".to_string(), ColType::Text)], 1);
        t.oid = 16384;
        t.toast_relid = 16385;
        t.toast_info.insert(
            5u32,
            ToastInfo {
                compressed: false,
                method: ToastCompression::Pglz,
            },
        );
        t.toast_info.insert(
            6u32,
            ToastInfo {
                compressed: true,
                method: ToastCompression::Pglz,
            },
        );
        // Dead version (xmax committed, no active snapshots) toasted
        // with vid 5; live version toasted with vid 6.
        t.push_version(RowVersion {
            id: 1,
            values: Row::new(vec![Value::Text("old".into())]),
            xmin: 1,
            xmax: 8,
            toast: vec![5],
        });
        t.push_version(RowVersion {
            id: 2,
            values: Row::new(vec![Value::Text("new".into())]),
            xmin: 8,
            xmax: 0,
            toast: vec![6],
        });
        eng.db.tables.insert("t".into(), vec![t]);
        // Toast table with chunks for both vids.
        let mut tt = Table::new(
            vec![
                ("chunk_id".to_string(), ColType::Int),
                ("chunk_seq".to_string(), ColType::Int),
                ("chunk_data".to_string(), ColType::Bytea),
            ],
            1,
        );
        tt.oid = 16385;
        for (cid, vid) in [(10u64, 5i64), (11u64, 6i64)] {
            tt.push_version(RowVersion {
                id: cid,
                values: Row::new(vec![
                    Value::Int(vid),
                    Value::Int(0),
                    Value::Bytea(vec![1, 2, 3]),
                ]),
                xmin: 1,
                xmax: 0,
                toast: Vec::new(),
            });
        }
        eng.db
            .tables
            .insert("pg_toast.pg_toast_16384".into(), vec![tt]);
        eng.txns.next_xid = 20;

        // table_name_by_oid must resolve 16385 -> the toast table name.
        let n = eng.vacuum_table("t");
        assert_eq!(n, 1);
        // Dead version gone; its chunk gone; live chunk kept.
        let tt = &eng.db.tables["pg_toast.pg_toast_16384"][0];
        let vids: Vec<i64> = tt
            .rows
            .iter()
            .map(|r| match r.values.0[0] {
                Value::Int(v) => v,
                _ => -1,
            })
            .collect();
        assert_eq!(vids, vec![6]);
        // toast_info pruned for the reaped vid only.
        let t = &eng.db.tables["t"][0];
        assert!(!t.toast_info.contains_key(&5));
        assert!(t.toast_info.contains_key(&6));
    }
}

#[cfg(test)]
mod v059_division_tests {
    use super::*;
    use std::cmp::Ordering;

    fn num(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    fn div_text(a: &str, b: &str) -> String {
        num(a).checked_div(&num(b)).unwrap().to_text()
    }

    fn big(s: &str) -> BigUint {
        BigUint::from_decimal_str(s)
    }

    #[test]
    fn biguint_div_rem_basic() {
        let (q, r) = big("100").div_rem(&big("3"));
        assert_eq!(q.cmp(&big("33")), Ordering::Equal);
        assert_eq!(r.cmp(&big("1")), Ordering::Equal);
        // Exact division.
        let (q, r) = big("1000").div_rem(&big("8"));
        assert_eq!(q.cmp(&big("125")), Ordering::Equal);
        assert!(r.is_zero());
        // Dividend smaller than divisor.
        let (q, r) = big("7").div_rem(&big("1000"));
        assert!(q.is_zero());
        assert_eq!(r.cmp(&big("7")), Ordering::Equal);
        // Zero dividend.
        let (q, r) = big("0").div_rem(&big("12345"));
        assert!(q.is_zero());
        assert!(r.is_zero());
        // Large multi-limb dividend: q*divisor + rem == dividend.
        let dvd = big("123456789012345678901234567890");
        let (q, r) = dvd.div_rem(&big("123"));
        assert_eq!(q.cmp(&big("1003713731807688446351500551")), Ordering::Equal);
        assert_eq!(r.cmp(&big("117")), Ordering::Equal);
        let mut back = q.mul(&big("123"));
        back.add_assign(&r);
        assert_eq!(back.cmp(&dvd), Ordering::Equal);
        // Power-of-ten-heavy limbs (base-1e9 packing edge).
        let (q, r) = big("1000000000000000000000000").div_rem(&big("1000000000"));
        assert_eq!(q.cmp(&big("1000000000000000")), Ordering::Equal);
        assert!(r.is_zero());
    }

    #[test]
    fn pg19_division_regression_cases() {
        // The v0.58 failures, now exact per PG19 select_div_scale.
        // v0.61: 0.999999999999999999999 rounds to 1 at rscale 20,
        // and PG displays the full rscale.
        assert_eq!(
            div_text("999999999999999999999", "1000000000000000000000"),
            "1.00000000000000000000"
        );
        assert_eq!(
            div_text("12345678901234567890", "123"),
            "100371373180768845"
        );
        assert_eq!(div_text("1", "3"), "0.33333333333333333333");
        assert_eq!(div_text("2", "3"), "0.66666666666666666667");
        assert_eq!(div_text("22", "7"), "3.1428571428571429");
        assert_eq!(div_text("1", "6"), "0.16666666666666666667");
        assert_eq!(div_text("10", "3"), "3.3333333333333333");
    }

    #[test]
    fn division_unequal_scales() {
        // v0.61: PG19 select_div_scale rscales (qweight-aware):
        // 1.2/3 -> rscale 20, 12/0.3 -> 12, 1e3/0.001 -> 12,
        // 0.001/1e3 -> 24, 5/4 and 2.5/1 -> 16, 1/8 -> 20.
        assert_eq!(div_text("1.2", "3"), "0.40000000000000000000");
        assert_eq!(div_text("12", "0.3"), "40.0000000000000000");
        assert_eq!(div_text("1e3", "0.001"), "1000000.000000000000");
        assert_eq!(div_text("0.001", "1e3"), "0.000001000000000000000000");
        assert_eq!(div_text("5", "4"), "1.2500000000000000");
        assert_eq!(div_text("1", "8"), "0.12500000000000000000");
        assert_eq!(div_text("2.5", "1"), "2.5000000000000000");
    }

    #[test]
    fn division_signs_and_specials() {
        // v0.61: rscale 16 per PG19 select_div_scale.
        assert_eq!(div_text("-7", "2"), "-3.5000000000000000");
        assert_eq!(div_text("7", "-2"), "-3.5000000000000000");
        assert_eq!(div_text("-7", "-2"), "3.5000000000000000");
        // NaN propagates.
        let r = num("nan").checked_div(&num("1")).unwrap();
        assert!(r.is_nan());
        // Infinity / finite keeps the sign.
        let r = num("inf").checked_div(&num("2")).unwrap();
        assert_eq!(r.special, NumericSpecial::PosInf);
        let r = num("-inf").checked_div(&num("2")).unwrap();
        assert_eq!(r.special, NumericSpecial::NegInf);
        // Finite / Infinity = 0.
        let r = num("5").checked_div(&num("inf")).unwrap();
        assert!(r.is_zero());
        // Division by zero is None (caller raises 22012).
        assert!(num("1").checked_div(&num("0")).is_none());
        assert!(num("0").checked_div(&num("0")).is_none());
    }

    #[test]
    fn div_trunc_matches_pg() {
        // div() truncates toward zero at scale 0, never rounds.
        let t = |a: &str, b: &str| num(a).div_trunc(&num(b)).unwrap().to_text();
        assert_eq!(t("7", "2"), "3");
        assert_eq!(t("-7", "2"), "-3");
        assert_eq!(t("7", "-2"), "-3");
        assert_eq!(t("-7", "-2"), "3");
        assert_eq!(t("5", "2"), "2");
        assert_eq!(t("1", "2"), "0");
        assert_eq!(t("0", "5"), "0");
    }

    #[test]
    fn round_widening_is_noop() {
        // v0.61: PG's round(x, s) sets the display scale to s (pads with
        // zeros); widening never overflows i128 because the stored value
        // is unchanged.
        assert_eq!(
            num("3.14").round_to(40).unwrap().to_text(),
            "3.14".to_string() + &"0".repeat(38)
        );
        assert_eq!(num("1.5").round_to(1).unwrap().to_text(), "1.5");
        // Narrowing still rounds half away from zero.
        assert_eq!(num("2.5").round_to(0).unwrap().to_text(), "3");
        assert_eq!(num("-2.5").round_to(0).unwrap().to_text(), "-3");
        assert_eq!(num("2.4").round_to(0).unwrap().to_text(), "2");
    }

    #[test]
    fn numeric_typmod_pg19() {
        // v0.60: PG19 `apply_typmod` for numeric(p,s) assignment
        // (bundled PG19 numeric.out cases).
        let t = |s: &str, p: u32, sc: i32| num(s).apply_typmod(p, sc);
        // numeric(4,4): round to scale, then overflow.
        assert_eq!(t("0.99994", 4, 4).unwrap().to_text(), "0.9999");
        assert_eq!(t("0.00017", 4, 4).unwrap().to_text(), "0.0002");
        assert_eq!(t("1.0", 4, 4), Err(TypmodError::Overflow));
        assert_eq!(t("0.99995", 4, 4), Err(TypmodError::Overflow));
        // +/-Infinity rejected, NaN allowed.
        assert_eq!(t("Infinity", 4, 4), Err(TypmodError::Infinite));
        assert_eq!(t("-Infinity", 4, 4), Err(TypmodError::Infinite));
        assert!(t("NaN", 4, 4).unwrap().is_nan());
        // numeric(3,-6): round left of the point, keep scale 0.
        assert_eq!(t("123456", 3, -6).unwrap().to_text(), "0");
        assert_eq!(t("654321", 3, -6).unwrap().to_text(), "1000000");
        assert_eq!(t("999500000", 3, -6), Err(TypmodError::Overflow));
        assert_eq!(t("999499999", 3, -6).unwrap().to_text(), "999000000");
        // numeric(3,3) keeps the value; (3,0) rounds fractions.
        assert_eq!(t("0.123", 3, 3).unwrap().to_text(), "0.123");
        assert_eq!(t("3.7", 3, 0).unwrap().to_text(), "4");
        assert_eq!(t("999", 3, 0).unwrap().to_text(), "999");
        assert_eq!(t("1000", 3, 0), Err(TypmodError::Overflow));
        // Ties round away from zero, like PG.
        assert_eq!(t("0.5", 3, 0).unwrap().to_text(), "1");
        assert_eq!(t("-0.5", 3, 0).unwrap().to_text(), "-1");
        // Zero (and values that round to zero) always fit, even when
        // precision - scale is negative (PG stores 0.000000 in
        // numeric(3,6)). But a nonzero value must be strictly less than
        // 10^(precision-scale): PG rejects 0.0009995 (rounds to 0.001)
        // and 0.5 in numeric(3,6).
        // v0.61: PG pads typmod-coerced results to the declared scale:
        // 0.000000123::numeric(3,6) displays as 0.000000.
        assert_eq!(t("0.000000123", 3, 6).unwrap().to_text(), "0.000000");
        assert_eq!(t("0.0009994", 3, 6).unwrap().to_text(), "0.000999");
        assert_eq!(t("0.0009995", 3, 6), Err(TypmodError::Overflow));
        assert_eq!(t("0.5", 3, 6), Err(TypmodError::Overflow));
        assert_eq!(t("5.0", 3, 6), Err(TypmodError::Overflow));
        // Unconstrained-equivalent typmods are value-preserving;
        // v0.61: PG pads to the declared scale on output.
        assert_eq!(t("123.456", 10, 5).unwrap().to_text(), "123.45600");
    }

    #[test]
    fn underscore_input_rules() {
        // PG19 set_var_from_str: leading/trailing/doubled/adjacent
        // underscores are rejected.
        assert!(Numeric::parse("_123").is_err());
        assert!(Numeric::parse("123_").is_err());
        assert!(Numeric::parse("123._456").is_err());
        assert!(Numeric::parse("1.2e_34").is_err());
        assert!(Numeric::parse("1__2").is_err());
        assert!(Numeric::parse("1_.2").is_err());
        // Interior underscores are fine.
        assert_eq!(num("1_2").to_text(), "12");
        assert_eq!(num("1_2.5_6").to_text(), "12.56");
    }
}

#[cfg(test)]
mod v061_power_dscale_tests {
    use super::*;

    fn num(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    fn pow_text(base: &str, exp: i64, exp_dscale: i32) -> String {
        num(base).power_int(exp, exp_dscale).unwrap().to_text()
    }

    #[test]
    fn power_var_int_pg_vectors() {
        // PG19 regression vectors (numeric.out).
        assert_eq!(pow_text("3.789", 21, 16), "1409343026052.8716016316022141");
        assert_eq!(
            pow_text("3.789", 35, 16),
            "177158169650516670809.3820586142670135"
        );
        assert_eq!(pow_text("1.2", 345, 0), "2077446682327378559843444695.6");
        assert_eq!(pow_text("0.12", -20, 0), "2608405330458882702.55");
        assert_eq!(pow_text("0.12", -25, 0), "104825960103961013959336.50");
        assert_eq!(pow_text("0.5678", -85, 0), "782333637740774446257.7719");
        assert_eq!(
            pow_text("1.000000000123", -2147483648, 0),
            "0.7678656556403084"
        );
    }

    #[test]
    fn power_underflow_zero_at_dscale_1000() {
        let z = num("10.0").power_int(-2147483648, 0).unwrap();
        assert_eq!(z.to_text(), "0.".to_string() + &"0".repeat(1000));
        let z2 = num("10.0").power_int(-2147483647, 0).unwrap();
        assert_eq!(z2.to_text(), "0.".to_string() + &"0".repeat(1000));
    }

    #[test]
    fn power_overflow_and_identities() {
        // v0.63: f = 5678*log10(1.234) ~ 518 — exact via the big
        // mantissa; matches PG19's numeric.out digit-for-digit.
        let big = num("1.234").power_int(5678, 0).unwrap();
        // Full 523-character expected value from PG19's numeric.out.
        assert_eq!(
            big.to_text(),
            "307239295662090741644584872593956173493568238595074141254349565406661439636598896798876823220904084953233015553994854875890890858118656468658643918169805277399402542281777901029346337707622181574346585989613344285010764501017625366742865066948856161360224801370482171458030533346309750557140549621313515752078638620714732831815297168231790779296290266207315344008883935010274044001522606235576584215999260117523114297033944018699691024106823438431754073086813382242140602291215149759520833200152654884259619588924545324.597"
        );
        // exp == 0 -> exactly 1 with dscale rscale.
        let one = num("3.789").power_int(0, 16).unwrap();
        assert_eq!(one.to_text(), "1.0000000000000000");
        // exp == 1 -> round(base, rscale).
        let id = num("3.789").power_int(1, 16).unwrap();
        assert_eq!(id.to_text(), "3.7890000000000000");
        // 2^100 fits i128 exactly (the old i128 path gave up here).
        assert_eq!(pow_text("2", 100, 0), "1267650600228229401496703205376");
        // negative base, odd/even exponents keep the sign; PG's rscale
        // is max(16 - int(f), ...): (-2)^3 has f=0.9 -> 16 digits,
        // (-2)^4 has f=1.2 -> 15 digits.
        assert_eq!(pow_text("-2", 3, 0), "-8.0000000000000000");
        assert_eq!(pow_text("-2", 4, 0), "16.000000000000000");
    }

    #[test]
    fn cmp_subunit_against_zero() {
        // v0.64: comparing |x| < 1 against zero used the magnitude
        // shortcut, which assigned zero a bogus magnitude of `-scale`
        // — so `0.5 > 0` was false and `0.5 < 0` was true.
        use std::cmp::Ordering::*;
        let z = Numeric::zero();
        assert_eq!(num("0.5").cmp(&z), Greater);
        assert_eq!(z.cmp(&num("0.5")), Less);
        assert_eq!(num("-0.5").cmp(&z), Less);
        assert_eq!(z.cmp(&num("-0.5")), Greater);
        assert_eq!(num("3e-500").cmp(&z), Greater);
        assert_eq!(num("-3e-500").cmp(&z), Less);
        assert_eq!(z.cmp(&z), Equal);
        assert_eq!(num("0.0").cmp(&z), Equal);
        // Sanity: non-subunit comparisons still work.
        assert_eq!(num("5").cmp(&z), Greater);
        assert_eq!(num("-5").cmp(&z), Less);
        assert_eq!(num("1e340").cmp(&z), Greater);
    }

    #[test]
    fn cmp_huge_magnitudes_order() {
        // v0.64: the numeric.out 13-row ORDER BY vector — specials,
        // big-mantissa 1e340, and plain small values sort exactly as
        // PostgreSQL orders them.
        let mut v = vec![
            num("0"),
            num("1"),
            num("-1"),
            num("4.2"),
            num("-7.777"),
            num("1e340"),
            num("-1e340"),
            Numeric::neg_infinity(),
            Numeric::nan(),
            Numeric::infinity(),
            Numeric::neg_infinity(),
            Numeric::infinity(),
            Numeric::nan(),
        ];
        v.sort_by(|a, b| a.cmp(b));
        let texts: Vec<String> = v.iter().map(|n| n.to_text()).collect();
        assert_eq!(
            texts,
            vec![
                "-Infinity".to_string(),
                "-Infinity".to_string(),
                format!("-1{}", "0".repeat(340)),
                "-7.777".to_string(),
                "-1".to_string(),
                "0".to_string(),
                "1".to_string(),
                "4.2".to_string(),
                format!("1{}", "0".repeat(340)),
                "Infinity".to_string(),
                "Infinity".to_string(),
                "NaN".to_string(),
                "NaN".to_string(),
            ]
        );
    }

    #[test]
    fn add_sub_extreme_scale_gap() {
        // v0.64: scales differing by more than i128 can bridge take the
        // exact BigDec path — the old coarse alignment rounded the
        // small operand to zero (`1 - 1.5e-1000` came out as exactly 1,
        // breaking the extreme-power regression vector).
        let d = num("1").checked_sub(&num("1.500012345678e-1000")).unwrap();
        let t = d.to_text();
        assert!(t.starts_with("0.999"), "got {t}");
        assert!(t.ends_with("8499987654322"), "got {t}");
        assert_eq!(t.len(), 2 + 1012, "got {t}");
        // The reverse direction.
        let s = num("1.5e-1000").checked_add(&num("1")).unwrap().to_text();
        assert!(s.starts_with("1.000"), "got {s}");
        assert!(s.ends_with("00015"), "got {s}");
        // The tiny-operand remainder is the tiny operand, not zero.
        assert_eq!(
            num("1.5e-1000").checked_rem(&num("1")).unwrap(),
            num("1.5e-1000")
        );
        // Ordering still distinguishes values f64 cannot.
        assert!(num("1") < num("1.0000000000000000000000001"));
        // Huge exact sums keep working.
        let big = num("1e308").checked_add(&num("1")).unwrap().to_text();
        assert!(big.starts_with("100000000000000000000"), "got {big}");
        assert!(big.ends_with("00001"), "got {big}");
        assert_eq!(big.len(), 309, "got {big}");
    }

    #[test]
    fn power_frac_extreme_vector() {
        // v0.64: regression — `1 - 1.500012345678e-1000` used to lose
        // the tiny term (coarse alignment rounded it to zero), making
        // ln(base) = 0 and the power come out as 1.
        let base = num("1").checked_sub(&num("1.500012345678e-1000")).unwrap();
        let exp = num("1.45e1003");
        let r = power_var_frac(&base, &exp).unwrap();
        let scaled = r.checked_mul(&num("1e1000")).unwrap();
        let rounded = scaled.round_to(0).unwrap();
        assert_eq!(
            rounded.to_text(),
            "25218976308958387188077465658068501556514992509509282366"
        );
    }

    #[test]
    fn power_int_pow10_fast_path() {
        // v0.64: exact power-of-10 bases take the O(n) fast path;
        // outputs are byte-identical to the binary-exponentiation path
        // (same round_to_scale(rscale) + dscale tail).
        assert_eq!(pow_text("10", 3, 0), "1000.0000000000000");
        assert_eq!(pow_text("-10", 3, 0), "-1000.0000000000000");
        assert_eq!(pow_text("-10", 2, 0), "100.00000000000000");
        assert_eq!(pow_text("10", -3, 0), "0.0010000000000000000");
        assert_eq!(pow_text("0.1", 3, 0), "0.0010000000000000000");
        assert_eq!(pow_text("-0.1", 3, 0), "-0.0010000000000000000");
        // Big-mantissa power of 10: exact digits, no rounding loss.
        let big = num("10").power_int(200, 0).unwrap();
        let t = big.to_text();
        assert_eq!(t.len(), 201);
        assert!(t.starts_with('1'));
        assert!(t[1..].chars().all(|c| c == '0'));
        // as_pow10 unit checks.
        assert_eq!(BigUint::from_u64(1000).as_pow10(), Some(3));
        assert_eq!(BigUint::from_u64(1).as_pow10(), Some(0));
        assert_eq!(BigUint::from_u64(999).as_pow10(), None);
        assert_eq!(BigUint::zero().as_pow10(), None);
        let mut b = BigUint::from_u64(1);
        b.mul_pow10_assign(131071);
        assert_eq!(b.as_pow10(), Some(131071));
        assert_eq!(b.to_decimal_string().len(), 131072);
        // to_decimal_string fast path agrees with limb structure.
        assert_eq!(
            BigUint::from_u64(1000000007).to_decimal_string(),
            "1000000007"
        );
    }

    #[test]
    fn dscale_parse_and_display() {
        // Declared scale survives normalization.
        assert_eq!(num("1.50").dscale, 2);
        assert_eq!(num("1.50").to_text(), "1.50");
        assert_eq!(num("0.00").dscale, 2);
        assert_eq!(num("0.00").to_text(), "0.00");
        assert_eq!(num("-13.000000000000000").dscale, 15);
        assert_eq!(num("21.00").to_text(), "21.00");
        assert_eq!(num("1e200").dscale, 0);
        // v0.64: negative-scale magnitudes print in plain decimal
        // notation, matching PostgreSQL (`1e340` renders as all 341
        // digits); the old "1e+200" scientific spelling was wrong.
        assert_eq!(num("1e200").to_text(), format!("1{}", "0".repeat(200)));
        assert_eq!(num("1e340").to_text(), format!("1{}", "0".repeat(340)));
        // Equality is by value, not by display scale.
        assert_eq!(num("1.50"), num("1.5"));
    }

    #[test]
    fn dscale_arithmetic_propagation() {
        // add/sub: max; mul: sum; div: rscale; round: target.
        let s = num("1.50").checked_add(&num("2.5")).unwrap();
        assert_eq!(s.dscale, 2);
        assert_eq!(s.to_text(), "4.00");
        let m = num("1.50").checked_mul(&num("2.0")).unwrap();
        assert_eq!(m.dscale, 3);
        assert_eq!(m.to_text(), "3.000");
        let d = num("1").checked_div(&num("3")).unwrap();
        // PG19 select_div_scale: 1/3 has rscale 20.
        assert_eq!(d.dscale, 20);
        assert_eq!(d.to_text(), "0.33333333333333333333");
        let r = num("3.14").round_to(4).unwrap();
        assert_eq!(r.dscale, 4);
        assert_eq!(r.to_text(), "3.1400");
        // neg/abs preserve.
        assert_eq!(num("1.50").neg().to_text(), "-1.50");
        assert_eq!(num("-1.50").abs().to_text(), "1.50");
    }

    #[test]
    fn bigdec_round_trip_helpers() {
        // round_to_scale half away from zero.
        let b = BigDec::from_numeric(&num("2.5")).unwrap().round_to_scale(0);
        assert_eq!(b.to_numeric().unwrap().to_text(), "3");
        let b = BigDec::from_numeric(&num("-2.5"))
            .unwrap()
            .round_to_scale(0);
        assert_eq!(b.to_numeric().unwrap().to_text(), "-3");
        // recip_round: 1/8 = 0.125.
        let r = BigDec::from_numeric(&num("8"))
            .unwrap()
            .recip_round(3)
            .unwrap();
        assert_eq!(r.to_numeric().unwrap().to_text(), "0.125");
        // rem drives the Euclidean algorithm.
        let a = BigDec::from_numeric(&num("43312.5")).unwrap();
        let c = BigDec::from_numeric(&num("4637.5")).unwrap();
        let g = {
            let (mut x, mut y) = (a, c);
            while !y.is_zero() {
                let t = x.rem(&y);
                x = y;
                y = t;
            }
            x
        };
        assert_eq!(g.to_numeric().unwrap().to_text(), "87.5");
        // div_exact: 42328.2 / 47.4 = 893 exactly.
        let q = BigDec::from_numeric(&num("42328.2"))
            .unwrap()
            .div_exact(&BigDec::from_numeric(&num("47.4")).unwrap())
            .unwrap();
        assert_eq!(q.to_numeric().unwrap().to_text(), "893");
    }
}

#[cfg(test)]
mod v062_transcendental_tests {
    use super::*;

    fn num(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    fn dec(s: &str) -> BigDec {
        BigDec::from_numeric(&num(s)).unwrap()
    }

    fn div_text(a: &str, b: &str, p: i32) -> String {
        dec(a)
            .div_round(&dec(b), p)
            .unwrap()
            .to_numeric()
            .unwrap()
            .to_text()
    }

    #[test]
    fn div_round_basic_vectors() {
        assert_eq!(div_text("1", "3", 16), "0.3333333333333333");
        assert_eq!(div_text("22", "7", 6), "3.142857");
        assert_eq!(div_text("1", "8", 3), "0.125");
        assert_eq!(div_text("2", "3", 0), "1");
        // Half away from zero.
        assert_eq!(div_text("5", "2", 0), "3");
        assert_eq!(div_text("-5", "2", 0), "-3");
        assert_eq!(div_text("-1", "8", 3), "-0.125");
    }

    #[test]
    fn div_round_negative_power_branch() {
        // p = rscale - sa + sb < 0 here. 3e-17/1 at rscale 16 must be
        // zero (the denominator power was off by one before the fix,
        // yielding 3e-16).
        assert_eq!(
            div_text("0.00000000000000003", "1", 16),
            "0.0000000000000000"
        );
        // 9e-17/1 at rscale 16 rounds up to 1e-16 through the same branch.
        assert_eq!(
            div_text("0.00000000000000009", "1", 16),
            "0.0000000000000001"
        );
    }

    #[test]
    fn div_rem_pow10_vectors() {
        // v0.64: O(limbs) power-of-10 division used by the div fast paths.
        fn big(s: &str) -> BigUint {
            BigUint::from_decimal_str(s)
        }
        let t = |s: &str, k: u32| {
            let (q, r) = big(s).div_rem_pow10(k);
            (q.to_decimal_string(), r.to_decimal_string())
        };
        assert_eq!(t("123456789", 4), ("12345".into(), "6789".into()));
        assert_eq!(t("123456789", 9), ("0".into(), "123456789".into()));
        assert_eq!(t("123456789", 10), ("0".into(), "123456789".into()));
        assert_eq!(t("100000000000000000000", 18), ("100".into(), "0".into()));
        assert_eq!(t("100000000000000000000", 19), ("10".into(), "0".into()));
        assert_eq!(t("999", 0), ("999".into(), "0".into()));
        assert_eq!(t("0", 100), ("0".into(), "0".into()));
        // Cross-checked against schoolbook div_rem on random-ish values.
        for (s, k) in [
            ("123456789012345678901234567890", 7),
            ("99999999999999999999999999999", 13),
            ("1000000000000000000000000000000", 30),
            ("3141592653589793238462643383279", 25),
        ] {
            let v = big(s);
            let (q, r) = v.div_rem_pow10(k);
            let ten = BigUint::from_u64(10);
            let mut pw = BigUint::from_u64(1);
            for _ in 0..k {
                pw = pw.mul(&ten);
            }
            let (qe, re) = v.div_rem(&pw);
            assert_eq!(
                (q.to_decimal_string(), r.to_decimal_string()),
                (qe.to_decimal_string(), re.to_decimal_string()),
                "k={k}"
            );
        }
    }

    #[test]
    fn div_pow10_fast_path_vectors() {
        // v0.64: exact power-of-10 divisors take the O(limbs) path in
        // both div_impl (`/`, div()) and div_round; outputs match the
        // long-division path digit-for-digit.
        assert_eq!(div_text("15", "1000", 2), "0.02"); // rounds up (guard 5)
        assert_eq!(div_text("14", "1000", 2), "0.01"); // rounds down
        assert_eq!(div_text("-15", "1000", 2), "-0.02");
        assert_eq!(div_text("7", "100", 20), "0.07000000000000000000");
        assert_eq!(div_text("1", "1000000000000", 3), "0.000");
        // Huge divisor: exact, instant.
        let q = dec("600000000000000000000000000000000000000")
            .div_pow10(38, 2, true)
            .unwrap()
            .to_numeric()
            .unwrap()
            .to_text();
        assert_eq!(q, "6.00");
        // Truncation variant (div()).
        let t = dec("1999")
            .div_pow10(3, 0, false)
            .unwrap()
            .to_numeric()
            .unwrap()
            .to_text();
        assert_eq!(t, "1");
        let t = dec("-1999")
            .div_pow10(3, 0, false)
            .unwrap()
            .to_numeric()
            .unwrap()
            .to_text();
        assert_eq!(t, "-1");
    }

    #[test]
    fn sqrt_pg_vectors() {
        // PG19 numeric.out vectors, including the 34-digit rounding
        // boundary pair (roots sit ~1e-18 from x.5).
        let s = |x: &str| num(x).sqrt_pg().unwrap().to_text();
        assert_eq!(s("1.000000000000003"), "1.000000000000001");
        assert_eq!(s("96627521408608.56340355805"), "9829929.87811248648");
        assert_eq!(s("96627521408608.56340355806"), "9829929.87811248649");
        assert_eq!(
            s("515549506212297735.073688290367"),
            "718017761.766585921184"
        );
        assert_eq!(
            s("515549506212297735.073688290368"),
            "718017761.766585921185"
        );
        assert_eq!(s("8015491789940783531003294973900306"), "89529278953540017");
        assert_eq!(s("8015491789940783531003294973900307"), "89529278953540018");
        // sqrt(4) = 2 at the adaptive scale (dscale 0 -> rscale 15).
        assert_eq!(s("4"), "2.000000000000000");
        // sqrt(2) at the adaptive scale.
        assert_eq!(s("2"), "1.414213562373095");
    }

    #[test]
    fn exp_pg_vectors() {
        let e = |x: &str| num(x).exp_pg().unwrap().to_text();
        assert_eq!(e("32.999"), "214429043492155.053");
        assert_eq!(e("-32.999"), "0.000000000000004663547361468248");
        assert_eq!(
            e("-123.456"),
            "0.000000000000000000000000000000000000000000000000000002419582541264601"
        );
        assert_eq!(e("0"), "1.0000000000000000");
        assert_eq!(e("1"), "2.7182818284590452");
        // v0.67: PG19's overflow guard is |x| >= 6000
        // (NUMERIC_MAX_RESULT_SCALE * 3), so exp(3000) is a finite
        // 1303-digit value, not 22003 (the old 3000 guard was wrong).
        // Leading digits cross-checked against 1400-digit Decimal.
        let t3000 = num("3000").exp_pg().expect("exp(3000) is finite").to_text();
        assert_eq!(t3000.len(), 1303);
        assert!(t3000.starts_with("7646200989054704889310727660502434"));
        assert_eq!(num("6000").exp_pg(), None);
        assert_eq!(
            num("-3000").exp_pg().unwrap().to_text(),
            "0.".to_string() + &"0".repeat(1000)
        );
        // v0.63: 51-digit result (PG's exp(123.456)) — exact via the
        // big mantissa; matches PG19's numeric.out digit-for-digit.
        assert_eq!(
            e("123.456"),
            "413294435277809344957685441227343146614594393746575438.725"
        );
    }

    #[test]
    fn ln_pg_vectors() {
        let l = |x: &str| num(x).ln_pg().unwrap().to_text();
        assert_eq!(l("0.99949452"), "-0.00050560779808326467");
        assert_eq!(l("1.00049687395"), "0.00049675054901370394");
        assert_eq!(l("1234.567890123456789"), "7.1184763012977896");
        assert_eq!(l("5.80397490724e5"), "13.271468476626518");
        assert_eq!(l("9.342536355e34"), "80.522470935524187");
        assert_eq!(l("1"), "0.0000000000000000");
        // 38-digit result (PG regression literal), and the 32-digit
        // truncation of PG's 48-digit literal (full mantissa exceeds
        // i128; expected value independently verified at 80 digits).
        assert_eq!(
            l("1.2345678e-28"),
            "-64.26166165451762991204894255882820859"
        );
        assert_eq!(
            l("0.34987394835935402949394830974571"),
            "-1.05018233691208277569399169797975"
        );
    }

    #[test]
    fn log_pg_vectors() {
        let lg = |b: &str, x: &str| Numeric::log_pg(&num(b), &num(x)).unwrap().to_text();
        assert_eq!(lg("10", "9.999999999999999999"), "1.000000000000000000");
        assert_eq!(lg("10", "10.00000000000000000"), "1.00000000000000000");
        assert_eq!(lg("10", "10.00000000000000001"), "1.00000000000000000");
        assert_eq!(lg("10", "590489.45235237"), "5.771212144411727");
        assert_eq!(lg("0.99923", "4.58934e34"), "-103611.55579544132");
        assert_eq!(lg("1.000016", "8.452010e18"), "2723830.2877097365");
        // log(1, x): PG's div_var raises 22012 division by zero.
        assert_eq!(
            Numeric::log_pg(&num("1"), &num("10")),
            Err(LogError::DivisionByZero)
        );
    }

    #[test]
    fn power_frac_vectors() {
        let p = |b: &str, e: &str| power_var_frac(&num(b), &num(e)).unwrap().to_text();
        assert_eq!(p("32.1", "9.8"), "580429286790711.10");
        assert_eq!(p("32.1", "-9.8"), "0.000000000000001722862754788209");
        // Smoke-probe cases (PG19 values).
        assert_eq!(p("2", "4.2"), "18.379173679952560");
        assert_eq!(p("4.2", "4.2"), "414.61691860129675");
        assert_eq!(p("10", "0.5"), "3.1622776601683793");
        assert_eq!(
            p("12.3", "-45.6"),
            "0.00000000000000000000000000000000000000000000000001996764828785491"
        );
        // Negative base to a non-integer power: 2201F.
        assert_eq!(
            power_var_frac(&num("-2"), &num("2.5")),
            Err(PowerFracError::NegativeBase)
        );
        // 0 ^ positive fraction: zero with dscale 16.
        assert_eq!(
            power_var_frac(&num("0"), &num("2.5")).unwrap().to_text(),
            "0.0000000000000000"
        );
        // Huge integral exponents that miss the int32 fast path keep
        // their sign through the frac path.
        assert_eq!(
            power_var_frac(&num("-1"), &num("4000000000"))
                .unwrap()
                .to_text(),
            "1.0000000000000000"
        );
        assert_eq!(
            power_var_frac(&num("-1"), &num("4000000001"))
                .unwrap()
                .to_text(),
            "-1.0000000000000000"
        );
    }

    #[test]
    fn taylor_series_exp_small_arg() {
        // exp_var_inner Taylor path directly (|x| <= 0.01, no halving).
        let t = match exp_var_inner(&dec("0.01"), 2, 20) {
            ExpOutcome::Finite(d) => d.to_numeric().unwrap().to_text(),
            _ => panic!("exp(0.01) should be finite"),
        };
        assert_eq!(t, "1.01005016708416805754");
    }

    #[test]
    fn taylor_series_ln_atanh() {
        // ln_var_inner atanh series directly (1.1 needs no sqrt reduction).
        let t = ln_var_inner(&dec("1.1"), 20)
            .unwrap()
            .to_numeric()
            .unwrap()
            .to_text();
        assert_eq!(t, "0.09531017980432486004");
    }

    #[test]
    fn high_dscale_power_ln_regression() {
        // v0.62 regression: conformance INSERT
        //   POWER(numeric '10', LN(ABS(round(val,200))))
        // failed with 22003 because round(val,200) sets dscale=200 and
        // PG's dscale-driven rscale demanded 200-digit intermediates.
        // The i128-backed Numeric honestly narrows the fractional
        // precision (keeping the integer part exact) instead of
        // erroring.
        let v = num("74881");
        let r = v.round_to(200).unwrap();
        assert_eq!(r.dscale, 200);
        let y = r.ln_pg().expect("ln of round(val,200) must succeed");
        // y ≈ 11.223..., narrowed from 200-digit PG scale to i128 range.
        let ten = num("10");
        let p = power_var_frac(&ten, &y).expect("power must succeed");
        // 10^ln(74881) = 10^11.223... ≈ 1.6736e11; the integer part
        // must be exact (narrowing only drops fractional digits).
        let text = p.to_text();
        assert!(
            text.starts_with("167361463828."),
            "expected 10^ln(74881)≈167361463828, got {text}"
        );
    }

    #[test]
    fn taylor_series_terminates() {
        // Adversarial inputs for the Taylor loops: ln just above 1
        // (many atanh terms) and exp at the halving boundary.
        let l = ln_var_inner(&dec("1.0000000001"), 30).unwrap();
        assert!(!l.is_zero());
        let r = exp_var_inner(&dec("0.0100000001"), 10, 30);
        assert!(matches!(r, ExpOutcome::Finite(_)));
    }
}

#[cfg(test)]
mod v063_big_mantissa_tests {
    use super::*;

    fn num(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    #[test]
    fn big_parse_and_render_roundtrip() {
        let n = num("12345678901234567890123456789012345678901234567890");
        assert!(n.is_big());
        assert_eq!(
            n.to_text(),
            "12345678901234567890123456789012345678901234567890"
        );
        // WAL roundtrip: to_text -> parse is exact.
        assert_eq!(Numeric::parse(&n.to_text()).unwrap(), n);
        // Negative big.
        let m = num("-99999999999999999999999999999999999999999");
        assert!(m.is_big());
        assert!(m.unscaled < 0);
        assert_eq!(m.to_text(), "-99999999999999999999999999999999999999999");
    }

    #[test]
    fn big_arithmetic_exact() {
        let a = num("99999999999999999999999999999999999999");
        let b = num("99999999999999999999999999999999999999");
        assert_eq!(
            a.checked_mul(&b).unwrap().to_text(),
            "9999999999999999999999999999999999999800000000000000000000000000000000000001"
        );
        assert_eq!(
            num("100000000000000000000000000000000000000")
                .checked_rem(&num("3"))
                .unwrap()
                .to_text(),
            "1"
        );
        assert_eq!(
            num("-100000000000000000000000000000000000007")
                .checked_rem(&num("3"))
                .unwrap()
                .to_text(),
            "-2"
        );
        // v0.64: PG's mod_var special matrix: finite % ±Infinity is the
        // dividend; infinite dividend (or NaN anywhere) is NaN.
        assert_eq!(
            num("4.2")
                .checked_rem(&Numeric::infinity())
                .unwrap()
                .to_text(),
            "4.2"
        );
        assert_eq!(
            num("-1")
                .checked_rem(&Numeric::neg_infinity())
                .unwrap()
                .to_text(),
            "-1"
        );
        assert_eq!(
            Numeric::infinity()
                .checked_rem(&num("2"))
                .unwrap()
                .to_text(),
            "NaN"
        );
        assert_eq!(
            Numeric::infinity()
                .checked_rem(&Numeric::infinity())
                .unwrap()
                .to_text(),
            "NaN"
        );
        assert_eq!(
            Numeric::nan()
                .checked_rem(&Numeric::infinity())
                .unwrap()
                .to_text(),
            "NaN"
        );
        // Big division at scale (10^39 is big; 10^38 still fits i128).
        assert_eq!(
            num("1000000000000000000000000000000000000000")
                .div_at_scale(&num("3"), 2)
                .unwrap()
                .to_text(),
            "333333333333333333333333333333333333333.33"
        );
        // Small-huge quotient no longer saturates (exact division).
        assert_eq!(
            num("100000000000000000000000000000000000000")
                .div_at_scale(&num("3"), 2)
                .unwrap()
                .to_text(),
            "33333333333333333333333333333333333333.33"
        );
    }

    #[test]
    fn big_ordering_and_equality() {
        let big = num("100000000000000000000000000000000000000");
        let small = num("1");
        assert!(big > small);
        assert!(small < big);
        assert_eq!(big, num("100000000000000000000000000000000000000"));
        assert_ne!(big, num("99999999999999999999999999999999999999"));
        // Big vs zero.
        assert!(big > Numeric::zero());
        assert!(Numeric::zero() < big);
        // Negative big.
        let neg = num("-100000000000000000000000000000000000000");
        assert!(neg < small);
        assert!(neg < big);
    }

    #[test]
    fn big_integral_parity() {
        // 10^39 is even; 10^39+1 is odd.
        assert_eq!(
            integral_parity(&num("1000000000000000000000000000000000000000")),
            Some(false)
        );
        assert_eq!(
            integral_parity(&num("1000000000000000000000000000000000000001")),
            Some(true)
        );
        // Fractional big is not integral.
        assert_eq!(
            integral_parity(&num("1000000000000000000000000000000000000000.5")),
            Some(false)
        );
    }

    #[test]
    fn big_toast_bytes_carry_magnitude() {
        let n = num("12345678901234567890123456789012345678901234567890");
        let b = n.toast_bytes();
        assert_eq!(b.len(), n.toast_len());
        assert!(b.len() > 21);
        // Magnitude rides along as decimal bytes after the header.
        assert!(b.ends_with(b"12345678901234567890123456789012345678901234567890"));
        // Small values keep the 21-byte encoding.
        let s = num("1.5");
        assert_eq!(s.toast_len(), 21);
        assert_eq!(s.toast_bytes().len(), 21);
    }

    #[test]
    fn big_power_int_exact() {
        // (10^40)^2 = 10^80 exactly (big base, integer exponent).
        let base = num("10000000000000000000000000000000000000000");
        assert!(base.is_big());
        let p = base.power_int(2, 0).unwrap();
        assert_eq!(p.to_text(), "1".to_string() + &"0".repeat(80));
        // (10^40)^-1 = 10^-40.
        let q = base.power_int(-1, 0).unwrap();
        assert!(
            q.to_text()
                .starts_with("0.0000000000000000000000000000000000000001")
        );
    }

    #[test]
    fn numeric_limits_still_enforced() {
        // Beyond 131072 integer digits -> None (exec maps to 22003).
        assert!(
            Numeric::from_big(false, BigUint::from_decimal_str(&"9".repeat(131073)), 0, 0)
                .is_none()
        );
        // Exactly at the limit is fine.
        assert!(
            Numeric::from_big(false, BigUint::from_decimal_str(&"9".repeat(131072)), 0, 0)
                .is_some()
        );
    }
}

#[cfg(test)]
mod v067_numeric_edge_tests {
    use super::*;

    fn num(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    fn dec(s: &str) -> BigDec {
        BigDec::from_numeric(&num(s)).unwrap()
    }

    #[test]
    fn div_rem_small_matches_div_rem() {
        // Deterministic pseudo-random dividends against every small
        // divisor class, incl. multi-limb and boundary values.
        let mut x: u64 = 0x243F6A8885A308D3;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..200 {
            let limbs = (next() % 5 + 1) as usize;
            let mut v = BigUint::zero();
            for _ in 0..limbs {
                v.limbs.push((next() % 1_000_000_000) as u32);
            }
            v.normalize();
            let d = (next() % 1_000_000_000 + 1) as u32;
            let (q1, r1) = v.div_rem_small(d);
            let (q2, r2) = v.div_rem(&BigUint::from_u64(d as u64));
            assert_eq!(q1, q2, "quotient mismatch for d={d}");
            assert_eq!(r1, r2.to_u32().unwrap(), "remainder mismatch for d={d}");
            // Quotient * d + r == v.
            let mut check = q1;
            check.mul_small_assign(d as u64);
            check.add_assign(&BigUint::from_u64(r1 as u64));
            assert_eq!(check, v);
        }
        // Zero dividend.
        let (q, r) = BigUint::zero().div_rem_small(7);
        assert!(q.is_zero() && r == 0);
    }

    #[test]
    fn div_rem_knuth_invariant() {
        // v0.90: Knuth Algorithm D differential test. q*v + r == u and
        // r < v uniquely determine (q, r), so checking the invariant on
        // random multi-limb inputs is a complete correctness proof
        // (no reference implementation needed).
        fn xorshift64(x: &mut u64) -> u64 {
            *x ^= *x << 13;
            *x ^= *x >> 7;
            *x ^= *x << 17;
            *x
        }
        let mut x: u64 = 0xB7E151628AED2A6B;
        for _ in 0..300 {
            let mut u = BigUint::zero();
            for _ in 0..(xorshift64(&mut x) % 6 + 1) {
                u.limbs.push((xorshift64(&mut x) % 1_000_000_000) as u32);
            }
            u.normalize();
            if u.is_zero() {
                u.limbs.push(1);
            }
            let mut v = BigUint::zero();
            for _ in 0..(xorshift64(&mut x) % 6 + 1) {
                v.limbs.push((xorshift64(&mut x) % 1_000_000_000) as u32);
            }
            v.normalize();
            if v.is_zero() {
                v.limbs.push(1);
            }
            let (q, r) = u.div_rem(&v);
            // Invariant 1: r < v.
            assert!(
                r.cmp(&v) == std::cmp::Ordering::Less,
                "remainder >= divisor: u={} v={}",
                u.to_decimal_string(),
                v.to_decimal_string()
            );
            // Invariant 2: q * v + r == u.
            let mut check = q.mul(&v);
            check.add_assign(&r);
            assert_eq!(
                check,
                u,
                "q*v+r != u: u={} v={}",
                u.to_decimal_string(),
                v.to_decimal_string()
            );
        }
        // Edge cases: u < v, u == v, exact division, powers of 10,
        // divisor with top limb < B/2 (forces d > 1 normalization),
        // single-limb fast path vs general path agreement.
        let cases = [
            ("1", "999999999999999999"),
            (
                "123456789012345678901234567890",
                "123456789012345678901234567890",
            ),
            ("1000000000000000000000000000000", "3"),
            (
                "999999999999999999999999999999",
                "999999999999999999999999999999",
            ),
            ("123456789", "987654321987654321"),
            ("1000000000000000000", "999999999"),
            ("555555555555555555555555555", "777777777777777777"),
            ("100000000000000000000000000000000000000", "1000000007"),
            ("18446744073709551615", "4294967297"),
            (
                "99999999999999999999999999999999999999",
                "1000000000000000003",
            ),
        ];
        for (us, vs) in cases {
            let u = BigUint::from_decimal_str(us);
            let v = BigUint::from_decimal_str(vs);
            let (q, r) = u.div_rem(&v);
            assert!(
                r.cmp(&v) == std::cmp::Ordering::Less,
                "remainder >= divisor for {us}/{vs}"
            );
            let mut check = q.mul(&v);
            check.add_assign(&r);
            assert_eq!(check, u, "q*v+r != u for {us}/{vs}");
        }
        // Cross-check against Python-style big-int truth for a few
        // hand-computed values.
        let (q, r) = BigUint::from_decimal_str("1000000000000000000000000000000")
            .div_rem(&BigUint::from_decimal_str("3"));
        assert_eq!(q.to_decimal_string(), "333333333333333333333333333333");
        assert_eq!(r.to_decimal_string(), "1");
        let (q, r) = BigUint::from_decimal_str("123456789012345678901234567890")
            .div_rem(&BigUint::from_decimal_str("987654321"));
        assert_eq!(q.to_decimal_string(), "124999998873437499901");
        assert_eq!(r.to_decimal_string(), "574845669");
    }

    /// v0.90: test-only copy of the pre-v0.90 bit-by-bit `div_rem`
    /// (binary long division). Used for differential testing against
    /// the Knuth Algorithm D replacement.
    fn div_rem_bitwise_old(u: &BigUint, v: &BigUint) -> (BigUint, BigUint) {
        debug_assert!(!v.is_zero());
        if u.cmp(v) == std::cmp::Ordering::Less {
            return (BigUint::zero(), u.clone());
        }
        // Dividend bits, LSB-first: bit = limbs[0] & 1, then halve.
        let mut tmp = u.clone();
        let mut bits_lsb = Vec::new();
        while !tmp.is_zero() {
            bits_lsb.push(tmp.limbs[0] & 1 == 1);
            tmp.div_small_assign(2);
        }
        let mut q = BigUint::zero();
        let mut r = BigUint::zero();
        for &b in bits_lsb.iter().rev() {
            r.mul_small_assign(2);
            if b {
                r.add_small_assign(1);
            }
            q.mul_small_assign(2);
            if r.cmp(v) != std::cmp::Ordering::Less {
                r.sub_assign(v);
                q.add_small_assign(1);
            }
        }
        (q, r)
    }

    #[test]
    fn div_rem_knuth_matches_bitwise_differential() {
        // v0.90: differential test — the new Knuth Algorithm D
        // implementation must produce bit-identical (q, r) to the old
        // bit-by-bit algorithm on random multi-limb inputs, including
        // cases that exercise qhat correction and the add-back step.
        fn xorshift64(x: &mut u64) -> u64 {
            *x ^= *x << 13;
            *x ^= *x >> 7;
            *x ^= *x << 17;
            *x
        }
        let mut x: u64 = 0xDEADBEEFCAFEBABE;
        for i in 0..200 {
            // Vary limb counts to hit normalization (d>1) and
            // qhat-correction paths.
            let n_limbs = (xorshift64(&mut x) % 5 + 1) as usize;
            let m_limbs = (xorshift64(&mut x) % 4 + 1) as usize;
            let mut u = BigUint::zero();
            for _ in 0..n_limbs {
                // Include edge values: 0, B-1, and values that force
                // qhat to be too large.
                let limb = match xorshift64(&mut x) % 10 {
                    0 => 0,
                    1 => 999_999_999,
                    2 => 999_999_998, // forces qhat correction
                    _ => (xorshift64(&mut x) % 1_000_000_000) as u32,
                };
                u.limbs.push(limb);
            }
            u.normalize();
            if u.is_zero() {
                u.limbs.push(1);
            }
            let mut v = BigUint::zero();
            for _ in 0..m_limbs {
                let limb = match xorshift64(&mut x) % 10 {
                    0 => 1, // small divisor
                    1 => 999_999_999,
                    2 => 500_000_000, // top limb < B/2, forces d>1
                    _ => (xorshift64(&mut x) % 1_000_000_000) as u32,
                };
                v.limbs.push(limb);
            }
            v.normalize();
            if v.is_zero() {
                v.limbs.push(1);
            }
            // Ensure u >= v for interesting cases (else both return
            // (0, u) trivially).
            if u.cmp(&v) == std::cmp::Ordering::Less {
                std::mem::swap(&mut u, &mut v);
            }
            let (q_new, r_new) = u.div_rem(&v);
            let (q_old, r_old) = div_rem_bitwise_old(&u, &v);
            assert_eq!(
                q_new,
                q_old,
                "quotient mismatch on iter {i}: u={} v={}",
                u.to_decimal_string(),
                v.to_decimal_string()
            );
            assert_eq!(
                r_new,
                r_old,
                "remainder mismatch on iter {i}: u={} v={}",
                u.to_decimal_string(),
                v.to_decimal_string()
            );
        }
    }

    #[test]
    fn giant_lcm_division_paths_are_fast_and_exact() {
        // The test25 scenario: 131072-digit dividend, tiny gcd.
        // The old bit-by-bit div_rem hung here (>20s); the single-limb
        // path is O(n).
        let big = BigDec {
            neg: false,
            mag: BigUint::from_decimal_str(&("9".repeat(131072))),
            scale: 0,
        };
        let two = BigDec {
            neg: false,
            mag: BigUint::from_u64(2),
            scale: 0,
        };
        let one = BigDec {
            neg: false,
            mag: BigUint::from_u64(1),
            scale: 0,
        };
        assert_eq!(big.rem(&two).mag.to_u32(), Some(1));
        let q = big.div_exact(&one).expect("exact division by 1");
        assert_eq!(q.mag.decimal_digits(), 131072);
        // A 131072-digit gcd result is a legal numeric (past i128).
        let n = Numeric::from_bigdec(&q, 0).expect("within 131072-digit limit");
        assert_eq!(n.to_text().len(), 131072);
    }

    #[test]
    fn div_exact_overflow_short_circuit() {
        // Quotient guaranteed past PG's 131072-digit format limit ->
        // None without running the division (exec maps to 22003).
        let huge = BigDec {
            neg: false,
            mag: BigUint::from_decimal_str(&("9".repeat(131073))),
            scale: 0,
        };
        let one = BigDec {
            neg: false,
            mag: BigUint::from_u64(1),
            scale: 0,
        };
        assert!(huge.div_exact(&one).is_none());
        // Exactly at the limit still divides.
        let at_limit = BigDec {
            neg: false,
            mag: BigUint::from_decimal_str(&("9".repeat(131072))),
            scale: 0,
        };
        assert!(at_limit.div_exact(&one).is_some());
    }

    #[test]
    fn exp_pg19_overflow_guard_is_6000() {
        // PG19: |x| >= NUMERIC_MAX_RESULT_SCALE * 3 = 6000 overflows;
        // the old 3000 guard wrongly errored exp(3000..6000).
        match exp_var_inner(&dec("3000"), 0, 0) {
            ExpOutcome::Finite(_) => {}
            o => panic!("exp(3000) must be finite under PG19, got {o:?}"),
        }
        assert!(matches!(
            exp_var_inner(&dec("6000"), 0, 0),
            ExpOutcome::Overflow
        ));
        assert!(matches!(
            exp_var_inner(&dec("-6000"), 0, 0),
            ExpOutcome::Underflow
        ));
        // The test18 case: exp(1000) is a finite 435-digit value.
        match exp_var_inner(&dec("1000"), 0, 16) {
            ExpOutcome::Finite(d) => {
                let t = Numeric::from_bigdec_exact(&d).unwrap().to_text();
                assert!(t.starts_with("1970071114017046993888879352243323125"));
                assert_eq!(t.split('.').next().unwrap().len(), 435);
            }
            o => panic!("exp(1000) must be finite, got {o:?}"),
        }
    }
}
