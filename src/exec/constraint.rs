// v1.78 mechanical split: moved verbatim from src/exec.rs (3621-4477).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ============================================================================
// v0.9: constraint enforcement (NOT NULL / CHECK / FOREIGN KEY / DEFAULT).
// ============================================================================

/// Owned copy of a table's constraint metadata, so checks can run while
/// `eng` is mutably borrowed for expression evaluation.
#[derive(Clone)]
pub(crate) struct TableMeta {
    pub(crate) columns: Vec<(String, ColType)>,
    /// v0.84: named composite type per column, parallel to `columns`
    /// (`Some(name)` iff the ColType is `Composite`).
    pub(crate) composite_types: Vec<Option<String>>,
    /// v0.85: domain name per column, parallel to `columns`
    /// (`Some(d)` iff the column was declared with domain type `d`).
    pub(crate) domain_types: Vec<Option<String>>,
    /// v2.50: enum type name per column, parallel to `columns`.
    pub(crate) enum_types: Vec<Option<String>>,
    /// v1.93: declared bit typmod per column, parallel to `columns`.
    pub(crate) bit_typmods: Vec<Option<(i32, bool)>>,
    /// v2.53: declared timestamp precision per column, parallel
    /// to `columns`.
    pub(crate) ts_typmods: Vec<Option<i32>>,
    /// v0.85: iff `domain_types[i]` is `Some` and the column was
    /// declared as `d[]`: the domain applies per array element.
    pub(crate) domain_elem: Vec<bool>,
    pub(crate) not_null: Vec<bool>,
    pub(crate) defaults: Vec<Option<DefaultExpr>>,
    pub(crate) checks: Vec<CheckDef>,
    pub(crate) pkey: Option<UniqueDef>,
    pub(crate) fks: Vec<FkDef>,
    /// v2.03: generated columns, parallel to `columns`.
    pub(crate) gen_cols: Vec<Option<(crate::sql::Expr, bool)>>,
    /// v2.28: identity kinds, parallel to `columns` (0 / b'a' / b'd'),
    /// normalized to full length by `TableMeta::of`.
    pub(crate) identity: Vec<u8>,
    /// v2.56: the table's OID (`pg_class.oid`), for evaluating
    /// `tableoid` inside generation expressions.
    pub(crate) oid: u32,
}

impl TableMeta {
    pub(crate) fn of(t: &Table) -> Self {
        TableMeta {
            columns: t.columns.clone(),
            composite_types: t.composite_types.clone(),
            domain_types: t.domain_types.clone(),
            enum_types: t.enum_types.clone(),
            bit_typmods: t.bit_typmods.clone(),
            ts_typmods: t.ts_typmods.clone(),
            domain_elem: t.domain_elem.clone(),
            not_null: t.not_null.clone(),
            defaults: t.defaults.clone(),
            checks: t.checks.clone(),
            pkey: t.pkey.clone(),
            fks: t.fks.clone(),
            gen_cols: t.gen_cols.clone(),
            identity: (0..t.columns.len()).map(|i| t.identity_at(i)).collect(),
            oid: t.oid,
        }
    }

    pub(crate) fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|(n, _)| n == name)
    }
}

/// Evaluate a column DEFAULT to a value of the column's type.
pub(crate) fn eval_default(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    d: &DefaultExpr,
    ctype: &ColType,
    cname: &str,
) -> Result<Value, ExecError> {
    match d {
        DefaultExpr::Lit(lit) => coerce_literal(lit, ctype, cname),
        DefaultExpr::Nextval(seq) => {
            let v = seq_nextval(eng, snap, own, session, role, seq)?;
            coerce_value(Value::BigInt(v), ctype, cname)
        }
        DefaultExpr::Expr(e) => {
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng,
                snap,
                own,
                all_xids: vec![own],
                session,
                role,
                // v0.17: DML-only helper — INSERT/UPDATE/DELETE are
                // statement-blocked when read-only, so this is false.
                read_only: false,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: Vec::new(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                hashed_in: Rc::new(RefCell::new(Vec::new())),
                pending_updates: None,
                write: None,
            };
            let v = eval_expr(&mut q, &[], e)?;
            coerce_value(v, ctype, cname)
        }
    }
}

/// v0.85: enforce a domain's constraints on a finished value (PG19
/// `coerce_to_domain` / `domain_check`). The checks run only on the
/// fully reconstructed container value — never on partial subfield
/// assignments. TRUE and NULL pass; only FALSE violates (23514),
/// matching the table CHECK semantics. `is_elem` marks the
/// array-of-domain case: each array element is checked as a domain
/// value (a NULL array passes whole).
pub(crate) fn check_domain_value(
    q: &mut Q,
    dname: &str,
    value: &Value,
    is_elem: bool,
) -> Result<Value, ExecError> {
    let dom = q
        .eng
        .db
        .types
        .get(dname)
        .and_then(|st| st.domain.clone())
        .ok_or_else(|| exec_err("42704", format!("type \"{}\" does not exist", dname)))?;
    if is_elem {
        // Array of domain: check each element against the domain.
        match value {
            Value::Null => return Ok(Value::Null),
            Value::Array(a) => {
                // v2.40: when the domain's base is itself an array
                // type (dposinta AS posint[]), each element must be
                // an array value — PG19 rejects a scalar element
                // with 42804 ("column is of type dposinta[] but
                // expression is of type integer[]"). The flattened
                // element list of a nested constructor reaches here
                // as scalars; before the constructor learned to
                // build well-formed nested arrays the malformed
                // value failed the assignment type check upstream,
                // so this shape rule restores that rejection.
                if dom.array_base {
                    for e in &a.elems {
                        if !matches!(e, Value::Array(_) | Value::Null) {
                            return Err(exec_err(
                                "42804",
                                format!("value for domain {} must be an array value", dname),
                            ));
                        }
                    }
                }
                // v2.45: keep each element's coerced value (a
                // typmod-carrying domain transforms its elements;
                // the checked-but-uncoerced array is not PG's
                // result).
                let mut a2 = (**a).clone();
                for (slot, e) in a2.elems.iter_mut().zip(a.elems.iter()) {
                    *slot = check_domain_value(q, dname, e, false)?;
                }
                return Ok(Value::Array(Box::new(a2)));
            }
            _ => {}
        }
    }
    if matches!(value, Value::Null) {
        if dom.not_null {
            return Err(exec_err(
                "23502",
                format!("value for domain {} violates not-null constraint", dname),
            ));
        }
        // PG19 still enforces inner domains' NOT NULL on nulls.
        if let Some(inner) = &dom.base_domain {
            check_domain_value(q, inner, value, false)?;
        }
        // v2.54 fix round: PG19 domain_check evaluates the domain's
        // CHECK constraints on NULL values too — a check that
        // returns FALSE for NULL (e.g. `VALUE IS DISTINCT FROM
        // NULL`) rejects the null (23514); a check returning NULL
        // passes, like any other value. The early return here used
        // to skip the checks entirely, so `null::inotnull` and
        // `INSERT INTO dom_table VALUES (null)` wrongly succeeded.
        run_domain_checks(q, &dom, dname, value)?;
        return Ok(Value::Null);
    }
    // Domain over domain: the inner domain's constraints run first
    // (PG19 checks innermost first). v2.45: the inner call's coerced
    // value becomes the value — a typmod on the inner domain
    // transforms it, and PG's result is the coerced one.
    let inner_coerced: Value;
    let value = if let Some(inner) = &dom.base_domain {
        inner_coerced = check_domain_value(q, inner, value, false)?;
        &inner_coerced
    } else {
        value
    };
    // v1.92: a bit(n) / bit varying(n) domain typmod — ColType::Bit
    // is typmod-free in this engine, so the domain carries the
    // typmod and it is enforced here, before the CHECKs (PG coerces
    // to the domain type ahead of running its checks).
    if let (Some((n, varying)), Value::BitString(bs)) = (dom.bit_typmod, value) {
        super::json::sj_check_bit_len(bs.bitlen, n, varying)?;
    }
    // v2.45: a numeric(p,s) domain typmod — for a domain over an
    // array of numeric the ColType drops it, so the domain carries
    // it and the coercion happens here, before the CHECKs (PG's
    // coerce_to_domain applies the base typmod the same way). The
    // coerced value is what the CHECKs see and what is returned.
    let coerced_holder: Value;
    let value = if let Some(tm) = dom.numeric_typmod {
        match value {
            Value::Numeric(n) => {
                coerced_holder =
                    Value::Numeric(super::dml::apply_numeric_typmod(n.clone(), Some(tm))?);
                &coerced_holder
            }
            Value::Array(a) if a.elem == crate::storage::ArrayElem::Numeric => {
                let mut a2 = (**a).clone();
                for e in &mut a2.elems {
                    if let Value::Numeric(n) = e {
                        *e = Value::Numeric(super::dml::apply_numeric_typmod(n.clone(), Some(tm))?);
                    }
                }
                coerced_holder = Value::Array(Box::new(a2));
                &coerced_holder
            }
            _ => value,
        }
    } else {
        value
    };
    // v2.54 fix round: a char/varchar typmod of the base — for a
    // domain over an array of varchar(n)/char(n) the ColType drops
    // the element typmod, so the domain carries it and the coercion
    // happens here, before the CHECKs (PG's coerce_to_domain applies
    // the base typmod the same way). Scalar bases carry the typmod
    // in the ColType and mostly arrive pre-coerced; applying the
    // assignment cast again is a no-op for them. Overlong non-blank
    // excess is 22001 ("value too long for type character
    // varying(n)") — this is what rejects the domarrtest 'toolong'
    // element for `domainchar4arr varchar(4)[2][3]`.
    let char_coerced_holder: Value;
    let value = if let Some((n, varying)) = dom.char_typmod {
        let target = if varying {
            ColType::Varchar(Some(n))
        } else {
            ColType::Char(Some(n))
        };
        match value {
            Value::Text(_) | Value::BpChar(_) => {
                char_coerced_holder = super::cast::eval_assign_cast(value, &target)?;
                &char_coerced_holder
            }
            Value::Array(a)
                if matches!(
                    a.elem,
                    crate::storage::ArrayElem::Varchar | crate::storage::ArrayElem::Char
                ) =>
            {
                let mut a2 = (**a).clone();
                for e in &mut a2.elems {
                    if matches!(e, Value::Text(_) | Value::BpChar(_)) {
                        *e = super::cast::eval_assign_cast(e, &target)?;
                    }
                }
                char_coerced_holder = Value::Array(Box::new(a2));
                &char_coerced_holder
            }
            _ => value,
        }
    } else {
        value
    };
    // This domain's CHECKs see a one-column scope named `value` (PG19's
    // VALUE pseudo-column).
    run_domain_checks(q, &dom, dname, value)?;
    Ok(value.clone())
}

/// v0.85: evaluate one domain's CHECK constraints against one value
/// (PG19 domain_check). Only a FALSE result violates (23514); TRUE
/// and NULL pass. Runs for NULL values as well as non-null ones —
/// PG evaluates domain checks with a NULL datum, which is what makes
/// `CHECK (VALUE IS DISTINCT FROM NULL)` domains reject nulls.
fn run_domain_checks(
    q: &mut Q,
    dom: &crate::storage::DomainDef,
    dname: &str,
    value: &Value,
) -> Result<(), ExecError> {
    for c in &dom.checks {
        let schema = vec![QCol {
            qual: String::new(),
            name: "value".to_string(),
            ty: dom.base.clone(),
            hidden: false,
            src_ord: 0,
        }];
        let frame = Scope {
            schema: &schema,
            row: std::slice::from_ref(value),
            prov: None,
        };
        let result = eval_expr(q, &[frame], &c.expr)?;
        if matches!(result, Value::Bool(false)) {
            return Err(exec_err(
                "23514",
                format!(
                    "value for domain {} violates check constraint \"{}\"",
                    dname, c.name
                ),
            ));
        }
    }
    Ok(())
}

/// v0.97: the domain name for a `pg_typeof(arg)` argument that is
/// statically domain-typed (PG19 resolves `pg_typeof` at parse
/// analysis and reports the domain, not the base type). Handles
/// `pg_typeof('x'::d)` (a `CastNamed` to a domain) and
/// `pg_typeof(col)` where the column resolves through the scope
/// chain to a table with a domain-typed column (best-effort: table
/// aliases do not resolve to the base table, so those fall back to
/// the base type). Returns None otherwise — the caller falls back
/// to the value's type name.
pub(crate) fn pg_typeof_domain_name(q: &Q, scopes: &[Scope], arg: &Expr) -> Option<String> {
    let is_domain = |n: &str| q.eng.db.find_type(n).is_some_and(|st| st.domain.is_some());
    match arg {
        Expr::CastNamed { name, .. } => is_domain(name).then(|| name.clone()),
        Expr::Column { table, name: col } => {
            let (si, ci) = resolve_col(scopes, table.as_deref(), col).ok()?;
            let qual = scopes[si].schema[ci].qual.clone();
            let t = q.eng.db.find_table(&qual, q.snap, &q.all_xids, q.session)?;
            let idx = t.columns.iter().position(|(n, _)| n == col)?;
            t.domain_types.get(idx).and_then(Clone::clone)
        }
        _ => None,
    }
}

/// v0.85: coerce a record value to a named composite by position
/// (PG19 assignment coercion): record field `i` goes to composite
/// field `i`, each coerced to the field's type; missing fields become
/// NULL and extras are dropped. Used for bare `ROW(...)` values
/// assigned to composite (or domain-over-composite) columns.
pub(crate) fn coerce_record_to_composite(
    eng: &Engine,
    rec: &[(String, Value)],
    tname: &str,
) -> Result<Value, ExecError> {
    let st = eng
        .db
        .types
        .get(tname)
        .ok_or_else(|| exec_err("42704", format!("type \"{}\" does not exist", tname)))?;
    let cdef = st.composite.clone().ok_or_else(|| {
        exec_err(
            "0A000",
            format!("type \"{}\" is not a composite type", tname),
        )
    })?;
    let mut out: Vec<(String, Value)> = Vec::with_capacity(cdef.len());
    for (i, (fname, fty, _nested)) in cdef.iter().enumerate() {
        let fv = rec
            .get(i)
            .map(|(_, val)| val.clone())
            .unwrap_or(Value::Null);
        let cv = eval_cast(&fv, fty.clone())?;
        out.push((fname.clone(), cv));
    }
    Ok(Value::Record(out))
}

/// v0.85: after the ordinary assignment coercion, a record value
/// assigned to a composite (or domain-over-composite) column is
/// coerced by position. Non-record values pass through unchanged.
pub(crate) fn coerce_assign_composite(
    eng: &Engine,
    v: Value,
    comp: Option<&str>,
) -> Result<Value, ExecError> {
    match (v, comp) {
        (Value::Record(rec), Some(tname)) => coerce_record_to_composite(eng, &rec, tname),
        // v1.88: stamp the user range type's name onto values stored
        // in a column of that type (so pg_typeof / output naming
        // matches PG).
        (Value::Range(mut r), Some(tname)) => {
            if eng.db.find_type(tname).and_then(|st| st.range) == Some((r.elem, false)) {
                r.name = Some(tname.to_string());
            }
            Ok(Value::Range(r))
        }
        (Value::Multirange(mut m), Some(tname)) => {
            if eng.db.find_type(tname).and_then(|st| st.range) == Some((m.elem, true)) {
                m.name = Some(tname.to_string());
            }
            Ok(Value::Multirange(m))
        }
        (v, _) => Ok(v),
    }
}

