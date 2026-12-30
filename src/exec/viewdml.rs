// v2.18: auto-updatable views (PG19 rewrite/rewriteHandler.c
// rewriteTargetView). A view with no INSTEAD OF trigger for the event
// is rewritten onto its base relation when the view query is "simply
// updatable": a single base relation, no DISTINCT / GROUP BY / HAVING
// / set operations / WITH / LIMIT / OFFSET, and no aggregates, window
// functions or set-returning functions in the target list. View
// columns whose target-list entry is a simple Var of the base are
// updatable; expression / system / whole-row entries are not
// (SQL:1999 T111 mix, per view_col_is_auto_updatable).
//
// The rewrite is a syntactic translation: target columns, SET
// assignments, WHERE (ANDed with the view qual), RETURNING and the
// ON CONFLICT arbiter are renamed from view columns to base columns
// (expression columns are substituted with their target-list
// expression where a value is read), and the ordinary table DML
// executor runs on the base relation — so defaults, identity /
// generated columns, constraints, triggers, FK actions and
// partition routing all come from the one machinery. A base that is
// itself a view recurses through the same path.
//
// WITH CHECK OPTION is enforced on the FINAL base rows (PG19
// ExecWithCheckOptions runs after BEFORE triggers): when any check
// in the view chain applies, the base DML is executed with an
// internal RETURNING capture and the applicable quals are evaluated
// over the captured rows; a violation is 44000 and the statement's
// writes are undone by the normal statement-atomicity path.
use super::*;

use crate::storage::CheckOption;

/// One view output column's mapping onto the base relation.
#[derive(Clone, Debug)]
pub(crate) enum VCol {
    /// Simple Var of the base relation: updatable, maps to this
    /// base column name.
    Base(String),
    /// Any other expression: readable by substitution, not
    /// updatable.
    Subst(Expr),
    /// Not updatable and (when `Some`) readable as this base column
    /// (system columns); the string is PG's per-column reason.
    Blocked(Option<String>, &'static str),
}

impl VCol {
    pub(crate) fn reason(&self) -> Option<&'static str> {
        match self {
            VCol::Blocked(_, r) => Some(r),
            VCol::Subst(_) => Some(R_NOTCOL),
            VCol::Base(_) => None,
        }
    }
}

/// The analysis of one auto-updatable view.
#[derive(Clone, Debug)]
pub(crate) struct AutoView {
    /// The view's own name as classified (v2.61: expressions in a
    /// view chain may qualify columns with the view's own name —
    /// e.g. a correlated `v1.c` inside the next view's EXISTS qual
    /// — and the rename must treat that qualifier like the base).
    pub name: String,
    /// Base relation name exactly as written in the view's FROM
    /// (the string the executor resolves and uses as the DML target).
    pub base: String,
    /// Alias of the base relation in the view query, if any.
    pub base_alias: Option<String>,
    /// The view's WHERE, over base-relation columns.
    pub qual: Option<Expr>,
    /// Per view output column, positionally aligned with view_cols.
    pub cols: Vec<VCol>,
    /// View output columns (name, type), CREATE VIEW aliases applied.
    pub view_cols: Vec<(String, ColType)>,
    /// The view's check-option flavor.
    pub check_option: CheckOption,
}

pub(crate) enum ViewClass {
    Auto(AutoView),
    /// PG's reason string (rewriteHandler.c gettext_noop texts).
    NotAuto(String),
}

const R_DISTINCT: &str = "Views containing DISTINCT are not automatically updatable.";
const R_GROUP: &str = "Views containing GROUP BY are not automatically updatable.";
const R_HAVING: &str = "Views containing HAVING are not automatically updatable.";
const R_SETOP: &str =
    "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.";
const R_WITH: &str = "Views containing WITH are not automatically updatable.";
const R_LIMIT: &str = "Views containing LIMIT or OFFSET are not automatically updatable.";
const R_AGG: &str = "Views that return aggregate functions are not automatically updatable.";
const R_WINDOW: &str = "Views that return window functions are not automatically updatable.";
const R_SRF: &str = "Views that return set-returning functions are not automatically updatable.";
const R_SINGLE: &str =
    "Views that do not select from a single table or view are not automatically updatable.";
const R_NOCOLS: &str = "Views that have no updatable columns are not automatically updatable.";
const R_SYSTEM: &str = "View columns that refer to system columns are not updatable.";
const R_WHOLE: &str = "View columns that return whole-row references are not updatable.";
const R_NOTCOL: &str =
    "View columns that are not columns of their base relation are not updatable.";

fn is_system_col(name: &str) -> bool {
    matches!(
        name,
        "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid"
    )
}

/// Built-in set-returning functions (a user function with
/// returns_set is detected from the catalog instead).
fn builtin_srf(name: &str) -> bool {
    matches!(
        name,
        "generate_series"
            | "generate_subscripts"
            | "unnest"
            | "regexp_split_to_table"
            | "string_to_table"
            | "json_each"
            | "jsonb_each"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "json_array_elements"
            | "jsonb_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements_text"
            | "json_populate_recordset"
            | "jsonb_populate_recordset"
            | "json_to_recordset"
            | "jsonb_to_recordset"
    )
}

fn expr_has_srf(eng: &Engine, e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if let Expr::Func { name, .. } = x {
            let n = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
            if builtin_srf(&n) {
                found = true;
            } else if let Some(defs) = eng.db.functions.get(&n) {
                if defs.iter().any(|d| d.returns_set) {
                    found = true;
                }
            }
        }
    });
    found
}

fn expr_has_window(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if matches!(x, Expr::Window { .. }) {
            found = true;
        }
    });
    found
}

/// view_columns_of without a StmtCtx (the information_schema
/// scans run from catalog contexts that only carry the pieces).
pub(crate) fn view_columns_of_db(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    view: &str,
) -> Result<Vec<(String, ColType)>, ExecError> {
    let v = eng
        .db
        .find_view(view, snap, own)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", view)))?
        .clone();
    let stmt = parse_statement(&v.query).map_err(sql_err)?;
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return Err(exec_err("XX000", "view query is not a SELECT".to_string())),
    };
    let mut cols = describe_select(eng, snap, own, session, &sel, &[], &[])?;
    for (i, a) in v.col_aliases.iter().enumerate() {
        if i < cols.len() {
            cols[i].0 = a.clone();
        }
    }
    Ok(cols)
}

/// v2.61: does view `v` actually reference column `col` of
/// `table`? PG19 records view dependencies per column (pg_depend
/// attnum), so ALTER TABLE ... DROP COLUMN is blocked only by
/// views using THAT column. The engine's `deps` are
/// relation-level; refine with (a) the view's output column names
/// (star expansions land there) and (b) an AST scan for column
/// references qualified by the table / one of its aliases, or
/// unqualified. Parse failure stays conservative (dependent).
/// This matters now that CREATE VIEW records deps from set-op
/// branches and CTE bodies too: vv4 (create_view.sql) reads tt7
/// through a UNION ALL branch but never references the
/// later-added zz, so `DROP COLUMN zz` must still succeed.
pub(crate) fn view_depends_on_column(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    vname: &str,
    v: &crate::storage::ViewDef,
    table: &str,
    col: &str,
) -> bool {
    let stmt = match parse_statement(&v.query) {
        Ok(s) => s,
        Err(_) => return true,
    };
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return true,
    };
    let leaf = table.rsplit('.').next().unwrap_or(table).to_string();
    let mut quals: Vec<String> = vec![table.to_string(), leaf.clone()];
    collect_view_table_aliases(&sel, table, &leaf, &mut quals);
    if select_refs_column(&sel, &quals, col) {
        return true;
    }
    // v2.65: `*` / NATURAL / USING references bind the view to the
    // columns that existed at CREATE VIEW time (PG19: the stored
    // query tree references attnos; a column added later is not a
    // dependency — the create_view tt2.d case). The eref snapshot
    // carries those columns; without one (post-restart) fall back
    // to the table's current columns. (Before this, the check used
    // the view's CURRENT output column names, so any later-added
    // column whose name surfaced in the expanded `*` blocked the
    // drop, and an output alias matching the column name blocked
    // it too.)
    let eref_cols: Vec<String> = match eng.db.view_erefs.get(vname) {
        Some(snap_entries) => snap_entries
            .iter()
            .find(|(rel, _)| rel == table || rel == &leaf)
            .map(|(_, cols)| cols.iter().map(|(_, n, _)| n.clone()).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let known_cols: Vec<String> = if !eref_cols.is_empty() {
        eref_cols
    } else {
        match eng.db.find_table(table, snap, &[own], session) {
            Some(t) => t.columns.iter().map(|(n, _)| n.clone()).collect(),
            None => return true,
        }
    };
    if !known_cols.iter().any(|n| n == col) {
        return false;
    }
    select_star_join_refs_column(&sel, table, &leaf, &quals, col)
}

/// v2.65: does this SELECT level (or a nested level) bind `table`
/// to `col` through a `*` item, a NATURAL join, or a USING list —
/// the implicit-reference forms select_refs_column cannot see?
fn select_star_join_refs_column(
    sel: &SelectStmt,
    table: &str,
    leaf: &str,
    quals: &[String],
    col: &str,
) -> bool {
    fn item_has_table(item: &FromItem, table: &str, leaf: &str) -> bool {
        match item {
            FromItem::Table { name, .. } => name == table || name == leaf,
            FromItem::Join { left, right, .. } => {
                item_has_table(left, table, leaf) || item_has_table(right, table, leaf)
            }
            _ => false,
        }
    }
    fn item_join_refs(item: &FromItem, table: &str, leaf: &str, col: &str) -> bool {
        match item {
            FromItem::Join {
                left,
                right,
                using,
                natural,
                ..
            } => {
                let has = item_has_table(left, table, leaf) || item_has_table(right, table, leaf);
                if has && (*natural || using.iter().any(|u| u == col)) {
                    return true;
                }
                item_join_refs(left, table, leaf, col) || item_join_refs(right, table, leaf, col)
            }
            FromItem::Derived { sub, .. } => {
                select_star_join_refs_column(sub, table, leaf, &[], col)
            }
            _ => false,
        }
    }
    // A `*` at this level expands every FROM relation of the level.
    let level_has = sel.from.iter().any(|f| item_has_table(f, table, leaf));
    if level_has {
        for it in &sel.items {
            match it {
                SelectItem::All => return true,
                SelectItem::AllOf(q) if quals.iter().any(|x| x == q) => return true,
                _ => {}
            }
        }
    }
    if sel.from.iter().any(|f| item_join_refs(f, table, leaf, col)) {
        return true;
    }
    // Nested levels: derived tables, CTE bodies, set-op branches.
    fn from_nested(item: &FromItem, table: &str, leaf: &str, quals: &[String], col: &str) -> bool {
        match item {
            FromItem::Derived { sub, .. } => {
                select_star_join_refs_column(sub, table, leaf, quals, col)
            }
            FromItem::Join { left, right, .. } => {
                from_nested(left, table, leaf, quals, col)
                    || from_nested(right, table, leaf, quals, col)
            }
            _ => false,
        }
    }
    if sel
        .from
        .iter()
        .any(|f| from_nested(f, table, leaf, quals, col))
    {
        return true;
    }
    for c in &sel.with {
        let h = match &c.body {
            CteBody::Simple(s) => select_star_join_refs_column(s, table, leaf, quals, col),
            CteBody::Union { left, right, .. } => {
                select_star_join_refs_column(left, table, leaf, quals, col)
                    || select_star_join_refs_column(right, table, leaf, quals, col)
            }
            _ => false,
        };
        if h {
            return true;
        }
    }
    if let Some(so) = &sel.set_op {
        if select_star_join_refs_column(&so.left, table, leaf, quals, col)
            || so
                .chain
                .iter()
                .any(|br| select_star_join_refs_column(&br.right, table, leaf, quals, col))
        {
            return true;
        }
    }
    false
}

fn collect_view_table_aliases(sel: &SelectStmt, table: &str, leaf: &str, out: &mut Vec<String>) {
    fn from_aliases(item: &FromItem, table: &str, leaf: &str, out: &mut Vec<String>) {
        match item {
            FromItem::Table { name, alias, .. } => {
                if name == table || name == leaf {
                    if let Some(a) = alias {
                        out.push(a.clone());
                    }
                }
            }
            FromItem::Join { left, right, .. } => {
                from_aliases(left, table, leaf, out);
                from_aliases(right, table, leaf, out);
            }
            FromItem::Derived { sub, .. } => collect_view_table_aliases(sub, table, leaf, out),
            _ => {}
        }
    }
    for f in &sel.from {
        from_aliases(f, table, leaf, out);
    }
    for c in &sel.with {
        match &c.body {
            CteBody::Simple(s) => collect_view_table_aliases(s, table, leaf, out),
            CteBody::Union { left, right, .. } => {
                collect_view_table_aliases(left, table, leaf, out);
                collect_view_table_aliases(right, table, leaf, out);
            }
            _ => {}
        }
    }
    if let Some(so) = &sel.set_op {
        collect_view_table_aliases(&so.left, table, leaf, out);
        for br in &so.chain {
            collect_view_table_aliases(&br.right, table, leaf, out);
        }
    }
}

fn select_refs_column(sel: &SelectStmt, quals: &[String], col: &str) -> bool {
    let er = |e: &Expr| expr_refs_column(e, quals, col);
    if sel
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Expr { expr, .. } if er(expr)))
        || sel.where_.as_ref().is_some_and(|w| er(w))
        || sel.having.as_ref().is_some_and(|h| er(h))
        || sel.distinct_on.iter().any(er)
        || sel.group_by.iter().any(|s| s.iter().any(er))
        || sel.order_by.iter().any(|t| er(&t.expr))
        || sel.from.iter().any(|f| from_refs_column(f, quals, col))
    {
        return true;
    }
    for c in &sel.with {
        let h = match &c.body {
            CteBody::Simple(s) => select_refs_column(s, quals, col),
            CteBody::Union { left, right, .. } => {
                select_refs_column(left, quals, col) || select_refs_column(right, quals, col)
            }
            _ => false,
        };
        if h {
            return true;
        }
    }
    if let Some(so) = &sel.set_op {
        if select_refs_column(&so.left, quals, col)
            || so
                .chain
                .iter()
                .any(|br| select_refs_column(&br.right, quals, col))
            || so.order_by.iter().any(|t| er(&t.expr))
        {
            return true;
        }
    }
    false
}

fn from_refs_column(item: &FromItem, quals: &[String], col: &str) -> bool {
    match item {
        FromItem::Join {
            left, right, on, ..
        } => {
            from_refs_column(left, quals, col)
                || from_refs_column(right, quals, col)
                || on.as_ref().is_some_and(|e| expr_refs_column(e, quals, col))
        }
        FromItem::Derived { sub, .. } => select_refs_column(sub, quals, col),
        FromItem::Values { rows, .. } => rows
            .iter()
            .any(|r| r.iter().any(|e| expr_refs_column(e, quals, col))),
        FromItem::Function { args, .. } => args.iter().any(|e| expr_refs_column(e, quals, col)),
        _ => false,
    }
}

fn expr_refs_column(e: &Expr, quals: &[String], col: &str) -> bool {
    match e {
        Expr::Column { table, name } => {
            name == col
                && match table {
                    None => true,
                    Some(q) => quals.iter().any(|x| x == q),
                }
        }
        Expr::WholeRow { qual } => quals.iter().any(|x| x == qual),
        Expr::ScalarSub(s) | Expr::ArraySubquery(s) => select_refs_column(s, quals, col),
        Expr::JsonArraySubq { query, .. } => select_refs_column(query, quals, col),
        Expr::Exists { sub, .. } => select_refs_column(sub, quals, col),
        Expr::InSub { expr, sub, .. } => {
            expr_refs_column(expr, quals, col) || select_refs_column(sub, quals, col)
        }
        Expr::Quantified { left, sub, .. } => {
            expr_refs_column(left, quals, col) || select_refs_column(sub, quals, col)
        }
        _ => {
            let mut hit = false;
            let _ = map_children(e, &mut |c| {
                if expr_refs_column(c, quals, col) {
                    hit = true;
                }
                Ok(c.clone())
            });
            hit
        }
    }
}

/// Analyze a view for auto-updatability (PG19
/// view_query_is_auto_updatable + view_cols_are_auto_updatable).
/// The view must exist (the caller has already established that).
pub(crate) fn classify_view(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
) -> Result<ViewClass, ExecError> {
    classify_view_x(eng, ctx.snap, ctx.own, ctx.session, &ctx.all_xids, view)
}

pub(crate) fn classify_view_x(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    all_xids: &[u64],
    view: &str,
) -> Result<ViewClass, ExecError> {
    classify_view_xd(eng, snap, own, session, all_xids, view, 0)
}

fn classify_view_xd(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    all_xids: &[u64],
    view: &str,
    depth: u32,
) -> Result<ViewClass, ExecError> {
    if depth > 32 {
        return Ok(ViewClass::NotAuto(R_SINGLE.to_string()));
    }
    let v = eng
        .db
        .find_view(view, snap, own)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", view)))?
        .clone();
    let stmt = parse_statement(&v.query).map_err(sql_err)?;
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return Ok(ViewClass::NotAuto(R_SINGLE.to_string())),
    };
    if sel.set_op.is_some() {
        return Ok(ViewClass::NotAuto(R_SETOP.to_string()));
    }
    if !sel.with.is_empty() {
        return Ok(ViewClass::NotAuto(R_WITH.to_string()));
    }
    if sel.distinct || !sel.distinct_on.is_empty() {
        return Ok(ViewClass::NotAuto(R_DISTINCT.to_string()));
    }
    if !sel.group_by.is_empty() {
        return Ok(ViewClass::NotAuto(R_GROUP.to_string()));
    }
    if sel.having.is_some() {
        return Ok(ViewClass::NotAuto(R_HAVING.to_string()));
    }
    if sel.limit.is_some() || sel.offset.is_some() {
        return Ok(ViewClass::NotAuto(R_LIMIT.to_string()));
    }
    for item in &sel.items {
        if let SelectItem::Expr { expr, .. } = item {
            if contains_agg(expr) {
                return Ok(ViewClass::NotAuto(R_AGG.to_string()));
            }
            if expr_has_window(expr) {
                return Ok(ViewClass::NotAuto(R_WINDOW.to_string()));
            }
            if expr_has_srf(eng, expr) {
                return Ok(ViewClass::NotAuto(R_SRF.to_string()));
            }
        }
    }
    if sel.from.len() != 1 {
        return Ok(ViewClass::NotAuto(R_SINGLE.to_string()));
    }
    let (base, base_alias, base_col_aliases) = match &sel.from[0] {
        FromItem::Table {
            name,
            alias,
            col_aliases,
            ..
        } => (name.clone(), alias.clone(), col_aliases.clone()),
        _ => return Ok(ViewClass::NotAuto(R_SINGLE.to_string())),
    };
    // The base relation's columns: `visible` = names as the view
    // query sees them (FROM column aliases applied), `real` = names
    // DML on the base must use, positionally aligned.
    let (visible_cols, real_cols): (Vec<String>, Vec<String>) =
        if let Some(t) = eng.db.find_table(&base, snap, all_xids, session) {
            let real: Vec<String> = t.columns.iter().map(|(n, _)| n.clone()).collect();
            let mut visible = real.clone();
            for (i, a) in base_col_aliases.iter().enumerate() {
                if i < visible.len() {
                    visible[i] = a.clone();
                }
            }
            (visible, real)
        } else if eng.db.find_view(&base, snap, own).is_some() {
            let cols = view_columns_of_db(eng, snap, own, session, &base)?;
            let names: Vec<String> = cols.iter().map(|(n, _)| n.clone()).collect();
            (names.clone(), names)
        } else {
            // A sequence or a missing relation: a valid view shape
            // (sequences) but not a DML target.
            return Ok(ViewClass::NotAuto(R_SINGLE.to_string()));
        };
    let view_cols = view_columns_of_db(eng, snap, own, session, view)?;
    // v2.18: when the base is itself a view, outer columns inherit
    // the INNER view's per-column classification (a Var of an inner
    // expression column is itself non-updatable). If the inner view
    // is not auto-updatable at all and has no INSTEAD OF triggers to
    // route through, the outer view is not updatable either (PG
    // checks the expanded query tree).
    let base_is_view = eng.db.find_table(&base, snap, all_xids, session).is_none()
        && eng.db.find_view(&base, snap, own).is_some();
    // v2.61: INSTEAD rules route inner DML just like INSTEAD OF
    // triggers (PG19 RewriteQuery: a view with an INSTEAD rule for
    // the event is never sent through rewriteTargetView). When the
    // inner view carries either, the outer view's columns keep the
    // LOCAL PG semantics (a Var of the inner view is updatable at
    // this hop); the inner dispatch decides per event, and a column
    // the inner auto rewrite would reject errors there, naming the
    // inner view — exactly PG's recursion.
    let inner_has_instead = if base_is_view {
        let inner_v = eng.db.find_view(&base, snap, own).unwrap().clone();
        !inner_v.triggers.is_empty()
            || [
                crate::sql::rule_event::INSERT,
                crate::sql::rule_event::UPDATE,
                crate::sql::rule_event::DELETE,
            ]
            .iter()
            .any(|ev| {
                crate::exec::rules::firing_rules(eng, &crate::exec::rules::rule_rel_key(&base), *ev)
                    .iter()
                    .any(|rule| rule.instead)
            })
    } else {
        false
    };
    let inner_kinds: Option<Vec<VCol>> = if base_is_view {
        if inner_has_instead {
            None
        } else {
            match classify_view_xd(eng, snap, own, session, all_xids, &base, depth + 1)? {
                ViewClass::Auto(inner_av) => Some(inner_av.cols),
                ViewClass::NotAuto(r) => return Ok(ViewClass::NotAuto(r)),
            }
        }
    } else {
        None
    };
    // The KIND comes from the inner classification; the NAME is
    // always this view's base-relation column at `pos` (VCol::Base
    // names a column of av.base, i.e. the inner view here — the
    // inner execution maps it further down).
    let map_inner = |pos: usize, real: &str, subst_expr: Expr| -> VCol {
        match &inner_kinds {
            Some(kinds) => match kinds.get(pos) {
                Some(VCol::Base(_)) => VCol::Base(real.to_string()),
                Some(VCol::Subst(_)) => VCol::Subst(subst_expr),
                Some(VCol::Blocked(obn, r)) => {
                    VCol::Blocked(obn.as_ref().map(|_| real.to_string()), r)
                }
                None => VCol::Base(real.to_string()),
            },
            None => VCol::Base(real.to_string()),
        }
    };
    let mut cols: Vec<VCol> = Vec::new();
    for item in &sel.items {
        match item {
            // v2.35: `(base).*` in a view definition expands like `*`.
            SelectItem::CompositeStar(_) => {
                for (pos, real) in real_cols.iter().enumerate() {
                    let e = Expr::Column {
                        table: None,
                        name: real.clone(),
                    };
                    cols.push(map_inner(pos, real, e));
                }
            }
            SelectItem::All => {
                for (pos, real) in real_cols.iter().enumerate() {
                    let e = Expr::Column {
                        table: None,
                        name: real.clone(),
                    };
                    cols.push(map_inner(pos, real, e));
                }
            }
            SelectItem::AllOf(q) => {
                let bq = base.rsplit('.').next().unwrap_or(&base);
                if q == &base || Some(q.as_str()) == base_alias.as_deref() || q == bq {
                    for (pos, real) in real_cols.iter().enumerate() {
                        let e = Expr::Column {
                            table: None,
                            name: real.clone(),
                        };
                        cols.push(map_inner(pos, real, e));
                    }
                } else {
                    return Ok(ViewClass::NotAuto(R_SINGLE.to_string()));
                }
            }
            SelectItem::Expr { expr, .. } => match expr {
                Expr::Column { table, name } => {
                    let qual_ok = match table {
                        None => true,
                        Some(q) => {
                            q == &base
                                || Some(q.as_str()) == base_alias.as_deref()
                                || q == base.rsplit('.').next().unwrap_or(&base)
                        }
                    };
                    if !qual_ok {
                        cols.push(VCol::Blocked(None, R_NOTCOL));
                    } else if is_system_col(name) {
                        cols.push(VCol::Blocked(Some(name.clone()), R_SYSTEM));
                    } else if let Some(pos) = visible_cols.iter().position(|c| c == name) {
                        let e = Expr::Column {
                            table: table.clone(),
                            name: name.clone(),
                        };
                        cols.push(map_inner(pos, &real_cols[pos], e));
                    } else {
                        cols.push(VCol::Blocked(None, R_NOTCOL));
                    }
                }
                Expr::WholeRow { .. } => cols.push(VCol::Blocked(None, R_WHOLE)),
                other => cols.push(VCol::Subst(other.clone())),
            },
        }
    }
    if cols.len() != view_cols.len() {
        // describe_select and the item walk disagree (exotic query
        // shapes): refuse rather than guess a mapping.
        return Ok(ViewClass::NotAuto(R_SINGLE.to_string()));
    }
    Ok(ViewClass::Auto(AutoView {
        name: view.to_string(),
        base,
        base_alias,
        qual: sel.where_.clone(),
        cols,
        view_cols,
        check_option: v.check_option,
    }))
}

