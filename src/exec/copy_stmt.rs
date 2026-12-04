// v1.78 mechanical split: moved verbatim from src/exec.rs (27424-27569).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

/// v0.10: COPY support — data layer for the server's COPY protocol.
// ---------------------------------------------------------------------------

/// v0.10: resolve the column count for a COPY target (explicit column
/// list, or the table's full width).
pub fn copy_ncols(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    table: &str,
    columns: &Option<Vec<String>>,
) -> Result<usize, ExecError> {
    if let Some(cols) = columns {
        // Validate the names while we're at it.
        let t = eng
            .db
            .find_table(table, snap, &[own], session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
        let meta = TableMeta::of(t);
        for n in cols {
            let Some(pos) = meta.columns.iter().position(|(c, _)| c == n) else {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" of relation \"{}\" does not exist", n, table),
                ));
            };
            // v2.03: PG19 copy.c — a generated column named in a
            // COPY column list is 42P10 (both directions).
            if meta.gen_cols.get(pos).is_some_and(|g| g.is_some()) {
                return Err(ExecError {
                    code: "42P10",
                    message: format!("column \"{}\" is a generated column", n),
                    detail: Some("Generated columns cannot be used in COPY.".to_string()),
                    hint: None,
                });
            }
        }
        Ok(cols.len())
    } else {
        let t = eng
            .db
            .find_table(table, snap, &[own], session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
        // v2.56: PG19 copy.c — with no explicit column list, COPY
        // covers the non-generated columns only.
        let meta = TableMeta::of(t);
        Ok(meta
            .columns
            .iter()
            .enumerate()
            .filter(|(i, _)| meta.gen_cols.get(*i).is_none_or(|g| g.is_none()))
            .count())
    }
}

/// v2.37: the effective COPY column names (explicit list, or the
/// table's columns in declaration order) — used to resolve FORCE_*
/// column names to positions before ingest.
pub fn copy_column_names(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    table: &str,
    columns: &Option<Vec<String>>,
) -> Result<Vec<String>, ExecError> {
    // Validate exactly like copy_ncols (42P01/42703/generated rules).
    copy_ncols(eng, snap, own, session, table, columns)?;
    match columns {
        Some(cols) => Ok(cols.clone()),
        None => {
            let t = eng
                .db
                .find_table(table, snap, &[own], session)
                .ok_or_else(|| {
                    exec_err("42P01", format!("relation \"{}\" does not exist", table))
                })?;
            // v2.56: default COPY column list excludes generated
            // columns (PG19 copy.c).
            let meta = TableMeta::of(t);
            Ok(meta
                .columns
                .iter()
                .enumerate()
                .filter(|(i, _)| meta.gen_cols.get(*i).is_none_or(|g| g.is_none()))
                .map(|(_, (n, _))| n.clone())
                .collect())
        }
    }
}

/// v0.10: COPY TO STDOUT — run `SELECT <cols> FROM <table>` and return
/// the (name, type) columns and the visible rows.
pub fn copy_to_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    columns: &Option<Vec<String>>,
) -> Result<(Vec<(String, ColType)>, Vec<Row>), ExecError> {
    // Validate the table/columns first (clean 42P01/42703 errors).
    copy_ncols(eng, ctx.snap, ctx.own, ctx.session, table, columns)?;
    let col_list = match columns {
        Some(cols) => cols
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", "),
        // v2.56: COPY TO with no column list emits the
        // non-generated columns (an explicit list, not `*`, so
        // generated columns stay out — PG19 copy.c).
        None => copy_column_names(eng, ctx.snap, ctx.own, ctx.session, table, &None)?
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", "),
    };
    let sql = format!(
        "SELECT {} FROM \"{}\"",
        col_list,
        table.replace('"', "\"\"")
    );
    let stmt = crate::sql::parse_statement(&sql).map_err(|e| ExecError {
        detail: None,
        hint: None,
        code: e.code,
        message: e.message,
    })?;
    match execute(eng, ctx, &stmt)? {
        ExecResult::Select { columns, rows } => Ok((columns, rows)),
        _ => Err(ExecError {
            detail: None,
            hint: None,
            code: "XX000",
            message: "internal error: COPY TO did not return rows".to_string(),
        }),
    }
}