/// v0.85: the DEFAULT for a domain-typed column with no column-level
/// DEFAULT: the domain's own DEFAULT (PG19 falls back to it). Does not
/// apply to `d[]` columns (the array column's type is not the domain).
pub(crate) fn domain_default<'e>(
    eng: &'e Engine,
    meta: &TableMeta,
    ci: usize,
) -> Option<&'e DefaultExpr> {
    if meta.domain_elem.get(ci).copied().unwrap_or(false) {
        return None;
    }
    let dname = meta.domain_types.get(ci)?.as_deref()?;
    eng.db.find_type(dname)?.domain.as_ref()?.default.as_ref()
}

/// NOT NULL + CHECK validation for a fully-built row (INSERT / UPDATE /
/// cascades writes). SQLSTATEs 23502 / 23514, like Postgres.
/// v0.85: domain CHECKs are enforced here too, on the finished row
/// (PG19 checks domain constraints during value coercion, before the
/// table's own CHECK constraints).

/// v2.03: materialize generated columns into `values` (PG19
/// ExecComputeStoredGenerated; virtual columns are materialized the
/// same way in this engine). Each generated expression evaluates
/// against the row's other columns; generated columns may reference
/// earlier generated columns, so evaluate in column order and write
/// back as we go.
#[allow(clippy::too_many_arguments)]

/// v2.03: PG19 generation-expression validity (heap.c cookDefault +
/// parse_agg/parse_expr EXPR_KIND_GENERATED_COLUMN), enforced at
/// CREATE TABLE: only immutable expressions over the table's own
/// non-generated columns. Without this, an expression the s-expr
/// codec cannot represent (e.g. an aggregate) would be stored and
/// then fail WAL replay on every restart.
/// v2.56: the user-defined type name recorded for column `i` of a
/// def/meta shape (domain first, then composite, then enum), if any.
/// PG19 treats every named (non-builtin) type alike for the virtual
/// generated-column restrictions.
pub(crate) fn named_type_at(
    domain_types: &[Option<String>],
    composite_types: &[Option<String>],
    enum_types: &[Option<String>],
    i: usize,
) -> Option<String> {
    domain_types
        .get(i)
        .cloned()
        .flatten()
        .or_else(|| composite_types.get(i).cloned().flatten())
        .or_else(|| enum_types.get(i).cloned().flatten())
}

pub(crate) fn validate_generated_columns(
    eng: &Engine,
    def: &crate::sql::TableDef,
) -> Result<(), ExecError> {
    for (i, g) in def.gen_cols.iter().enumerate() {
        let Some((expr, stored)) = g else { continue };
        let named: Vec<Option<String>> = (0..def.columns.len())
            .map(|j| named_type_at(&def.domain_types, &def.composite_types, &def.enum_types, j))
            .collect();
        let _ = i;
        gen_expr_walk(eng, &def.columns, &def.gen_cols, &named, !stored, expr)?;
    }
    Ok(())
}

/// v2.47: validate one generation expression against an existing
/// table's shape (ALTER TABLE ADD COLUMN ... GENERATED): the same
/// rules as CREATE (own non-generated columns only, immutable
/// functions only), with `gen_cols` describing the post-ADD shape.
/// v2.56: `named` carries the per-column user-defined type names and
/// `virt` the new column's kind (virtual columns face the extra
/// PG19 user-defined type/function bans).
pub(crate) fn validate_generated_expr_for_add(
    eng: &Engine,
    columns: &[(String, crate::sql::ColType)],
    gen_cols: &[Option<(Expr, bool)>],
    named: &[Option<String>],
    virt: bool,
    expr: &Expr,
) -> Result<(), ExecError> {
    gen_expr_walk(eng, columns, gen_cols, named, virt, expr)
}

/// v2.56: PG19's virtual generated-column type restrictions
/// (heap.c CheckAttributeType): a VIRTUAL generated column may not
/// have a domain type, nor any other user-defined type. `domain` is
/// the column's recorded domain; `named` its recorded named type
/// (composite / enum / range / rowtype). Stored columns are exempt.
pub(crate) fn check_virtual_gen_col_type(
    eng: &Engine,
    col: &str,
    domain: Option<&str>,
    named: Option<&str>,
) -> Result<(), ExecError> {
    if domain.is_some() {
        return Err(exec_err(
            "0A000",
            format!(
                "virtual generated column \"{}\" cannot have a domain type",
                col
            ),
        ));
    }
    if let Some(n) = named {
        // A name that resolves to a builtin type (oid, varchar,
        // ...) is not user-defined — the parser records such
        // columns through the named channel too.
        if crate::sql::coltype_by_name(n.rsplit('.').next().unwrap_or(n)).is_ok() {
            return Ok(());
        }
        // A named type that is itself a domain (recorded through
        // the composite channel) takes the domain message.
        if eng.db.find_type(n).is_some_and(|st| st.domain.is_some()) {
            return Err(exec_err(
                "0A000",
                format!(
                    "virtual generated column \"{}\" cannot have a domain type",
                    col
                ),
            ));
        }
        return Err(exec_err_detail(
            "0A000",
            format!(
                "virtual generated column \"{}\" cannot have a user-defined type",
                col
            ),
            "Virtual generated columns that make use of user-defined types are not yet supported.",
        ));
    }
    Ok(())
}

/// v2.56: PG19 — UNIQUE / PRIMARY KEY constraints may not include
/// a VIRTUAL generated column (indexcmds.c, 0A000). Stored
/// generated columns are fine.
pub(crate) fn check_unique_gen_columns(
    columns: &[(String, crate::sql::ColType)],
    gen_cols: &[Option<(Expr, bool)>],
    key: &crate::sql::UniqueDef,
    is_pkey: bool,
) -> Result<(), ExecError> {
    for c in &key.cols {
        let Some(p) = columns
            .iter()
            .position(|(cn, _)| cn.eq_ignore_ascii_case(c))
        else {
            continue;
        };
        if let Some((_, false)) = gen_cols.get(p).and_then(|g| g.as_ref()) {
            return Err(exec_err(
                "0A000",
                if is_pkey {
                    "primary keys on virtual generated columns are not supported".to_string()
                } else {
                    "unique constraints on virtual generated columns are not supported".to_string()
                },
            ));
        }
    }
    Ok(())
}

/// v2.56: PG19 tablecmds.c — a foreign key containing ANY generated
/// column rejects the CASCADE / SET NULL / SET DEFAULT actions
/// (42601, checked first); a foreign key on a VIRTUAL generated
/// column is banned outright (0A000). Stored generated columns with
/// NO ACTION / RESTRICT are fine.
pub(crate) fn check_fk_gen_columns(
    columns: &[(String, crate::sql::ColType)],
    gen_cols: &[Option<(Expr, bool)>],
    fk: &crate::sql::FkDef,
) -> Result<(), ExecError> {
    let mut any_virtual = false;
    let mut any_gen = false;
    for c in &fk.cols {
        let Some(p) = columns
            .iter()
            .position(|(cn, _)| cn.eq_ignore_ascii_case(c))
        else {
            continue;
        };
        if let Some((_, stored)) = gen_cols.get(p).and_then(|g| g.as_ref()) {
            any_gen = true;
            if !*stored {
                any_virtual = true;
            }
        }
    }
    if !any_gen {
        return Ok(());
    }
    use crate::sql::FkAction;
    if matches!(
        fk.on_update,
        FkAction::Cascade | FkAction::SetNull | FkAction::SetDefault
    ) {
        return Err(exec_err(
            "42601",
            "invalid ON UPDATE action for foreign key constraint containing generated column",
        ));
    }
    if matches!(
        fk.on_delete,
        FkAction::Cascade | FkAction::SetNull | FkAction::SetDefault
    ) {
        return Err(exec_err(
            "42601",
            "invalid ON DELETE action for foreign key constraint containing generated column",
        ));
    }
    if any_virtual {
        return Err(exec_err(
            "0A000",
            "foreign key constraints on virtual generated columns are not supported",
        ));
    }
    Ok(())
}