/// PG19 error_view_not_updatable: 55000 with the reason as detail.
pub(crate) fn err_view_not_updatable(view: &str, event: &str, reason: &str) -> ExecError {
    let base = view.rsplit('.').next().unwrap_or(view);
    let msg = match event {
        "INSERT" => format!("cannot insert into view \"{}\"", base),
        "UPDATE" => format!("cannot update view \"{}\"", base),
        "DELETE" => format!("cannot delete from view \"{}\"", base),
        _ => format!("cannot merge into view \"{}\"", base),
    };
    // The runner compares SQLSTATE + message; PG's detail travels in
    // the detail field, which this engine folds into the message of
    // some errors — keep the primary message exact and append the
    // reason after a newline-free separator only via detail slot:
    let mut e = exec_err("55000", msg);
    e.detail = Some(reason.to_string());
    e
}

/// PG19 rewriteTargetView column error: 0A000 "cannot <verb> into
/// column ... of view ..." — MERGE uses "merge into column".
pub(crate) fn err_view_col_not_updatable(
    view: &str,
    event: &str,
    col: &str,
    reason: &str,
) -> ExecError {
    let base = view.rsplit('.').next().unwrap_or(view);
    let msg = match event {
        "INSERT" => format!("cannot insert into column \"{}\" of view \"{}\"", col, base),
        "UPDATE" => format!("cannot update column \"{}\" of view \"{}\"", col, base),
        _ => format!("cannot merge into column \"{}\" of view \"{}\"", col, base),
    };
    let mut e = exec_err("0A000", msg);
    e.detail = Some(reason.to_string());
    e
}

/// Does this view have at least one updatable column?
pub(crate) fn av_has_updatable(av: &AutoView) -> bool {
    av.cols.iter().any(|c| matches!(c, VCol::Base(_)))
}

/// PG19 relation_is_updatable (include_triggers = false), as used by
/// information_schema: returns (insert, update, delete) event support.
/// `cols`, when given, restricts the columns considered (the
/// include_cols bitmapset): INSERT/UPDATE then require an updatable
/// column within the set, mapped through each view hop. Recursion is
/// depth-capped (PG uses a reloid stack; cycles cannot be created
/// through CREATE VIEW's dependency checks in practice).
pub(crate) fn view_updatable_events(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    view: &str,
) -> (bool, bool, bool) {
    view_events_inner(eng, snap, own, session, view, None, 0)
}

fn view_events_inner(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    view: &str,
    cols: Option<&[String]>,
    depth: u32,
) -> (bool, bool, bool) {
    if depth > 16 {
        return (false, false, false);
    }
    // PG19 relation_is_updatable, step 1: unconditional DO INSTEAD
    // rules on THIS relation contribute their events regardless of
    // the view's shape, and they are NOT restricted by include_cols
    // (a rule-backed view reports every column updatable once the
    // UPDATE+DELETE bits are set — see pg_column_is_updatable).
    let mut events = (false, false, false);
    for (slot, ev) in [
        crate::sql::rule_event::INSERT,
        crate::sql::rule_event::UPDATE,
        crate::sql::rule_event::DELETE,
    ]
    .iter()
    .enumerate()
    {
        let has =
            crate::exec::rules::firing_rules(eng, &crate::exec::rules::rule_rel_key(view), *ev)
                .iter()
                .any(|r| r.instead && r.condition.is_none());
        match slot {
            0 => events.0 = has,
            1 => events.1 = has,
            _ => events.2 = has,
        }
    }
    if events == (true, true, true) {
        return events;
    }
    // Step 2: the automatically-updatable part. PG computes it from
    // the view's LOCAL structure and ANDs it with the base
    // relation's events (recursively), so an inner view's INSTEAD
    // rules make an outer auto-shaped view updatable for exactly
    // the ruled events even though the inner view itself is not
    // auto-updatable.
    let av = match classify_view_x(eng, snap, own, session, &[own], view) {
        Ok(ViewClass::Auto(av)) => av,
        _ => return events,
    };
    // Locally updatable columns, restricted to `cols` when given.
    let local: Vec<String> = av
        .view_cols
        .iter()
        .enumerate()
        .filter(|(i, _)| matches!(av.cols[*i], VCol::Base(_)))
        .map(|(_, (n, _))| n.clone())
        .filter(|n| cols.map(|cs| cs.iter().any(|c| c == n)).unwrap_or(true))
        .collect();
    // PG: no updatable columns in the considered set -> the auto
    // part may still support DELETE; otherwise it supports all
    // events, subject to the base relation supporting them too.
    let auto = if local.is_empty() {
        (false, false, true)
    } else {
        (true, true, true)
    };
    if eng.db.find_table(&av.base, snap, &[own], session).is_some() {
        return (events.0 || auto.0, events.1 || auto.1, events.2 || auto.2);
    }
    if eng.db.find_view(&av.base, snap, own).is_some() {
        // Map the surviving local columns to inner view column names.
        let mapped: Vec<String> = av
            .view_cols
            .iter()
            .enumerate()
            .filter(|(_, (n, _))| local.iter().any(|l| l == n))
            .filter_map(|(i, _)| match &av.cols[i] {
                VCol::Base(b) => Some(b.clone()),
                _ => None,
            })
            .collect();
        let inner = view_events_inner(eng, snap, own, session, &av.base, Some(&mapped), depth + 1);
        return (
            events.0 || (auto.0 && inner.0),
            events.1 || (auto.1 && inner.1),
            events.2 || (auto.2 && inner.2),
        );
    }
    events
}

/// PG19 pg_column_is_updatable (include_triggers = false):
/// relation_is_updatable with include_cols = {col}, requiring the
/// UPDATE and DELETE bits. The rule-event part is not column
/// restricted, so a view backed by unconditional INSTEAD rules for
/// all events reports every column updatable; the auto part
/// requires the column to be a simple Var of the base at every hop
/// (classify_view_x's propagated kinds encode exactly that).
pub(crate) fn view_col_updatable(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    view: &str,
    col: &str,
) -> bool {
    let cols = [col.to_string()];
    let (_ins, upd, del) = view_events_inner(eng, snap, own, session, view, Some(&cols), 0);
    upd && del
}

// ===========================================================================
// Expression renaming: view space -> base space.
// ===========================================================================

/// Rebuild `e` with `f` applied to every direct child expression.
/// Subquery bodies (ScalarSub / InSub.sub / Exists / Quantified.sub /
/// ArraySubquery / JsonArraySubq) are a different scope and are NOT
/// descended into: correlated references to the view inside a
/// subquery are a documented hold-back.
fn map_children(
    e: &Expr,
    f: &mut impl FnMut(&Expr) -> Result<Expr, ExecError>,
) -> Result<Expr, ExecError> {
    fn map_terms(
        terms: &[OrderTerm],
        f: &mut impl FnMut(&Expr) -> Result<Expr, ExecError>,
    ) -> Result<Vec<OrderTerm>, ExecError> {
        terms
            .iter()
            .map(|t| {
                Ok(OrderTerm {
                    expr: f(&t.expr)?,
                    desc: t.desc,
                    nulls_first: t.nulls_first,
                })
            })
            .collect()
    }
    fn opt(
        o: &Option<Box<Expr>>,
        f: &mut impl FnMut(&Expr) -> Result<Expr, ExecError>,
    ) -> Result<Option<Box<Expr>>, ExecError> {
        Ok(match o {
            Some(x) => Some(Box::new(f(x)?)),
            None => None,
        })
    }
    Ok(match e {
        Expr::Column { .. }
        | Expr::ResolvedCol { .. }
        | Expr::Literal(_)
        | Expr::Param(_)
        | Expr::WholeRow { .. }
        | Expr::ScalarSub(_)
        | Expr::ArraySubquery(_)
        | Expr::JsonArraySubq { .. }
        | Expr::Exists { .. }
        | Expr::CurrentOf(_) => e.clone(),
        Expr::Arith { op, left, right } => Expr::Arith {
            op: *op,
            left: Box::new(f(left)?),
            right: Box::new(f(right)?),
        },
        Expr::Cast {
            expr,
            to,
            written,
            ts_typmod,
        } => Expr::Cast {
            expr: Box::new(f(expr)?),
            to: *to,
            written: written.clone(),
            ts_typmod: *ts_typmod,
        },
        Expr::CastNamed { expr, name } => Expr::CastNamed {
            expr: Box::new(f(expr)?),
            name: name.clone(),
        },
        Expr::AtTimeZone { expr, zone } => Expr::AtTimeZone {
            expr: Box::new(f(expr)?),
            zone: opt(zone, f)?,
        },
        Expr::Row(elems) => Expr::Row(elems.iter().map(|x| f(x)).collect::<Result<Vec<_>, _>>()?),
        Expr::FieldAccess { expr, field } => Expr::FieldAccess {
            expr: Box::new(f(expr)?),
            field: field.clone(),
        },
        Expr::Concat(l, r) => Expr::Concat(Box::new(f(l)?), Box::new(f(r)?)),
        Expr::JsonOp { op, left, right } => Expr::JsonOp {
            op: *op,
            left: Box::new(f(left)?),
            right: Box::new(f(right)?),
        },
        Expr::Like {
            expr,
            pattern,
            not,
            ilike,
            escape,
        } => Expr::Like {
            expr: Box::new(f(expr)?),
            pattern: Box::new(f(pattern)?),
            not: *not,
            ilike: *ilike,
            escape: opt(escape, f)?,
        },
        Expr::Regex {
            expr,
            pattern,
            not,
            case_insensitive,
        } => Expr::Regex {
            expr: Box::new(f(expr)?),
            pattern: Box::new(f(pattern)?),
            not: *not,
            case_insensitive: *case_insensitive,
        },
        Expr::Between {
            expr,
            low,
            high,
            neg,
        } => Expr::Between {
            expr: Box::new(f(expr)?),
            low: Box::new(f(low)?),
            high: Box::new(f(high)?),
            neg: *neg,
        },
        Expr::IsBool { expr, neg, val } => Expr::IsBool {
            expr: Box::new(f(expr)?),
            neg: *neg,
            val: *val,
        },
        Expr::Func { name, args } => Expr::Func {
            name: name.clone(),
            args: args.iter().map(|x| f(x)).collect::<Result<Vec<_>, _>>()?,
        },
        Expr::NamedArg { name, expr } => Expr::NamedArg {
            name: name.clone(),
            expr: Box::new(f(expr)?),
        },
        // v2.21: collation wrappers rebuild around the mapped child.
        Expr::Collate { name, expr } => Expr::Collate {
            name: name.clone(),
            expr: Box::new(f(expr)?),
        },
        Expr::CollationFor { expr } => Expr::CollationFor {
            expr: Box::new(f(expr)?),
        },
        Expr::Extract { field, from } => Expr::Extract {
            field: field.clone(),
            from: Box::new(f(from)?),
        },
        Expr::Cmp { op, left, right } => Expr::Cmp {
            op: *op,
            left: Box::new(f(left)?),
            right: Box::new(f(right)?),
        },
        Expr::And(l, r) => Expr::And(Box::new(f(l)?), Box::new(f(r)?)),
        Expr::Or(l, r) => Expr::Or(Box::new(f(l)?), Box::new(f(r)?)),
        Expr::Not(x) => Expr::Not(Box::new(f(x)?)),
        Expr::BitNot(x) => Expr::BitNot(Box::new(f(x)?)),
        Expr::Neg(x) => Expr::Neg(Box::new(f(x)?)),
        Expr::Case {
            operand,
            whens,
            else_,
        } => Expr::Case {
            operand: opt(operand, f)?,
            whens: whens
                .iter()
                .map(|(a, b)| Ok((Box::new(f(a)?), Box::new(f(b)?))))
                .collect::<Result<Vec<_>, ExecError>>()?,
            else_: opt(else_, f)?,
        },
        Expr::IsNull { expr, neg } => Expr::IsNull {
            expr: Box::new(f(expr)?),
            neg: *neg,
        },
        Expr::IsDistinctFrom { left, right, neg } => Expr::IsDistinctFrom {
            left: Box::new(f(left)?),
            right: Box::new(f(right)?),
            neg: *neg,
        },
        Expr::Agg {
            func,
            arg,
            distinct,
            arg2,
            agg_order_by,
            filter,
            written,
        } => Expr::Agg {
            func: *func,
            arg: opt(arg, f)?,
            distinct: *distinct,
            arg2: opt(arg2, f)?,
            agg_order_by: map_terms(agg_order_by, f)?,
            filter: opt(filter, f)?,
            written: written.clone(),
        },
        Expr::WithinGroup {
            func,
            direct_args,
            within_order_by,
            filter,
        } => Expr::WithinGroup {
            func: *func,
            direct_args: direct_args
                .iter()
                .map(|x| f(x))
                .collect::<Result<Vec<_>, _>>()?,
            within_order_by: map_terms(within_order_by, f)?,
            filter: opt(filter, f)?,
        },
        Expr::ArrayCtor { elems, nested } => Expr::ArrayCtor {
            elems: elems.iter().map(|x| f(x)).collect::<Result<Vec<_>, _>>()?,
            nested: *nested,
        },
        Expr::Subscript { array, indices } => Expr::Subscript {
            array: Box::new(f(array)?),
            indices: indices
                .iter()
                .map(|x| f(x))
                .collect::<Result<Vec<_>, _>>()?,
        },
        Expr::Slice { array, bounds } => Expr::Slice {
            array: Box::new(f(array)?),
            bounds: bounds
                .iter()
                .map(|(lo, hi)| Ok((opt(lo, f)?, opt(hi, f)?)))
                .collect::<Result<Vec<_>, ExecError>>()?,
        },
        Expr::InSub { expr, sub, neg } => Expr::InSub {
            expr: Box::new(f(expr)?),
            sub: sub.clone(),
            neg: *neg,
        },
        Expr::Quantified {
            left,
            op,
            quant,
            sub,
        } => Expr::Quantified {
            left: Box::new(f(left)?),
            op: op.clone(),
            quant: *quant,
            sub: sub.clone(),
        },
        Expr::UserOp { op, left, right } => Expr::UserOp {
            op: op.clone(),
            left: Box::new(f(left)?),
            right: Box::new(f(right)?),
        },
        Expr::Window {
            func,
            args,
            distinct,
            partition_by,
            order_by,
            frame,
            wid,
            filter,
            exclusion,
            null_treatment,
            win_ref,
            written,
        } => Expr::Window {
            func: func.clone(),
            args: args.iter().map(|x| f(x)).collect::<Result<Vec<_>, _>>()?,
            distinct: *distinct,
            partition_by: partition_by
                .iter()
                .map(|x| f(x))
                .collect::<Result<Vec<_>, _>>()?,
            order_by: map_terms(order_by, f)?,
            frame: frame.clone(),
            wid: *wid,
            filter: opt(filter, f)?,
            exclusion: exclusion.clone(),
            null_treatment: *null_treatment,
            win_ref: win_ref.clone(),
            written: written.clone(),
        },
    })
}

/// v2.61: range names a SELECT level binds (FROM items + CTE
/// names), for the subquery deep rename's shadow check.
fn select_bound_quals(sel: &SelectStmt, out: &mut Vec<String>) {
    fn from_quals(item: &FromItem, out: &mut Vec<String>) {
        match item {
            FromItem::Table { name, alias, .. } => {
                out.push(
                    alias
                        .clone()
                        .unwrap_or_else(|| name.rsplit('.').next().unwrap_or(name).to_string()),
                );
                out.push(name.rsplit('.').next().unwrap_or(name).to_string());
            }
            FromItem::Derived { alias, .. } => out.push(alias.clone()),
            FromItem::Values { alias, .. } => out.push(alias.clone()),
            FromItem::Function { name, alias, .. } => {
                out.push(
                    alias
                        .clone()
                        .unwrap_or_else(|| name.rsplit('.').next().unwrap_or(name).to_string()),
                );
            }
            FromItem::Join { left, right, .. } => {
                from_quals(left, out);
                from_quals(right, out);
            }
        }
    }
    for item in &sel.from {
        from_quals(item, out);
    }
    for cte in &sel.with {
        out.push(cte.name.clone());
    }
}

/// v2.61: deep-rename a subquery body in BASE space. Correlated
/// references to the view's base relation (by its name or FROM
/// alias) are renamed like top-level ones — pre-v2.61
/// rename_base_expr left subquery bodies untouched, so a view
/// qual like `EXISTS (SELECT 1 FROM ref_tbl r WHERE r.a = b.a)`
/// (FROM alias `b`) failed 42703 when the check-option machinery
/// evaluated it over the base scope, and target-list scalar
/// subqueries lost their correlation the same way. A level that
/// itself binds the base name/alias shadows the outer reference:
/// its subtree is left alone. When a level has NO FROM items, an
/// unqualified column reference can only be a correlated one, so
/// it is qualified with the effective target qualifier.
/// v2.61: rename within ONE nesting level of a subquery body.
/// Like rename_base_expr, but at a level with NO FROM items an
/// unqualified column can only be a correlated reference to the
/// row the whole expression is evaluated against, so it is
/// qualified with the effective target qualifier — the plain
/// rename leaves it unqualified, and the subquery runner
/// evaluates a FROM-less SELECT's items without consulting the
/// outer scopes, yielding NULL (seen on a view target-list
/// scalar subquery in MERGE ... RETURNING t.*).
fn rename_level_expr(
    e: &Expr,
    av: &AutoView,
    target_qual: &str,
    oldnew: Option<&str>,
    no_from: bool,
) -> Expr {
    match e {
        Expr::Column { table: None, name } if no_from => Expr::Column {
            table: Some(oldnew.unwrap_or(target_qual).to_string()),
            name: name.clone(),
        },
        Expr::ScalarSub(s) => {
            Expr::ScalarSub(Box::new(rename_select_deep(s, av, target_qual, oldnew)))
        }
        Expr::ArraySubquery(s) => {
            Expr::ArraySubquery(Box::new(rename_select_deep(s, av, target_qual, oldnew)))
        }
        Expr::JsonArraySubq {
            query,
            format_json,
            ret,
            ret_ty,
        } => Expr::JsonArraySubq {
            query: Box::new(rename_select_deep(query, av, target_qual, oldnew)),
            format_json: *format_json,
            ret: ret.clone(),
            ret_ty: *ret_ty,
        },
        Expr::Exists { sub, neg } => Expr::Exists {
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
            neg: *neg,
        },
        Expr::InSub { expr, sub, neg } => Expr::InSub {
            expr: Box::new(rename_level_expr(expr, av, target_qual, oldnew, no_from)),
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
            neg: *neg,
        },
        Expr::Quantified {
            left,
            op,
            quant,
            sub,
        } => Expr::Quantified {
            left: Box::new(rename_level_expr(left, av, target_qual, oldnew, no_from)),
            op: op.clone(),
            quant: *quant,
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
        },
        Expr::Column { .. } | Expr::WholeRow { .. } => rename_base_expr(e, av, target_qual, oldnew),
        _ => map_children(e, &mut |c| {
            Ok(rename_level_expr(c, av, target_qual, oldnew, no_from))
        })
        .unwrap_or_else(|_| e.clone()),
    }
}