/// v2.37: COPY (query) TO STDOUT — run the query and return its
/// columns and rows (PG19: the query is executed like a SELECT;
/// RLS and privileges apply through the normal executor path).
pub fn copy_query_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    query: &crate::sql::SelectStmt,
) -> Result<(Vec<(String, ColType)>, Vec<Row>), ExecError> {
    let stmt = Stmt::Select(query.clone());
    match execute(eng, ctx, &stmt)? {
        ExecResult::Select { columns, rows } => Ok((columns, rows)),
        _ => Err(ExecError {
            detail: None,
            hint: None,
            code: "XX000",
            message: "internal error: COPY (query) did not return rows".to_string(),
        }),
    }
}

/// v0.10: COPY FROM STDIN — insert pre-parsed rows. Returns the row count.
pub fn copy_from_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    columns: &Option<Vec<String>>,
    rows: Vec<Vec<crate::copy::CopyField>>,
) -> Result<u64, ExecError> {
    use crate::copy::CopyField;
    use crate::sql::{InsertTarget, Literal};
    let insert_rows: Vec<Vec<InsertValue>> = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|f| match f {
                    CopyField::Text(s) => InsertValue::Lit(Literal::Text(s.into())),
                    CopyField::Null => InsertValue::Lit(Literal::Null),
                })
                .collect()
        })
        .collect();
    let n = insert_rows.len() as u64;
    // v2.37: PG19 COPY FROM + RLS (copy.c CopyFrom): the INSERT
    // privilege is checked first; then, when row-level security is
    // enabled on the relation and applies to this role, COPY FROM
    // is rejected outright — 42501 via check_enable_rls when
    // row_security is off, else 0A000 "COPY FROM not supported with
    // row-level security". Owners and BYPASSRLS roles are exempt.
    {
        // Mirror exec_insert's privilege shape exactly (column list
        // -> per-column grants satisfy; no list -> table privilege),
        // so this pre-check never changes an outcome vs the INSERT
        // path below — it only runs before the RLS gate, as PG does.
        match columns {
            Some(cols) => {
                require_column_privs(eng, ctx, table, cols, crate::storage::PRIV_INSERT, "INSERT")?
            }
            None => require_table_priv(eng, ctx, table, crate::storage::PRIV_INSERT, "INSERT")?,
        }
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned();
        if let Some(t) = t {
            if t.rls_enabled
                && crate::exec::rls_applies(eng, ctx.snap, ctx.own, &t, table, ctx.role)?
            {
                return Err(ExecError {
                    detail: None,
                    hint: Some("Use INSERT statements instead.".to_string()),
                    code: "0A000",
                    message: "COPY FROM not supported with row-level security".to_string(),
                });
            }
        }
    }
    // v0.84: COPY's column list is plain names (PG has no indirection
    // in COPY) — wrap as whole-column InsertTargets.
    let targets: Option<Vec<InsertTarget>> = columns.as_ref().map(|cs| {
        cs.iter()
            .map(|name| InsertTarget {
                name: name.clone(),
                indirection: Vec::new(),
            })
            .collect()
    });
    // Reuse the full INSERT path: coercion, defaults, constraints,
    // unique indexes, foreign keys, WAL — atomically.
    let _ = exec_insert(
        eng,
        ctx,
        table,
        &None,
        // v2.28: COPY FROM treats explicitly listed columns as
        // user-supplied system values (PG19 copy.c: a listed
        // GENERATED ALWAYS identity column stores the input).
        Some(b's'),
        &targets,
        &insert_rows,
        &None,
        &[],
        &None,
        &[],
    )?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// v0.10: Window functions
// ---------------------------------------------------------------------------

/// v0.10: an executable window specification, deduplicated across the
/// query level. `wid` indexes the precomputed values in the query
/// context (`Q.wctx`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExecWindow {
    pub(crate) func: WindowFunc,
    pub(crate) args: Vec<Expr>,
    pub(crate) distinct: bool,
    pub(crate) partition_by: Vec<Expr>,
    pub(crate) order_by: Vec<OrderTerm>,
    pub(crate) frame: WindowFrame,
    /// v1.29: FILTER on a windowed aggregate (PG19 `wfunc->aggfilter`).
    pub(crate) filter: Option<Expr>,
    /// v1.31: PG19 `opt_window_exclusion_clause`; participates in
    /// window identity like `filter`.
    pub(crate) exclusion: FrameExclusion,
    /// v2.39: PG19 `null_treatment`; participates in window identity
    /// like `filter`.
    pub(crate) null_treatment: crate::sql::NullTreatment,
}