/// v2.56: PG19 tablecmds.c — a partition key may not reference a
/// generated column of either kind, directly, inside an expression,
/// or via a whole-row reference (0A000 with DETAIL).
pub(crate) fn check_partition_key_gen_columns(
    def: &crate::sql::TableDef,
    table_name: &str,
) -> Result<(), ExecError> {
    let Some(p) = &def.partition else {
        return Ok(());
    };
    if p.parent.is_some() {
        return Ok(());
    }
    let leaf = table_name.rsplit('.').next().unwrap_or(table_name);
    for k in &p.keys {
        match k {
            crate::sql::PartitionKeyDef::Column(cname, _) => {
                if let Some(pos) = def
                    .columns
                    .iter()
                    .position(|(cn, _)| cn.eq_ignore_ascii_case(cname))
                {
                    if def.gen_cols.get(pos).is_some_and(|g| g.is_some()) {
                        return Err(exec_err_detail(
                            "0A000",
                            "cannot use generated column in partition key",
                            format!("Column \"{}\" is a generated column.", def.columns[pos].0),
                        ));
                    }
                }
            }
            crate::sql::PartitionKeyDef::Expr(e, _) => {
                let mut refs = Vec::new();
                crate::sql::collect_col_refs(e, &mut refs);
                for (qual, r) in &refs {
                    // A bare reference to the table itself is a
                    // whole-row reference: it covers every column,
                    // generated ones included.
                    if qual.is_none()
                        && r.eq_ignore_ascii_case(leaf)
                        && !def.columns.iter().any(|(cn, _)| cn.eq_ignore_ascii_case(r))
                    {
                        if let Some((cn, _)) = def
                            .columns
                            .iter()
                            .zip(def.gen_cols.iter())
                            .find(|(_, g)| g.is_some())
                            .map(|(c, _)| c)
                        {
                            return Err(exec_err_detail(
                                "0A000",
                                "cannot use generated column in partition key",
                                format!("Column \"{}\" is a generated column.", cn),
                            ));
                        }
                    }
                    if let Some(pos) = def
                        .columns
                        .iter()
                        .position(|(cn, _)| cn.eq_ignore_ascii_case(r))
                    {
                        if def.gen_cols.get(pos).is_some_and(|g| g.is_some()) {
                            return Err(exec_err_detail(
                                "0A000",
                                "cannot use generated column in partition key",
                                format!("Column \"{}\" is a generated column.", def.columns[pos].0),
                            ));
                        }
                    }
                }
                // WholeRow nodes are not column refs; walk for them.
                let mut wr = false;
                super::eval::walk_expr(e, &mut |x| {
                    if matches!(x, Expr::WholeRow { .. }) {
                        wr = true;
                    }
                });
                if wr {
                    if let Some((cn, _)) = def
                        .columns
                        .iter()
                        .zip(def.gen_cols.iter())
                        .find(|(_, g)| g.is_some())
                        .map(|(c, _)| c)
                    {
                        return Err(exec_err_detail(
                            "0A000",
                            "cannot use generated column in partition key",
                            format!("Column \"{}\" is a generated column.", cn),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// v2.56: the full PG19 virtual generated-column restriction set
/// for a CREATE TABLE definition (after LIKE/INHERITS expansion):
/// per-column type bans, UNIQUE/PK bans, FK action + virtual bans,
/// and the partition-key ban. The expression-level bans (user
/// functions / user types / tableoid) live in gen_expr_walk.
pub(crate) fn validate_virtual_gen_restrictions(
    eng: &Engine,
    def: &crate::sql::TableDef,
    table_name: &str,
) -> Result<(), ExecError> {
    for (i, g) in def.gen_cols.iter().enumerate() {
        let Some((_, stored)) = g else { continue };
        if *stored {
            continue;
        }
        let (col, _) = &def.columns[i];
        let domain = def.domain_types.get(i).cloned().flatten();
        let named = named_type_at(&def.domain_types, &def.composite_types, &def.enum_types, i);
        // The domain message wins when the column is domain-typed;
        // named_type_at already prefers the domain slot, so pass
        // the composite/enum name only when there is no domain.
        let named = if domain.is_some() { None } else { named };
        check_virtual_gen_col_type(eng, col, domain.as_deref(), named.as_deref())?;
    }
    if let Some(pk) = &def.pkey {
        check_unique_gen_columns(&def.columns, &def.gen_cols, pk, true)?;
    }
    for u in &def.uniques {
        check_unique_gen_columns(&def.columns, &def.gen_cols, u, false)?;
    }
    for fk in &def.fks {
        check_fk_gen_columns(&def.columns, &def.gen_cols, fk)?;
    }
    check_partition_key_gen_columns(def, table_name)?;
    Ok(())
}

const GEN_SYSTEM_COLS: [&str; 6] = ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"];

/// v2.56: PG19's "generation expression uses user-defined type"
/// (heap.c, 0A000 with the virtual-columns DETAIL).
fn gen_uses_user_type_err() -> ExecError {
    exec_err_detail(
        "0A000",
        "generation expression uses user-defined type",
        "Virtual generated columns that make use of user-defined types are not yet supported.",
    )
}

fn gen_expr_walk(
    eng: &Engine,
    columns: &[(String, crate::sql::ColType)],
    gen_cols: &[Option<(Expr, bool)>],
    named: &[Option<String>],
    virt: bool,
    e: &Expr,
) -> Result<(), ExecError> {
    match e {
        Expr::Column { table: qual, name } => {
            let lname = name.to_lowercase();
            // v2.56: PG19 allows `tableoid` in generation
            // expressions (parse_relation.c); every other system
            // column is 42P10.
            if lname == "tableoid" && qual.is_none() {
                return Ok(());
            }
            if GEN_SYSTEM_COLS.contains(&lname.as_str()) {
                return Err(exec_err(
                    "42P10",
                    format!(
                        "cannot use system column \"{}\" in column generation expression",
                        name
                    ),
                ));
            }
            if qual.is_some() {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" does not exist", name),
                ));
            }
            match columns
                .iter()
                .position(|(cn, _)| cn.eq_ignore_ascii_case(name))
            {
                None => Err(exec_err(
                    "42703",
                    format!("column \"{}\" does not exist", name),
                )),
                Some(p) if gen_cols.get(p).is_some_and(|g| g.is_some()) => Err(exec_err(
                    "42P10",
                    format!(
                        "cannot use generated column \"{}\" in column generation expression",
                        name
                    ),
                )),
                // v2.56: a VIRTUAL generation expression may not
                // reference a column of user-defined type (heap.c).
                // Builtin type names recorded through the named
                // channel (oid & friends) do not count.
                Some(p)
                    if virt
                        && named.get(p).is_some_and(|n| {
                            n.as_ref().is_some_and(|n| {
                                crate::sql::coltype_by_name(n.rsplit('.').next().unwrap_or(n))
                                    .is_err()
                            })
                        }) =>
                {
                    Err(gen_uses_user_type_err())
                }
                _ => Ok(()),
            }
        }
        Expr::WholeRow { .. } => Err(exec_err(
            "0A000",
            "cannot use whole-row variable in column generation expression".to_string(),
        )),
        Expr::Agg { .. } | Expr::WithinGroup { .. } => Err(exec_err(
            "42803",
            "aggregate functions are not allowed in column generation expressions".to_string(),
        )),
        Expr::Window { .. } => Err(exec_err(
            "42P20",
            "window functions are not allowed in column generation expressions".to_string(),
        )),
        Expr::ScalarSub(_) | Expr::InSub { .. } | Expr::Exists { .. } | Expr::Quantified { .. } => {
            Err(exec_err(
                "0A000",
                "cannot use subquery in column generation expression".to_string(),
            ))
        }
        Expr::Func { name, args, .. } => {
            let lname = name.to_lowercase();
            // v2.56: constructors of user-defined range types are
            // immutable by construction (PG19 creates them as such);
            // both stored and virtual expressions may call them (a
            // virtual column over such a type is rejected by the
            // column-type check, not here).
            let is_range_ctor = eng.db.find_type(&lname).and_then(|st| st.range).is_some();
            if lname == "generate_series" || lname == "generate_subscripts" {
                return Err(exec_err(
                    "42P17",
                    "generation expression is not immutable".to_string(),
                ));
            }
            if let Some(defs) = eng.db.functions.get(&lname) {
                // v2.56: PG19 heap.c — a VIRTUAL generation
                // expression may not use a user-defined function at
                // all; a STORED one may use it when it is IMMUTABLE
                // (the pre-v2.56 code rejected both with 42P17).
                if virt {
                    return Err(exec_err_detail(
                        "0A000",
                        "generation expression uses user-defined function",
                        "Virtual generated columns that make use of user-defined functions are not yet supported.",
                    ));
                }
                if !defs
                    .iter()
                    .any(|d| d.volatility == crate::sql::FuncVolatility::Immutable)
                {
                    return Err(exec_err(
                        "42P17",
                        "generation expression is not immutable".to_string(),
                    ));
                }
            } else if !is_range_ctor
                && !super::publication::IMMUTABLE_FUNCS.contains(&lname.as_str())
            {
                return Err(exec_err(
                    "42P17",
                    "generation expression is not immutable".to_string(),
                ));
            }
            for a in args {
                gen_expr_walk(eng, columns, gen_cols, named, virt, a)?;
            }
            Ok(())
        }
        // v2.56: a cast to a user-defined type inside a VIRTUAL
        // generation expression is a use of a user-defined type.
        Expr::CastNamed { expr, name } => {
            if virt && eng.db.find_type(name).is_some() {
                return Err(gen_uses_user_type_err());
            }
            gen_expr_walk(eng, columns, gen_cols, named, virt, expr)
        }
        Expr::UserOp { .. } => Err(exec_err(
            "42P17",
            "generation expression is not immutable".to_string(),
        )),
        Expr::Arith { left, right, .. } | Expr::Cmp { left, right, .. } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, left)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, right)
        }
        Expr::Concat(a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, a)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, b)
        }
        Expr::JsonOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, left)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, right)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, expr)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, pattern)?;
            if let Some(x) = escape {
                gen_expr_walk(eng, columns, gen_cols, named, virt, x)?;
            }
            Ok(())
        }
        Expr::Regex { expr, pattern, .. } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, expr)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, pattern)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, expr)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, low)?;
            gen_expr_walk(eng, columns, gen_cols, named, virt, high)
        }
        Expr::IsBool { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Not(expr)
        | Expr::BitNot(expr)
        | Expr::Neg(expr)
        | Expr::Cast { expr, .. }
        | Expr::NamedArg { expr, .. }
        | Expr::FieldAccess { expr, .. }
        | Expr::Extract { from: expr, .. } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, expr)
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                gen_expr_walk(eng, columns, gen_cols, named, virt, o)?;
            }
            for (k, r) in whens {
                gen_expr_walk(eng, columns, gen_cols, named, virt, k)?;
                gen_expr_walk(eng, columns, gen_cols, named, virt, r)?;
            }
            if let Some(x) = else_ {
                gen_expr_walk(eng, columns, gen_cols, named, virt, x)?;
            }
            Ok(())
        }
        Expr::Row(elems) | Expr::ArrayCtor { elems, .. } => {
            for x in elems {
                gen_expr_walk(eng, columns, gen_cols, named, virt, x)?;
            }
            Ok(())
        }
        Expr::AtTimeZone { expr, zone } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, expr)?;
            if let Some(z) = zone {
                gen_expr_walk(eng, columns, gen_cols, named, virt, z)?;
            }
            Ok(())
        }
        Expr::Subscript { array, indices } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, array)?;
            for x in indices {
                gen_expr_walk(eng, columns, gen_cols, named, virt, x)?;
            }
            Ok(())
        }
        Expr::Slice { array, bounds } => {
            gen_expr_walk(eng, columns, gen_cols, named, virt, array)?;
            for (l, u) in bounds {
                if let Some(l) = l {
                    gen_expr_walk(eng, columns, gen_cols, named, virt, l)?;
                }
                if let Some(u) = u {
                    gen_expr_walk(eng, columns, gen_cols, named, virt, u)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// v2.47 Bolt: the per-column projection `compute_generated_columns` needs
// as its eval `Scope` depends only on `meta`, which is invariant across
// every row of one INSERT statement. Batch call sites that already loop
// over many rows for the same `meta` build it once via this helper and
// reuse it through `compute_generated_columns_with_schema` instead of
// paying `compute_generated_columns`'s per-row rebuild.
pub(crate) fn generated_columns_schema(meta: &TableMeta) -> Vec<QCol> {
    meta.columns
        .iter()
        .map(|(n, ty)| QCol {
            qual: String::new(),
            name: n.clone(),
            ty: ty.clone(),
            hidden: false,
            src_ord: 0,
        })
        .collect()
}

pub(crate) fn compute_generated_columns(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    meta: &TableMeta,
    values: &mut [Value],
) -> Result<(), ExecError> {
    if meta.gen_cols.iter().all(|g| g.is_none()) {
        return Ok(());
    }
    let schema = generated_columns_schema(meta);
    compute_generated_columns_with_schema(eng, snap, own, session, role, meta, &schema, values)
}

/// v2.56: how a generated-column computation treats VIRTUAL columns
/// and evaluation errors (PG19 computes virtual columns on READ;
/// this engine still materializes them on write, within limits).
#[derive(Clone, Copy, PartialEq, Eq)]
enum GenComputeMode {
    /// Write path: compute every generated column; a VIRTUAL
    /// column whose evaluation/coercion fails stores NULL instead
    /// of failing the statement (the error resurfaces on read).
    Write,
    /// Read path (base-table scan funnel): recompute VIRTUAL
    /// columns only, from the current meta; errors propagate to
    /// the reader (an overflowing virtual column fails the SELECT
    /// with 22003, exactly like PG).
    ReadVirtual,
    /// Validation path (SET EXPRESSION revalidation): compute
    /// every generated column; all errors propagate.
    Strict,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_generated_columns_with_schema(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    meta: &TableMeta,
    schema: &[QCol],
    values: &mut [Value],
) -> Result<(), ExecError> {
    compute_generated_impl(
        eng,
        snap,
        own,
        session,
        role,
        meta,
        schema,
        values,
        GenComputeMode::Write,
    )
}

/// v2.56: recompute only the VIRTUAL generated columns of a row
/// being read (base-table scan funnel in build_source). Stored
/// columns keep their materialized values.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_virtual_generated_columns(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    meta: &TableMeta,
    values: &mut [Value],
) -> Result<(), ExecError> {
    if meta.gen_cols.iter().all(|g| !matches!(g, Some((_, false)))) {
        return Ok(());
    }
    let schema = generated_columns_schema(meta);
    compute_generated_impl(
        eng,
        snap,
        own,
        session,
        role,
        meta,
        &schema,
        values,
        GenComputeMode::ReadVirtual,
    )
}

/// v2.56: compute every generated column with all errors propagated
/// (SET EXPRESSION revalidation judges the true new values).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_generated_columns_strict(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    meta: &TableMeta,
    values: &mut [Value],
) -> Result<(), ExecError> {
    if meta.gen_cols.iter().all(|g| g.is_none()) {
        return Ok(());
    }
    let schema = generated_columns_schema(meta);
    compute_generated_impl(
        eng,
        snap,
        own,
        session,
        role,
        meta,
        &schema,
        values,
        GenComputeMode::Strict,
    )
}

/// v2.56: does any generation expression in `meta` reference the
/// `tableoid` system column? (The one system column PG19 allows in
/// generation expressions; evaluation needs the extended scope
/// built by compute_generated_impl.)
fn gen_exprs_use_tableoid(meta: &TableMeta) -> bool {
    let mut found = false;
    for g in meta.gen_cols.iter().flatten() {
        super::eval::walk_expr(&g.0, &mut |x| {
            if let Expr::Column { name, .. } = x {
                if name.eq_ignore_ascii_case("tableoid") {
                    found = true;
                }
            }
        });
        if found {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn compute_generated_impl(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    meta: &TableMeta,
    schema: &[QCol],
    values: &mut [Value],
    mode: GenComputeMode,
) -> Result<(), ExecError> {
    if meta.gen_cols.iter().all(|g| g.is_none()) {
        return Ok(());
    }
    // v2.56: `tableoid` in a generation expression evaluates
    // against an extended scope: one extra QCol (ty Oid) carrying
    // the table's own OID, appended to the row.
    let use_tableoid = gen_exprs_use_tableoid(meta);
    let ext_schema: Vec<QCol>;
    let mut ext_values: Vec<Value> = Vec::new();
    {
        let (schema, work): (&[QCol], &mut [Value]) = if use_tableoid {
            let mut s = schema.to_vec();
            s.push(QCol {
                qual: String::new(),
                name: "tableoid".to_string(),
                ty: ColType::Oid,
                // NOT hidden: resolve_col skips hidden columns for
                // unqualified references, and the generation
                // expression references tableoid unqualified.
                hidden: false,
                src_ord: 0,
            });
            ext_schema = s;
            let mut v = values.to_vec();
            v.push(Value::Int(meta.oid as i64));
            ext_values = v;
            (&ext_schema, ext_values.as_mut_slice())
        } else {
            (schema, &mut *values)
        };
        let n = meta.gen_cols.len().min(meta.columns.len()).min(work.len());
        for i in 0..n {
            let Some((expr, stored)) = meta.gen_cols.get(i).and_then(|o| o.as_ref()) else {
                continue;
            };
            if mode == GenComputeMode::ReadVirtual && *stored {
                continue;
            }
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng,
                snap,
                own,
                all_xids: vec![own],
                session,
                role,
                read_only: false,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: Vec::new(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                hashed_in: Rc::new(RefCell::new(Vec::new())),
                pending_updates: None,
                write: None,
            };
            let frame = Scope {
                schema,
                row: work,
                prov: None,
            };
            let computed = eval_expr(&mut q, &[frame], expr).and_then(|v| {
                let (_, ctype) = &meta.columns[i];
                coerce_value(v, ctype, &meta.columns[i].0)
            });
            match computed {
                Ok(v) => {
                    // v2.56: regclass values ride as their display text
                    // in this engine (eval_regclass_cast); a computed
                    // numeric oid (e.g. from `tableoid`) converts
                    // through the same display so a regclass generated
                    // column renders its relation name.
                    let v = if meta.columns[i].1 == ColType::Regclass {
                        match &v {
                            Value::Int(n) => Value::text(regclass_display(&q, *n as u32)),
                            Value::BigInt(n) => Value::text(regclass_display(&q, *n as u32)),
                            _ => v,
                        }
                    } else {
                        v
                    };
                    work[i] = v;
                }
                Err(e) => {
                    // v2.56: on the write path a failing VIRTUAL column
                    // stores NULL (PG computes it on read, where the
                    // error resurfaces); stored columns keep failing
                    // the statement, as do all read/validation paths.
                    if mode == GenComputeMode::Write && !*stored {
                        work[i] = Value::Null;
                    } else {
                        return Err(e);
                    }
                }
            }
        }
    }
    if use_tableoid {
        // Copy the computed cells back into the caller's row (the
        // working buffer carries one extra tableoid cell).
        let m = values.len().min(ext_values.len());
        values[..m].clone_from_slice(&ext_values[..m]);
    }
    Ok(())
}

/// v2.53: PG's AdjustTimestampForTypmod at assignment: round
/// timestamp/timestamptz values in a finished row to each
/// column's declared fractional-seconds precision. Called on the
/// mutable row at the write paths' finalization points (INSERT
/// VALUES / INSERT..SELECT / UPDATE), mirroring where PG applies
/// the assignment cast.
pub(crate) fn apply_ts_typmods(meta: &TableMeta, values: &mut [Value]) {
    for (i, tm) in meta.ts_typmods.iter().enumerate() {
        if let (Some(p), Some(v)) = (tm, values.get_mut(i)) {
            match v {
                Value::Timestamp(m) | Value::Timestamptz(m) => {
                    *m = crate::datetime::adjust_ts_for_typmod(*m, *p);
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn check_row_constraints(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    meta: &TableMeta,
    table: &str,
    values: &[Value],
) -> Result<(), ExecError> {
    for (i, (name, _)) in meta.columns.iter().enumerate() {
        if meta.not_null[i] && matches!(values[i], Value::Null) {
            return Err(exec_err(
                "23502",
                format!(
                    "null value in column \"{}\" of relation \"{}\" violates not-null constraint",
                    name, table
                ),
            ));
        }
    }
    // v2.53: (rounding itself is applied by apply_ts_typmods on
    // the mutable row before this validation runs.)
    // v1.93: declared bit typmods (PG19 varbit.c assignment rules):
    // fixed bit requires the exact length, varying only bounds it
    // (22026). This is the shared row-write choke point — INSERT
    // VALUES / INSERT..SELECT / COPY (which reuses exec_insert) and
    // UPDATE all materialize their final rows through here. The check
    // runs on the finished BitString value, so text-literal input
    // (COPY hex, casts) is judged post-coercion, like PG.
    for (i, tm) in meta.bit_typmods.iter().enumerate() {
        if let (Some((n, varying)), Some(Value::BitString(bs))) = (tm, values.get(i)) {
            super::json::sj_check_bit_len(bs.bitlen, *n, *varying)?;
        }
    }
    // v2.50: enum label validation (PG19 enum_in at assignment) — on
    // the finished value at the same choke point. An enum-typed
    // column accepts only labels of its type (22P02) that are safe
    // to use in this transaction (55P03); array columns validate per
    // element. Domain-over-enum columns are covered by the domain
    // loop below (their base validation routes through enum_in).
    for (i, ename) in meta.enum_types.iter().enumerate() {
        if let Some(ename) = ename {
            match values.get(i) {
                Some(Value::Text(s)) | Some(Value::BpChar(s)) => {
                    enum_validate_label(&eng.db, own, ename, s)?;
                }
                Some(Value::Array(av)) => {
                    for e in &av.elems {
                        if let Value::Text(s) | Value::BpChar(s) = e {
                            enum_validate_label(&eng.db, own, ename, s)?;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // v0.85: domain CHECK constraints (PG19 coerce_to_domain) — on the
    // finished value, before the table's own CHECK constraints.
    for (i, dname) in meta.domain_types.iter().enumerate() {
        if let Some(dname) = dname {
            let is_elem = meta.domain_elem.get(i).copied().unwrap_or(false);
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng,
                snap,
                own,
                all_xids: vec![own],
                session,
                role,
                // v0.17: DML-only helper — INSERT/UPDATE/DELETE are
                // statement-blocked when read-only, so this is false.
                read_only: false,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: Vec::new(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                hashed_in: Rc::new(RefCell::new(Vec::new())),
                pending_updates: None,
                write: None,
            };
            check_domain_value(&mut q, dname, &values[i], is_elem)?;
        }
    }
    if meta.checks.is_empty() {
        return Ok(());
    }
    let schema: Vec<QCol> = meta
        .columns
        .iter()
        .map(|(n, ty)| QCol {
            qual: String::new(),
            name: n.clone(),
            ty: ty.clone(),

            hidden: false,
            src_ord: 0,
        })
        .collect();
    // v2.56: a CHECK may reference the table itself as a whole-row
    // variable (`CHECK (gtest20c IS NOT NULL)`): the bare name
    // resolves through the whole-row fallback in eval, which needs
    // a scope whose qualifier is the table's leaf name. Such checks
    // evaluate against a second schema variant carrying that qual;
    // all other checks keep the historical unqualified schema.
    let leaf = table.rsplit('.').next().unwrap_or(table);
    let schema_wr: Vec<QCol> = meta
        .columns
        .iter()
        .map(|(n, ty)| QCol {
            qual: leaf.to_string(),
            name: n.clone(),
            ty: ty.clone(),
            hidden: false,
            src_ord: 0,
        })
        .collect();
    let check_uses_wholerow = |e: &Expr| -> bool {
        let mut refs = Vec::new();
        crate::sql::collect_col_refs(e, &mut refs);
        refs.iter().any(|(qual, r)| {
            qual.is_none() && r.eq_ignore_ascii_case(leaf) && meta.column_index(r).is_none()
        })
    };
    for check in &meta.checks {
        // v2.06: a NOT ENFORCED constraint is catalogued, not
        // evaluated (PG19 conenforced).
        if !check.enforced {
            continue;
        }
        let schema = if check_uses_wholerow(&check.expr) {
            &schema_wr
        } else {
            &schema
        };
        let mut lock_ids = Vec::new();
        let mut q = Q {
            eng,
            snap,
            own,
            all_xids: vec![own],
            session,
            role,
            // v0.17: DML-only helper — INSERT/UPDATE/DELETE are
            // statement-blocked when read-only, so this is false.
            read_only: false,
            depth: 0,
            lock_ids: &mut lock_ids,
            ctes: Vec::new(),
            wctx: None,
            srf_vals: Vec::new(),
            grouping_union: None,
            grouping_frame: Vec::new(),
            priv_scopes: Vec::new(),
            priv_role_override: None,
            hashed_exists: Rc::new(RefCell::new(HashMap::new())),
            immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
            plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
            hashed_in: Rc::new(RefCell::new(Vec::new())),
            pending_updates: None,
            write: None,
        };
        let frame = Scope {
            schema,
            row: values,
            prov: None,
        };
        let v = eval_expr(&mut q, &[frame], &check.expr)?;
        // Postgres CHECK passes on TRUE or NULL; only FALSE fails it.
        if matches!(v, Value::Bool(false)) {
            // v0.77: an ALTER-added NOT NULL constraint is stored as an
            // `IS NOT NULL` check; PG19 reports its violation as 23502
            // (not-null violation), not 23514 (check violation). The
            // `CheckKind` marker decides — not the expression shape — so
            // an ordinary user CHECK with an `IS NOT NULL` shape still
            // reports 23514.
            if check.kind == crate::sql::CheckKind::NotNull {
                if let crate::sql::Expr::IsNull { expr, neg: true } = &check.expr {
                    if let crate::sql::Expr::Column { table: None, name } = expr.as_ref() {
                        return Err(exec_err(
                            "23502",
                            format!(
                                "null value in column \"{}\" of relation \"{}\" violates not-null constraint",
                                name, table
                            ),
                        ));
                    }
                }
            }
            return Err(exec_err(
                "23514",
                format!(
                    "new row for relation \"{}\" violates check constraint \"{}\"",
                    table, check.name
                ),
            ));
        }
    }
    Ok(())
}

/// Resolve an FK's referenced column names (empty = parent's primary key).
pub(crate) fn fk_ref_cols(parent_meta: &TableMeta, fk: &FkDef) -> Result<Vec<String>, ExecError> {
    if fk.ref_cols.is_empty() {
        match &parent_meta.pkey {
            // v2.31: a PERIOD foreign key with an omitted referenced
            // list keys on the WITHOUT OVERLAPS primary key's SCALAR
            // columns (the PERIOD column is the containment key).
            Some(pk) if fk.period_col.is_some() && pk.without_overlaps && !pk.cols.is_empty() => {
                Ok(pk.cols[..pk.cols.len() - 1].to_vec())
            }
            Some(pk) => Ok(pk.cols.clone()),
            None => Err(exec_err(
                "42830",
                format!(
                    "there is no primary key for referenced table \"{}\"",
                    fk.ref_table
                ),
            )),
        }
    } else {
        Ok(fk.ref_cols.clone())
    }
}

/// v2.50: PG19 RI validation function-privilege rule (ri_triggers.c
/// RI_Initial_Check + the per-row fallback in RI_FKey_check_ins /
/// ri_FastPathCheck). The bulk initial check runs as the CURRENT
/// role; it punts to per-row checks — which run AS THE REFERENCED
/// TABLE'S OWNER — when the current role lacks SELECT on the key
/// columns of either table, or when RLS is enabled on either table
/// and the current role does not own that table (and has no
/// bypassrls). Whichever role runs the check, the functions it
/// invokes are EXECUTE-checked for THAT role: the equality
/// operator's function (from the referenced unique index's btree
/// opclass, OPERATOR 3) and any implicit cast function coercing an
/// FK column type to the referenced type. A denial is 42501
/// "permission denied for function <name>".
///
/// This check was unreachable before v2.50 in the foreign_key
/// suite's ACL section: CREATE TYPE ... AS ENUM was a syntax error,
/// so the whole block aborted and every statement "passed" by
/// erroring. With real enums the block runs, and the ADD FOREIGN
/// KEY statements must produce the real 42501s.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ri_validate_function_privs(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    cur_role: &str,
    child: &Table,
    fk: &FkDef,
    parent: &Table,
) -> Result<(), ExecError> {
    if crate::storage::is_superuser_snap(&eng.db, cur_role, snap, own) {
        return Ok(());
    }
    let parent_meta = TableMeta::of(parent);
    let ref_cols = fk_ref_cols(&parent_meta, fk)?;
    let closure = crate::storage::role_closure(&eng.db, cur_role, snap, own);
    let sel_on = |t: &Table, col: &str| -> bool {
        crate::storage::table_privs_in(&eng.db, cur_role, t, &closure, snap, own)
            & crate::storage::PRIV_SELECT
            != 0
            || crate::storage::column_privs_in(&eng.db, cur_role, t, col, &closure, snap, own)
                & crate::storage::PRIV_SELECT
                != 0
    };
    let bypass = crate::storage::role_bypassrls_snap(&eng.db, cur_role, snap, own);
    let rls_punt = !bypass
        && ((parent.rls_enabled && parent.owner != cur_role)
            || (child.rls_enabled && child.owner != cur_role));
    let perm_punt =
        !ref_cols.iter().all(|c| sel_on(parent, c)) || !fk.cols.iter().all(|c| sel_on(child, c));
    let checker: &str = if rls_punt || perm_punt {
        parent.owner.as_str()
    } else {
        cur_role
    };
    if crate::storage::is_superuser_snap(&eng.db, checker, snap, own) {
        return Ok(());
    }
    let check_fn = |fname: &str| -> Result<(), ExecError> {
        let bare = fname.rsplit('.').next().unwrap_or(fname);
        let privs = super::function_privs_for(&eng.db, checker, bare, snap, own);
        if privs & crate::storage::PRIV_USAGE == 0 {
            return Err(exec_err(
                "42501",
                format!("permission denied for function {}", bare),
            ));
        }
        Ok(())
    };
    // The type name an RI comparison sees for one column: its named
    // type when it has one (enum / domain / composite), else the
    // builtin pg type name.
    let col_type_name = |t: &Table, pos: usize| -> String {
        for slot in [&t.enum_types, &t.domain_types, &t.composite_types] {
            if let Some(Some(n)) = slot.get(pos) {
                return n.rsplit('.').next().unwrap_or(n).to_ascii_lowercase();
            }
        }
        t.columns[pos].1.pg_typname().to_string()
    };
    let indexes = eng
        .db
        .visible_indexes_for(&fk.ref_table, snap, &[own], session);
    for (ci, cc) in fk.cols.iter().enumerate() {
        let rc = &ref_cols[ci];
        let (Some(child_pos), Some(parent_pos)) = (child.column_index(cc), parent.column_index(rc))
        else {
            continue;
        };
        // (1) The equality operator's function, via the backing
        // unique index's per-column btree opclass (OPERATOR 3).
        // Only user-defined operators are in the registry; builtin
        // equality functions carry default PUBLIC EXECUTE.
        for ix in &indexes {
            if !ix.def.unique {
                continue;
            }
            let Some(ipos) = ix.def.col_names.iter().position(|n| n == rc) else {
                continue;
            };
            let Some(Some(ocname)) = ix.def.opclasses.get(ipos) else {
                continue;
            };
            let Some(oc) = super::opclass::find_opclass(&eng.db, ocname, "btree") else {
                continue;
            };
            let Some(opname) = &oc.btree_eq_operator else {
                continue;
            };
            let bare_op = opname.rsplit('.').next().unwrap_or(opname);
            for defs in eng.db.operators.values() {
                for d in defs {
                    if d.name.rsplit('.').next().unwrap_or(&d.name) == bare_op {
                        check_fn(&d.procedure)?;
                    }
                }
            }
        }
        // (2) An implicit cast function coercing the FK column's
        // type to the referenced column's type.
        let src_name = col_type_name(child, child_pos);
        let dst_ty = parent.columns[parent_pos].1.clone();
        let dst_name = col_type_name(parent, parent_pos);
        if src_name != dst_name {
            for ((s, d), cdef) in eng.db.casts.iter() {
                if cdef.context != crate::sql::CastContext::Implicit {
                    continue;
                }
                let s_bare = s.rsplit('.').next().unwrap_or(s).to_ascii_lowercase();
                let d_match = d
                    .rsplit('.')
                    .next()
                    .unwrap_or(d)
                    .eq_ignore_ascii_case(&dst_name)
                    || crate::sql::coltype_by_name(d).ok().as_ref() == Some(&dst_ty);
                if s_bare == src_name && d_match {
                    if let Some(f) = &cdef.function {
                        check_fn(f)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// v2.55: the FK's referenced column names for a whole partition
/// tree walk. The names come from the referenced ROOT's primary
/// key; resolving them per tree table fails 42830 on attached
/// partitions that carry no pkey clone of their own (fkpart3's
/// pk2/pk4/pk5). Positions are still computed per table from the
/// names, so differing leaf column layouts stay correct.
fn tree_ref_cols(tables: &[(String, &Table)], fk: &FkDef) -> Result<Vec<String>, ExecError> {
    if !fk.ref_cols.is_empty() {
        return Ok(fk.ref_cols.clone());
    }
    for (_, t) in tables {
        let m = TableMeta::of(t);
        if m.pkey.is_some() {
            return fk_ref_cols(&m, fk);
        }
    }
    match tables.first() {
        Some((_, t)) => fk_ref_cols(&TableMeta::of(t), fk),
        None => Err(exec_err(
            "42830",
            format!(
                "there is no primary key for referenced table \"{}\"",
                fk.ref_table
            ),
        )),
    }
}

/// v2.06: does a visible row carrying `key` in the FK's referenced
/// columns exist in the referenced table — OR IN ANY OF ITS PARTITION
/// DESCENDANTS? A partitioned parent's own row store is always empty
/// (rows live in the leaves), so the pre-v2.06 root-only scan
/// reported every key missing for partitioned parents; the deferred
/// flush shared the same blindness via its own copy. `ignore` skips
/// one row id on one named table (self-referencing UPDATE).
pub(crate) fn fk_parent_key_exists(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    fk: &FkDef,
    key: &[Value],
    ignore: Option<(&str, u64)>,
) -> Result<bool, ExecError> {
    // Collect the referenced table plus its partition tree. Borrowed,
    // not cloned: `eng` is only ever borrowed immutably here, so there
    // is no need to deep-copy every row of every table just to check
    // one key's presence (this runs once per child row checked).
    let mut tables: Vec<(String, &Table)> = Vec::new();
    let mut stack = vec![fk.ref_table.clone()];
    let mut seen: HashSet<String> = HashSet::new();
    while let Some(name) = stack.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(t) = eng.db.find_table(&name, snap, &[own], session) else {
            continue;
        };
        if let Some(p) = &t.partition {
            for c in &p.children {
                stack.push(c.clone());
            }
        }
        tables.push((name, t));
    }
    let ref_cols = tree_ref_cols(&tables, fk)?;
    for (name, t) in &tables {
        let pos: Vec<usize> = ref_cols
            .iter()
            .map(|c| t.column_index(c).expect("fk ref cols validated at DDL"))
            .collect();
        let hit = t
            .rows
            .iter()
            .filter(|r| row_visible(r, snap, &[own]))
            .filter(|r| !matches!(ignore, Some((tn, id)) if tn == name && r.id == id))
            .any(|r| {
                pos.iter()
                    .zip(key.iter())
                    .all(|(&pi, kv)| fk_key_eq(&r.values[pi], kv))
            });
        if hit {
            return Ok(true);
        }
    }
    Ok(false)
}

/// v2.31: a range/multirange value as a multirange (for union /
/// containment math over PERIOD columns).
pub(crate) fn value_to_multi(v: &Value) -> Option<crate::storage::MultiVal> {
    match v {
        Value::Range(r) => Some(crate::exec::ranges::multi_from_range((**r).clone())),
        Value::Multirange(m) => Some((**m).clone()),
        _ => None,
    }
}

/// v2.48: count rows in the referenced table's partition tree whose
/// key equals `key`, skipping rows whose (table, id) is in `exclude`
/// — the statement-final-image count for rows being deleted/updated
/// by the current statement (their old images must not count).
pub(crate) fn fk_parent_key_count_excluding(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    fk: &FkDef,
    key: &[Value],
    exclude: &[(String, u64)],
) -> Result<usize, ExecError> {
    let mut tables: Vec<(String, &Table)> = Vec::new();
    let mut stack = vec![fk.ref_table.clone()];
    let mut seen: HashSet<String> = HashSet::new();
    while let Some(name) = stack.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(t) = eng.db.find_table(&name, snap, &[own], session) else {
            continue;
        };
        if let Some(p) = &t.partition {
            for c in &p.children {
                stack.push(c.clone());
            }
        }
        tables.push((name, t));
    }
    let mut count = 0usize;
    let ref_cols = tree_ref_cols(&tables, fk)?;
    for (name, t) in &tables {
        let pos: Vec<usize> = ref_cols
            .iter()
            .map(|c| t.column_index(c).expect("fk ref cols validated at DDL"))
            .collect();
        count += t
            .rows
            .iter()
            .filter(|r| row_visible(r, snap, &[own]))
            .filter(|r| !exclude.iter().any(|(tn, id)| tn == name && r.id == *id))
            .filter(|r| {
                pos.iter()
                    .zip(key.iter())
                    .all(|(&pi, kv)| fk_key_eq(&r.values[pi], kv))
            })
            .count();
    }
    Ok(count)
}

/// v2.31: is `period_value` contained in the union of the PERIOD
/// ranges of every referenced-table row (whole partition tree)
/// whose scalar key equals `key`? PG19 ri_triggers.c semantics:
/// coverage may be joint across several referenced rows
/// (`$n <@ range_agg(...)`). `extra_periods` are period values of
/// statement-local rows (self-referencing INSERT batch) that also
/// count as referenced rows for this key.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fk_period_covered(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    fk: &FkDef,
    key: &[Value],
    period_value: &Value,
    ignore: Option<(&str, u64)>,
    extra_periods: &[Value],
) -> Result<bool, ExecError> {
    let Some(child_multi) = value_to_multi(period_value) else {
        return Ok(true);
    };
    if child_multi.ranges.is_empty() {
        return Ok(true);
    }
    // v2.31: the referenced PERIOD column is the explicit one, or
    // (omitted referenced list) the WITHOUT OVERLAPS primary key's
    // last column.
    let ref_pc_owned: String = match &fk.ref_period_col {
        Some(c) => c.clone(),
        None => {
            let parent = eng.db.find_table(&fk.ref_table, snap, &[own], session);
            match parent
                .and_then(|t| t.pkey.as_ref())
                .filter(|pk| pk.without_overlaps)
                .and_then(|pk| pk.cols.last().cloned())
            {
                Some(c) => c,
                None => return Ok(false),
            }
        }
    };
    let ref_pc = &ref_pc_owned;
    let mut union: Option<crate::storage::MultiVal> = None;
    let add = |u: &mut Option<crate::storage::MultiVal>, v: &Value| {
        if let Some(m) = value_to_multi(v) {
            *u = Some(match u.take() {
                None => m,
                Some(prev) => crate::exec::ranges::multi_union(&prev, &m),
            });
        }
    };
    for v in extra_periods {
        add(&mut union, v);
    }
    let mut tables: Vec<(String, &Table)> = Vec::new();
    let mut stack = vec![fk.ref_table.clone()];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    while let Some(name) = stack.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(t) = eng.db.find_table(&name, snap, &[own], session) else {
            continue;
        };
        if let Some(p) = &t.partition {
            for c in &p.children {
                stack.push(c.clone());
            }
        }
        tables.push((name, t));
    }
    let ref_cols = tree_ref_cols(&tables, fk)?;
    for (name, t) in &tables {
        let pos: Vec<usize> = ref_cols
            .iter()
            .map(|c| t.column_index(c).expect("fk ref cols validated at DDL"))
            .collect();
        let ppos = t
            .column_index(ref_pc)
            .expect("fk ref period col validated at DDL");
        for r in t
            .rows
            .iter()
            .filter(|r| row_visible(r, snap, &[own]))
            .filter(|r| !matches!(ignore, Some((tn, id)) if tn == name && r.id == id))
        {
            if pos
                .iter()
                .zip(key.iter())
                .all(|(&pi, kv)| fk_key_eq(&r.values[pi], kv))
            {
                add(&mut union, &r.values[ppos]);
            }
        }
    }
    Ok(match union {
        None => false,
        Some(u) => crate::exec::ranges::multi_contains_multi(&u, &child_multi),
    })
}

/// v2.31: PG19 DETAIL text for a temporal FK key:
/// `Key (parent_id, valid_at)=([1,2), [2018-01-02,2018-04-01))`.
pub(crate) fn fk_key_text(cols: &[String], values: &[Value]) -> String {
    let vals: Vec<String> = values
        .iter()
        .map(|v| v.to_text().unwrap_or_else(|| "null".to_string()))
        .collect();
    format!("Key ({})=({})", cols.join(", "), vals.join(", "))
}

/// Child-side foreign-key check for one new row (INSERT / UPDATE /
/// cascaded SET NULL / SET DEFAULT). `self_new` holds the statement's own
/// new rows on the child table (self-references); `ignore_id` excludes the
/// row version being replaced (self-referencing UPDATE).
///
/// MATCH SIMPLE semantics: a NULL in any referencing column skips the
/// v1.96 finishing pass: FK key equality with PG semantics —
/// cross-type numeric representations compare by value (an
/// ALTER COLUMN TYPE int->bigint on either side must not unlink
/// the constraint), where raw `Value` equality would miss.
pub(crate) fn fk_key_eq(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return false;
    }
    compare_values(a, b, false, None)
        .map(|o| o == std::cmp::Ordering::Equal)
        .unwrap_or(false)
}

/// v2.72: the type name an RI comparison sees for one column of a
/// TableMeta: its named type when it has one (enum / domain /
/// composite), else the builtin pg type name. (Same rule as the
/// v2.48 privilege walk in this file, lifted to TableMeta.)
fn fk_meta_type_name(meta: &TableMeta, pos: usize) -> String {
    for slot in [&meta.enum_types, &meta.domain_types, &meta.composite_types] {
        if let Some(Some(n)) = slot.get(pos) {
            return n.rsplit('.').next().unwrap_or(n).to_ascii_lowercase();
        }
    }
    meta.columns[pos].1.pg_typname().to_string()
}

/// v2.72: coerce one FK key value from the child column's type to the
/// referenced column's type, PG19 ri_triggers.c style: the RI query
/// compares through the PK opfamily equality, which applies the
/// IMPLICIT cast between the two types — invoking the cast function
/// (whose side effects are real: the foreign_key fast-path sections
/// have cast functions that INSERT). A binary cast leaves the value;
/// with no user cast, the builtin eval_cast is tried and failure
/// keeps the raw value (the check then fails exactly as before).
/// The cast runs as the referenced table's owner (PG19
/// SetUserIdAndSecContext to pk_rel->relowner for RI checks).
#[allow(clippy::too_many_arguments)]
fn coerce_fk_key_value(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    owner: &str,
    value: &Value,
    src_name: &str,
    dst_name: &str,
    dst_ty: &ColType,
    write: &mut Option<QWrite<'_>>,
) -> Result<Value, ExecError> {
    if matches!(value, Value::Null) {
        return Ok(value.clone());
    }
    // Find the registered IMPLICIT cast (src -> dst), mirroring the
    // v2.48 finder below in this file.
    let mut func: Option<Option<String>> = None;
    for ((s, d), cdef) in eng.db.casts.iter() {
        if cdef.context != crate::sql::CastContext::Implicit {
            continue;
        }
        let s_bare = s.rsplit('.').next().unwrap_or(s).to_ascii_lowercase();
        let d_match = d
            .rsplit('.')
            .next()
            .unwrap_or(d)
            .eq_ignore_ascii_case(dst_name)
            || crate::sql::coltype_by_name(d).ok().as_ref() == Some(dst_ty);
        if s_bare == src_name && d_match {
            func = Some(cdef.function.clone());
            break;
        }
    }
    match func {
        Some(Some(fname)) => {
            let bare = fname.rsplit('.').next().unwrap_or(&fname).to_string();
            let defs = eng
                .db
                .functions
                .get(&fname)
                .or_else(|| eng.db.functions.get(&bare));
            let Some(fdef) = defs.and_then(|v| {
                v.iter()
                    .find(|d| {
                        d.arg_types.len() == 1
                            && d.arg_types[0]
                                .rsplit('.')
                                .next()
                                .unwrap_or(&d.arg_types[0])
                                .eq_ignore_ascii_case(src_name)
                    })
                    .or_else(|| v.iter().find(|d| d.arg_types.len() == 1))
            }) else {
                return Ok(value.clone());
            };
            let fdef = fdef.clone();
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng,
                snap,
                own,
                all_xids: vec![own],
                session,
                role: owner,
                read_only: false,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: Vec::new(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::HashMap::new(),
                )),
                immutable_fn_cache: std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::HashMap::new(),
                )),
                plan_fold_memo: std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::HashMap::new(),
                )),
                hashed_in: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                pending_updates: None,
                write: write.as_mut().map(QWrite::reborrow),
            };
            call_user_function(&mut q, &[], &fdef, &[value.clone()], &[None], &[])
        }
        Some(None) => Ok(value.clone()),
        None => Ok(eval_cast(value, *dst_ty).unwrap_or_else(|_| value.clone())),
    }
}

/// v2.72: coerce every cross-type key cell of one FK in `values`
/// (a child row image) to the referenced columns' types. Returns
/// the coerced row copy; cells whose types already agree (the vast
/// majority) are untouched and no cast function runs for them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn coerce_fk_row_for_fk(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    child_meta: &TableMeta,
    fk: &FkDef,
    values: &[Value],
    write: &mut Option<QWrite<'_>>,
) -> Result<Vec<Value>, ExecError> {
    let mut out = values.to_vec();
    if !fk.enforced {
        return Ok(out);
    }
    let Some(parent) = eng.db.find_table(&fk.ref_table, snap, &[own], session) else {
        return Ok(out);
    };
    let parent_meta = TableMeta::of(parent);
    let owner = parent.owner.clone();
    let ref_cols = fk_ref_cols(&parent_meta, fk)?;
    for (ci, cc) in fk.cols.iter().enumerate() {
        let (Some(child_pos), Some(parent_pos)) = (
            child_meta.column_index(cc),
            parent_meta.column_index(&ref_cols[ci]),
        ) else {
            continue;
        };
        let src_name = fk_meta_type_name(child_meta, child_pos);
        let dst_name = fk_meta_type_name(&parent_meta, parent_pos);
        if src_name == dst_name {
            continue;
        }
        let dst_ty = parent_meta.columns[parent_pos].1;
        out[child_pos] = coerce_fk_key_value(
            eng,
            snap,
            own,
            session,
            &owner,
            &out[child_pos].clone(),
            &src_name,
            &dst_name,
            &dst_ty,
            write,
        )?;
    }
    Ok(out)
}

/// v2.72: `check_fk_child_row` with PG19 cross-type key coercion:
/// every enforced FK's key cells are first cast to the referenced
/// columns' types (invoking user cast functions), so a composite- /
/// domain- / enum-typed FK column can actually match its referenced
/// key. Used where the caller can supply the statement write
/// context (INSERT path, deferred flush).
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_fk_child_row_coerced(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    child_meta: &TableMeta,
    child_table: &str,
    values: &[Value],
    self_new: &[Row],
    ignore_id: Option<u64>,
    write: &mut Option<QWrite<'_>>,
) -> Result<(), ExecError> {
    let mut coerced = values.to_vec();
    let mut any = false;
    for fk in &child_meta.fks {
        let before = coerced.clone();
        coerced = coerce_fk_row_for_fk(eng, snap, own, session, child_meta, fk, &coerced, write)?;
        if coerced != before {
            any = true;
        }
    }
    if !any {
        return check_fk_child_row(
            eng,
            snap,
            own,
            session,
            child_meta,
            child_table,
            values,
            self_new,
            ignore_id,
        );
    }
    // NOTE: self_new rows are NOT coerced. The self-reference match
    // reads their REFERENCED columns (parent side), which already
    // hold referenced-type values as stored; coercing their FK
    // columns would be a no-op for the comparison but would invoke
    // the cast function (and its side effects) a second time per
    // row — PG invokes it once, for the checked row's key.
    check_fk_child_row(
        eng,
        snap,
        own,
        session,
        child_meta,
        child_table,
        &coerced,
        self_new,
        ignore_id,
    )
}

/// check. Violation is SQLSTATE 23503.
pub(crate) fn check_fk_child_row(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    child_meta: &TableMeta,
    child_table: &str,
    values: &[Value],
    self_new: &[Row],
    ignore_id: Option<u64>,
) -> Result<(), ExecError> {
    check_fk_child_row_pv(
        eng,
        snap,
        own,
        session,
        child_meta,
        child_table,
        values,
        self_new,
        ignore_id,
        None,
    )
}

/// As `check_fk_child_row`, plus a prevalidated (referenced table,
/// key) pair: a key the caller guarantees exists in that table's
/// FINAL image. The ON UPDATE CASCADE planner uses this — the
/// cascaded child row's new key is carried by the parent row being
/// updated, whose new version is not visible in the table yet at
/// plan time (the pre-fix planner therefore reported every cascaded
/// key missing and failed plain ON UPDATE CASCADE 23503). Matching
/// by referenced table (not constraint name) also covers several
/// FKs from one child to the same parent acting on the same row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_fk_child_row_pv(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    child_meta: &TableMeta,
    child_table: &str,
    values: &[Value],
    self_new: &[Row],
    ignore_id: Option<u64>,
    prevalidated: Option<(&str, &[Value])>,
) -> Result<(), ExecError> {
    for fk in &child_meta.fks {
        // v2.06: NOT ENFORCED FKs are never checked.
        if !fk.enforced {
            continue;
        }
        let child_pos: Vec<usize> = fk
            .cols
            .iter()
            .map(|c| {
                child_meta
                    .column_index(c)
                    .expect("fk columns validated at DDL")
            })
            .collect();
        let key: Vec<Value> = child_pos.iter().map(|&i| values[i].clone()).collect();
        if key.iter().any(|v| matches!(v, Value::Null)) {
            // v2.06: MATCH SIMPLE/PARTIAL skip on any NULL; MATCH
            // FULL fails on a partially-NULL key (deferred FKs queue
            // the key and fail at fire time instead).
            if fk.match_full && !key.iter().all(|v| matches!(v, Value::Null)) {
                if fk_mode_deferred(eng, session, child_table, fk) {
                    queue_child_fk(eng, session, child_table, &fk.name, key);
                    continue;
                }
                return Err(exec_err(
                    "23503",
                    format!(
                        "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                        child_table, fk.name
                    ),
                ));
            }
            continue;
        }
        // v2.06: a currently-deferred FK queues its check for
        // COMMIT / SET CONSTRAINTS IMMEDIATE instead of running it.
        if fk_mode_deferred(eng, session, child_table, fk) {
            queue_child_fk(eng, session, child_table, &fk.name, key);
            continue;
        }
        // Prevalidated key (ON UPDATE CASCADE plan): the parent's
        // pending row carries exactly this key, so it exists in the
        // final image by construction.
        if let Some((href, hkey)) = prevalidated
            && href == fk.ref_table
            && hkey.len() == key.len()
            && hkey.iter().zip(key.iter()).all(|(a, b)| fk_key_eq(a, b))
        {
            continue;
        }
        // v2.31: PERIOD foreign keys — the scalar key must exist
        // AND the union of the referenced rows' PERIOD ranges must
        // cover this row's PERIOD range (PG19 ri_triggers.c).
        if let Some(pc) = &fk.period_col {
            let ppos = child_meta
                .column_index(pc)
                .expect("fk period col validated at DDL");
            let pval = values[ppos].clone();
            if matches!(pval, Value::Null) {
                continue;
            }
            let self_ref = fk.ref_table == child_table;
            let extra: Vec<Value> = if self_ref {
                self_new
                    .iter()
                    .filter(|v| {
                        child_pos
                            .iter()
                            .zip(key.iter())
                            .all(|(&ci, kv)| fk_key_eq(&v[ci], kv))
                    })
                    .map(|v| v[ppos].clone())
                    .collect()
            } else {
                Vec::new()
            };
            let covered = fk_period_covered(
                eng,
                snap,
                own,
                session,
                fk,
                &key,
                &pval,
                if self_ref {
                    ignore_id.map(|id| (child_table, id))
                } else {
                    None
                },
                &extra,
            )?;
            if !covered {
                let mut cols = fk.cols.clone();
                cols.push(pc.clone());
                let mut vals = key.clone();
                vals.push(pval);
                return Err(exec_err_detail(
                    "23503",
                    format!(
                        "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                        child_table, fk.name
                    ),
                    format!(
                        "{} is not present in table \"{}\".",
                        fk_key_text(&cols, &vals),
                        fk.ref_table
                    ),
                ));
            }
            continue;
        }
        let parent = eng
            .db
            .find_table(&fk.ref_table, snap, &[own], session)
            .expect("fk parent validated at DDL time");
        let parent_meta = TableMeta::of(parent);
        let ref_cols = fk_ref_cols(&parent_meta, fk)?;
        // v2.48: PG19 ri_triggers.c — the per-row check runs AS THE
        // REFERENCED TABLE'S OWNER (SetUserIdAndSecContext to
        // pk_rel->relowner + ri_CheckPermissions): the owner needs
        // SELECT on every key column and UPDATE on at least one
        // column of the referenced table (the FOR KEY SHARE lock
        // fallback), else 42501 "permission denied for table"
        // (foreign_key.sql's GRANT/REVOKE section around PKTABLE,
        // whose owner is regress_foreign_key_user).
        {
            let pk_owner = parent.owner.clone();
            if !crate::storage::is_superuser_snap(&eng.db, &pk_owner, snap, own) {
                let closure = crate::storage::role_closure(&eng.db, &pk_owner, snap, own);
                let tprivs =
                    crate::storage::table_privs_in(&eng.db, &pk_owner, parent, &closure, snap, own);
                let sel_ok = ref_cols.iter().all(|c| {
                    crate::storage::column_privs_in(
                        &eng.db, &pk_owner, parent, c, &closure, snap, own,
                    ) & crate::storage::PRIV_SELECT
                        != 0
                });
                let upd_ok = tprivs & crate::storage::PRIV_UPDATE != 0
                    || parent.columns.iter().any(|(c, _)| {
                        crate::storage::column_privs_in(
                            &eng.db, &pk_owner, parent, c, &closure, snap, own,
                        ) & crate::storage::PRIV_UPDATE
                            != 0
                    });
                if !sel_ok || !upd_ok {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for table \"{}\"",
                            fk.ref_table.rsplit('.').next().unwrap_or(&fk.ref_table)
                        ),
                    ));
                }
            }
        }
        let parent_pos: Vec<usize> = ref_cols
            .iter()
            .map(|c| {
                parent
                    .column_index(c)
                    .expect("fk ref cols validated at DDL")
            })
            .collect();
        let matches_key = |vals: &[Value]| {
            parent_pos
                .iter()
                .zip(key.iter())
                .all(|(&pi, kv)| fk_key_eq(&vals[pi], kv))
        };
        let self_ref = fk.ref_table == child_table;
        // v2.06: the key may live in any partition leaf of the
        // referenced table, not only in its (always empty) root.
        let found = fk_parent_key_exists(
            eng,
            snap,
            own,
            session,
            fk,
            &key,
            if self_ref {
                ignore_id.map(|id| (child_table, id))
            } else {
                None
            },
        )? || (self_ref && self_new.iter().any(|v| matches_key(v)));
        if !found {
            return Err(exec_err(
                "23503",
                format!(
                    "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                    child_table, fk.name
                ),
            ));
        }
    }
    Ok(())
}

/// v2.55: PG19's per-relation constraint namespace: every constraint
/// name on the table (checks, uniques, pkey, FKs and their
/// referenced-side clone names). Clone names are uniquified against
/// it (tablecmds.c ConstraintNameIsUsed via pg_constraint).
fn constraint_namespace(t: &Table) -> std::collections::HashSet<String> {
    let mut ns = std::collections::HashSet::new();
    for c in &t.checks {
        ns.insert(c.name.clone());
    }
    for u in &t.uniques {
        ns.insert(u.name.clone());
    }
    if let Some(p) = &t.pkey {
        ns.insert(p.name.clone());
    }
    for f in &t.fks {
        ns.insert(f.name.clone());
        for (_, nm, _) in &f.ref_clones {
            ns.insert(nm.clone());
        }
    }
    ns
}

fn uniquified_name(ns: &mut std::collections::HashSet<String>, base: &str) -> String {
    if ns.insert(base.to_string()) {
        return base.to_string();
    }
    for i in 1.. {
        let cand = format!("{base}_{i}");
        if ns.insert(cand.clone()) {
            return cand;
        }
    }
    unreachable!()
}

/// v2.55: DFS pre-order over the partition subtree rooted at `key`
/// (excluding `key` itself), in stored children order.
fn partition_subtree(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    key: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    if let Some(t) = eng.db.find_table(key, snap, &[own], session) {
        if let Some(pi) = &t.partition {
            for c in pi.children.iter().rev() {
                stack.push(c.clone());
            }
        }
    }
    while let Some(k) = stack.pop() {
        out.push(k.clone());
        if let Some(t) = eng.db.find_table(&k, snap, &[own], session) {
            if let Some(pi) = &t.partition {
                for c in pi.children.iter().rev() {
                    stack.push(c.clone());
                }
            }
        }
    }
    out
}

/// v2.55: name of the referenced-side clone `fk` carries for
/// partition `part_key` (the FK's own name when `part_key` is the
/// referenced root).
fn ref_clone_name(fk: &FkDef, root_key: &str, part_key: &str) -> Option<String> {
    if part_key == root_key {
        return Some(fk.name.clone());
    }
    fk.ref_clones
        .iter()
        .find(|(p, _, _)| p == part_key)
        .map(|(_, n, _)| n.clone())
}

/// v2.55: compute the full referenced-side clone set for `fk` over
/// the referenced tree as it currently stands (FK creation time,
/// PG19 addFkRecurseReferenced): every partition gets a clone named
/// by uniquifying the FK's name against the referencing table's
/// namespace; a clone's parent is the clone of its parent partition.
pub(crate) fn compute_ref_clones(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    namespace: &mut std::collections::HashSet<String>,
    fk: &FkDef,
) -> Vec<(String, String, String)> {
    let root_key = eng.db.table_storage_key(&fk.ref_table);
    let mut out: Vec<(String, String, String)> = Vec::new();
    // (partition key, parent partition key) in DFS pre-order.
    let mut assigned: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    assigned.insert(root_key.clone(), fk.name.clone());
    let mut order: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<(String, String)> = Vec::new();
    if let Some(t) = eng.db.find_table(&root_key, snap, &[own], session) {
        if let Some(pi) = &t.partition {
            for c in pi.children.iter().rev() {
                stack.push((c.clone(), root_key.clone()));
            }
        }
    }
    while let Some((k, par)) = stack.pop() {
        order.push((k.clone(), par.clone()));
        if let Some(t) = eng.db.find_table(&k, snap, &[own], session) {
            if let Some(pi) = &t.partition {
                for c in pi.children.iter().rev() {
                    stack.push((c.clone(), k.clone()));
                }
            }
        }
    }
    for (k, par) in order {
        let nm = uniquified_name(namespace, &fk.name);
        let parent_nm = assigned
            .get(&par)
            .cloned()
            .unwrap_or_else(|| fk.name.clone());
        assigned.insert(k.clone(), nm.clone());
        out.push((k, nm, parent_nm));
    }
    out
}

/// v2.55: version-commit a table mutation under its exact storage
/// key. commit_table_version re-resolves the name through the
/// search path, which can land on a different entry when bare and
/// schema-qualified spellings coexist (the fkpart9 ref split); the
/// ref-clone maintenance already knows the exact map key.
fn commit_table_key(eng: &mut Engine, ctx: &mut StmtCtx, key: &str, prev: Table, mut next: Table) {
    next.created_xmin = ctx.own;
    next.dropped_xmax = 0;
    let Some(versions) = eng.db.tables.get_mut(key) else {
        return;
    };
    let Some(old_live) = versions
        .iter_mut()
        .find(|t| crate::storage::table_visible(t, ctx.snap, &ctx.all_xids))
    else {
        return;
    };
    old_live.dropped_xmax = ctx.own;
    next.rows = std::mem::take(&mut old_live.rows);
    next.rebuild_row_index();
    old_live.rebuild_row_index();
    versions.push(next);
    ctx.writes.push(crate::storage::WriteOp::AlterTable {
        name: key.to_string(),
        prev,
        renamed_to: None,
        rewrite_rows: false,
    });
}

/// v2.55: fill in ref_clones for every top (is_local) FK on `table`
/// whose referenced tree has partitions. Called after CREATE TABLE
/// and ADD CONSTRAINT install an FK.
pub(crate) fn init_ref_clones_for_table(eng: &mut Engine, ctx: &mut StmtCtx, table: &str) {
    let Some(t) = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return;
    };
    if !t.fks.iter().any(|f| f.is_local && f.ref_clones.is_empty()) {
        return;
    }
    let mut ns = constraint_namespace(&t);
    let mut next = t.clone();
    let mut changed = false;
    for f in next.fks.iter_mut() {
        if f.is_local && f.ref_clones.is_empty() {
            let clones = compute_ref_clones(eng, ctx.snap, ctx.own, ctx.session, &mut ns, f);
            if !clones.is_empty() {
                f.ref_clones = clones;
                changed = true;
            }
        }
    }
    if changed {
        // Locate the exact map key by oid (the name may resolve to a
        // sibling entry when spellings coexist).
        let key = eng
            .db
            .tables
            .iter()
            .find(|(_, vs)| {
                vs.iter().any(|v| {
                    v.oid == t.oid && crate::storage::table_visible(v, ctx.snap, &ctx.all_xids)
                })
            })
            .map(|(k, _)| k.clone());
        if let Some(key) = key {
            commit_table_key(eng, ctx, &key, t, next);
        }
    }
}

/// v2.55: a partition was just linked under `parent_key`: extend
/// every FK whose referenced subtree contains the new partition
/// with clones for its subtree (PG19 CloneFkReferenced at ATTACH /
/// PARTITION OF). The subtree root's clone takes its supplied name
/// from its parent partition's clone; pre-existing descendants take
/// the FK's own name (the attach-batch rule).
pub(crate) fn extend_ref_clones_for_attach(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    child_key: &str,
    parent_key: &str,
) {
    // Candidate (table key, fk index) pairs: FKs whose referenced
    // root is an ancestor-or-self of the parent partition.
    let mut targets: Vec<(String, usize)> = Vec::new();
    for (tkey, versions) in &eng.db.tables {
        let Some(t) = versions
            .iter()
            .find(|v| crate::storage::table_visible(v, ctx.snap, &ctx.all_xids))
        else {
            continue;
        };
        for (i, f) in t.fks.iter().enumerate() {
            if !f.is_local {
                continue;
            }
            let root_key = eng.db.table_storage_key(&f.ref_table);
            // Is parent_key inside root_key's subtree (or root itself)?
            let mut cur = parent_key.to_string();
            let mut hit = cur == root_key;
            for _ in 0..10_000 {
                if hit {
                    break;
                }
                match eng
                    .db
                    .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|x| x.partition.as_ref())
                    .and_then(|p| p.parent.clone())
                {
                    Some(par) => {
                        cur = eng.db.table_storage_key(&par);
                        hit = cur == root_key;
                    }
                    None => break,
                }
            }
            if hit {
                targets.push((tkey.clone(), i));
            }
        }
    }
    for (tkey, fi) in targets {
        let Some(t) = eng
            .db
            .find_table(&tkey, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        else {
            continue;
        };
        let fk = t.fks[fi].clone();
        let root_key = eng.db.table_storage_key(&fk.ref_table);
        if fk.ref_clones.iter().any(|(p, _, _)| p == child_key) {
            continue;
        }
        let Some(supplied) = ref_clone_name(&fk, &root_key, parent_key) else {
            continue;
        };
        let mut ns = constraint_namespace(&t);
        let mut new_clones: Vec<(String, String, String)> = Vec::new();
        let mut assigned: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let nm = uniquified_name(&mut ns, &supplied);
        assigned.insert(child_key.to_string(), nm.clone());
        new_clones.push((child_key.to_string(), nm, supplied.clone()));
        // Pre-existing descendants of the attached subtree root:
        // supplied = the FK's name; parent = parent partition's clone.
        let mut stack: Vec<(String, String)> = Vec::new();
        if let Some(ct) = eng
            .db
            .find_table(child_key, ctx.snap, &ctx.all_xids, ctx.session)
        {
            if let Some(pi) = &ct.partition {
                for c in pi.children.iter().rev() {
                    stack.push((c.clone(), child_key.to_string()));
                }
            }
        }
        let mut order: Vec<(String, String)> = Vec::new();
        while let Some((k, par)) = stack.pop() {
            order.push((k.clone(), par.clone()));
            if let Some(ct) = eng.db.find_table(&k, ctx.snap, &ctx.all_xids, ctx.session) {
                if let Some(pi) = &ct.partition {
                    for c in pi.children.iter().rev() {
                        stack.push((c.clone(), k.clone()));
                    }
                }
            }
        }
        for (k, par) in order {
            if fk.ref_clones.iter().any(|(p, _, _)| p == &k)
                || new_clones.iter().any(|(p, _, _)| p == &k)
            {
                continue;
            }
            let cnm = uniquified_name(&mut ns, &fk.name);
            let parent_nm = assigned
                .get(&par)
                .cloned()
                .or_else(|| ref_clone_name(&fk, &root_key, &par))
                .unwrap_or_else(|| fk.name.clone());
            assigned.insert(k.clone(), cnm.clone());
            new_clones.push((k, cnm, parent_nm));
        }
        if new_clones.is_empty() {
            continue;
        }
        let mut next = t.clone();
        next.fks[fi].ref_clones.extend(new_clones);
        commit_table_key(eng, ctx, &tkey, t, next);
    }
}

/// v2.55: a partition subtree was unlinked (DETACH or DROP): remove
/// every FK clone pointing into it (PG19 drops the clone constraint
/// rows with the partition's departure).
pub(crate) fn prune_ref_clones_for_detach(eng: &mut Engine, ctx: &mut StmtCtx, child_key: &str) {
    let mut subtree: std::collections::HashSet<String> =
        partition_subtree(eng, ctx.snap, ctx.own, ctx.session, child_key)
            .into_iter()
            .collect();
    subtree.insert(child_key.to_string());
    let mut targets: Vec<(String, usize)> = Vec::new();
    for (tkey, versions) in &eng.db.tables {
        let Some(t) = versions
            .iter()
            .find(|v| crate::storage::table_visible(v, ctx.snap, &ctx.all_xids))
        else {
            continue;
        };
        for (i, f) in t.fks.iter().enumerate() {
            if f.ref_clones.iter().any(|(p, _, _)| subtree.contains(p)) {
                targets.push((tkey.clone(), i));
            }
        }
    }
    for (tkey, fi) in targets {
        let Some(t) = eng
            .db
            .find_table(&tkey, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        else {
            continue;
        };
        let mut next = t.clone();
        next.fks[fi]
            .ref_clones
            .retain(|(p, _, _)| !subtree.contains(p));
        if next.fks[fi].ref_clones.len() != t.fks[fi].ref_clones.len() {
            commit_table_key(eng, ctx, &tkey, t, next);
        }
    }
}

/// Every (child table, FK) pair in the database whose referenced table is
/// `parent`, using the versions visible to (`snap`, `own`).
pub(crate) fn fks_referencing(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    parent: &str,
) -> Vec<(String, FkDef)> {
    // v2.15: an FK referencing a partitioned ROOT also governs rows
    // deleted/updated through any of its leaves: the DELETE/UPDATE
    // planners call plan_fk_cascade per leaf, and the FK clones
    // stored on child partitions keep ref_table = the root's name,
    // so a plain name equality missed every partitioned parent
    // (parted_self_fk deleted referenced rows without a check).
    let parent_ancestors: Vec<String> = {
        let mut v = vec![parent.to_string()];
        let mut cur = parent.to_string();
        for _ in 0..32 {
            match eng
                .db
                .find_table(&cur, snap, &[own], session)
                .and_then(|t| t.partition.as_ref())
                .and_then(|p| p.parent.clone())
            {
                Some(par) => {
                    v.push(par.clone());
                    cur = par;
                }
                None => break,
            }
        }
        v
    };
    let hits = |fk: &FkDef| parent_ancestors.iter().any(|a| a == &fk.ref_table);
    let mut out = Vec::new();
    for (name, versions) in &eng.db.tables {
        if let Some(t) = versions
            .iter()
            .find(|t| crate::storage::table_visible(t, snap, &[own]))
        {
            for fk in &t.fks {
                if hits(fk) {
                    out.push((name.clone(), fk.clone()));
                }
            }
        }
    }
    // v0.22: the session's temp tables can also reference the parent.
    if let Some(tmps) = eng.db.temp_tables.get(&session) {
        for (name, t) in tmps {
            for fk in &t.fks {
                if hits(fk) {
                    out.push((name.clone(), fk.clone()));
                }
            }
        }
    }
    out
}

/// Cascaded writes collected while planning parent-side FK actions.
#[derive(Default)]
pub(crate) struct FkCascade {
    /// (table, row id, prev xmax) to delete.
    pub(crate) deletes: Vec<(String, u64, u64)>,
    /// (table, row id, prev xmax, new values) to update.
    pub(crate) updates: Vec<(String, u64, u64, Row)>,
    /// v2.15: rows the statement itself is deleting (a DELETE's
    /// primary targets). RI checks must not count them as live
    /// references — PG's RI queries run on the current command's
    /// snapshot, where a row deleted earlier in the same command
    /// is already invisible — but they are not part of `deletes`
    /// (the statement applies them itself, not the cascade).
    pub(crate) stmt_deletes: Vec<(String, u64)>,
}

impl FkCascade {
    pub(crate) fn is_planned_delete(&self, table: &str, id: u64) -> bool {
        self.deletes.iter().any(|(t, i, _)| t == table && *i == id)
            || self
                .stmt_deletes
                .iter()
                .any(|(t, i)| t == table && *i == id)
    }

    /// The values a previously planned action will leave in this
    /// row, if any (v2.06 composition: several FKs between the same
    /// parent/child pair can act on one row — PG applies each RI
    /// action to the row's current image, so later actions must
    /// start from the planned image, not the table image).
    pub(crate) fn planned_values(&self, table: &str, id: u64) -> Option<Row> {
        self.updates
            .iter()
            .find(|(t, i, _, _)| t == table && *i == id)
            .map(|(_, _, _, v)| v.clone())
    }

    /// Insert or replace the planned update for a row.
    pub(crate) fn upsert_update(&mut self, table: &str, id: u64, xmax: u64, values: Row) {
        if let Some(e) = self
            .updates
            .iter_mut()
            .find(|(t, i, _, _)| t == table && *i == id)
        {
            e.3 = values;
        } else {
            self.updates.push((table.to_string(), id, xmax, values));
        }
    }

    /// A planned delete subsumes any planned update of the row.
    pub(crate) fn supersede_with_delete(&mut self, table: &str, id: u64, xmax: u64) {
        self.updates
            .retain(|(t, i, _, _)| !(t == table && *i == id));
        if !self.is_planned_delete(table, id) {
            self.deletes.push((table.to_string(), id, xmax));
        }
    }
}

/// Plan the child-side effects of deleting/updating parent rows.
///
/// `changed` holds (row id, old values, new values or None for delete) for
/// the parent table. RESTRICT violations fail with 23503; CASCADE / SET
/// NULL / SET DEFAULT collect into `out` (recursively, depth-limited).
/// v2.31: referenced-side PERIOD check (PG19 ri_triggers.c
/// RI_FKey_noaction_upd/del over temporal FKs): after the changed
/// rows' final images are applied, every referencing row whose
/// scalar key was touched must still be covered by the union of
/// the referenced rows' PERIOD ranges for that key. The "post"
/// image is computed from the visible rows minus the changed row
/// ids plus their new images.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_fk_period_parent_change(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    parent_table: &str,
    parent_meta: &TableMeta,
    child_table: &str,
    fk: &FkDef,
    changed: &[(u64, Row, Option<Row>)],
) -> Result<(), ExecError> {
    let Some(pc) = &fk.period_col else {
        return Ok(());
    };
    // Referenced PERIOD column: explicit, or the WITHOUT OVERLAPS
    // primary key's last column for an omitted referenced list.
    let ref_pc_owned: String = match &fk.ref_period_col {
        Some(c) => c.clone(),
        None => match parent_meta
            .pkey
            .as_ref()
            .filter(|pk| pk.without_overlaps)
            .and_then(|pk| pk.cols.last().cloned())
        {
            Some(c) => c,
            None => return Ok(()),
        },
    };
    let ref_pc = &ref_pc_owned;
    let ref_cols = fk_ref_cols(parent_meta, fk)?;
    // Post-change referenced rows across the whole partition tree:
    // (scalar key, period value) pairs.
    let changed_ids: Vec<u64> = changed.iter().map(|(id, _, _)| *id).collect();
    let mut post: Vec<(Vec<Value>, Value)> = Vec::new();
    let mut stack = vec![parent_table.to_string()];
    // Include ancestors' trees: coverage may live in sibling leaves;
    // walk up to the root first.
    let mut root = parent_table.to_string();
    loop {
        let parent_of = eng
            .db
            .find_table(&root, snap, &[own], session)
            .and_then(|t| t.partition.as_ref())
            .and_then(|p| p.parent.clone());
        match parent_of {
            Some(p) => root = p,
            None => break,
        }
    }
    stack.push(root);
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    while let Some(name) = stack.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(t) = eng.db.find_table(&name, snap, &[own], session) else {
            continue;
        };
        if let Some(p) = &t.partition {
            for c in &p.children {
                stack.push(c.clone());
            }
        }
        let Ok(rc) = fk_ref_cols(&TableMeta::of(t), fk) else {
            continue;
        };
        let pos: Vec<usize> = rc
            .iter()
            .map(|c| t.column_index(c).expect("fk ref cols validated at DDL"))
            .collect();
        let ppos = t
            .column_index(ref_pc)
            .expect("fk ref period col validated at DDL");
        for r in t.rows.iter().filter(|r| row_visible(r, snap, &[own])) {
            if changed_ids.contains(&r.id) {
                continue;
            }
            post.push((
                pos.iter().map(|&i| r.values[i].clone()).collect(),
                r.values[ppos].clone(),
            ));
        }
    }
    // New images of the changed rows (in the changed table's order).
    let parent_pos: Vec<usize> = ref_cols
        .iter()
        .map(|c| {
            parent_meta
                .column_index(c)
                .expect("fk ref cols validated at DDL")
        })
        .collect();
    let parent_ppos = parent_meta
        .column_index(ref_pc)
        .expect("fk ref period col validated at DDL");
    for (_, _, nv) in changed {
        if let Some(nv) = nv {
            post.push((
                parent_pos.iter().map(|&i| nv[i].clone()).collect(),
                nv[parent_ppos].clone(),
            ));
        }
    }
    // Affected scalar keys: old and new keys of the changed rows.
    let mut affected: Vec<Vec<Value>> = Vec::new();
    for (_, old, nv) in changed {
        for vals in std::iter::once(old).chain(nv.iter()) {
            let k: Vec<Value> = parent_pos.iter().map(|&i| vals[i].clone()).collect();
            if !affected
                .iter()
                .any(|a| a.iter().zip(k.iter()).all(|(x, y)| fk_key_eq(x, y)))
            {
                affected.push(k);
            }
        }
    }
    // Referencing rows across the child's whole tree.
    let mut cstack = vec![child_table.to_string()];
    let mut cseen: std::collections::HashSet<String> = std::collections::HashSet::new();
    while let Some(cname) = cstack.pop() {
        if !cseen.insert(cname.clone()) {
            continue;
        }
        let Some(ct) = eng.db.find_table(&cname, snap, &[own], session) else {
            continue;
        };
        if let Some(p) = &ct.partition {
            for c in &p.children {
                cstack.push(c.clone());
            }
        }
        let cpos: Vec<usize> = fk
            .cols
            .iter()
            .map(|c| ct.column_index(c).expect("fk cols validated at DDL"))
            .collect();
        let cppos = ct.column_index(pc).expect("fk period col validated at DDL");
        for r in ct.rows.iter().filter(|r| row_visible(r, snap, &[own])) {
            let ckey: Vec<Value> = cpos.iter().map(|&i| r.values[i].clone()).collect();
            if ckey.iter().any(|v| matches!(v, Value::Null)) {
                continue;
            }
            if !affected
                .iter()
                .any(|a| a.iter().zip(ckey.iter()).all(|(x, y)| fk_key_eq(x, y)))
            {
                continue;
            }
            let pval = &r.values[cppos];
            if matches!(pval, Value::Null) {
                continue;
            }
            let Some(child_multi) = value_to_multi(pval) else {
                continue;
            };
            if child_multi.ranges.is_empty() {
                continue;
            }
            let mut union: Option<crate::storage::MultiVal> = None;
            for (k, pv) in &post {
                if k.iter().zip(ckey.iter()).all(|(x, y)| fk_key_eq(x, y)) {
                    if let Some(m) = value_to_multi(pv) {
                        union = Some(match union.take() {
                            None => m,
                            Some(prev) => crate::exec::ranges::multi_union(&prev, &m),
                        });
                    }
                }
            }
            let covered = match &union {
                None => false,
                Some(u) => crate::exec::ranges::multi_contains_multi(u, &child_multi),
            };
            if !covered {
                // Blame a changed row with this scalar key (prefer
                // one whose old period overlapped the child's).
                let blamed = changed
                    .iter()
                    .filter(|(_, old, _)| {
                        parent_pos
                            .iter()
                            .zip(ckey.iter())
                            .all(|(&pi, kv)| fk_key_eq(&old[pi], kv))
                    })
                    .max_by_key(|(_, old, _)| values_overlap_pub(&old[parent_ppos], pval));
                let Some((_, old, nv)) = blamed else {
                    continue;
                };
                let mut cols = ref_cols.clone();
                cols.push(ref_pc.clone());
                let mut vals: Vec<Value> = parent_pos.iter().map(|&i| old[i].clone()).collect();
                vals.push(old[parent_ppos].clone());
                return Err(exec_err_detail(
                    "23503",
                    format!(
                        "{} on table \"{}\" violates foreign key constraint \"{}\" on table \"{}\"",
                        if nv.is_some() { "update" } else { "delete" },
                        parent_table,
                        fk.name,
                        child_table
                    ),
                    format!(
                        "{} is still referenced from table \"{}\".",
                        fk_key_text(&cols, &vals),
                        child_table
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Small pub wrapper so the blame heuristic can reuse the WO
/// overlap helper.
fn values_overlap_pub(a: &Value, b: &Value) -> bool {
    crate::exec::indexes::values_overlap(a, b)
}

pub(crate) fn plan_fk_cascade(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    level: IsolationLevel,
    parent_table: &str,
    parent_meta: &TableMeta,
    changed: &[(u64, Row, Option<Row>)],
    depth: u8,
    out: &mut FkCascade,
    // v2.55: cross-partition moves among `changed`: row id ->
    // destination leaf. A move whose destination lies OUTSIDE an
    // FK's referenced relation is a DELETE from that relation
    // (PG19: the leaf's delete-side RI triggers fire), so the
    // ON DELETE action applies; a move staying inside the
    // referenced relation keeps ON UPDATE semantics.
    move_dsts: &[(u64, String)],
) -> Result<(), ExecError> {
    if depth > 16 {
        return Err(exec_err(
            "54000",
            "foreign key cascade depth exceeded".to_string(),
        ));
    }
    for (child_table, fk) in fks_referencing(eng, snap, own, session, parent_table) {
        // v2.06: NOT ENFORCED FKs never act. A currently-deferred FK
        // queues one parent entry per changed row; the action is
        // planned at fire time against the row's final image.
        if !fk.enforced {
            continue;
        }
        if fk_mode_deferred(eng, session, &child_table, &fk) {
            for (pid, old_values, _) in changed {
                queue_parent_fk(
                    eng,
                    session,
                    parent_table,
                    &child_table,
                    &fk.name,
                    *pid,
                    old_values.clone(),
                );
            }
            continue;
        }
        // v2.31: PERIOD FKs take the coverage path (NO ACTION only;
        // every other action was rejected at DDL).
        if fk.period_col.is_some() {
            check_fk_period_parent_change(
                eng,
                snap,
                own,
                session,
                parent_table,
                parent_meta,
                &child_table,
                &fk,
                changed,
            )?;
            continue;
        }
        // v2.55: the caller plans per source LEAF; an attached leaf
        // may carry no pkey clone, so fall back to the referenced
        // root's meta for the column NAMES (positions stay leaf-local).
        let ref_cols = if fk.ref_cols.is_empty() && parent_meta.pkey.is_none() {
            match eng.db.find_table(&fk.ref_table, snap, &[own], session) {
                Some(rt) => fk_ref_cols(&TableMeta::of(rt), &fk)?,
                None => fk_ref_cols(parent_meta, &fk)?,
            }
        } else {
            fk_ref_cols(parent_meta, &fk)?
        };
        let parent_pos: Vec<usize> = ref_cols
            .iter()
            .map(|c| {
                parent_meta
                    .column_index(c)
                    .expect("fk ref cols validated at DDL")
            })
            .collect();
        // Child metadata (owned; the borrow ends before recursion).
        let child_meta = {
            let t = eng
                .db
                .find_table(&child_table, snap, &[own], session)
                .expect("child table visible; engine lock held");
            TableMeta::of(t)
        };
        let child_pos: Vec<usize> = fk
            .cols
            .iter()
            .map(|c| {
                child_meta
                    .column_index(c)
                    .expect("fk cols validated at DDL")
            })
            .collect();
        for (pid, old_values, new_values) in changed {
            // v2.55: a cross-partition move out of this FK's
            // referenced relation plans as a DELETE (see the
            // move_dsts parameter note).
            let moved_out = new_values.is_some() && {
                match move_dsts.iter().find(|(id, _)| id == pid) {
                    Some((_, dst)) => {
                        let ref_key = eng.db.table_storage_key(&fk.ref_table);
                        let mut cur = Some(eng.db.table_storage_key(dst));
                        let mut inside = false;
                        while let Some(k) = cur {
                            if k == ref_key {
                                inside = true;
                                break;
                            }
                            cur = eng
                                .db
                                .find_table(&k, snap, &[own], session)
                                .and_then(|t| t.partition.as_ref())
                                .and_then(|p| p.parent.as_ref())
                                .map(|pn| eng.db.table_storage_key(pn));
                        }
                        !inside
                    }
                    None => false,
                }
            };
            let new_values: Option<&Row> = if moved_out { None } else { new_values.as_ref() };
            let old_key: Vec<Value> = parent_pos.iter().map(|&i| old_values[i].clone()).collect();
            let new_key: Option<Vec<Value>> = new_values
                .as_ref()
                .map(|nv| parent_pos.iter().map(|&i| nv[i].clone()).collect());
            if let Some(nk) = &new_key {
                if nk.len() == old_key.len()
                    && nk.iter().zip(old_key.iter()).all(|(a, b)| fk_key_eq(a, b))
                {
                    continue; // key unchanged: nothing to do
                }
            }
            let act = if new_values.is_some() {
                fk.on_update
            } else {
                fk.on_delete
            };
            // Visible child rows referencing the old key.
            let refs: Vec<(u64, u64, Row)> = {
                let t = eng
                    .db
                    .find_table(&child_table, snap, &[own], session)
                    .expect("child table visible; engine lock held");
                t.rows
                    .iter()
                    .filter(|r| row_visible(r, snap, &[own]))
                    .filter(|r| {
                        child_pos
                            .iter()
                            .zip(old_key.iter())
                            .all(|(&ci, kv)| fk_key_eq(&r.values[ci], kv))
                    })
                    .map(|r| (r.id, r.xmax, r.values.clone()))
                    .collect()
            };
            for (cid, cxmax, cvalues) in refs {
                if out.is_planned_delete(&child_table, cid) {
                    continue; // a planned delete subsumes later actions
                }
                // v2.06 composition: an earlier FK action on this
                // row (several FKs can join the same parent/child
                // pair — e.g. tasks.owner/worker/checked_by) leaves
                // a planned image; this action applies to THAT
                // image, not the table image. The pre-fix blanket
                // `contains` skip applied only the first FK's action
                // and left the row referencing the dead key.
                // v2.15: a SELF-referencing row that is itself one
                // of this call's primary changes composes from its
                // own NEW image — otherwise ON UPDATE CASCADE on
                // `SET a = 123` planned the child image (0, 123),
                // reverting the very key change being cascaded
                // (bug #6268 shape).
                let primary_new: Option<&Row> = if child_table == parent_table {
                    changed
                        .iter()
                        .find(|(id, _, _)| *id == cid)
                        .and_then(|(_, _, nv)| nv.as_ref())
                } else {
                    None
                };
                let base: Vec<Value> = match primary_new {
                    Some(nv) => nv.to_vec(),
                    None => out
                        .planned_values(&child_table, cid)
                        .map(|r| r.to_vec())
                        .unwrap_or_else(|| cvalues.to_vec()),
                };
                let base_row = Row::new(base.clone());
                match act {
                    FkAction::Restrict => {
                        // v2.48: NO ACTION (the *_no_action flag)
                        // checks against the statement's FINAL image
                        // (PG19 RI_FKey_noaction is an AFTER check):
                        // if another row changed by this statement
                        // lands ON the old key, the key still exists
                        // and nothing is violated (foreign_key.sql
                        // pp/cc: UPDATE pp SET f1=f1+1 over {11,12}
                        // with cc referencing 13 after {12,13}).
                        let is_no_action = if new_values.is_some() {
                            fk.on_update_no_action
                        } else {
                            fk.on_delete_no_action
                        };
                        if is_no_action
                            && changed.iter().any(|(_, _, nv)| {
                                nv.as_ref().is_some_and(|nv| {
                                    parent_pos
                                        .iter()
                                        .map(|&i| &nv[i])
                                        .zip(old_key.iter())
                                        .all(|(a, b)| fk_key_eq(a, b))
                                })
                            })
                        {
                            continue;
                        }
                        // If a planned action already moved this
                        // row off the old key, it no longer restricts.
                        let still_refs = child_pos
                            .iter()
                            .zip(old_key.iter())
                            .all(|(&ci, kv)| fk_key_eq(&base[ci], kv));
                        if !still_refs {
                            continue;
                        }
                        return Err(exec_err(
                            "23503",
                            format!(
                                "{} on table \"{}\" violates foreign key constraint \"{}\" on table \"{}\"",
                                if new_values.is_some() {
                                    "update"
                                } else {
                                    "delete"
                                },
                                parent_table,
                                fk.name,
                                child_table,
                            ),
                        ));
                    }
                    FkAction::Cascade => {
                        check_write_conflict(eng, cxmax, level)?;
                        check_row_lock(eng, &child_table, cid, own)?;
                        if let Some(nk) = &new_key {
                            // ON UPDATE CASCADE: move the child key.
                            let mut nv = base.to_vec();
                            for (&ci, kv) in child_pos.iter().zip(nk.iter()) {
                                nv[ci] = kv.clone();
                            }
                            check_row_constraints(
                                eng,
                                snap,
                                own,
                                session,
                                role,
                                &child_meta,
                                &child_table,
                                &nv,
                            )?;
                            if let Some(vname) = eng.db.unique_violation(
                                &child_table,
                                &nv,
                                Some(cid),
                                snap,
                                &[own],
                                session,
                            ) {
                                return Err(exec_err(
                                    "23505",
                                    format!(
                                        "duplicate key value violates unique constraint \"{}\"",
                                        vname
                                    ),
                                ));
                            }
                            // The child's own FKs must still hold.
                            // This FK is prevalidated: the parent's
                            // pending row carries the new key.
                            check_fk_child_row_pv(
                                eng,
                                snap,
                                own,
                                session,
                                &child_meta,
                                &child_table,
                                &nv,
                                &[],
                                Some(cid),
                                // v2.15: the prevalidation key is the
                                // FK's referenced table (the ROOT for
                                // a partitioned parent) — callers group
                                // `changed` by leaf, so parent_table
                                // here is a leaf name the FK never
                                // references, and the pv match missed,
                                // failing cascades into partitioned
                                // children with a phantom 23503.
                                Some((fk.ref_table.as_str(), nk.as_slice())),
                            )?;
                            let nv = Row::new(nv);
                            out.upsert_update(&child_table, cid, cxmax, nv.clone());
                            let child_meta2 = child_meta.clone();
                            plan_fk_cascade(
                                eng,
                                snap,
                                own,
                                session,
                                role,
                                level,
                                &child_table,
                                &child_meta2,
                                &[(cid, base_row.clone(), Some(nv))],
                                depth + 1,
                                out,
                                move_dsts,
                            )?;
                        } else {
                            // ON DELETE CASCADE.
                            out.supersede_with_delete(&child_table, cid, cxmax);
                            let child_meta2 = child_meta.clone();
                            plan_fk_cascade(
                                eng,
                                snap,
                                own,
                                session,
                                role,
                                level,
                                &child_table,
                                &child_meta2,
                                &[(cid, base_row.clone(), None)],
                                depth + 1,
                                out,
                                move_dsts,
                            )?;
                        }
                    }
                    FkAction::SetNull | FkAction::SetDefault => {
                        check_write_conflict(eng, cxmax, level)?;
                        check_row_lock(eng, &child_table, cid, own)?;
                        let mut nv = base.to_vec();
                        // v2.15: a SET NULL/DEFAULT column list
                        // restricts the columns actually set (PG19
                        // confdelsetcols/confupdsetcols); unlisted FK
                        // columns keep their values.
                        let list_cols = if new_values.is_some() {
                            &fk.on_update_cols
                        } else {
                            &fk.on_delete_cols
                        };
                        let set_pos: Vec<usize> = match list_cols {
                            Some(names) => child_pos
                                .iter()
                                .zip(fk.cols.iter())
                                .filter(|(_, cn)| names.contains(cn))
                                .map(|(&ci, _)| ci)
                                .collect(),
                            None => child_pos.clone(),
                        };
                        for &ci in &set_pos {
                            nv[ci] = match act {
                                FkAction::SetNull => Value::Null,
                                _ => {
                                    let (cname, ctype) = &child_meta.columns[ci];
                                    // v2.55: SET DEFAULT on a partition
                                    // leaf uses the nearest ancestor's
                                    // default when the leaf column has
                                    // none (PG19: fk_partitioned_fk_3's
                                    // row takes fk_partitioned_fk's
                                    // 2501/142857 defaults).
                                    let dflt = child_meta.defaults[ci].clone().or_else(|| {
                                        partition_ancestor_default(
                                            eng,
                                            snap,
                                            own,
                                            session,
                                            &child_table,
                                            cname,
                                        )
                                    });
                                    match &dflt {
                                        Some(d) => eval_default(
                                            eng, snap, own, session, role, d, ctype, cname,
                                        )?,
                                        None => Value::Null,
                                    }
                                }
                            };
                        }
                        check_row_constraints(
                            eng,
                            snap,
                            own,
                            session,
                            role,
                            &child_meta,
                            &child_table,
                            &nv,
                        )?;
                        if let Some(vname) = eng.db.unique_violation(
                            &child_table,
                            &nv,
                            Some(cid),
                            snap,
                            &[own],
                            session,
                        ) {
                            return Err(exec_err(
                                "23505",
                                format!(
                                    "duplicate key value violates unique constraint \"{}\"",
                                    vname
                                ),
                            ));
                        }
                        // v2.48: ON DELETE SET DEFAULT — the
                        // rewritten key must exist in the parent's
                        // FINAL image too: the rows this statement
                        // deletes must not count (foreign_key.sql
                        // defp/defc: DELETE defp f1=0 with defc
                        // defaulting to 0 fails 23503 in PG19).
                        if act == FkAction::SetDefault && new_values.is_none() {
                            let nkey: Vec<Value> =
                                child_pos.iter().map(|&ci| nv[ci].clone()).collect();
                            if nkey.iter().all(|v| !matches!(v, Value::Null)) {
                                let exclude: Vec<(String, u64)> = changed
                                    .iter()
                                    .map(|(id, _, _)| (parent_table.to_string(), *id))
                                    .collect();
                                let cnt = fk_parent_key_count_excluding(
                                    eng, snap, own, session, &fk, &nkey, &exclude,
                                )?;
                                if cnt == 0 {
                                    return Err(exec_err_detail(
                                        "23503",
                                        format!(
                                            "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                                            child_table, fk.name
                                        ),
                                        format!(
                                            "{} is not present in table \"{}\".",
                                            fk_key_text(&fk.cols, &nkey),
                                            fk.ref_table
                                        ),
                                    ));
                                }
                            }
                        }
                        // v2.48: ON UPDATE SET DEFAULT — the
                        // rewritten key must exist in the parent's
                        // FINAL image; the parent row's pending new
                        // key prevalidates exactly like the CASCADE
                        // arm (foreign_key.sql constrname3 section:
                        // the defaults equal the updated PK row's
                        // new key).
                        check_fk_child_row_pv(
                            eng,
                            snap,
                            own,
                            session,
                            &child_meta,
                            &child_table,
                            &nv,
                            &[],
                            Some(cid),
                            new_key
                                .as_ref()
                                .map(|k| (fk.ref_table.as_str(), k.as_slice())),
                        )?;
                        let nv = Row::new(nv);
                        out.upsert_update(&child_table, cid, cxmax, nv.clone());
                        let child_meta2 = child_meta.clone();
                        plan_fk_cascade(
                            eng,
                            snap,
                            own,
                            session,
                            role,
                            level,
                            &child_table,
                            &child_meta2,
                            &[(cid, base_row.clone(), Some(nv))],
                            depth + 1,
                            out,
                            move_dsts,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// v2.15: the leaf a cascaded update's new image belongs to. For a
/// row in a partition leaf, route the new image from the tree root;
/// a non-partitioned table (or a root) keeps the row in place.
/// v2.55: the default for `col` from the nearest partition ancestor
/// of `table` that defines one (PG19 SET DEFAULT on a partition row
/// uses the partitioned table's defaults when the leaf has none).
fn partition_ancestor_default(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    table: &str,
    col: &str,
) -> Option<DefaultExpr> {
    let mut cur = table.to_string();
    for _ in 0..10_000 {
        let t = eng.db.find_table(&cur, snap, &[own], session)?;
        let parent = t.partition.as_ref().and_then(|p| p.parent.clone())?;
        let pt = eng.db.find_table(&parent, snap, &[own], session)?;
        if let Some(pos) = pt.columns.iter().position(|(n, _)| n == col) {
            if let Some(d) = &pt.defaults[pos] {
                return Some(d.clone());
            }
        }
        cur = parent;
    }
    None
}

fn cascade_dest_leaf(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    values: &[Value],
) -> Result<(String, Row), ExecError> {
    let leaf = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?
        .clone();
    let Some(pinfo) = &leaf.partition else {
        return Ok((table.to_string(), Row::new(values.to_vec())));
    };
    if pinfo.parent.is_none() {
        return Ok((table.to_string(), Row::new(values.to_vec())));
    }
    // Walk to the tree root.
    let mut root = table.to_string();
    for _ in 0..10_000 {
        let t = eng
            .db
            .find_table(&root, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", root)))?;
        match t.partition.as_ref().and_then(|p| p.parent.clone()) {
            Some(p) => root = p,
            None => break,
        }
    }
    let root_t = eng
        .db
        .find_table(&root, ctx.snap, &ctx.all_xids, ctx.session)
        .expect("root resolved above")
        .clone();
    let root_pinfo = root_t.partition.clone().expect("root is partitioned");
    let root_row =
        crate::exec::partition::remap_row_to_parent(&leaf.columns, &root_t.columns, values);
    let dest = match crate::exec::partition::find_partition_leaf(
        eng,
        ctx,
        &root,
        &root_pinfo,
        &root_t.columns,
        &root_row,
    ) {
        Ok(d) => d,
        Err(e) => {
            // If the new image still fits THIS leaf's bound, the
            // row stays (routing can only fail spuriously when the
            // tree is in a state PG never produces mid-suite, e.g.
            // same-named trees from earlier schema sections); a
            // genuine no-fit keeps PG's 23514.
            let key = crate::exec::partition::eval_table_part_key(
                eng,
                ctx,
                &root,
                &root_pinfo,
                &root_t.columns,
                &root_row,
            )?;
            // v2.23: HASH roots judge by the PG row hash.
            let row_hash = if root_pinfo.method == crate::storage::PartMethod::Hash {
                crate::exec::partition::partition_row_hash(
                    eng,
                    ctx,
                    &root_pinfo,
                    &root_t.columns,
                    &key,
                )
                .ok()
            } else {
                None
            };
            let fits = leaf
                .partition
                .as_ref()
                .and_then(|p| p.bound.as_ref())
                .is_some_and(|b| {
                    crate::exec::partition::bound_contains_hash(
                        &root_pinfo.method,
                        b,
                        &key,
                        row_hash,
                    )
                });
            if fits {
                table.to_string()
            } else {
                return Err(e);
            }
        }
    };
    if dest == table {
        return Ok((table.to_string(), Row::new(values.to_vec())));
    }
    let dest_t = eng
        .db
        .find_table(&dest, ctx.snap, &ctx.all_xids, ctx.session)
        .expect("destination leaf visible")
        .clone();
    let dest_row =
        crate::exec::partition::remap_row_to_parent(&root_t.columns, &dest_t.columns, &root_row);
    Ok((dest, Row::new(dest_row)))
}

/// Apply a planned FK cascade: deletes then updates, with index
/// maintenance and write logging, like exec_update/exec_delete do.
pub(crate) fn apply_fk_cascade(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    out: FkCascade,
) -> Result<(), ExecError> {
    // Deletes.
    for (table, id, prev_xmax) in &out.deletes {
        let t = eng
            .db
            .find_table_mut(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible; engine lock held throughout");
        let pos = t
            .row_pos(*id)
            .expect("row version still present; engine lock held throughout");
        t.rows[pos].xmax = ctx.write_xid;
        ctx.writes.push(WriteOp::DeleteRow {
            table: table.clone(),
            row_id: *id,
            prev_xmax: *prev_xmax,
        });
    }
    // v2.15: a cascaded update whose new key falls outside the
    // row's leaf bound MOVES the row to the routed leaf (PG row
    // movement for RI actions — fkpart6/fkpart13 shapes). Resolve
    // every update's destination leaf before mutating anything.
    let mut dests: Vec<(String, Row)> = Vec::with_capacity(out.updates.len());
    for (table, _, _, new_values) in &out.updates {
        let dest = cascade_dest_leaf(eng, ctx, table, new_values)?;
        dests.push(dest);
    }
    // Updates = delete old version + insert new version.
    let mut new_ids = Vec::with_capacity(out.updates.len());
    for _ in 0..out.updates.len() {
        new_ids.push(eng.alloc_row_id());
    }
    let mut indexed: Vec<(String, u64, Row)> = Vec::with_capacity(out.updates.len());
    for (((table, old_id, prev_xmax, _), (dest, dest_values)), new_id) in
        out.updates.iter().zip(dests.iter()).zip(new_ids)
    {
        let t = eng
            .db
            .find_table_mut(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible; engine lock held throughout");
        let pos = t
            .row_pos(*old_id)
            .expect("row version still present; engine lock held throughout");
        // v0.13: capture the old values for the UpdateRow op (the
        // logical decoder needs them); values never change in place.
        let old_values = t.rows[pos].values.clone();
        t.rows[pos].xmax = ctx.write_xid;
        if dest == table {
            let new_values = dest_values.clone();
            t.push_version(RowVersion::plain(new_id, new_values.clone(), ctx.write_xid));
            ctx.writes.push(WriteOp::UpdateRow {
                table: table.clone(),
                old_id: *old_id,
                new_id,
                prev_xmax: *prev_xmax,
                old_values,
            });
            indexed.push((table.clone(), new_id, new_values));
        } else {
            // Row movement: delete from the source leaf, insert
            // into the destination leaf.
            ctx.writes.push(WriteOp::DeleteRow {
                table: table.clone(),
                row_id: *old_id,
                prev_xmax: *prev_xmax,
            });
            let dt = eng
                .db
                .find_table_mut(dest, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("destination leaf visible; engine lock held throughout");
            dt.push_version(RowVersion::plain(
                new_id,
                dest_values.clone(),
                ctx.write_xid,
            ));
            ctx.writes.push(WriteOp::InsertRow {
                table: dest.clone(),
                row_id: new_id,
            });
            indexed.push((dest.clone(), new_id, dest_values.clone()));
        }
    }
    for (table, new_id, new_values) in &indexed {
        eng.db
            .index_insert_row(table, *new_id, new_values, ctx.session);
    }
    Ok(())
}