fn rename_select_deep(
    sel: &SelectStmt,
    av: &AutoView,
    target_qual: &str,
    oldnew: Option<&str>,
) -> SelectStmt {
    let mut bound = Vec::new();
    select_bound_quals(sel, &mut bound);
    let base_short = av.base.rsplit('.').next().unwrap_or(&av.base);
    let shadowed = bound
        .iter()
        .any(|b| b == &av.base || b == base_short || Some(b.as_str()) == av.base_alias.as_deref());
    if shadowed {
        return sel.clone();
    }
    let no_from = sel.from.is_empty() && sel.set_op.is_none();
    let ren = |e: &Expr| -> Expr { rename_level_expr(e, av, target_qual, oldnew, no_from) };
    let mut out = sel.clone();
    out.items = sel
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: ren(expr),
                alias: alias.clone(),
            },
            other => other.clone(),
        })
        .collect();
    out.where_ = sel.where_.as_ref().map(|w| ren(w));
    out.having = sel.having.as_ref().map(|h| ren(h));
    out.distinct_on = sel.distinct_on.iter().map(|d| ren(d)).collect();
    out.group_by = sel
        .group_by
        .iter()
        .map(|set| set.iter().map(|g| ren(g)).collect())
        .collect();
    out.order_by = sel
        .order_by
        .iter()
        .map(|t| OrderTerm {
            expr: ren(&t.expr),
            desc: t.desc,
            nulls_first: t.nulls_first,
        })
        .collect();
    out.from = sel
        .from
        .iter()
        .map(|f| rename_from_deep(f, av, target_qual, oldnew))
        .collect();
    out.with = sel
        .with
        .iter()
        .map(|c| {
            let mut c2 = c.clone();
            c2.body = match &c.body {
                CteBody::Simple(s) => {
                    CteBody::Simple(rename_select_deep(s, av, target_qual, oldnew))
                }
                CteBody::Union { left, right, all } => CteBody::Union {
                    left: Box::new(rename_select_deep(left, av, target_qual, oldnew)),
                    right: Box::new(rename_select_deep(right, av, target_qual, oldnew)),
                    all: *all,
                },
                other => other.clone(),
            };
            c2
        })
        .collect();
    if let Some(so) = &sel.set_op {
        let mut so2 = (**so).clone();
        so2.left = Box::new(rename_select_deep(&so.left, av, target_qual, oldnew));
        for br in so2.chain.iter_mut() {
            br.right = Box::new(rename_select_deep(&br.right, av, target_qual, oldnew));
        }
        so2.order_by = so
            .order_by
            .iter()
            .map(|t| OrderTerm {
                expr: ren(&t.expr),
                desc: t.desc,
                nulls_first: t.nulls_first,
            })
            .collect();
        out.set_op = Some(Box::new(so2));
    }
    out
}

fn rename_from_deep(
    item: &FromItem,
    av: &AutoView,
    target_qual: &str,
    oldnew: Option<&str>,
) -> FromItem {
    match item {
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
        } => FromItem::Join {
            left: Box::new(rename_from_deep(left, av, target_qual, oldnew)),
            kind: *kind,
            right: Box::new(rename_from_deep(right, av, target_qual, oldnew)),
            on: on
                .as_ref()
                .map(|e| rename_base_expr(e, av, target_qual, oldnew)),
            using: using.clone(),
            natural: *natural,
            using_alias: using_alias.clone(),
            alias: alias.clone(),
            col_aliases: col_aliases.clone(),
        },
        FromItem::Derived {
            sub,
            alias,
            col_aliases,
            lateral,
        } => FromItem::Derived {
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
            alias: alias.clone(),
            col_aliases: col_aliases.clone(),
            lateral: *lateral,
        },
        FromItem::Values {
            rows,
            alias,
            col_aliases,
            lateral,
        } => FromItem::Values {
            rows: rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|e| rename_base_expr(e, av, target_qual, oldnew))
                        .collect()
                })
                .collect(),
            alias: alias.clone(),
            col_aliases: col_aliases.clone(),
            lateral: *lateral,
        },
        FromItem::Function { args, .. } => {
            let mut f2 = item.clone();
            if let FromItem::Function { args: a2, .. } = &mut f2 {
                *a2 = args
                    .iter()
                    .map(|e| rename_base_expr(e, av, target_qual, oldnew))
                    .collect();
            }
            f2
        }
        other => other.clone(),
    }
}

/// Rename an expression written in BASE space (a Subst target-list
/// entry, or the view qual): only qualifier normalization — base
/// alias / base name become `target_qual`; with `oldnew` set (inside
/// RETURNING old./new. expansion) every base reference is forced
/// into that qualifier.
fn rename_base_expr(e: &Expr, av: &AutoView, target_qual: &str, oldnew: Option<&str>) -> Expr {
    match e {
        Expr::Column { table, name } => {
            // v2.68 (Cluster W): a BARE reference whose name is the
            // base relation itself is a whole-row reference to the
            // base row (e.g. `uv_iocu_tab::text` in a view's
            // targetlist) — the parser leaves it as an unqualified
            // column and the evaluator's whole-row fallback binds
            // it to whichever scope carries that qualifier, which
            // in an ON CONFLICT DO UPDATE is the TARGET (existing)
            // row even when the expression was renamed into the
            // EXCLUDED scope. Rewrite it to an explicit WholeRow
            // of the destination scope. A real base column of the
            // same name wins (parse analysis resolves columns
            // before whole-row Vars), so mapped columns are left
            // alone.
            if table.is_none() {
                let leaf = av.base.rsplit('.').next().unwrap_or(&av.base);
                if name == leaf
                    && !av
                        .cols
                        .iter()
                        .any(|c| matches!(c, VCol::Base(b) if b == name))
                {
                    return Expr::WholeRow {
                        qual: oldnew
                            .map(|q| q.to_string())
                            .unwrap_or_else(|| target_qual.to_string()),
                    };
                }
            }
            let new_table = if let Some(q) = oldnew {
                Some(q.to_string())
            } else {
                match table {
                    None => None,
                    Some(q)
                        if q == &av.base
                            || Some(q.as_str()) == av.base_alias.as_deref()
                            || q == av.base.rsplit('.').next().unwrap_or(&av.base)
                            // v2.61: a qualifier naming the VIEW
                            // itself (correlated refs from the next
                            // view out, e.g. `v1.c` in v2's EXISTS
                            // qual, surviving into v1's own hop)
                            // denotes this view's rows, i.e. the
                            // base rows in this space.
                            || q == &av.name
                            || q == av.name.rsplit('.').next().unwrap_or(&av.name) =>
                    {
                        Some(target_qual.to_string())
                    }
                    Some(q) => Some(q.clone()),
                }
            };
            Expr::Column {
                table: new_table,
                name: name.clone(),
            }
        }
        Expr::WholeRow { qual } => {
            if let Some(q) = oldnew {
                Expr::WholeRow {
                    qual: q.to_string(),
                }
            } else if qual == &av.base
                || Some(qual.as_str()) == av.base_alias.as_deref()
                || qual == av.base.rsplit('.').next().unwrap_or(&av.base)
                || qual == &av.name
                || qual == av.name.rsplit('.').next().unwrap_or(&av.name)
            {
                Expr::WholeRow {
                    qual: target_qual.to_string(),
                }
            } else {
                e.clone()
            }
        }
        // v2.61: subquery bodies carry correlated references to
        // the base relation — rename them too (shadow-checked).
        Expr::ScalarSub(s) => {
            Expr::ScalarSub(Box::new(rename_select_deep(s, av, target_qual, oldnew)))
        }
        Expr::ArraySubquery(s) => {
            Expr::ArraySubquery(Box::new(rename_select_deep(s, av, target_qual, oldnew)))
        }
        Expr::JsonArraySubq {
            query,
            format_json,
            ret,
            ret_ty,
        } => Expr::JsonArraySubq {
            query: Box::new(rename_select_deep(query, av, target_qual, oldnew)),
            format_json: *format_json,
            ret: ret.clone(),
            ret_ty: *ret_ty,
        },
        Expr::Exists { sub, neg } => Expr::Exists {
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
            neg: *neg,
        },
        Expr::InSub { expr, sub, neg } => Expr::InSub {
            expr: Box::new(rename_base_expr(expr, av, target_qual, oldnew)),
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
            neg: *neg,
        },
        Expr::Quantified {
            left,
            op,
            quant,
            sub,
        } => Expr::Quantified {
            left: Box::new(rename_base_expr(left, av, target_qual, oldnew)),
            op: op.clone(),
            quant: *quant,
            sub: Box::new(rename_select_deep(sub, av, target_qual, oldnew)),
        },
        _ => map_children(e, &mut |c| Ok(rename_base_expr(c, av, target_qual, oldnew)))
            .unwrap_or_else(|_| e.clone()),
    }
}

/// Context for renaming user expressions (WHERE / SET / RETURNING /
/// ON CONFLICT) from view space to base space.
pub(crate) struct Ren<'a> {
    pub view: &'a str,
    pub alias: Option<&'a str>,
    pub av: &'a AutoView,
    /// Qualifier the base executor will use for the target scope.
    pub target_qual: String,
    /// Rename unqualified column references that match view columns
    /// (true for UPDATE/DELETE/INSERT paths; false for MERGE, where
    /// unqualified references may belong to the source).
    pub unqualified: bool,
}

impl Ren<'_> {
    fn view_col(&self, name: &str) -> Option<(usize, &VCol)> {
        self.av
            .view_cols
            .iter()
            .position(|(n, _)| n == name)
            .map(|i| (i, &self.av.cols[i]))
    }
    fn is_view_qual(&self, q: &str) -> bool {
        q == self.view
            || Some(q) == self.alias
            || q == self.view.rsplit('.').next().unwrap_or(self.view)
    }
    /// A view-space column reference -> base space.
    fn col(&self, table: &Option<String>, name: &str) -> Result<Expr, ExecError> {
        if let Some(q) = table {
            if q == "old" || q == "new" {
                // RETURNING old.col / new.col.
                return match self.view_col(name) {
                    Some((_, VCol::Base(b))) => Ok(Expr::Column {
                        table: Some(q.clone()),
                        name: b.clone(),
                    }),
                    Some((_, VCol::Subst(se))) => Ok(rename_base_expr(
                        se,
                        self.av,
                        &self.target_qual,
                        Some(q.as_str()),
                    )),
                    Some((_, VCol::Blocked(Some(bn), _))) => Ok(Expr::Column {
                        table: Some(q.clone()),
                        name: bn.clone(),
                    }),
                    _ => Err(exec_err(
                        "42703",
                        format!(
                            "column \"{}\" of relation \"{}\" does not exist",
                            name, self.view
                        ),
                    )),
                };
            }
            if q == "excluded" {
                // ON CONFLICT's proposed-row reference. An expression
                // column reads as its defining expression evaluated
                // over the proposed row's base columns (PG semantics:
                // excluded.<viewcol> for a non-simple column is the
                // expression over EXCLUDED's underlying values).
                return match self.view_col(name) {
                    Some((_, VCol::Base(b))) => Ok(Expr::Column {
                        table: Some("excluded".to_string()),
                        name: b.clone(),
                    }),
                    Some((_, VCol::Subst(se))) => {
                        Ok(rename_base_expr(se, self.av, "excluded", None))
                    }
                    Some((_, VCol::Blocked(Some(bn), _))) => Ok(Expr::Column {
                        table: Some("excluded".to_string()),
                        name: bn.clone(),
                    }),
                    _ => Ok(Expr::Column {
                        table: table.clone(),
                        name: name.to_string(),
                    }),
                };
            }
            if !self.is_view_qual(q) {
                return Ok(Expr::Column {
                    table: table.clone(),
                    name: name.to_string(),
                });
            }
            // Qualified by the view name/alias: fall through to the
            // view-column resolution below.
        } else if !self.unqualified {
            return Ok(Expr::Column {
                table: None,
                name: name.to_string(),
            });
        } else if (name == "old" || name == "new") && self.view_col(name).is_none() {
            // Bare `old` / `new` in RETURNING: PG's whole-row forms;
            // the base executor resolves them.
            return Ok(Expr::Column {
                table: None,
                name: name.to_string(),
            });
        }
        match self.view_col(name) {
            Some((_, VCol::Base(b))) => Ok(Expr::Column {
                table: Some(self.target_qual.clone()),
                name: b.clone(),
            }),
            Some((_, VCol::Subst(se))) => {
                Ok(rename_base_expr(se, self.av, &self.target_qual, None))
            }
            Some((_, VCol::Blocked(Some(bn), _))) => Ok(Expr::Column {
                table: Some(self.target_qual.clone()),
                name: bn.clone(),
            }),
            _ => Ok(Expr::Column {
                table: table.clone(),
                name: name.to_string(),
            }),
        }
    }
    /// v2.68 (Cluster W): the VIEW row for one base-space scope, as
    /// a ROW(...) construction over that scope: base-mapped columns
    /// read the scope's base columns, expression columns evaluate
    /// their defining expression over the scope (PG19
    /// rewriteTargetView: a whole-row reference to the view expands
    /// to the view's targetlist applied to the base row — it must
    /// NOT collapse to a whole-row Var of the base relation, whose
    /// rowtype lacks the view's constant/expression columns and
    /// column order). `scope` is the target qualifier for the
    /// primary row, or "old" / "new" / "excluded".
    pub(crate) fn whole_row_expr(&self, scope: &str) -> Expr {
        let oldnew = if scope == "old" || scope == "new" {
            Some(scope)
        } else {
            None
        };
        let mut elems = Vec::with_capacity(self.av.cols.len());
        for c in &self.av.cols {
            elems.push(match c {
                VCol::Base(b) => Expr::Column {
                    table: Some(scope.to_string()),
                    name: b.clone(),
                },
                VCol::Subst(se) => rename_base_expr(se, self.av, scope, oldnew),
                VCol::Blocked(Some(bn), _) => Expr::Column {
                    table: Some(scope.to_string()),
                    name: bn.clone(),
                },
                VCol::Blocked(None, _) => Expr::Literal(Literal::Null),
            });
        }
        Expr::Row(elems)
    }

    /// `scope.* IS NULL`-style guard: true when every base-mapped
    /// column of the scope row is NULL, i.e. the scope row is the
    /// absent image (OLD for an INSERT, NEW for a DELETE in MERGE
    /// RETURNING). PG's old/new are then the NULL datum, and each
    /// projected field is NULL — an expression column must not
    /// evaluate its constant/expression over the all-NULL row.
    /// (Same all-NULL heuristic as eval_wholerow: a genuine row
    /// whose base columns are all NULL is indistinguishable here.)
    fn scope_all_null_cond(&self, scope: &str) -> Option<Expr> {
        let mut cond: Option<Expr> = None;
        let mut seen: Vec<&str> = Vec::new();
        for c in &self.av.cols {
            let b = match c {
                VCol::Base(b) => Some(b.as_str()),
                VCol::Blocked(Some(bn), _) => Some(bn.as_str()),
                _ => None,
            };
            if let Some(b) = b {
                if seen.contains(&b) {
                    continue;
                }
                seen.push(b);
                let isn = Expr::IsNull {
                    expr: Box::new(Expr::Column {
                        table: Some(scope.to_string()),
                        name: b.to_string(),
                    }),
                    neg: false,
                };
                cond = Some(match cond {
                    None => isn,
                    Some(prev) => Expr::And(Box::new(prev), Box::new(isn)),
                });
            }
        }
        cond
    }

    /// Wrap `inner` so it yields NULL when the old/new scope row
    /// is the absent image (see scope_all_null_cond).
    fn guard_absent_image(&self, scope: &str, inner: Expr) -> Expr {
        match self.scope_all_null_cond(scope) {
            Some(cond) => Expr::Case {
                operand: None,
                whens: vec![(Box::new(cond), Box::new(Expr::Literal(Literal::Null)))],
                else_: Some(Box::new(inner)),
            },
            None => inner,
        }
    }

    /// A whole-row reference in view space -> the view row over
    /// the matching base-space scope (Cluster W).
    fn whole_row_for(&self, qual: &str) -> Option<Expr> {
        if self.is_view_qual(qual) {
            Some(self.whole_row_expr(&self.target_qual.clone()))
        } else if qual == "excluded" {
            Some(self.whole_row_expr("excluded"))
        } else if qual == "old" || qual == "new" {
            let row = self.whole_row_expr(qual);
            Some(self.guard_absent_image(qual, row))
        } else {
            None
        }
    }

    pub(crate) fn expr(&self, e: &Expr) -> Result<Expr, ExecError> {
        match e {
            Expr::Column { table, name } => self.col(table, name),
            Expr::WholeRow { qual } => match self.whole_row_for(qual) {
                Some(x) => Ok(x),
                None => Ok(e.clone()),
            },
            // v2.61: subquery bodies are a nested scope, but
            // CORRELATED references qualified by the view name /
            // alias still denote this view's columns and must be
            // renamed into base space — map_children treats
            // subqueries as leaves, which used to strand a
            // `v1.c` inside v2's EXISTS qual all the way into the
            // UPDATE on t1 (42703 "column c does not exist").
            Expr::ScalarSub(s) => Ok(Expr::ScalarSub(Box::new(self.select_deep(s, &[])?))),
            Expr::ArraySubquery(s) => Ok(Expr::ArraySubquery(Box::new(self.select_deep(s, &[])?))),
            Expr::JsonArraySubq {
                query,
                format_json,
                ret,
                ret_ty,
            } => Ok(Expr::JsonArraySubq {
                query: Box::new(self.select_deep(query, &[])?),
                format_json: *format_json,
                ret: ret.clone(),
                ret_ty: *ret_ty,
            }),
            Expr::Exists { sub, neg } => Ok(Expr::Exists {
                sub: Box::new(self.select_deep(sub, &[])?),
                neg: *neg,
            }),
            Expr::InSub { expr, sub, neg } => Ok(Expr::InSub {
                expr: Box::new(self.expr(expr)?),
                sub: Box::new(self.select_deep(sub, &[])?),
                neg: *neg,
            }),
            Expr::Quantified {
                left,
                op,
                quant,
                sub,
            } => Ok(Expr::Quantified {
                left: Box::new(self.expr(left)?),
                op: op.clone(),
                quant: *quant,
                sub: Box::new(self.select_deep(sub, &[])?),
            }),
            _ => map_children(e, &mut |c| self.expr(c)),
        }
    }

    /// Deep-rename one subquery level in view space (see the
    /// subquery arms of `expr`). `outer_bound` carries the
    /// qualifiers bound by enclosing subquery levels.
    fn select_deep(
        &self,
        sel: &SelectStmt,
        outer_bound: &[String],
    ) -> Result<SelectStmt, ExecError> {
        // Shadowing: a level that binds the view's own name/alias
        // as a FROM item makes refs to that name denote the inner
        // binding — leave the whole level untouched.
        let mut own: Vec<String> = Vec::new();
        select_bound_quals(sel, &mut own);
        if own.iter().any(|q| self.is_view_qual(q)) {
            return Ok(sel.clone());
        }
        let mut bound: Vec<String> = outer_bound.to_vec();
        bound.extend(own);
        let no_from = sel.from.is_empty() && sel.set_op.is_none();
        let lvl = |e: &Expr| self.level_deep(e, &bound, no_from);
        let mut out = sel.clone();
        out.items = sel
            .items
            .iter()
            .map(|it| match it {
                SelectItem::Expr { expr, alias } => Ok(SelectItem::Expr {
                    expr: lvl(expr)?,
                    alias: alias.clone(),
                }),
                other => Ok(other.clone()),
            })
            .collect::<Result<_, ExecError>>()?;
        out.where_ = sel.where_.as_ref().map(|w| lvl(w)).transpose()?;
        out.having = sel.having.as_ref().map(|h| lvl(h)).transpose()?;
        out.distinct_on = sel
            .distinct_on
            .iter()
            .map(|d| lvl(d))
            .collect::<Result<_, ExecError>>()?;
        out.group_by = sel
            .group_by
            .iter()
            .map(|set| set.iter().map(|g| lvl(g)).collect::<Result<_, ExecError>>())
            .collect::<Result<_, ExecError>>()?;
        out.order_by = sel
            .order_by
            .iter()
            .map(|t| {
                Ok(OrderTerm {
                    expr: lvl(&t.expr)?,
                    desc: t.desc,
                    nulls_first: t.nulls_first,
                })
            })
            .collect::<Result<_, ExecError>>()?;
        out.from = sel
            .from
            .iter()
            .map(|f| self.from_deep(f, &bound))
            .collect::<Result<_, ExecError>>()?;
        out.with = sel
            .with
            .iter()
            .map(|c| {
                let mut c2 = c.clone();
                c2.body = match &c.body {
                    CteBody::Simple(s) => CteBody::Simple(self.select_deep(s, &bound)?),
                    CteBody::Union { left, right, all } => CteBody::Union {
                        left: Box::new(self.select_deep(left, &bound)?),
                        right: Box::new(self.select_deep(right, &bound)?),
                        all: *all,
                    },
                    other => other.clone(),
                };
                Ok(c2)
            })
            .collect::<Result<_, ExecError>>()?;
        if let Some(so) = &sel.set_op {
            let mut so2 = (**so).clone();
            so2.left = Box::new(self.select_deep(&so.left, &bound)?);
            for br in so2.chain.iter_mut() {
                br.right = Box::new(self.select_deep(&br.right, &bound)?);
            }
            so2.order_by = so
                .order_by
                .iter()
                .map(|t| {
                    Ok(OrderTerm {
                        expr: lvl(&t.expr)?,
                        desc: t.desc,
                        nulls_first: t.nulls_first,
                    })
                })
                .collect::<Result<_, ExecError>>()?;
            out.set_op = Some(Box::new(so2));
        }
        Ok(out)
    }

    /// Rename correlated references at one subquery level.
    fn level_deep(&self, e: &Expr, bound: &[String], no_from: bool) -> Result<Expr, ExecError> {
        match e {
            Expr::Column { table, name } => match table {
                Some(q) if bound.iter().any(|b| b == q) => Ok(e.clone()),
                Some(q) if self.is_view_qual(q) => self.col(table, name),
                // v2.68 (Cluster W): old./new./excluded.-qualified
                // refs inside a subquery still denote THIS hop's
                // pseudo-rows — a prior hop's whole-row expansion
                // (old.aa over the outer view) must be re-mapped
                // through this view's columns (old.a over the
                // base), or the base executor dies 42703.
                Some(q) if q == "old" || q == "new" || q == "excluded" => self.col(table, name),
                Some(_) => Ok(e.clone()),
                None => {
                    // At a FROM-less level an unqualified ref can
                    // only be correlated; at a level with a FROM it
                    // may bind locally, so leave it for the runner's
                    // own scope resolution.
                    if no_from && self.view_col(name).is_some() {
                        self.col(table, name)
                    } else {
                        Ok(e.clone())
                    }
                }
            },
            Expr::WholeRow { qual } => match self.whole_row_for(qual) {
                Some(x) => Ok(x),
                None => Ok(e.clone()),
            },
            Expr::ScalarSub(s) => Ok(Expr::ScalarSub(Box::new(self.select_deep(s, bound)?))),
            Expr::ArraySubquery(s) => {
                Ok(Expr::ArraySubquery(Box::new(self.select_deep(s, bound)?)))
            }
            Expr::JsonArraySubq {
                query,
                format_json,
                ret,
                ret_ty,
            } => Ok(Expr::JsonArraySubq {
                query: Box::new(self.select_deep(query, bound)?),
                format_json: *format_json,
                ret: ret.clone(),
                ret_ty: *ret_ty,
            }),
            Expr::Exists { sub, neg } => Ok(Expr::Exists {
                sub: Box::new(self.select_deep(sub, bound)?),
                neg: *neg,
            }),
            Expr::InSub { expr, sub, neg } => Ok(Expr::InSub {
                expr: Box::new(self.level_deep(expr, bound, no_from)?),
                sub: Box::new(self.select_deep(sub, bound)?),
                neg: *neg,
            }),
            Expr::Quantified {
                left,
                op,
                quant,
                sub,
            } => Ok(Expr::Quantified {
                left: Box::new(self.level_deep(left, bound, no_from)?),
                op: op.clone(),
                quant: *quant,
                sub: Box::new(self.select_deep(sub, bound)?),
            }),
            _ => map_children(e, &mut |c| self.level_deep(c, bound, no_from)),
        }
    }

    fn from_deep(&self, item: &FromItem, bound: &[String]) -> Result<FromItem, ExecError> {
        match item {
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
            } => Ok(FromItem::Join {
                left: Box::new(self.from_deep(left, bound)?),
                kind: *kind,
                right: Box::new(self.from_deep(right, bound)?),
                on: on
                    .as_ref()
                    .map(|e| self.level_deep(e, bound, false))
                    .transpose()?,
                using: using.clone(),
                natural: *natural,
                using_alias: using_alias.clone(),
                alias: alias.clone(),
                col_aliases: col_aliases.clone(),
            }),
            FromItem::Derived {
                sub,
                alias,
                col_aliases,
                lateral,
            } => Ok(FromItem::Derived {
                sub: Box::new(self.select_deep(sub, bound)?),
                alias: alias.clone(),
                col_aliases: col_aliases.clone(),
                lateral: *lateral,
            }),
            FromItem::Values {
                rows,
                alias,
                col_aliases,
                lateral,
            } => Ok(FromItem::Values {
                rows: rows
                    .iter()
                    .map(|r| {
                        r.iter()
                            .map(|e| self.level_deep(e, bound, false))
                            .collect::<Result<_, ExecError>>()
                    })
                    .collect::<Result<_, ExecError>>()?,
                alias: alias.clone(),
                col_aliases: col_aliases.clone(),
                lateral: *lateral,
            }),
            FromItem::Function { args, .. } => {
                let mut out = item.clone();
                if let FromItem::Function { args: a2, .. } = &mut out {
                    *a2 = args
                        .iter()
                        .map(|e| self.level_deep(e, bound, false))
                        .collect::<Result<_, ExecError>>()?;
                }
                Ok(out)
            }
            other => Ok(other.clone()),
        }
    }
}

// ===========================================================================
// Check-option collection + capture-mode RETURNING projection.
// ===========================================================================

/// A check to enforce on final rows, in `av.base` space.
struct PendingCheck {
    owner: String,
    qual: Expr,
}

/// Invert one rename step: an expression over view `w`'s BASE
/// columns -> the same expression over `w`'s OUTPUT columns.
/// Returns None when a referenced column is not a simple Var of
/// w's base (the value is not recoverable from w's output row).
fn invert_rename(e: &Expr, w: &AutoView) -> Option<Expr> {
    match e {
        Expr::Column { name, .. } => {
            let pos = w
                .cols
                .iter()
                .position(|c| matches!(c, VCol::Base(b) if b == name))?;
            Some(Expr::Column {
                table: None,
                name: w.view_cols[pos].0.clone(),
            })
        }
        Expr::WholeRow { .. } => None,
        _ => {
            let mut failed = false;
            let out = map_children(e, &mut |c| match invert_rename(c, w) {
                Some(x) => Ok(x),
                None => {
                    failed = true;
                    Ok(c.clone())
                }
            })
            .ok()?;
            if failed { None } else { Some(out) }
        }
    }
}

/// The checks this statement must enforce at THIS view level
/// (PG19 rewriteTargetView's WithCheckOption collection): the
/// view's own qual when it carries a check option, plus — for
/// CASCADED — every underlying view's qual translated into this
/// view's base space. LOCAL relies on the recursion to enforce
/// flagged underlying views in their own space.
fn collect_checks(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
    av: &AutoView,
) -> Result<Vec<PendingCheck>, ExecError> {
    let mut out = Vec::new();
    if !av.check_option.present() {
        return Ok(out);
    }
    if let Some(q) = &av.qual {
        out.push(PendingCheck {
            owner: view.rsplit('.').next().unwrap_or(view).to_string(),
            qual: rename_base_expr(q, av, &av.base, None),
        });
    }
    if av.check_option == CheckOption::Cascaded {
        // Walk the chain, translating each deeper qual up into
        // av.base space one inverse rename at a time.
        let mut chain: Vec<(String, AutoView)> = Vec::new();
        let mut cur_base = av.base.clone();
        loop {
            let Some(wv) = eng.db.find_view(&cur_base, ctx.snap, ctx.own) else {
                break;
            };
            // PG19: the cascade stops at a view with INSTEAD OF
            // triggers — the row never flows through that view's
            // query, so neither its qual nor anything below it is
            // checked ("check options don't work with INSTEAD
            // triggers/rules").
            if wv
                .triggers
                .iter()
                .any(|t| t.timing == crate::sql::TriggerTiming::InsteadOf)
            {
                break;
            }
            match classify_view(eng, ctx, &cur_base)? {
                ViewClass::Auto(w) => {
                    let next = w.base.clone();
                    chain.push((cur_base.clone(), w));
                    cur_base = next;
                }
                ViewClass::NotAuto(_) => break,
            }
        }
        // chain[i] is the view whose output space is chain[i-1]'s
        // base space (av.base for i=0). The qual of chain[i] lives
        // in chain[i].base space; invert through chain[i], then
        // chain[i-1], ..., chain[0] to reach av.base space.
        for i in 0..chain.len() {
            let (wname, w) = &chain[i];
            let Some(q) = &w.qual else { continue };
            let mut expr = q.clone();
            let mut ok = true;
            for j in (0..=i).rev() {
                match invert_rename(&expr, &chain[j].1) {
                    Some(x) => expr = x,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                // The refs are now av.base's output column names,
                // unqualified.
                out.push(PendingCheck {
                    owner: wname.rsplit('.').next().unwrap_or(wname).to_string(),
                    qual: expr,
                });
            }
        }
    }
    Ok(out)
}

/// Columns of the relation `av.base` (a table's columns, or a
/// view's output columns), for capture scopes.
fn base_scope_cols(
    eng: &Engine,
    ctx: &StmtCtx,
    av: &AutoView,
) -> Result<Vec<(String, ColType)>, ExecError> {
    if let Some(t) = eng
        .db
        .find_table(&av.base, ctx.snap, &ctx.all_xids, ctx.session)
    {
        Ok(t.columns.clone())
    } else {
        view_columns_of(eng, ctx, &av.base)
    }
}

fn qcols_of(qual: &str, cols: &[(String, ColType)]) -> Vec<QCol> {
    cols.iter()
        .enumerate()
        .map(|(i, (n, ty))| QCol {
            qual: qual.to_string(),
            name: n.clone(),
            ty: *ty,
            hidden: false,
            src_ord: i as u32,
        })
        .collect()
}

/// Precomputed scope for repeated `eval_scoped` calls against the same
/// (qualifier, column-list) pair: every call site here evaluates many
/// rows (and/or many expressions) against one fixed base-relation scope
/// per statement, so the `QCol`/`RowProv` vectors -- built once here --
/// are reused instead of being re-derived (re-cloning every column name)
/// on every row.
struct ScopeCtx {
    qc: Vec<QCol>,
    prov: Vec<RowProv>,
}

fn scope_ctx(qual: &str, cols: &[(String, ColType)]) -> ScopeCtx {
    ScopeCtx {
        qc: qcols_of(qual, cols),
        prov: vec![RowProv {
            qual: qual.to_string(),
            table: qual.to_string(),
            row_id: u64::MAX,
        }],
    }
}

fn eval_scoped(
    eng: &mut Engine,
    ctx: &StmtCtx,
    scope: &ScopeCtx,
    row: &[Value],
    expr: &Expr,
) -> Result<Value, ExecError> {
    eval_dml_expr(
        eng,
        ctx.snap,
        ctx.own,
        ctx.session,
        ctx.role,
        &[(&scope.qc, row)],
        Some(&scope.prov),
        expr,
        &[],
        None,
        None,
    )
}

/// Enforce the collected checks over final (new) base rows.
fn enforce_checks(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    av: &AutoView,
    base_cols: &[(String, ColType)],
    checks: &[PendingCheck],
    new_rows: &[Row],
) -> Result<(), ExecError> {
    let scope = scope_ctx(&av.base, base_cols);
    for row in new_rows {
        for chk in checks {
            let v = eval_scoped(eng, ctx, &scope, row, &chk.qual)?;
            if v != Value::Bool(true) {
                return Err(exec_err(
                    "44000",
                    format!("new row violates check option for view \"{}\"", chk.owner),
                ));
            }
        }
    }
    Ok(())
}

/// Build the view-space row for one base-space row.
fn view_row_from_base(
    eng: &mut Engine,
    ctx: &StmtCtx,
    av: &AutoView,
    base_cols: &[(String, ColType)],
    scope: &ScopeCtx,
    base_row: &[Value],
) -> Result<Vec<Value>, ExecError> {
    let mut out = Vec::with_capacity(av.cols.len());
    for c in &av.cols {
        out.push(match c {
            VCol::Base(b) | VCol::Blocked(Some(b), _) => base_cols
                .iter()
                .position(|(n, _)| n == b)
                .and_then(|i| base_row.get(i).cloned())
                .unwrap_or(Value::Null),
            VCol::Subst(e) => eval_scoped(eng, ctx, scope, base_row, e)?,
            VCol::Blocked(None, _) => Value::Null,
        });
    }
    Ok(out)
}

/// Does this RETURNING list need capture mode (star forms, whole
/// rows, or old/new references the base executor cannot evaluate)?
/// Does the RETURNING list read the OLD row (old.* / old.col /
/// bare `old`)?
fn returning_refs_old(returning: &[SelectItem]) -> bool {
    returning.iter().any(|item| match item {
        SelectItem::AllOf(q) => q == "old",
        SelectItem::Expr { expr, .. } => {
            let mut n = false;
            walk_expr(expr, &mut |x| {
                if let Expr::Column { table, name } = x {
                    if matches!(table.as_deref(), Some("old")) || (table.is_none() && name == "old")
                    {
                        n = true;
                    }
                }
                if matches!(x, Expr::WholeRow { qual } if qual == "old") {
                    n = true;
                }
            });
            n
        }
        _ => false,
    })
}

/// v2.19: the RETURNING list handed to the base-relation DML for
/// a capture. Normally `[All]` (the captured rows feed check
/// enforcement and the user's RETURNING projection). When the
/// base carries INSTEAD rules with no action RETURNING, capture
/// is impossible — PG evaluates neither check options nor a user
/// RETURNING through such rules ("check options don't work with
/// INSTEAD rules", updatable_views.sql) — and with no user
/// RETURNING the call degrades to no RETURNING at all: zero
/// captured rows, checks no-op, the rule layer's tag stands.
/// (With a user RETURNING the [All] form is kept so the rule
/// layer raises PG's cannot-perform-RETURNING error itself.)
fn capture_returning(
    eng: &Engine,
    ctx: &StmtCtx,
    base: &str,
    event: u8,
    capture: bool,
    user_returning: &[SelectItem],
    translated: Vec<SelectItem>,
) -> Vec<SelectItem> {
    if !capture {
        return translated;
    }
    if user_returning.is_empty() {
        let rs = crate::exec::rules::firing_rules(
            eng,
            &crate::exec::rules::rule_key_for(eng, ctx, base),
            event,
        );
        let has_instead = rs.iter().any(|r| r.instead);
        let has_ret = rs
            .iter()
            .filter(|r| r.instead)
            .any(|r| r.action_returning().is_some());
        if has_instead && !has_ret {
            return Vec::new();
        }
    }
    vec![SelectItem::All]
}

fn returning_needs_capture(returning: &[SelectItem]) -> bool {
    returning.iter().any(|item| match item {
        SelectItem::All | SelectItem::AllOf(_) | SelectItem::CompositeStar(_) => true,
        SelectItem::Expr { expr, .. } => {
            let mut need = false;
            walk_expr(expr, &mut |x| match x {
                Expr::WholeRow { .. } => need = true,
                Expr::Column { table, name } => {
                    if matches!(table.as_deref(), Some("old") | Some("new")) {
                        need = true;
                    }
                    if table.is_none() && (name == "old" || name == "new") {
                        need = true;
                    }
                }
                _ => {}
            });
            need
        }
    })
}

/// Expand star / bare-old-new forms of a RETURNING list into plain
/// Expr items over view-space scopes (qualifiers: view name for the
/// primary row, "old" / "new").
fn expand_capture_items(view: &str, av: &AutoView, returning: &[SelectItem]) -> Vec<SelectItem> {
    let col_items = |qual: &str| -> Vec<SelectItem> {
        av.view_cols
            .iter()
            .map(|(n, _)| SelectItem::Expr {
                expr: Expr::Column {
                    table: Some(qual.to_string()),
                    name: n.clone(),
                },
                alias: None,
            })
            .collect()
    };
    let mut out = Vec::new();
    for item in returning {
        match item {
            SelectItem::CompositeStar(_) => out.push(item.clone()),
            SelectItem::All => out.extend(col_items(view)),
            SelectItem::AllOf(q) if q == view || q == "old" || q == "new" => {
                out.extend(col_items(q))
            }
            SelectItem::AllOf(_) => out.push(item.clone()),
            SelectItem::Expr { expr, alias } => match expr {
                Expr::Column { table: None, name }
                    if (name == "old" || name == "new")
                        && av.view_cols.iter().all(|(n, _)| n != name) =>
                {
                    out.push(SelectItem::Expr {
                        expr: Expr::WholeRow { qual: name.clone() },
                        alias: alias.clone(),
                    })
                }
                _ => out.push(item.clone()),
            },
        }
    }
    out
}

/// Output columns for a capture-mode RETURNING.
fn capture_returning_cols(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
    av: &AutoView,
    expanded: &[SelectItem],
) -> Vec<(String, ColType)> {
    let primary = qcols_of(view, &av.view_cols);
    let old = qcols_of("old", &av.view_cols);
    let new = qcols_of("new", &av.view_cols);
    let refs: Vec<&[QCol]> = vec![&primary, &old, &new];
    let mut out = Vec::new();
    for item in expanded {
        if let SelectItem::Expr { expr, alias } = item {
            let ty = expr_type(eng, ctx.snap, ctx.own, ctx.session, &refs, &[], &[], expr)
                .unwrap_or(ColType::Text);
            let name = alias.clone().unwrap_or_else(|| expr_col_name(expr));
            out.push((name, ty));
        }
    }
    out
}

/// Project one capture-mode RETURNING row over view-space old/new
/// rows. `primary_is_old` for DELETE (unqualified refs read OLD).
fn project_capture_row(
    eng: &mut Engine,
    ctx: &StmtCtx,
    view: &str,
    av: &AutoView,
    old_row: &[Value],
    new_row: &[Value],
    primary_is_old: bool,
    expanded: &[SelectItem],
) -> Result<Vec<Value>, ExecError> {
    let (primary_row, _): (&[Value], ()) = if primary_is_old {
        (old_row, ())
    } else {
        (new_row, ())
    };
    let qc_primary = qcols_of(view, &av.view_cols);
    let qc_old = qcols_of("old", &av.view_cols);
    let qc_new = qcols_of("new", &av.view_cols);
    let prov = vec![
        RowProv {
            qual: view.to_string(),
            table: view.to_string(),
            row_id: u64::MAX,
        },
        RowProv {
            qual: "old".to_string(),
            table: view.to_string(),
            row_id: u64::MAX,
        },
        RowProv {
            qual: "new".to_string(),
            table: view.to_string(),
            row_id: u64::MAX,
        },
    ];
    project_returning(
        eng,
        ctx.snap,
        ctx.own,
        ctx.session,
        ctx.role,
        &[
            (&qc_primary, primary_row),
            (&qc_old, old_row),
            (&qc_new, new_row),
        ],
        &prov,
        expanded,
        &[],
        None,
    )
}

/// Translate a RETURNING list for pass-through (Mode T): every item
/// must be a plain expression; anything else returns None (caller
/// uses capture mode instead).
/// PG names a RETURNING column after the view column it reads;
/// when a rename substituted an expression (or a differently
/// named base column) for a bare column reference, pin the
/// original name as the item alias so the result keeps it.
fn pin_col_name(expr: &Expr, alias: &Option<String>) -> Option<String> {
    match (alias, expr) {
        (None, Expr::Column { name, .. }) => Some(name.clone()),
        (a, _) => a.clone(),
    }
}

fn translate_returning(ren: &Ren, returning: &[SelectItem]) -> Option<Vec<SelectItem>> {
    let mut out = Vec::with_capacity(returning.len());
    for item in returning {
        match item {
            SelectItem::Expr { expr, alias } => {
                let t_expr = ren.expr(expr).ok()?;
                out.push(SelectItem::Expr {
                    expr: t_expr,
                    alias: pin_col_name(expr, alias),
                })
            }
            _ => return None,
        }
    }
    Some(out)
}

/// The view-column index for a DML target name, or the PG error.
fn target_col(av: &AutoView, view: &str, name: &str) -> Result<usize, ExecError> {
    av.view_cols
        .iter()
        .position(|(n, _)| n == name)
        .ok_or_else(|| {
            exec_err(
                "42703",
                format!(
                    "column \"{}\" of relation \"{}\" does not exist",
                    name,
                    view.rsplit('.').next().unwrap_or(view)
                ),
            )
        })
}

/// A targeted column must be updatable: its base name, or PG's
/// 0A000 column error.
fn updatable_target(
    av: &AutoView,
    view: &str,
    event: &str,
    idx: usize,
) -> Result<String, ExecError> {
    match &av.cols[idx] {
        VCol::Base(b) => Ok(b.clone()),
        other => Err(err_view_col_not_updatable(
            view,
            event,
            &av.view_cols[idx].0,
            other.reason().unwrap_or(R_NOTCOL),
        )),
    }
}

// ---------------------------------------------------------------------
// v2.18: privilege model (PG19 aclchk.c via rewrite). The caller is
// checked against the VIEW (relation + column ACLs); each view hop's
// OWNER is then checked against the next object; the translated
// base statement itself runs with base checks suppressed
// (StmtCtx.privs_suppressed) because the chain check IS the check.
// ---------------------------------------------------------------------

fn view_privs_for(db: &Database, role: &str, v: &ViewDef, snap: &Snapshot, own: u64) -> u32 {
    if crate::storage::is_superuser_snap(db, role, snap, own) {
        return crate::storage::PRIV_ALL_TABLE;
    }
    let closure = crate::storage::role_closure(db, role, snap, own);
    let owner_item = |v: &ViewDef| {
        v.acl
            .iter()
            .find(|e| e.role == v.owner && (e.grantor.is_empty() || e.grantor == v.owner))
            .map(|e| e.privs)
            .unwrap_or(crate::storage::PRIV_ALL_TABLE)
    };
    if role == v.owner {
        return owner_item(v);
    }
    let mut privs = 0u32;
    if closure.iter().any(|n| n == &v.owner) {
        privs |= owner_item(v);
    }
    if closure.iter().any(|n| n == "pg_read_all_data") {
        privs |= crate::storage::PRIV_SELECT;
    }
    if closure.iter().any(|n| n == "pg_write_all_data") {
        privs |=
            crate::storage::PRIV_INSERT | crate::storage::PRIV_UPDATE | crate::storage::PRIV_DELETE;
    }
    for e in &v.acl {
        if e.role == "public" || closure.iter().any(|n| n == &e.role) {
            privs |= e.privs;
        }
    }
    privs
}

fn view_col_privs_for(
    db: &Database,
    role: &str,
    v: &ViewDef,
    col: &str,
    snap: &Snapshot,
    own: u64,
) -> u32 {
    let mut privs = view_privs_for(db, role, v, snap, own);
    if privs == crate::storage::PRIV_ALL_TABLE {
        return privs;
    }
    let closure = crate::storage::role_closure(db, role, snap, own);
    for e in &v.col_acl {
        if (e.role == "public" || closure.iter().any(|n| n == &e.role))
            && e.columns.iter().any(|c| c == col)
        {
            privs |= e.privs;
        }
    }
    privs
}

fn priv_err(obj_kind: &str, name: &str) -> ExecError {
    exec_err(
        "42501",
        format!("permission denied for {} \"{}\"", obj_kind, name),
    )
}

/// Collect target-side column references (unqualified, or qualified
/// by one of `quals`) from an expression.
fn collect_col_refs(e: &Expr, quals: &[&str], out: &mut Vec<String>) {
    if let Expr::Column { table, name } = e {
        let ok = match table {
            None => true,
            Some(q) => quals.iter().any(|x| *x == q),
        };
        if ok && !out.contains(name) {
            out.push(name.clone());
        }
    }
    let _ = map_children(e, &mut |c| {
        collect_col_refs(c, quals, out);
        Ok(c.clone())
    });
}

/// Position-based column lookup on an analyzed view.
fn av_col<'a>(av: &'a AutoView, name: &str) -> Option<&'a VCol> {
    av.view_cols
        .iter()
        .position(|(n, _)| n == name)
        .map(|i| &av.cols[i])
}

/// Verify PG's privilege chain for a DML statement rewritten
/// through `view_name`. `ev_priv`: the statement's event privilege
/// (PRIV_INSERT / PRIV_UPDATE / PRIV_DELETE). `set_cols`:
/// view-space columns assigned (INSERT targets / UPDATE SET
/// targets). `read_cols`: view-space columns read by WHERE / SET
/// RHS / ON / RETURNING (SELECT privilege).
#[allow(clippy::too_many_arguments)]
fn check_view_dml_privs(
    eng: &Engine,
    ctx: &StmtCtx,
    view_name: &str,
    av: &AutoView,
    ev_priv: u32,
    set_cols: &[String],
    read_cols: &[String],
) -> Result<(), ExecError> {
    check_view_dml_privs_x(
        eng, ctx, view_name, av, ev_priv, set_cols, read_cols, false, false,
    )
}

/// v2.61: PG19 locking-clause privileges for a view named in a
/// SELECT ... FOR UPDATE / FOR SHARE: the rowmark makes the
/// executor require UPDATE privilege on the locked relation, and
/// through a view that requirement walks the same definer chain
/// as an UPDATE with no SET columns (invoker vs the view, each
/// owner vs the next object, final owner vs the base table). The
/// plain SELECT privileges are checked separately by the scan
/// path; this is only the additional UPDATE requirement. Views
/// that are not auto-updatable are left to the scan path (PG
/// rejects locking clauses on some of them for other reasons).
pub(crate) fn check_view_lock_privs(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    all_xids: &[u64],
    role: &str,
    view_name: &str,
) -> Result<(), ExecError> {
    let av = match classify_view_x(eng, snap, own, session, all_xids, view_name) {
        Ok(ViewClass::Auto(av)) => av,
        _ => return Ok(()),
    };
    let mut writes: Vec<crate::storage::WriteOp> = Vec::new();
    let ctx = StmtCtx {
        snap,
        own,
        write_xid: own,
        all_xids: all_xids.to_vec(),
        level: crate::sql::IsolationLevel::ReadCommitted,
        writes: &mut writes,
        session,
        role,
        privs_suppressed: false,
        read_only: true,
        default_toast_compression: crate::storage::ToastCompression::default(),
        notices: Vec::new(),
    };
    check_view_dml_privs(
        eng,
        &ctx,
        view_name,
        &av,
        crate::storage::PRIV_UPDATE,
        &[],
        &[],
    )
}

/// v2.63: EXPLAIN of view DML — run the same privilege chain the
/// executors run (caller vs the view, each owner vs the next object)
/// for an Insert/Update/Delete whose target is an auto-updatable
/// view. PG checks privileges at parse analysis, before the rewrite,
/// so EXPLAIN must not re-check the rewritten base statement as the
/// invoking role (that double-checks the base table and wrongly
/// denies, e.g. EXPLAIN UPDATE on a security-barrier view by a role
/// granted ALL on the view but nothing on the base). Non-view or
/// non-auto targets are left to the caller's normal validation.
pub(crate) fn check_explain_view_dml_privs(
    eng: &Engine,
    ctx: &StmtCtx,
    stmt: &Stmt,
) -> Result<(), ExecError> {
    let (view, ev_priv, set_cols, read_cols) = match stmt {
        Stmt::Insert {
            table,
            columns,
            on_conflict,
            returning,
            ..
        } => {
            let set_cols: Vec<String> = match columns {
                Some(ts) => ts.iter().map(|t| t.name.clone()).collect(),
                None => Vec::new(),
            };
            let mut read_cols: Vec<String> = Vec::new();
            if let Some(oc) = on_conflict {
                if let ConflictAction::DoUpdate { sets, where_ } = &oc.action {
                    for (_, e) in sets {
                        collect_col_refs(e, &[table.as_str()], &mut read_cols);
                    }
                    if let Some(w) = where_ {
                        collect_col_refs(w, &[table.as_str()], &mut read_cols);
                    }
                }
            }
            for it in returning {
                if let SelectItem::Expr { expr, .. } = it {
                    collect_col_refs(expr, &[table.as_str()], &mut read_cols);
                }
            }
            (
                table.as_str(),
                crate::storage::PRIV_INSERT,
                set_cols,
                read_cols,
            )
        }
        Stmt::Update {
            table,
            alias,
            sets,
            where_,
            returning,
            ..
        } => {
            let set_cols: Vec<String> = sets.iter().map(|(c, _)| c.clone()).collect();
            let mut read_cols: Vec<String> = Vec::new();
            let quals: Vec<&str> = std::iter::once(table.as_str())
                .chain(alias.as_deref())
                .collect();
            if let Some(w) = where_ {
                collect_col_refs(w, &quals, &mut read_cols);
            }
            for (_, e) in sets {
                collect_col_refs(e, &quals, &mut read_cols);
            }
            for it in returning {
                if let SelectItem::Expr { expr, .. } = it {
                    collect_col_refs(expr, &quals, &mut read_cols);
                }
            }
            (
                table.as_str(),
                crate::storage::PRIV_UPDATE,
                set_cols,
                read_cols,
            )
        }
        Stmt::Delete {
            table,
            alias,
            where_,
            returning,
            ..
        } => {
            let mut read_cols: Vec<String> = Vec::new();
            let quals: Vec<&str> = std::iter::once(table.as_str())
                .chain(alias.as_deref())
                .collect();
            if let Some(w) = where_ {
                collect_col_refs(w, &quals, &mut read_cols);
            }
            for it in returning {
                if let SelectItem::Expr { expr, .. } = it {
                    collect_col_refs(expr, &quals, &mut read_cols);
                }
            }
            (
                table.as_str(),
                crate::storage::PRIV_DELETE,
                Vec::new(),
                read_cols,
            )
        }
        _ => return Ok(()),
    };
    let av = match classify_view(eng, ctx, view) {
        Ok(ViewClass::Auto(av)) => av,
        _ => return Ok(()),
    };
    check_view_dml_privs(eng, ctx, view, &av, ev_priv, &set_cols, &read_cols)
}

#[allow(clippy::too_many_arguments)]
fn check_view_dml_privs_x(
    eng: &Engine,
    ctx: &StmtCtx,
    view_name: &str,
    av: &AutoView,
    ev_priv: u32,
    set_cols: &[String],
    read_cols: &[String],
    deep_select_all: bool,
    deep_reads: bool,
) -> Result<(), ExecError> {
    // Nested execution: an outer view translation is driving this one
    // (privs_suppressed is set only by the viewdml executors). The
    // outermost walk already checked the whole chain with the correct
    // per-hop roles; re-walking from here with the caller's role would
    // wrongly deny hops the chain's owners are entitled to.
    if ctx.privs_suppressed {
        return Ok(());
    }
    let db = &eng.db;
    let mut role = ctx.role.to_string();
    let mut cur_name = view_name.to_string();
    let mut cur_av = av.clone();
    let mut cur_set: Vec<String> = set_cols.to_vec();
    let mut cur_read: Vec<String> = read_cols.to_vec();
    // Columns the previous hop's view exposes of the CURRENT object
    // (names in the current object's namespace), for the ON
    // CONFLICT deep whole-row read rule.
    let mut deep_cols: Vec<String> = Vec::new();
    let mut first = true;
    loop {
        let v = db
            .find_view(&cur_name, ctx.snap, ctx.own)
            .ok_or_else(|| priv_err("view", &cur_name))?;
        // -- event privilege of `role` on this view.
        if ev_priv == crate::storage::PRIV_DELETE || cur_set.is_empty() {
            if view_privs_for(db, &role, v, ctx.snap, ctx.own) & ev_priv != ev_priv {
                return Err(priv_err("view", &cur_name));
            }
        } else {
            for c in &cur_set {
                if view_col_privs_for(db, &role, v, c, ctx.snap, ctx.own) & ev_priv != ev_priv {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for column \"{}\" of view \"{}\"",
                            c, cur_name
                        ),
                    ));
                }
            }
        }
        // -- read privilege: per-column on the outermost view,
        // relation-level on deeper hops (and on the base below);
        // with deep_reads (the ON CONFLICT action walk) the read
        // set is mapped through the hops and checked per-column
        // at every level, as PG checks the rewritten query.
        if deep_reads && !first {
            for c in &cur_read {
                if view_col_privs_for(db, &role, v, c, ctx.snap, ctx.own)
                    & crate::storage::PRIV_SELECT
                    != crate::storage::PRIV_SELECT
                {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for column \"{}\" of view \"{}\"",
                            c, cur_name
                        ),
                    ));
                }
            }
        } else if first {
            for c in read_cols {
                if view_col_privs_for(db, &role, v, c, ctx.snap, ctx.own)
                    & crate::storage::PRIV_SELECT
                    != crate::storage::PRIV_SELECT
                {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for column \"{}\" of view \"{}\"",
                            c, cur_name
                        ),
                    ));
                }
            }
        } else if ev_priv != crate::storage::PRIV_INSERT
            && view_privs_for(db, &role, v, ctx.snap, ctx.own) & crate::storage::PRIV_SELECT
                != crate::storage::PRIV_SELECT
        {
            return Err(priv_err("view", &cur_name));
        }
        // ON CONFLICT DO UPDATE / DO SELECT: the speculative
        // machinery reads the whole row at every hop below the
        // caller's, so each view owner needs SELECT on every column
        // the view exposes of the next object.
        if deep_select_all && !first {
            for vn in &deep_cols {
                if view_col_privs_for(db, &role, v, vn, ctx.snap, ctx.own)
                    & crate::storage::PRIV_SELECT
                    != crate::storage::PRIV_SELECT
                {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for column \"{}\" of view \"{}\"",
                            vn, cur_name
                        ),
                    ));
                }
            }
        }
        // PG19: at a security_invoker view the current role keeps
        // its own privileges into the next hop (no owner switch).
        if !v.security_invoker {
            role = v.owner.clone();
        }
        let base_is_view = db.find_view(&cur_av.base, ctx.snap, ctx.own).is_some();
        if base_is_view {
            let next = cur_av.base.clone();
            let next_av =
                match classify_view_x(eng, ctx.snap, ctx.own, ctx.session, &ctx.all_xids, &next) {
                    Ok(ViewClass::Auto(a)) => a,
                    _ => return Ok(()), // classify already gated the outer call
                };
            cur_set = cur_set
                .iter()
                .filter_map(|c| match av_col(&cur_av, c) {
                    Some(VCol::Base(b)) => Some(b.clone()),
                    _ => None,
                })
                .collect();
            cur_read = cur_read
                .iter()
                .filter_map(|c| match av_col(&cur_av, c) {
                    Some(VCol::Base(b)) => Some(b.clone()),
                    _ => None,
                })
                .collect();
            deep_cols = cur_av
                .cols
                .iter()
                .filter_map(|k| match k {
                    VCol::Base(b) => Some(b.clone()),
                    _ => None,
                })
                .collect();
            cur_name = next;
            cur_av = next_av;
            first = false;
        } else {
            let bt = cur_av.base.clone();
            let t = db
                .find_table(&bt, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| priv_err("table", &bt))?;
            let closure = crate::storage::role_closure(db, &role, ctx.snap, ctx.own);
            if ev_priv == crate::storage::PRIV_DELETE || cur_set.is_empty() {
                let have =
                    crate::storage::table_privs_in(db, &role, t, &closure, ctx.snap, ctx.own);
                if have & ev_priv != ev_priv {
                    return Err(priv_err("table", &bt));
                }
            } else {
                for c in &cur_set {
                    let base_c = match av_col(&cur_av, c) {
                        Some(VCol::Base(b)) => b.clone(),
                        _ => continue,
                    };
                    let have = crate::storage::column_privs_in(
                        db, &role, t, &base_c, &closure, ctx.snap, ctx.own,
                    );
                    if have & ev_priv != ev_priv {
                        return Err(exec_err(
                            "42501",
                            format!(
                                "permission denied for column \"{}\" of table \"{}\"",
                                base_c, bt
                            ),
                        ));
                    }
                }
            }
            if ev_priv != crate::storage::PRIV_INSERT {
                if deep_reads {
                    for c in &cur_read {
                        let base_c = match av_col(&cur_av, c) {
                            Some(VCol::Base(b)) => b.clone(),
                            _ => continue,
                        };
                        let have = crate::storage::column_privs_in(
                            db, &role, t, &base_c, &closure, ctx.snap, ctx.own,
                        );
                        if have & crate::storage::PRIV_SELECT != crate::storage::PRIV_SELECT {
                            return Err(exec_err(
                                "42501",
                                format!(
                                    "permission denied for column \"{}\" of table \"{}\"",
                                    base_c, bt
                                ),
                            ));
                        }
                    }
                } else {
                    let have =
                        crate::storage::table_privs_in(db, &role, t, &closure, ctx.snap, ctx.own);
                    if have & crate::storage::PRIV_SELECT != crate::storage::PRIV_SELECT {
                        return Err(priv_err("table", &bt));
                    }
                }
            }
            if deep_select_all {
                let exposed: Vec<String> = cur_av
                    .cols
                    .iter()
                    .filter_map(|k| match k {
                        VCol::Base(b) => Some(b.clone()),
                        _ => None,
                    })
                    .collect();
                for bc in &exposed {
                    let have = crate::storage::column_privs_in(
                        db, &role, t, bc, &closure, ctx.snap, ctx.own,
                    );
                    if have & crate::storage::PRIV_SELECT != crate::storage::PRIV_SELECT {
                        return Err(exec_err(
                            "42501",
                            format!(
                                "permission denied for column \"{}\" of table \"{}\"",
                                bc, bt
                            ),
                        ));
                    }
                }
            }
            return Ok(());
        }
    }
}

/// Turn on base-object privilege suppression for the duration of
/// a translated base DML call (the chain check above already ran
/// PG's checks); returns the previous flag for restore.
fn suppress_privs(ctx: &mut StmtCtx) -> bool {
    std::mem::replace(&mut ctx.privs_suppressed, true)
}

// ===========================================================================
// The DML executors (translation onto the base relation).
// ===========================================================================

/// Scan the OLD base rows an UPDATE is about to touch (for
/// capture-mode RETURNING old.*), in the base executor's scan
/// order. Only for the no-FROM, no-WITH shape.
fn prescan_update_old_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    av: &AutoView,
    where_t: &Option<Expr>,
) -> Result<Vec<Row>, ExecError> {
    // PG reads the base through the view OWNER's rights (the
    // rewrite's security context), not the caller's.
    let owner_override = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .map(|v| v.owner.clone());
    let mut sel = crate::sql::empty_select();
    sel.items = vec![SelectItem::All];
    sel.from = vec![FromItem::Table {
        name: av.base.clone(),
        alias: None,
        col_aliases: Vec::new(),
        only: false,
    }];
    sel.where_ = where_t.clone();
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng: &mut *eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: true,
        depth: 0,
        lock_ids: &mut lock_ids,
        ctes: Vec::new(),
        wctx: None,
        srf_vals: Vec::new(),
        grouping_union: None,
        grouping_frame: Vec::new(),
        priv_scopes: Vec::new(),
        priv_role_override: owner_override,
        hashed_exists: Rc::new(RefCell::new(HashMap::new())),
        immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: Rc::new(RefCell::new(Vec::new())),
        pending_updates: None,
        write: None,
    };
    let out = run_select(&mut q, &sel, &[])?;
    Ok(out.rows)
}

/// v2.18: for ON CONFLICT DO UPDATE / DO SELECT, PG's RETURNING
/// `old` is the pre-existing conflicting row; the base executor
/// only returns post rows, so pre-scan the conflicting base rows
/// (one bounded probe per proposed VALUES row: arbiter-column
/// equalities ANDed with the view qual, read through the view
/// owner's rights). One Option per proposed row; None = no
/// conflicting row (fresh insert) or an uncovered shape (the
/// caller falls back to a null old row).
#[allow(clippy::too_many_arguments)]
fn prescan_conflict_old_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    av: &AutoView,
    on_conflict: &OnConflict,
    columns: &Option<Vec<InsertTarget>>,
    rows: &[Vec<InsertValue>],
) -> Vec<Option<Row>> {
    let none_vec = |n: usize| -> Vec<Option<Row>> { vec![None; n] };
    match &on_conflict.action {
        ConflictAction::DoUpdate { .. } | ConflictAction::DoSelect { .. } => {}
        ConflictAction::DoNothing => return Vec::new(),
    }
    let ConflictArbiter::Columns(elems) = &on_conflict.arbiter else {
        return Vec::new();
    };
    // Arbiter columns in view space, with their positions in the
    // target list (explicit or positional-updatable order).
    let target_names: Vec<String> = match columns {
        Some(ts) => ts.iter().map(|t| t.name.clone()).collect(),
        None => av
            .view_cols
            .iter()
            .enumerate()
            .filter(|(i, _)| matches!(av.cols[*i], VCol::Base(_)))
            .map(|(_, (n, _))| n.clone())
            .collect(),
    };
    let mut arb: Vec<(usize, String)> = Vec::new(); // (target pos, base col)
    for e in elems {
        let Some(vname) = arbiter_elem_bare_name(&e.key) else {
            return Vec::new();
        };
        let Ok(idx) = target_col(av, view, vname) else {
            return Vec::new();
        };
        let VCol::Base(bname) = &av.cols[idx] else {
            return Vec::new();
        };
        let Some(pos) = target_names.iter().position(|n| n == vname) else {
            return Vec::new();
        };
        arb.push((pos, bname.clone()));
    }
    if arb.is_empty() || rows.is_empty() || rows.len() > 256 {
        return Vec::new();
    }
    let owner_override = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .map(|v| v.owner.clone());
    let mut out: Vec<Option<Row>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cond: Option<Expr> = av
            .qual
            .as_ref()
            .map(|q| rename_base_expr(q, av, &av.base, None));
        let mut covered = true;
        for (pos, bname) in &arb {
            let val = match row.get(*pos) {
                Some(InsertValue::Lit(l)) => Expr::Literal(l.clone()),
                Some(InsertValue::Expr(e)) => {
                    // VALUES expressions must be column-free to be
                    // reused as probe predicates.
                    let mut has_col = false;
                    walk_expr(e, &mut |x| {
                        if matches!(x, Expr::Column { .. }) {
                            has_col = true;
                        }
                    });
                    if has_col {
                        covered = false;
                        break;
                    }
                    e.clone()
                }
                _ => {
                    covered = false;
                    break;
                }
            };
            let eq = Expr::Cmp {
                op: CmpOp::Eq,
                left: Box::new(Expr::Column {
                    table: None,
                    name: bname.clone(),
                }),
                right: Box::new(val),
            };
            cond = Some(match cond {
                Some(c) => Expr::And(Box::new(c), Box::new(eq)),
                None => eq,
            });
        }
        if !covered {
            out.push(None);
            continue;
        }
        let mut sel = crate::sql::empty_select();
        sel.items = vec![SelectItem::All];
        sel.from = vec![FromItem::Table {
            name: av.base.clone(),
            alias: None,
            col_aliases: Vec::new(),
            only: false,
        }];
        sel.where_ = cond;
        let mut lock_ids = Vec::new();
        let mut q = Q {
            eng: &mut *eng,
            snap: ctx.snap,
            own: ctx.own,
            all_xids: ctx.all_xids.clone(),
            session: ctx.session,
            role: ctx.role,
            read_only: true,
            depth: 0,
            lock_ids: &mut lock_ids,
            ctes: Vec::new(),
            wctx: None,
            srf_vals: Vec::new(),
            grouping_union: None,
            grouping_frame: Vec::new(),
            priv_scopes: Vec::new(),
            priv_role_override: owner_override.clone(),
            hashed_exists: Rc::new(RefCell::new(HashMap::new())),
            immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
            plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
            hashed_in: Rc::new(RefCell::new(Vec::new())),
            pending_updates: None,
            write: None,
        };
        match run_select(&mut q, &sel, &[]) {
            Ok(r) => out.push(r.rows.into_iter().next()),
            Err(_) => {
                return none_vec(rows.len());
            }
        }
    }
    out
}

/// Convert a stored column default into an expression usable in
/// a VALUES row / SELECT list (PG19: view defaults are expanded
/// into the rewritten query like base defaults).
fn default_to_expr(d: &DefaultExpr) -> Expr {
    match d {
        DefaultExpr::Lit(l) => Expr::Literal(l.clone()),
        DefaultExpr::Nextval(seq) => Expr::Func {
            name: "nextval".to_string(),
            args: vec![Expr::Literal(Literal::Text(seq.as_str().into()))],
        },
        DefaultExpr::Expr(e) => e.clone(),
    }
}

/// The view's per-column defaults, position-padded to the view's
/// output width (ALTER VIEW ... ALTER COLUMN c SET DEFAULT).
fn view_defaults_of(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
    width: usize,
) -> Vec<Option<DefaultExpr>> {
    let mut d = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .map(|v| v.col_defaults.clone())
        .unwrap_or_default();
    d.resize(width, None);
    d
}

/// Apply a view's column defaults to an INSERT in view space
/// (before translation): explicit DEFAULT placeholders take the
/// view default, omitted columns with view defaults are appended
/// as targets, and INSERT ... DEFAULT VALUES materializes the
/// defaulted columns. Only base-mapped columns are appended (a
/// default on an expression column affects only the proposed row
/// in ON CONFLICT / RETURNING, which this pass does not model).
/// Returns None when the view sets no defaults.
#[allow(clippy::type_complexity)]
fn apply_view_defaults_insert(
    av: &AutoView,
    vdefs: &[Option<DefaultExpr>],
    columns: &Option<Vec<InsertTarget>>,
    rows: &[Vec<InsertValue>],
    select: &Option<SelectStmt>,
) -> Option<(
    Option<Vec<InsertTarget>>,
    Vec<Vec<InsertValue>>,
    Option<SelectStmt>,
)> {
    if vdefs.iter().all(|d| d.is_none()) {
        return None;
    }
    let mut cols_o = columns.clone();
    let mut rows_o: Vec<Vec<InsertValue>> = rows.to_vec();
    let mut sel_o = select.clone();
    match &mut cols_o {
        Some(targets) => {
            for (j, t) in targets.iter().enumerate() {
                if let Some(idx) = av.view_cols.iter().position(|(n, _)| n == &t.name) {
                    if let Some(d) = &vdefs[idx] {
                        if sel_o.is_none() {
                            let e = default_to_expr(d);
                            for r in rows_o.iter_mut() {
                                if j < r.len() && matches!(r[j], InsertValue::Default) {
                                    r[j] = InsertValue::Expr(e.clone());
                                }
                            }
                        }
                    }
                }
            }
            let present: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
            for (i, (vn, _)) in av.view_cols.iter().enumerate() {
                if present.iter().any(|p| p == vn) {
                    continue;
                }
                if let Some(d) = &vdefs[i] {
                    targets.push(InsertTarget {
                        name: vn.clone(),
                        indirection: Vec::new(),
                    });
                    let e = default_to_expr(d);
                    match &mut sel_o {
                        Some(sel) => sel.items.push(SelectItem::Expr {
                            expr: e,
                            alias: None,
                        }),
                        None => {
                            for r in rows_o.iter_mut() {
                                r.push(InsertValue::Expr(e.clone()));
                            }
                        }
                    }
                }
            }
        }
        None => {
            let positional = sel_o.is_some() || rows_o.iter().any(|r| !r.is_empty());
            if positional {
                // v2.61: positional values address the FIRST N
                // view columns in view order (PG19 transformInsertRow),
                // so position i reads view column i's default.
                for r in rows_o.iter_mut() {
                    for (i, v) in r.iter_mut().enumerate() {
                        if matches!(v, InsertValue::Default) {
                            if let Some(Some(d)) = vdefs.get(i) {
                                *v = InsertValue::Expr(default_to_expr(d));
                            }
                        }
                    }
                }
                // v2.68 (Cluster D): PG19 rewriteTargetListIU adds
                // targetlist entries for the view defaults of the
                // columns BEYOND the supplied N (omitted trailing
                // columns), so a positional VALUES row must grow
                // explicit targets for base-mapped columns past N
                // that carry a view default — otherwise the base
                // INSERT fills them with the BASE defaults (or
                // NULL) and the view default never reaches the row.
                // (VALUES rows only; the SELECT form keeps the
                // placeholder-only behavior above.)
                if sel_o.is_none() {
                    let n = rows_o.iter().map(|r| r.len()).max().unwrap_or(0);
                    if n <= av.view_cols.len() {
                        let mut targets: Vec<InsertTarget> = (0..n)
                            .map(|i| InsertTarget {
                                name: av.view_cols[i].0.clone(),
                                indirection: Vec::new(),
                            })
                            .collect();
                        let mut extra: Vec<InsertValue> = Vec::new();
                        for i in n..av.view_cols.len() {
                            if let Some(d) = &vdefs[i] {
                                if matches!(av.cols[i], VCol::Base(_)) {
                                    targets.push(InsertTarget {
                                        name: av.view_cols[i].0.clone(),
                                        indirection: Vec::new(),
                                    });
                                    extra.push(InsertValue::Expr(default_to_expr(d)));
                                }
                            }
                        }
                        if !extra.is_empty() {
                            for r in rows_o.iter_mut() {
                                while r.len() < n {
                                    r.push(InsertValue::Default);
                                }
                                // A row shorter than N leaves the
                                // missing positions as DEFAULT, which
                                // reads the view default at that
                                // position (handled above for the
                                // pre-growth rows; redo for padded
                                // positions).
                                for i in 0..n {
                                    if matches!(r[i], InsertValue::Default) {
                                        if let Some(Some(d)) = vdefs.get(i) {
                                            r[i] = InsertValue::Expr(default_to_expr(d));
                                        }
                                    }
                                }
                                r.extend(extra.iter().cloned());
                            }
                            cols_o = Some(targets);
                        }
                    }
                }
            } else {
                let mut targets = Vec::new();
                let mut vals = Vec::new();
                for (i, (vn, _)) in av.view_cols.iter().enumerate() {
                    if let Some(d) = &vdefs[i] {
                        targets.push(InsertTarget {
                            name: vn.clone(),
                            indirection: Vec::new(),
                        });
                        vals.push(InsertValue::Expr(default_to_expr(d)));
                    }
                }
                if !targets.is_empty() {
                    cols_o = Some(targets);
                    rows_o = vec![vals];
                }
            }
        }
    }
    Some((cols_o, rows_o, sel_o))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_insert_auto_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    // v2.28: OVERRIDING clause (applies to the base relation's
    // identity columns, PG19).
    overriding: Option<u8>,
    columns: &Option<Vec<InsertTarget>>,
    rows: &[Vec<InsertValue>],
    select: &Option<SelectStmt>,
    with: &[CteDef],
    on_conflict: &Option<OnConflict>,
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    let av = match classify_view(eng, ctx, view)? {
        ViewClass::Auto(av) => av,
        ViewClass::NotAuto(r) => return Err(err_view_not_updatable(view, "INSERT", &r)),
    };
    if !av_has_updatable(&av) {
        return Err(err_view_not_updatable(view, "INSERT", R_NOCOLS));
    }
    // --- v2.18: PG privilege chain (caller vs view, owners vs base)
    {
        let set_cols: Vec<String> = match columns {
            Some(ts) => ts.iter().map(|t| t.name.clone()).collect(),
            None => Vec::new(),
        };
        let mut read_cols: Vec<String> = Vec::new();
        if let Some(oc) = on_conflict {
            match &oc.action {
                ConflictAction::DoUpdate { sets, where_ } => {
                    for (_, e) in sets {
                        collect_col_refs(e, &[view], &mut read_cols);
                    }
                    if let Some(w) = where_ {
                        collect_col_refs(w, &[view], &mut read_cols);
                    }
                }
                ConflictAction::DoSelect { where_, .. } => {
                    if let Some(w) = where_ {
                        collect_col_refs(w, &[view], &mut read_cols);
                    }
                }
                ConflictAction::DoNothing => {}
            }
        }
        for it in returning {
            if let SelectItem::Expr { expr, .. } = it {
                collect_col_refs(expr, &[view], &mut read_cols);
            }
        }
        // ON CONFLICT DO UPDATE / DO SELECT: every hop below the
        // caller's must be able to read the whole row (deep rule),
        // and DO UPDATE's SET columns need UPDATE coverage as a
        // separate walk with the UPDATE event.
        let deep_conflict = matches!(
            on_conflict.as_ref().map(|oc| &oc.action),
            Some(ConflictAction::DoUpdate { .. }) | Some(ConflictAction::DoSelect { .. })
        );
        check_view_dml_privs_x(
            eng,
            ctx,
            view,
            &av,
            crate::storage::PRIV_INSERT,
            &set_cols,
            &read_cols,
            deep_conflict,
            false,
        )?;
        if let Some(oc) = on_conflict {
            if let ConflictAction::DoSelect {
                for_update: true, ..
            } = &oc.action
            {
                let v = eng
                    .db
                    .find_view(view, ctx.snap, ctx.own)
                    .ok_or_else(|| priv_err("view", view))?;
                let rel = view_privs_for(&eng.db, ctx.role, v, ctx.snap, ctx.own)
                    & crate::storage::PRIV_UPDATE
                    == crate::storage::PRIV_UPDATE;
                let any_col = av.view_cols.iter().any(|(cn, _)| {
                    view_col_privs_for(&eng.db, ctx.role, v, cn, ctx.snap, ctx.own)
                        & crate::storage::PRIV_UPDATE
                        == crate::storage::PRIV_UPDATE
                });
                if !rel && !any_col {
                    return Err(priv_err("view", view));
                }
            }
            if let ConflictAction::DoUpdate { sets, where_ } = &oc.action {
                let uset: Vec<String> = sets.iter().map(|(n, _)| n.clone()).collect();
                let mut uread: Vec<String> = Vec::new();
                for (_, e) in sets {
                    collect_col_refs(e, &[view, "excluded"], &mut uread);
                }
                if let Some(w) = where_ {
                    collect_col_refs(w, &[view, "excluded"], &mut uread);
                }
                check_view_dml_privs_x(
                    eng,
                    ctx,
                    view,
                    &av,
                    crate::storage::PRIV_UPDATE,
                    &uset,
                    &uread,
                    false,
                    true,
                )?;
            }
        }
    }
    // --- v2.18: view column defaults (view space, pre-translation)
    let vdefs = view_defaults_of(eng, ctx, view, av.view_cols.len());
    let owned_ins = apply_view_defaults_insert(&av, &vdefs, columns, rows, select);
    let (columns, rows, select) = match &owned_ins {
        Some((c, r, s2)) => (c, &r[..], s2),
        None => (columns, rows, select),
    };
    // --- translate the target column list -------------------------
    let t_columns: Option<Vec<InsertTarget>> = match columns {
        Some(targets) => {
            let mut out = Vec::with_capacity(targets.len());
            for t in targets {
                let idx = target_col(&av, view, &t.name)?;
                let b = updatable_target(&av, view, "INSERT", idx)?;
                out.push(InsertTarget {
                    name: b,
                    indirection: t.indirection.clone(),
                });
            }
            Some(out)
        }
        None => {
            // Positional assignment (except the DEFAULT VALUES
            // shape: one empty row).
            let positional = select.is_some() || rows.iter().any(|r| !r.is_empty());
            if positional {
                // v2.61: PG19 analyze.c transformInsertStmt /
                // transformInsertRow — with no explicit column
                // list, VALUES (or SELECT) expressions map onto
                // the FIRST N columns of the view, in view order;
                // trailing view columns simply get defaults. Each
                // addressed column must be updatable (modified_cols
                // check in rewriteTargetView); more expressions
                // than view columns is 42601. (The pre-v2.61 code
                // mapped onto the updatable columns only, which
                // misaligned values whenever a non-updatable
                // column preceded an updatable one and dropped
                // values the base view's INSTEAD rule/trigger
                // expected to see in NEW.)
                let arity = match select {
                    Some(sel) => {
                        match describe_select(eng, ctx.snap, ctx.own, ctx.session, sel, &[], &[]) {
                            Ok(cols) => Some(cols.len()),
                            Err(_) => None,
                        }
                    }
                    None => Some(rows.iter().map(|r| r.len()).max().unwrap_or(0)),
                };
                match arity {
                    Some(n) => {
                        if n > av.view_cols.len() {
                            return Err(exec_err(
                                "42601",
                                "INSERT has more expressions than target columns".to_string(),
                            ));
                        }
                        let mut out = Vec::with_capacity(n);
                        for i in 0..n {
                            let b = updatable_target(&av, view, "INSERT", i)?;
                            out.push(InsertTarget {
                                name: b,
                                indirection: Vec::new(),
                            });
                        }
                        Some(out)
                    }
                    None => Some(
                        av.cols
                            .iter()
                            .filter_map(|c| match c {
                                VCol::Base(b) => Some(InsertTarget {
                                    name: b.clone(),
                                    indirection: Vec::new(),
                                }),
                                _ => None,
                            })
                            .collect(),
                    ),
                }
            } else {
                None
            }
        }
    };
    // --- translate ON CONFLICT ------------------------------------
    let ren = Ren {
        view,
        alias: None,
        av: &av,
        target_qual: av.base.clone(),
        unqualified: true,
    };
    let t_oc = match on_conflict {
        None => None,
        Some(oc) => Some(translate_on_conflict(&ren, view, oc)?),
    };
    // --- capture decision -----------------------------------------
    let checks = collect_checks(eng, ctx, view, &av)?;
    let capture = !checks.is_empty() || returning_needs_capture(returning);
    let base_cols = base_scope_cols(eng, ctx, &av)?;
    // ON CONFLICT old rows for RETURNING old (DO UPDATE / DO
    // SELECT): pre-scan before the write, while the conflicting
    // rows are still in their pre-statement state.
    let conflict_olds: Vec<Option<Row>> = if capture && returning_refs_old(returning) {
        match on_conflict {
            Some(oc) => prescan_conflict_old_rows(eng, ctx, view, &av, oc, columns, rows),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let t_returning: Vec<SelectItem> = capture_returning(
        eng,
        ctx,
        &av.base,
        crate::sql::rule_event::INSERT,
        capture,
        returning,
        translate_returning(&ren, returning).unwrap_or_default(),
    );
    let saved = suppress_privs(ctx);
    let res = exec_insert(
        eng,
        ctx,
        &av.base,
        &None,
        overriding,
        &t_columns,
        rows,
        select,
        with,
        &t_oc,
        &t_returning,
    );
    ctx.privs_suppressed = saved;
    let res = res?;
    if !capture {
        return Ok(res);
    }
    let ExecResult::Dml {
        tag,
        rows: base_rows,
        ..
    } = res
    else {
        return Ok(res);
    };
    enforce_checks(eng, ctx, &av, &base_cols, &checks, &base_rows)?;
    if returning.is_empty() {
        return Ok(ExecResult::Dml {
            tag,
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }
    let expanded = expand_capture_items(view, &av, returning);
    let rcols = capture_returning_cols(eng, ctx, view, &av, &expanded);
    let null_view_row = vec![Value::Null; av.view_cols.len()];
    let scope = scope_ctx(&av.base, &base_cols);
    // Positional pairing between proposed and output rows holds
    // for DO UPDATE / DO SELECT (every proposed row yields exactly
    // one output row); verify the counts before trusting it.
    let pair_olds = base_rows.len() == rows.len() && conflict_olds.len() == rows.len();
    let mut out_rows = Vec::with_capacity(base_rows.len());
    for (i, br) in base_rows.iter().enumerate() {
        let new_view = view_row_from_base(eng, ctx, &av, &base_cols, &scope, br)?;
        let old_view = if pair_olds {
            match &conflict_olds[i] {
                Some(old_base) => view_row_from_base(eng, ctx, &av, &base_cols, &scope, old_base)?,
                None => null_view_row.clone(),
            }
        } else {
            null_view_row.clone()
        };
        let vals =
            project_capture_row(eng, ctx, view, &av, &old_view, &new_view, false, &expanded)?;
        out_rows.push(Row::new(vals));
    }
    Ok(ExecResult::Dml {
        tag,
        columns: rcols,
        rows: out_rows,
    })
}

fn translate_on_conflict(ren: &Ren, view: &str, oc: &OnConflict) -> Result<OnConflict, ExecError> {
    let av = ren.av;
    let arbiter = match &oc.arbiter {
        ConflictArbiter::Columns(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for e in elems {
                let mut e2 = e.clone();
                if let Some(bare) = arbiter_elem_bare_name(&e.key) {
                    let idx = target_col(av, view, bare)?;
                    e2.key = updatable_target(av, view, "INSERT", idx)?;
                }
                out.push(e2);
            }
            ConflictArbiter::Columns(out)
        }
        other => other.clone(),
    };
    let action = match &oc.action {
        ConflictAction::DoNothing => ConflictAction::DoNothing,
        ConflictAction::DoUpdate { sets, where_ } => {
            let mut t_sets = Vec::with_capacity(sets.len());
            for (n, e) in sets {
                let idx = target_col(av, view, n)?;
                let b = updatable_target(av, view, "UPDATE", idx)?;
                t_sets.push((b, ren.expr(e)?));
            }
            ConflictAction::DoUpdate {
                sets: t_sets,
                where_: match where_ {
                    Some(w) => Some(ren.expr(w)?),
                    None => None,
                },
            }
        }
        ConflictAction::DoSelect {
            where_,
            for_update,
            strength,
        } => ConflictAction::DoSelect {
            where_: match where_ {
                Some(w) => Some(ren.expr(w)?),
                None => None,
            },
            for_update: *for_update,
            strength: *strength,
        },
    };
    Ok(OnConflict { arbiter, action })
}

/// AND the view qual into a translated WHERE (PG19: the view qual
/// becomes part of the rewritten query's qual).
fn and_qual(where_t: Option<Expr>, av: &AutoView, target_qual: &str) -> Option<Expr> {
    let qual_t = av
        .qual
        .as_ref()
        .map(|q| rename_base_expr(q, av, target_qual, None));
    match (where_t, qual_t) {
        (Some(w), Some(q)) => Some(Expr::And(Box::new(w), Box::new(q))),
        (Some(w), None) => Some(w),
        (None, Some(q)) => Some(q),
        (None, None) => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_update_auto_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    alias: &Option<String>,
    sets: &[(String, Expr)],
    from: &[FromItem],
    where_: &Option<Expr>,
    with: &[CteDef],
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    let av = match classify_view(eng, ctx, view)? {
        ViewClass::Auto(av) => av,
        ViewClass::NotAuto(r) => return Err(err_view_not_updatable(view, "UPDATE", &r)),
    };
    if !av_has_updatable(&av) {
        return Err(err_view_not_updatable(view, "UPDATE", R_NOCOLS));
    }
    // --- v2.18: PG privilege chain
    {
        let set_cols: Vec<String> = sets.iter().map(|(c, _)| c.clone()).collect();
        let mut read_cols: Vec<String> = Vec::new();
        let quals: Vec<&str> = std::iter::once(view).chain(alias.as_deref()).collect();
        if let Some(w) = where_ {
            collect_col_refs(w, &quals, &mut read_cols);
        }
        for (_, e) in sets {
            collect_col_refs(e, &quals, &mut read_cols);
        }
        for it in returning {
            if let SelectItem::Expr { expr, .. } = it {
                collect_col_refs(expr, &quals, &mut read_cols);
            }
        }
        check_view_dml_privs(
            eng,
            ctx,
            view,
            &av,
            crate::storage::PRIV_UPDATE,
            &set_cols,
            &read_cols,
        )?;
    }
    let target_qual = alias.clone().unwrap_or_else(|| av.base.clone());
    let ren = Ren {
        view,
        alias: alias.as_deref(),
        av: &av,
        target_qual: target_qual.clone(),
        unqualified: true,
    };
    // --- translate SET ---------------------------------------------
    let mut t_sets = Vec::with_capacity(sets.len());
    for (n, e) in sets {
        let idx = target_col(&av, view, n)?;
        let b = updatable_target(&av, view, "UPDATE", idx)?;
        t_sets.push((b, ren.expr(e)?));
    }
    let where_t0 = match where_ {
        Some(w) => Some(ren.expr(w)?),
        None => None,
    };
    let where_t = and_qual(where_t0, &av, &target_qual);
    // --- capture decision ------------------------------------------
    let checks = collect_checks(eng, ctx, view, &av)?;
    let capture = !checks.is_empty() || returning_needs_capture(returning);
    let base_cols = base_scope_cols(eng, ctx, &av)?;
    // Old rows are needed only when RETURNING reads them; the
    // pre-scan covers the no-FROM / no-WITH shape.
    let needs_old = returning.iter().any(|item| match item {
        SelectItem::AllOf(q) => q == "old",
        SelectItem::Expr { expr, .. } => {
            let mut n = false;
            walk_expr(expr, &mut |x| {
                if let Expr::Column { table, name } = x {
                    if matches!(table.as_deref(), Some("old")) || (table.is_none() && name == "old")
                    {
                        n = true;
                    }
                }
            });
            n
        }
        _ => false,
    });
    let old_base_rows: Vec<Row> = if capture && needs_old {
        if !from.is_empty() || !with.is_empty() {
            return Err(exec_err(
                "0A000",
                "RETURNING old.* on a view with UPDATE ... FROM / WITH is not supported yet"
                    .to_string(),
            ));
        }
        prescan_update_old_rows(eng, ctx, view, &av, &where_t)?
    } else {
        Vec::new()
    };
    let t_returning: Vec<SelectItem> = capture_returning(
        eng,
        ctx,
        &av.base,
        crate::sql::rule_event::UPDATE,
        capture,
        returning,
        translate_returning(&ren, returning).unwrap_or_default(),
    );
    let saved = suppress_privs(ctx);
    let res = exec_update(
        eng,
        ctx,
        &av.base,
        alias,
        &t_sets,
        from,
        &where_t,
        with,
        &t_returning,
        false,
    );
    ctx.privs_suppressed = saved;
    let res = res?;
    if !capture {
        return Ok(res);
    }
    let ExecResult::Dml {
        tag,
        rows: base_rows,
        ..
    } = res
    else {
        return Ok(res);
    };
    enforce_checks(eng, ctx, &av, &base_cols, &checks, &base_rows)?;
    if returning.is_empty() {
        return Ok(ExecResult::Dml {
            tag,
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }
    if needs_old && old_base_rows.len() != base_rows.len() {
        return Err(exec_err(
            "XX000",
            format!(
                "view UPDATE capture pairing failed ({} old vs {} new)",
                old_base_rows.len(),
                base_rows.len()
            ),
        ));
    }
    let expanded = expand_capture_items(view, &av, returning);
    let rcols = capture_returning_cols(eng, ctx, view, &av, &expanded);
    let null_view_row = vec![Value::Null; av.view_cols.len()];
    let scope = scope_ctx(&av.base, &base_cols);
    let mut out_rows = Vec::with_capacity(base_rows.len());
    for (i, br) in base_rows.iter().enumerate() {
        let new_view = view_row_from_base(eng, ctx, &av, &base_cols, &scope, br)?;
        let old_view = if needs_old {
            view_row_from_base(eng, ctx, &av, &base_cols, &scope, &old_base_rows[i])?
        } else {
            null_view_row.clone()
        };
        let vals =
            project_capture_row(eng, ctx, view, &av, &old_view, &new_view, false, &expanded)?;
        out_rows.push(Row::new(vals));
    }
    Ok(ExecResult::Dml {
        tag,
        columns: rcols,
        rows: out_rows,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_delete_auto_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    alias: &Option<String>,
    using: &[FromItem],
    where_: &Option<Expr>,
    with: &[CteDef],
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    let av = match classify_view(eng, ctx, view)? {
        ViewClass::Auto(av) => av,
        ViewClass::NotAuto(r) => return Err(err_view_not_updatable(view, "DELETE", &r)),
    };
    // --- v2.18: PG privilege chain
    {
        let mut read_cols: Vec<String> = Vec::new();
        let quals: Vec<&str> = std::iter::once(view).chain(alias.as_deref()).collect();
        if let Some(w) = where_ {
            collect_col_refs(w, &quals, &mut read_cols);
        }
        for it in returning {
            if let SelectItem::Expr { expr, .. } = it {
                collect_col_refs(expr, &quals, &mut read_cols);
            }
        }
        check_view_dml_privs(
            eng,
            ctx,
            view,
            &av,
            crate::storage::PRIV_DELETE,
            &[],
            &read_cols,
        )?;
    }
    let target_qual = alias.clone().unwrap_or_else(|| av.base.clone());
    let ren = Ren {
        view,
        alias: alias.as_deref(),
        av: &av,
        target_qual: target_qual.clone(),
        unqualified: true,
    };
    let where_t0 = match where_ {
        Some(w) => Some(ren.expr(w)?),
        None => None,
    };
    let where_t = and_qual(where_t0, &av, &target_qual);
    // DELETE has no check-option enforcement in PG.
    let capture = returning_needs_capture(returning);
    let base_cols = base_scope_cols(eng, ctx, &av)?;
    let t_returning: Vec<SelectItem> = capture_returning(
        eng,
        ctx,
        &av.base,
        crate::sql::rule_event::DELETE,
        capture,
        returning,
        translate_returning(&ren, returning).unwrap_or_default(),
    );
    let saved = suppress_privs(ctx);
    let res = exec_delete(
        eng,
        ctx,
        &av.base,
        alias,
        using,
        &where_t,
        with,
        &t_returning,
        false,
    );
    ctx.privs_suppressed = saved;
    let res = res?;
    if !capture {
        return Ok(res);
    }
    let ExecResult::Dml {
        tag,
        rows: base_rows,
        ..
    } = res
    else {
        return Ok(res);
    };
    if returning.is_empty() {
        return Ok(ExecResult::Dml {
            tag,
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }
    let expanded = expand_capture_items(view, &av, returning);
    let rcols = capture_returning_cols(eng, ctx, view, &av, &expanded);
    let null_view_row = vec![Value::Null; av.view_cols.len()];
    let scope = scope_ctx(&av.base, &base_cols);
    let mut out_rows = Vec::with_capacity(base_rows.len());
    for br in &base_rows {
        // DELETE's RETURNING * yields the OLD (deleted) rows.
        let old_view = view_row_from_base(eng, ctx, &av, &base_cols, &scope, br)?;
        let vals = project_capture_row(
            eng,
            ctx,
            view,
            &av,
            &old_view,
            &null_view_row,
            true,
            &expanded,
        )?;
        out_rows.push(Row::new(vals));
    }
    Ok(ExecResult::Dml {
        tag,
        columns: rcols,
        rows: out_rows,
    })
}

/// Is `name` a non-materialized view (the auto path's jurisdiction)?
pub(crate) fn is_plain_view(eng: &Engine, ctx: &StmtCtx, name: &str) -> bool {
    eng.db
        .find_view(name, ctx.snap, ctx.own)
        .is_some_and(|v| !v.matview)
}

// ===========================================================================
// MERGE translation (called from exec_merge's view branch).
// ===========================================================================

/// Output column names of MERGE source FROM items (for
/// unqualified-reference disambiguation: PG resolves an
/// unqualified name against both target and source and errors
/// only on a true collision).
fn merge_src_cols(eng: &Engine, ctx: &StmtCtx, source: &[FromItem]) -> HashSet<String> {
    let mut out = HashSet::new();
    for it in source {
        match it {
            FromItem::Table {
                name, col_aliases, ..
            } => {
                if !col_aliases.is_empty() {
                    out.extend(col_aliases.iter().cloned());
                } else if let Some(t) =
                    eng.db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    out.extend(t.columns.iter().map(|(n, _)| n.clone()));
                } else if let Ok(cols) =
                    view_columns_of_db(eng, ctx.snap, ctx.own, ctx.session, name)
                {
                    out.extend(cols.into_iter().map(|(n, _)| n));
                }
            }
            FromItem::Values {
                rows, col_aliases, ..
            } => {
                if !col_aliases.is_empty() {
                    out.extend(col_aliases.iter().cloned());
                } else if let Some(r) = rows.first() {
                    for i in 0..r.len() {
                        out.insert(format!("column{}", i + 1));
                    }
                }
            }
            FromItem::Derived {
                sub, col_aliases, ..
            } => {
                if !col_aliases.is_empty() {
                    out.extend(col_aliases.iter().cloned());
                } else {
                    for item in &sub.items {
                        match item {
                            SelectItem::Expr {
                                expr,
                                alias: Some(a),
                            } => {
                                out.insert(a.clone());
                                let _ = expr;
                            }
                            SelectItem::Expr {
                                expr: Expr::Column { name, .. },
                                alias: None,
                            } => {
                                out.insert(name.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Qualify unqualified references that name VIEW columns (and do
/// not collide with a source column) so the qualified-only MERGE
/// rename can map them; anything else is left for the base
/// executor's own resolution, matching PG's ambiguity rules.
fn merge_qualify_unqualified(
    e: &Expr,
    av: &AutoView,
    qual: &str,
    src_cols: &HashSet<String>,
) -> Result<Expr, ExecError> {
    let one = |c: &Expr| -> Expr {
        match c {
            Expr::Column { table: None, name }
                if !src_cols.contains(name) && av.view_cols.iter().any(|(n, _)| n == name) =>
            {
                Expr::Column {
                    table: Some(qual.to_string()),
                    name: name.clone(),
                }
            }
            other => other.clone(),
        }
    };
    let root = one(e);
    map_children(&root, &mut |c| Ok(one(c)))
}

/// v2.61: the view qual translated for MERGE: it is written in
/// BASE space, so rename_base_expr applies (base name / base
/// alias -> target qualifier), and every remaining unqualified
/// column reference is force-qualified with the target qualifier
/// (a view qual can only reference the target relation; leaving
/// the references unqualified lets them collide with MERGE
/// source columns of the same name).
fn merge_view_qual(av: &AutoView, target_qual: &str) -> Option<Expr> {
    let q = av.qual.as_ref()?;
    let renamed = rename_base_expr(q, av, target_qual, None);
    fn qualify(e: &Expr, qual: &str) -> Expr {
        match e {
            Expr::Column { table: None, name } => Expr::Column {
                table: Some(qual.to_string()),
                name: name.clone(),
            },
            Expr::WholeRow { qual: wq } => Expr::WholeRow { qual: wq.clone() },
            _ => map_children(e, &mut |c| Ok(qualify(c, qual))).unwrap_or_else(|_| e.clone()),
        }
    }
    Some(qualify(&renamed, target_qual))
}

/// v2.68 (Cluster W): rewrite bare `old` / `new` identifiers and
/// surviving whole-row references in a translated MERGE RETURNING
/// expression into the VIEW row over the old/new (or target)
/// scope. The Ren leaves bare old/new inside scalar subqueries
/// untouched (its deep rename only follows view-qualified refs),
/// and merge.rs's own rewrite only knows the BASE row — e.g.
/// `(SELECT new FROM (VALUES ((SELECT new))))` died 42703 because
/// no scope has a column literally named "new". `shadow_*` track
/// subquery levels that bind their own old/new range variable.
fn merge_whole_rowize(ren: &Ren, e: &Expr, shadow_old: bool, shadow_new: bool) -> Expr {
    let bare = |name: &str, shadow: bool| -> Option<Expr> {
        if shadow || ren.av.view_cols.iter().any(|(n, _)| n == name) {
            return None;
        }
        let row = ren.whole_row_expr(name);
        Some(ren.guard_absent_image(name, row))
    };
    match e {
        Expr::Column { table: None, name } if name == "old" => {
            bare("old", shadow_old).unwrap_or_else(|| e.clone())
        }
        Expr::Column { table: None, name } if name == "new" => {
            bare("new", shadow_new).unwrap_or_else(|| e.clone())
        }
        Expr::WholeRow { qual } if qual == "old" || qual == "new" => {
            let shadow = if qual == "old" {
                shadow_old
            } else {
                shadow_new
            };
            bare(qual, shadow).unwrap_or_else(|| e.clone())
        }
        Expr::WholeRow { qual } if qual == &ren.target_qual => ren.whole_row_expr(qual),
        Expr::ScalarSub(s) => Expr::ScalarSub(Box::new(merge_whole_rowize_select(
            ren, s, shadow_old, shadow_new,
        ))),
        Expr::ArraySubquery(s) => Expr::ArraySubquery(Box::new(merge_whole_rowize_select(
            ren, s, shadow_old, shadow_new,
        ))),
        Expr::JsonArraySubq {
            query,
            format_json,
            ret,
            ret_ty,
        } => Expr::JsonArraySubq {
            query: Box::new(merge_whole_rowize_select(
                ren, query, shadow_old, shadow_new,
            )),
            format_json: *format_json,
            ret: ret.clone(),
            ret_ty: *ret_ty,
        },
        Expr::Exists { sub, neg } => Expr::Exists {
            sub: Box::new(merge_whole_rowize_select(ren, sub, shadow_old, shadow_new)),
            neg: *neg,
        },
        Expr::InSub { expr, sub, neg } => Expr::InSub {
            expr: Box::new(merge_whole_rowize(ren, expr, shadow_old, shadow_new)),
            sub: Box::new(merge_whole_rowize_select(ren, sub, shadow_old, shadow_new)),
            neg: *neg,
        },
        Expr::Quantified {
            left,
            op,
            quant,
            sub,
        } => Expr::Quantified {
            left: Box::new(merge_whole_rowize(ren, left, shadow_old, shadow_new)),
            op: op.clone(),
            quant: *quant,
            sub: Box::new(merge_whole_rowize_select(ren, sub, shadow_old, shadow_new)),
        },
        _ => map_children(e, &mut |c| {
            Ok(merge_whole_rowize(ren, c, shadow_old, shadow_new))
        })
        .unwrap_or_else(|_| e.clone()),
    }
}

fn merge_whole_rowize_select(
    ren: &Ren,
    sel: &SelectStmt,
    shadow_old: bool,
    shadow_new: bool,
) -> SelectStmt {
    let mut bound: Vec<String> = Vec::new();
    select_bound_quals(sel, &mut bound);
    let so = shadow_old || bound.iter().any(|q| q == "old");
    let sn = shadow_new || bound.iter().any(|q| q == "new");
    let m = |e: &Expr| merge_whole_rowize(ren, e, so, sn);
    let mut out = sel.clone();
    out.items = sel
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Expr { expr, alias } => {
                // v2.68: `(SELECT old)` / `(SELECT new)` keep the
                // pseudo-row's name as the output column name —
                // the ROW(...) construction would otherwise
                // describe as "row".
                let alias = match (alias, expr) {
                    (None, Expr::Column { table: None, name })
                        if name == "old" || name == "new" =>
                    {
                        Some(name.clone())
                    }
                    (None, Expr::WholeRow { qual }) if qual == "old" || qual == "new" => {
                        Some(qual.clone())
                    }
                    _ => alias.clone(),
                };
                SelectItem::Expr {
                    expr: m(expr),
                    alias,
                }
            }
            other => other.clone(),
        })
        .collect();
    out.where_ = sel.where_.as_ref().map(|w| m(w));
    out.having = sel.having.as_ref().map(|h| m(h));
    out.distinct_on = sel.distinct_on.iter().map(|d| m(d)).collect();
    out.group_by = sel
        .group_by
        .iter()
        .map(|set| set.iter().map(|g| m(g)).collect())
        .collect();
    out.order_by = sel
        .order_by
        .iter()
        .map(|t| OrderTerm {
            expr: m(&t.expr),
            desc: t.desc,
            nulls_first: t.nulls_first,
        })
        .collect();
    out.from = sel
        .from
        .iter()
        .map(|f| merge_whole_rowize_from(ren, f, so, sn))
        .collect();
    out.with = sel
        .with
        .iter()
        .map(|c| {
            let mut c2 = c.clone();
            c2.body = match &c.body {
                CteBody::Simple(s) => CteBody::Simple(merge_whole_rowize_select(ren, s, so, sn)),
                CteBody::Union { left, right, all } => CteBody::Union {
                    left: Box::new(merge_whole_rowize_select(ren, left, so, sn)),
                    right: Box::new(merge_whole_rowize_select(ren, right, so, sn)),
                    all: *all,
                },
                other => other.clone(),
            };
            c2
        })
        .collect();
    if let Some(so_ast) = &sel.set_op {
        let mut s2 = (**so_ast).clone();
        s2.left = Box::new(merge_whole_rowize_select(ren, &so_ast.left, so, sn));
        for br in s2.chain.iter_mut() {
            let right = br.right.clone();
            br.right = Box::new(merge_whole_rowize_select(ren, &right, so, sn));
        }
        out.set_op = Some(Box::new(s2));
    }
    out
}

fn merge_whole_rowize_from(ren: &Ren, item: &FromItem, so: bool, sn: bool) -> FromItem {
    match item {
        FromItem::Derived {
            sub,
            alias,
            col_aliases,
            lateral,
        } => FromItem::Derived {
            sub: Box::new(merge_whole_rowize_select(ren, sub, so, sn)),
            alias: alias.clone(),
            col_aliases: col_aliases.clone(),
            lateral: *lateral,
        },
        FromItem::Values {
            rows,
            alias,
            col_aliases,
            lateral,
        } => FromItem::Values {
            rows: rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|e| merge_whole_rowize(ren, e, so, sn))
                        .collect()
                })
                .collect(),
            alias: alias.clone(),
            col_aliases: col_aliases.clone(),
            lateral: *lateral,
        },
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
        } => FromItem::Join {
            left: Box::new(merge_whole_rowize_from(ren, left, so, sn)),
            kind: *kind,
            right: Box::new(merge_whole_rowize_from(ren, right, so, sn)),
            on: on.as_ref().map(|e| merge_whole_rowize(ren, e, so, sn)),
            using: using.clone(),
            natural: *natural,
            using_alias: using_alias.clone(),
            alias: alias.clone(),
            col_aliases: col_aliases.clone(),
        },
        other => other.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_merge_auto_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    alias: &Option<String>,
    source: &[FromItem],
    on: &Expr,
    whens: &[MergeWhen],
    returning: &[SelectItem],
    with: &[CteDef],
) -> Result<ExecResult, ExecError> {
    // v2.18: a MERGE whose every action is DO NOTHING writes
    // nothing, so PG allows it on ANY view (updatability is not
    // required). Validate the join (refs in ON / source resolve
    // against the view) and count processed source rows.
    if whens
        .iter()
        .all(|w| matches!(w.action, MergeAction::DoNothing))
    {
        let mut sel = crate::sql::empty_select();
        sel.with = with.to_vec();
        sel.items = vec![SelectItem::Expr {
            expr: Expr::Literal(Literal::Int(1)),
            alias: None,
        }];
        let mut from: Vec<FromItem> = vec![FromItem::Table {
            name: view.to_string(),
            alias: alias.clone(),
            col_aliases: Vec::new(),
            only: false,
        }];
        from.extend(source.iter().cloned());
        sel.from = from;
        sel.where_ = Some(on.clone());
        let mut lock_ids = Vec::new();
        let mut q = Q {
            eng: &mut *eng,
            snap: ctx.snap,
            own: ctx.own,
            all_xids: ctx.all_xids.clone(),
            session: ctx.session,
            role: ctx.role,
            read_only: true,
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
        let out = run_select(&mut q, &sel, &[])?;
        return Ok(ExecResult::Command {
            tag: format!("MERGE {}", out.rows.len()),
        });
    }
    let av = match classify_view(eng, ctx, view)? {
        ViewClass::Auto(av) => av,
        ViewClass::NotAuto(r) => {
            // PG reports the first action (in written order) that
            // lacks a rewrite, with that action's message.
            for w in whens {
                let ev = match &w.action {
                    MergeAction::Insert { .. } => "INSERT",
                    MergeAction::Update { .. } => "UPDATE",
                    MergeAction::Delete => "DELETE",
                    MergeAction::DoNothing => continue,
                };
                return Err(err_view_not_updatable(view, ev, &r));
            }
            return Err(err_view_not_updatable(view, "INSERT", &r));
        }
    };
    let has_ins_upd = whens.iter().any(|w| {
        matches!(
            w.action,
            MergeAction::Insert { .. } | MergeAction::Update { .. }
        )
    });
    if has_ins_upd && !av_has_updatable(&av) {
        return Err(err_view_not_updatable(view, "INSERT", R_NOCOLS));
    }
    let target_qual = alias.clone().unwrap_or_else(|| av.base.clone());
    // ON / WHEN / SET expressions reference both target and source:
    // only view-QUALIFIED references are renamed (an unqualified
    // name may belong to the source).
    let ren_q = Ren {
        view,
        alias: alias.as_deref(),
        av: &av,
        target_qual: target_qual.clone(),
        unqualified: false,
    };
    // Unqualified refs: qualify the ones that name view columns
    // without colliding with source columns (PG resolution).
    let src_cols = merge_src_cols(eng, ctx, source);
    let qual_name = alias.clone().unwrap_or_else(|| view.to_string());
    let on_q = merge_qualify_unqualified(on, &av, &qual_name, &src_cols)?;
    let t_on = ren_q.expr(&on_q)?;
    // The target row set is the VIEW's rows: AND the view qual
    // into the join condition so a WHEN clause can never match a
    // base row outside the view. v2.61: the qual lives in BASE
    // space (it is part of the view definition), so it goes
    // through rename_base_expr — NOT the view-space Ren, which
    // left base column names unqualified and let them collide
    // with source columns of the same name (42702/42703) — and
    // every still-unqualified reference is force-qualified with
    // the target qualifier, since a view qual can only reference
    // the target.
    let qual_t = merge_view_qual(&av, &target_qual);
    let t_on = match &qual_t {
        Some(q) => Expr::And(Box::new(t_on), Box::new(q.clone())),
        None => t_on,
    };
    let mut t_whens = Vec::with_capacity(whens.len());
    for w in whens {
        let t_cond = match &w.condition {
            Some(c) => {
                let cq = merge_qualify_unqualified(c, &av, &qual_name, &src_cols)?;
                Some(ren_q.expr(&cq)?)
            }
            None => None,
        };
        // v2.61: NOT MATCHED BY SOURCE candidates are the VIEW's
        // rows, not the base relation's: the qual ANDed into ON
        // makes out-of-view rows merely "unmatched", so the qual
        // must also gate every BY SOURCE condition, or those rows
        // would be updated/deleted through the view.
        let t_cond = match (&qual_t, w.kind) {
            (Some(q), crate::sql::MergeMatchKind::NotMatchedBySource) => Some(match t_cond {
                Some(c) => Expr::And(Box::new(q.clone()), Box::new(c)),
                None => q.clone(),
            }),
            _ => t_cond,
        };
        let t_action = match &w.action {
            MergeAction::Update { sets } => {
                let mut t_sets = Vec::with_capacity(sets.len());
                for (n, e) in sets {
                    let idx = target_col(&av, view, n)?;
                    let b = updatable_target(&av, view, "UPDATE", idx)?;
                    let eq = merge_qualify_unqualified(e, &av, &qual_name, &src_cols)?;
                    t_sets.push((b, ren_q.expr(&eq)?));
                }
                MergeAction::Update { sets: t_sets }
            }
            MergeAction::Insert {
                columns,
                values,
                overriding,
            } => {
                // v2.18: view column defaults fill omitted columns
                // (and the whole row for INSERT DEFAULT VALUES).
                let vdefs = view_defaults_of(eng, ctx, view, av.view_cols.len());
                let (columns, values) = if vdefs.iter().all(|d| d.is_none()) {
                    (columns, values)
                } else {
                    match (columns, values) {
                        (Some(names), Some(vals)) => {
                            let mut names2 = names.clone();
                            let mut vals2 = vals.clone();
                            for (i, (vn, _)) in av.view_cols.iter().enumerate() {
                                if names.iter().any(|n| n == vn) {
                                    continue;
                                }
                                if let Some(d) = &vdefs[i] {
                                    names2.push(vn.clone());
                                    vals2.push(default_to_expr(d));
                                }
                            }
                            (&Some(names2), &Some(vals2))
                        }
                        (Some(names), None) => {
                            // INSERT (cols) DEFAULT VALUES: only
                            // columns WITH view defaults are named;
                            // the rest take base defaults.
                            let mut names2 = Vec::new();
                            let mut vals2 = Vec::new();
                            for (i, (vn, _)) in av.view_cols.iter().enumerate() {
                                let listed = names.iter().any(|n| n == vn);
                                if let Some(d) = &vdefs[i] {
                                    if listed || !names.iter().any(|n| n == vn) {
                                        names2.push(vn.clone());
                                        vals2.push(default_to_expr(d));
                                    }
                                }
                            }
                            (&Some(names2), &Some(vals2))
                        }
                        (None, None) => {
                            let mut names2 = Vec::new();
                            let mut vals2 = Vec::new();
                            for (i, (vn, _)) in av.view_cols.iter().enumerate() {
                                if let Some(d) = &vdefs[i] {
                                    names2.push(vn.clone());
                                    vals2.push(default_to_expr(d));
                                }
                            }
                            if names2.is_empty() {
                                (columns, values)
                            } else {
                                (&Some(names2), &Some(vals2))
                            }
                        }
                        other => other,
                    }
                };
                let t_cols = match columns {
                    Some(names) => {
                        let mut out = Vec::with_capacity(names.len());
                        for n in names {
                            let idx = target_col(&av, view, n)?;
                            out.push(updatable_target(&av, view, "MERGE", idx)?);
                        }
                        Some(out)
                    }
                    None => {
                        // v2.61: positional MERGE insert maps the
                        // values onto the FIRST N view columns
                        // (PG19 parse_merge.c checkInsertTargets +
                        // transformInsertRow), each of which must
                        // be updatable at this hop.
                        match values {
                            Some(vals) => {
                                if vals.len() > av.view_cols.len() {
                                    return Err(exec_err(
                                        "42601",
                                        "INSERT has more expressions than target columns"
                                            .to_string(),
                                    ));
                                }
                                let mut out = Vec::with_capacity(vals.len());
                                for i in 0..vals.len() {
                                    out.push(updatable_target(&av, view, "MERGE", i)?);
                                }
                                Some(out)
                            }
                            None => None,
                        }
                    }
                };
                MergeAction::Insert {
                    columns: t_cols,
                    values: values.clone(),
                    overriding: *overriding,
                }
            }
            MergeAction::Delete => MergeAction::Delete,
            MergeAction::DoNothing => MergeAction::DoNothing,
        };
        t_whens.push(MergeWhen {
            kind: w.kind,
            condition: t_cond,
            action: t_action,
        });
    }
    // --- v2.18: PG privilege chain, per action kind present
    {
        let quals: Vec<&str> = std::iter::once(view).chain(alias.as_deref()).collect();
        let mut read_cols: Vec<String> = Vec::new();
        collect_col_refs(on, &quals, &mut read_cols);
        let mut ins_cols: Vec<String> = Vec::new();
        let mut has_insert = false;
        let mut upd_cols: Vec<String> = Vec::new();
        let mut has_delete = false;
        for w in whens {
            if let Some(c) = &w.condition {
                collect_col_refs(c, &quals, &mut read_cols);
            }
            match &w.action {
                MergeAction::Insert {
                    columns, values, ..
                } => {
                    has_insert = true;
                    ins_cols = match columns {
                        Some(cs) => cs.clone(),
                        None => av
                            .view_cols
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| matches!(av.cols[*i], VCol::Base(_)))
                            .map(|(_, (n, _))| n.clone())
                            .collect(),
                    };
                    if let Some(vals) = values {
                        for e in vals {
                            collect_col_refs(e, &quals, &mut read_cols);
                        }
                    }
                }
                MergeAction::Update { sets } => {
                    for (col, e) in sets {
                        if !upd_cols.contains(col) {
                            upd_cols.push(col.clone());
                        }
                        collect_col_refs(e, &quals, &mut read_cols);
                    }
                }
                MergeAction::Delete => has_delete = true,
                MergeAction::DoNothing => {}
            }
        }
        if has_insert {
            check_view_dml_privs(
                eng,
                ctx,
                view,
                &av,
                crate::storage::PRIV_INSERT,
                &ins_cols,
                &read_cols,
            )?;
        }
        if !upd_cols.is_empty() {
            check_view_dml_privs(
                eng,
                ctx,
                view,
                &av,
                crate::storage::PRIV_UPDATE,
                &upd_cols,
                &read_cols,
            )?;
        }
        if has_delete {
            check_view_dml_privs(
                eng,
                ctx,
                view,
                &av,
                crate::storage::PRIV_DELETE,
                &[],
                &read_cols,
            )?;
        }
    }
    // RETURNING references the target only: unqualified renames on.
    let ren_r = Ren {
        view,
        alias: alias.as_deref(),
        av: &av,
        target_qual,
        unqualified: true,
    };
    // Star forms expand over the VIEW's columns (not the base's):
    // expression columns are substituted over the target/old/new
    // scope, exactly as PG's rewrite produces them.
    let expand_scope = |scope_qual: &str, oldnew: Option<&str>| -> Vec<SelectItem> {
        let mut out = Vec::with_capacity(av.view_cols.len());
        for (i, (vn, _)) in av.view_cols.iter().enumerate() {
            let expr = match &av.cols[i] {
                VCol::Base(b) => Expr::Column {
                    table: Some(scope_qual.to_string()),
                    name: b.clone(),
                },
                VCol::Subst(se) => {
                    let e = rename_base_expr(se, &av, &ren_r.target_qual, oldnew);
                    // v2.68 (Cluster W): in the old/new scopes an
                    // expression column of the ABSENT image (OLD
                    // of an INSERT, NEW of a DELETE) is NULL, not
                    // the expression evaluated over the all-NULL
                    // row ('Const' must not appear).
                    match oldnew {
                        Some(scope) => ren_r.guard_absent_image(scope, e),
                        None => e,
                    }
                }
                VCol::Blocked(Some(bn), _) => Expr::Column {
                    table: Some(scope_qual.to_string()),
                    name: bn.clone(),
                },
                VCol::Blocked(None, _) => Expr::Literal(Literal::Null),
            };
            // The result column carries the VIEW column's name.
            out.push(SelectItem::Expr {
                expr,
                alias: Some(vn.clone()),
            });
        }
        out
    };
    let mut t_returning = Vec::with_capacity(returning.len());
    for item in returning {
        match item {
            SelectItem::Expr { expr, alias } => t_returning.push(SelectItem::Expr {
                // v2.68 (Cluster W): bare old/new (incl. inside
                // scalar subqueries) become the VIEW row.
                expr: merge_whole_rowize(&ren_r, &ren_r.expr(expr)?, false, false),
                alias: pin_col_name(expr, alias),
            }),
            SelectItem::All => t_returning.extend(expand_scope(&ren_r.target_qual.clone(), None)),
            SelectItem::AllOf(q) if ren_r.is_view_qual(q) => {
                t_returning.extend(expand_scope(&ren_r.target_qual.clone(), None))
            }
            SelectItem::AllOf(q) if q == "old" || q == "new" => {
                let oq = q.clone();
                t_returning.extend(expand_scope(&oq, Some(&oq)))
            }
            other => t_returning.push(other.clone()),
        }
    }
    // WITH CHECK OPTION: when the user asked for no RETURNING,
    // capture merge_action() + the final base row per action and
    // enforce the collected quals on INSERT/UPDATE results (PG
    // checks the post-action row; DELETEs have no new row).
    let checks = collect_checks(eng, ctx, view, &av)?;
    let capture_merge = !checks.is_empty() && returning.is_empty();
    let base_cols = if capture_merge {
        base_scope_cols(eng, ctx, &av)?
    } else {
        Vec::new()
    };
    if capture_merge {
        let mut cap = vec![SelectItem::Expr {
            expr: Expr::Func {
                name: "merge_action".to_string(),
                args: Vec::new(),
            },
            alias: None,
        }];
        for (bn, _) in &base_cols {
            cap.push(SelectItem::Expr {
                expr: Expr::Column {
                    table: Some(ren_r.target_qual.clone()),
                    name: bn.clone(),
                },
                alias: Some(bn.clone()),
            });
        }
        t_returning = cap;
    }
    let saved = suppress_privs(ctx);
    let res = exec_merge(
        eng,
        ctx,
        &av.base,
        alias,
        source,
        &t_on,
        &t_whens,
        &t_returning,
        with,
    );
    ctx.privs_suppressed = saved;
    let res = res?;
    if !capture_merge {
        return Ok(res);
    }
    let ExecResult::Dml {
        tag,
        rows: cap_rows,
        ..
    } = res
    else {
        return Ok(res);
    };
    for row in &cap_rows {
        let action = row.first().and_then(|v| v.to_text());
        if action.as_deref() == Some("DELETE") || row.len() != base_cols.len() + 1 {
            continue;
        }
        let final_row = Row::new(row[1..].to_vec());
        enforce_checks(eng, ctx, &av, &base_cols, &checks, &[final_row])?;
    }
    Ok(ExecResult::Dml {
        tag,
        columns: Vec::new(),
        rows: Vec::new(),
    })
}

// ===========================================================================
// v2.61: EXPLAIN of view DML. PG19 plans the REWRITTEN statement
// (rewriteTargetView runs before planning), so EXPLAIN (and its
// validation pass) must translate a DML statement whose target is
// an auto-updatable view onto the base relation, hop by hop, with
// the same translations the executors apply — otherwise every
// EXPLAIN of view DML failed 42P01 (the validators resolved the
// target as a table only). When the chain reaches a view that is
// not auto-updatable but carries INSTEAD OF triggers or INSTEAD
// rules, PG plans the statement against that view itself; the
// rewrite stops there and reports InsteadView so the caller can
// validate/plan against the view's own columns.
// ===========================================================================

pub(crate) enum ExplainRewrite {
    /// Fully rewritten: the target is now a table (or a name that
    /// is not a view at all — the caller's normal error paths
    /// apply).
    Rewritten(Stmt),
    /// Stopped at a view handled by INSTEAD triggers/rules.
    InsteadView(Stmt),
}

/// Does `view` carry an INSTEAD OF trigger or an INSTEAD rule for
/// `event` (rule_event::*; MERGE passes INSERT and accepts any)?
fn view_has_instead(eng: &Engine, ctx: &StmtCtx, view: &str, event: u8) -> bool {
    // `event` is a rule_event::* byte; trigger event masks use the
    // trig_event::* bit numbering — translate.
    let trig_bit = match event {
        crate::sql::rule_event::INSERT => crate::sql::trig_event::INSERT,
        crate::sql::rule_event::UPDATE => crate::sql::trig_event::UPDATE,
        _ => crate::sql::trig_event::DELETE,
    };
    if let Some(v) = eng.db.find_view(view, ctx.snap, ctx.own) {
        if v.triggers
            .iter()
            .any(|t| t.timing == crate::sql::TriggerTiming::InsteadOf && (t.events & trig_bit) != 0)
        {
            return true;
        }
    }
    crate::exec::rules::firing_rules(
        eng,
        &crate::exec::rules::rule_key_for(eng, ctx, view),
        event,
    )
    .iter()
    .any(|r| r.instead)
}

/// RETURNING translation for the EXPLAIN rewrite: expression
/// items rename like the executors'; star forms expand over the
/// view's columns in base space (the validators only need the
/// expressions to resolve).
fn translate_returning_explain(
    ren: &Ren,
    av: &AutoView,
    returning: &[SelectItem],
) -> Result<Vec<SelectItem>, ExecError> {
    fn expand(av: &AutoView, target_qual: &str, oldnew: Option<&str>) -> Vec<SelectItem> {
        let mut out = Vec::with_capacity(av.view_cols.len());
        for (i, (vn, _)) in av.view_cols.iter().enumerate() {
            let expr = match &av.cols[i] {
                VCol::Base(b) => Expr::Column {
                    table: Some(oldnew.unwrap_or(target_qual).to_string()),
                    name: b.clone(),
                },
                VCol::Subst(se) => rename_base_expr(se, av, target_qual, oldnew),
                VCol::Blocked(Some(bn), _) => Expr::Column {
                    table: Some(oldnew.unwrap_or(target_qual).to_string()),
                    name: bn.clone(),
                },
                VCol::Blocked(None, _) => Expr::Literal(Literal::Null),
            };
            out.push(SelectItem::Expr {
                expr,
                alias: Some(vn.clone()),
            });
        }
        out
    }
    let mut out = Vec::with_capacity(returning.len());
    for item in returning {
        match item {
            SelectItem::Expr { expr, alias } => out.push(SelectItem::Expr {
                expr: ren.expr(expr)?,
                alias: pin_col_name(expr, alias),
            }),
            SelectItem::All => out.extend(expand(av, &ren.target_qual, None)),
            SelectItem::AllOf(q) if ren.is_view_qual(q) => {
                out.extend(expand(av, &ren.target_qual, None))
            }
            SelectItem::AllOf(q) if q == "old" || q == "new" => {
                out.extend(expand(av, &ren.target_qual, Some(q)))
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

/// Translate one DML statement hop from `view` onto `av.base`.
/// Mirrors the exec_*_auto_view translations minus privileges,
/// check options and defaults (EXPLAIN validates/plans the
/// rewritten shape; defaults do not change its validity).
#[allow(clippy::too_many_arguments)]
fn translate_explain_hop(
    eng: &Engine,
    ctx: &StmtCtx,
    stmt: &Stmt,
    view: &str,
    av: &AutoView,
) -> Result<Stmt, ExecError> {
    match stmt {
        Stmt::Insert {
            alias,
            overriding,
            columns,
            rows,
            select,
            with,
            on_conflict,
            returning,
            ..
        } => {
            let t_columns: Option<Vec<InsertTarget>> = match columns {
                Some(targets) => {
                    let mut out = Vec::with_capacity(targets.len());
                    for t in targets {
                        let idx = target_col(av, view, &t.name)?;
                        let b = updatable_target(av, view, "INSERT", idx)?;
                        out.push(InsertTarget {
                            name: b,
                            indirection: t.indirection.clone(),
                        });
                    }
                    Some(out)
                }
                None => {
                    let positional = select.is_some() || rows.iter().any(|r| !r.is_empty());
                    if positional {
                        let arity = match select {
                            Some(sel) => {
                                describe_select(eng, ctx.snap, ctx.own, ctx.session, sel, &[], &[])
                                    .map(|c| c.len())
                                    .unwrap_or(0)
                            }
                            None => rows.iter().map(|r| r.len()).max().unwrap_or(0),
                        };
                        if arity > av.view_cols.len() {
                            return Err(exec_err(
                                "42601",
                                "INSERT has more expressions than target columns".to_string(),
                            ));
                        }
                        let mut out = Vec::with_capacity(arity);
                        for i in 0..arity {
                            out.push(InsertTarget {
                                name: updatable_target(av, view, "INSERT", i)?,
                                indirection: Vec::new(),
                            });
                        }
                        Some(out)
                    } else {
                        None
                    }
                }
            };
            let ren = Ren {
                view,
                alias: alias.as_deref(),
                av,
                target_qual: av.base.clone(),
                unqualified: true,
            };
            let t_oc = match on_conflict {
                None => None,
                Some(oc) => Some(translate_on_conflict(&ren, view, oc)?),
            };
            Ok(Stmt::Insert {
                table: av.base.clone(),
                alias: alias.clone(),
                overriding: *overriding,
                columns: t_columns,
                rows: rows.clone(),
                select: select.clone(),
                with: with.clone(),
                on_conflict: t_oc,
                returning: translate_returning_explain(&ren, av, returning)?,
            })
        }
        Stmt::Update {
            only,
            alias,
            sets,
            from,
            where_,
            with,
            returning,
            ..
        } => {
            let target_qual = alias.clone().unwrap_or_else(|| av.base.clone());
            let ren = Ren {
                view,
                alias: alias.as_deref(),
                av,
                target_qual: target_qual.clone(),
                unqualified: true,
            };
            let mut t_sets = Vec::with_capacity(sets.len());
            for (n, e) in sets {
                let idx = target_col(av, view, n)?;
                let b = updatable_target(av, view, "UPDATE", idx)?;
                t_sets.push((b, ren.expr(e)?));
            }
            let where_t0 = match where_ {
                Some(w) => Some(ren.expr(w)?),
                None => None,
            };
            let where_t = and_qual(where_t0, av, &target_qual);
            Ok(Stmt::Update {
                table: av.base.clone(),
                only: *only,
                alias: alias.clone(),
                sets: t_sets,
                from: from.clone(),
                where_: where_t,
                with: with.clone(),
                returning: translate_returning_explain(&ren, av, returning)?,
            })
        }
        Stmt::Delete {
            only,
            alias,
            using,
            where_,
            with,
            returning,
            ..
        } => {
            let target_qual = alias.clone().unwrap_or_else(|| av.base.clone());
            let ren = Ren {
                view,
                alias: alias.as_deref(),
                av,
                target_qual: target_qual.clone(),
                unqualified: true,
            };
            let where_t0 = match where_ {
                Some(w) => Some(ren.expr(w)?),
                None => None,
            };
            let where_t = and_qual(where_t0, av, &target_qual);
            Ok(Stmt::Delete {
                table: av.base.clone(),
                only: *only,
                alias: alias.clone(),
                using: using.clone(),
                where_: where_t,
                with: with.clone(),
                returning: translate_returning_explain(&ren, av, returning)?,
            })
        }
        Stmt::Merge {
            alias,
            source,
            on,
            whens,
            returning,
            with,
            ..
        } => {
            let target_qual = alias.clone().unwrap_or_else(|| av.base.clone());
            let ren_q = Ren {
                view,
                alias: alias.as_deref(),
                av,
                target_qual: target_qual.clone(),
                unqualified: false,
            };
            let src_cols = merge_src_cols(eng, ctx, source);
            let qual_name = alias.clone().unwrap_or_else(|| view.to_string());
            let on_q = merge_qualify_unqualified(on, av, &qual_name, &src_cols)?;
            let mut t_on = ren_q.expr(&on_q)?;
            let qual_t = merge_view_qual(av, &target_qual);
            if let Some(q) = &qual_t {
                t_on = Expr::And(Box::new(t_on), Box::new(q.clone()));
            }
            let mut t_whens = Vec::with_capacity(whens.len());
            for w in whens {
                let t_cond = match &w.condition {
                    Some(c) => {
                        let cq = merge_qualify_unqualified(c, av, &qual_name, &src_cols)?;
                        Some(ren_q.expr(&cq)?)
                    }
                    None => None,
                };
                let t_cond = match (&qual_t, w.kind) {
                    (Some(q), crate::sql::MergeMatchKind::NotMatchedBySource) => {
                        Some(match t_cond {
                            Some(c) => Expr::And(Box::new(q.clone()), Box::new(c)),
                            None => q.clone(),
                        })
                    }
                    _ => t_cond,
                };
                let t_action = match &w.action {
                    MergeAction::Update { sets } => {
                        let mut t_sets = Vec::with_capacity(sets.len());
                        for (n, e) in sets {
                            let idx = target_col(av, view, n)?;
                            let b = updatable_target(av, view, "UPDATE", idx)?;
                            let eq = merge_qualify_unqualified(e, av, &qual_name, &src_cols)?;
                            t_sets.push((b, ren_q.expr(&eq)?));
                        }
                        MergeAction::Update { sets: t_sets }
                    }
                    MergeAction::Insert {
                        columns,
                        values,
                        overriding,
                    } => {
                        let t_cols = match columns {
                            Some(names) => {
                                let mut out = Vec::with_capacity(names.len());
                                for n in names {
                                    let idx = target_col(av, view, n)?;
                                    out.push(updatable_target(av, view, "MERGE", idx)?);
                                }
                                Some(out)
                            }
                            None => match values {
                                Some(vals) => {
                                    if vals.len() > av.view_cols.len() {
                                        return Err(exec_err(
                                            "42601",
                                            "INSERT has more expressions than target columns"
                                                .to_string(),
                                        ));
                                    }
                                    let mut out = Vec::with_capacity(vals.len());
                                    for i in 0..vals.len() {
                                        out.push(updatable_target(av, view, "MERGE", i)?);
                                    }
                                    Some(out)
                                }
                                None => None,
                            },
                        };
                        MergeAction::Insert {
                            columns: t_cols,
                            values: values.clone(),
                            overriding: *overriding,
                        }
                    }
                    other => other.clone(),
                };
                t_whens.push(MergeWhen {
                    kind: w.kind,
                    condition: t_cond,
                    action: t_action,
                });
            }
            let ren_r = Ren {
                view,
                alias: alias.as_deref(),
                av,
                target_qual,
                unqualified: true,
            };
            Ok(Stmt::Merge {
                table: av.base.clone(),
                alias: alias.clone(),
                source: source.clone(),
                on: t_on,
                whens: t_whens,
                returning: translate_returning_explain(&ren_r, av, returning)?,
                with: with.clone(),
            })
        }
        _ => Ok(stmt.clone()),
    }
}

/// The DML target name + event of an explainable statement.
fn explain_target(stmt: &Stmt) -> Option<(&str, u8)> {
    match stmt {
        Stmt::Insert { table, .. } => Some((table, crate::sql::rule_event::INSERT)),
        Stmt::Update { table, .. } => Some((table, crate::sql::rule_event::UPDATE)),
        Stmt::Delete { table, .. } => Some((table, crate::sql::rule_event::DELETE)),
        Stmt::Merge { table, .. } => Some((table, crate::sql::rule_event::INSERT)),
        _ => None,
    }
}

/// Rewrite a DML statement for EXPLAIN: translate view targets
/// onto their base relations until the target is a table, a
/// missing name, or an INSTEAD-handled view. A statement whose
/// target is not a plain view is returned unchanged (Rewritten).
pub(crate) fn rewrite_explain_stmt(
    eng: &Engine,
    ctx: &StmtCtx,
    stmt: &Stmt,
) -> Result<ExplainRewrite, ExecError> {
    let mut cur = stmt.clone();
    for _ in 0..32 {
        let Some((table, event)) = explain_target(&cur) else {
            return Ok(ExplainRewrite::Rewritten(cur));
        };
        let table = table.to_string();
        if eng
            .db
            .find_table(&table, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some()
            || !is_plain_view(eng, ctx, &table)
        {
            return Ok(ExplainRewrite::Rewritten(cur));
        }
        // A MERGE whose every action is DO NOTHING is legal on
        // any view (PG19): plan it against the view itself.
        if let Stmt::Merge { whens, .. } = &cur {
            if whens
                .iter()
                .all(|w| matches!(w.action, MergeAction::DoNothing))
            {
                return Ok(ExplainRewrite::InsteadView(cur));
            }
        }
        match classify_view(eng, ctx, &table)? {
            ViewClass::Auto(av) => {
                cur = translate_explain_hop(eng, ctx, &cur, &table, &av)?;
            }
            ViewClass::NotAuto(r) => {
                if view_has_instead(eng, ctx, &table, event) {
                    return Ok(ExplainRewrite::InsteadView(cur));
                }
                let ev = match &cur {
                    Stmt::Insert { .. } => "INSERT",
                    Stmt::Update { .. } => "UPDATE",
                    Stmt::Delete { .. } => "DELETE",
                    _ => "MERGE",
                };
                return Err(err_view_not_updatable(&table, ev, &r));
            }
        }
    }
    Ok(ExplainRewrite::Rewritten(cur))
}
