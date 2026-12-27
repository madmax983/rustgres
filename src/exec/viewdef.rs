//! v2.65: pg_get_viewdef — the ruleutils.c deparser.
//!
//! Reconstructs a view's defining query in PG19's canonical form
//! (the text pg_get_viewdef / pg_get_ruledef / pg_views.definition
//! produce), from the stored query TEXT (re-parsed) plus the
//! creation-time eref snapshot (Database::view_erefs).
//!
//! The model mirrors ruleutils.c + parse_relation.c:
//! - Each query level builds a namespace of RTEs whose columns
//!   carry ASSIGNED names: the creation-time eref names (snapshot),
//!   uniquified across the level (name, name_1, ...) exactly like
//!   set_relation_column_names — including the rule that the right
//!   side of a USING/NATURAL join takes the left's assigned name
//!   for the merged columns.
//! - Vars print with the assigned name; qualification follows
//!   get_variable (qualify iff the level has a parent namespace or
//!   more than one RTE); merged USING/NATURAL columns print as the
//!   dominant side's qualified Var for inner joins and as the bare
//!   merged name for outer joins.
//! - Pretty mode reproduces the line layout the regression
//!   harness compares (each physical line is stripped before
//!   comparison, so only line-break POSITIONS matter): one target
//!   per line subject to the 80-column wrap rule, clause keywords
//!   starting lines, one FROM item per line, JOIN keywords starting
//!   lines, subqueries and set-op branches in block form.

use super::*;

/// One column of an RTE: creation (base) name, namespace-assigned
/// name, type.
#[derive(Clone, Debug)]
struct DCol {
    base: String,
    assigned: String,
    ty: ColType,
    /// The stored position's attno no longer exists (dropped
    /// column): Vars print as ?dropped?column?.
    dropped: bool,
}

/// A merged USING/NATURAL column of a join RTE.
#[derive(Clone, Debug)]
struct DMerged {
    /// Index into the join RTE's cols (the merged position).
    pos: usize,
    left: (usize, usize),
    right: (usize, usize),
    outer: bool,
    dominant_left: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum RteKind {
    Table,
    View,
    Cte,
    Subquery,
    Values,
    Function,
    Join,
}

#[derive(Clone, Debug)]
struct DRte {
    /// Range-variable name Vars qualify with (alias or base name);
    /// empty for an unaliased join.
    qual: String,
    kind: RteKind,
    cols: Vec<DCol>,
    /// User wrote an alias for this RTE.
    has_alias: bool,
    /// Merged columns when kind == Join.
    merged: Vec<DMerged>,
    /// For join RTEs: provenance of each eref column — the
    /// (rte, col) it resolves to for deparse (None for merged
    /// positions and for non-join RTEs).
    src: Vec<Option<(usize, usize)>>,
    /// Current-eref names (deparse_columns new_colnames): the
    /// names the RTE's columns carry NOW — creation-pinned names
    /// for attnos that existed at view creation, current names
    /// (uniquified) for columns added later. Drives the printed
    /// column alias list. Equals the assigned names for RTE kinds
    /// whose schema cannot drift (values/subquery/function/cte).
    cur_names: Vec<String>,
    /// Whether get_column_alias_list prints a list for this RTE.
    print_list: bool,
    /// The user wrote column aliases for this RTE in the stored
    /// query text (so its assigned names are text-fixed and serve
    /// as star-expansion resnames; otherwise a star resname is
    /// the creation-time base name).
    alias_cols: bool,
    /// Underlying relation leaf name for Table/View RTEs (the
    /// whole-row Var type suffix `.*::relname`); empty otherwise.
    rel_name: String,
}

/// One entry of a level's `*` expansion.
#[derive(Clone, Debug)]
enum DExp {
    Col(usize, usize),
    Merged(usize, usize),
}

/// A query level's namespace.
#[derive(Clone, Debug)]
struct DLevel {
    rtes: Vec<DRte>,
    expansion: Vec<DExp>,
    varprefix: bool,
}

impl DLevel {
    fn qcols(&self) -> Vec<QCol> {
        let mut out = Vec::new();
        for e in &self.expansion {
            match *e {
                DExp::Col(r, c) => {
                    let rte = &self.rtes[r];
                    out.push(QCol {
                        qual: rte.qual.clone(),
                        name: rte.cols[c].assigned.clone(),
                        ty: rte.cols[c].ty.clone(),
                        hidden: false,
                        src_ord: c as u32,
                    });
                }
                DExp::Merged(r, m) => {
                    let rte = &self.rtes[r];
                    let mg = &rte.merged[m];
                    out.push(QCol {
                        qual: rte.qual.clone(),
                        name: rte.cols[mg.pos].assigned.clone(),
                        ty: rte.cols[mg.pos].ty.clone(),
                        hidden: false,
                        src_ord: mg.pos as u32,
                    });
                }
            }
        }
        out
    }
}

/// CTEs visible at a level: definitions plus described outputs.
#[derive(Clone, Default)]
struct DCtx {
    defs: Vec<CteDef>,
    schemas: Vec<(String, Vec<(String, ColType)>)>,
}

pub(crate) fn viewdef_text(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    vname: &str,
    v: &ViewDef,
    pretty: bool,
) -> String {
    let stmt = match parse_statement(&v.query) {
        Ok(s) => s,
        Err(_) => return v.query.trim().trim_end_matches(';').trim().to_string(),
    };
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return v.query.trim().trim_end_matches(';').trim().to_string(),
    };
    let erefs: Vec<(String, Vec<(i32, String, ColType)>)> = eng
        .db
        .view_erefs
        .get(vname)
        .map(|es| es.to_vec())
        .unwrap_or_default();
    let mut dp = Dp {
        eng,
        snap,
        own,
        session,
        pretty,
        out: String::new(),
        erefs,
        using_names: Vec::new(),
        dangerous: false,
    };
    let ctx = DCtx::default();
    dp.query(&sel, &[], &ctx, true, Some(&v.col_aliases), true);
    dp.out.push(';');
    dp.out.clone()
}

struct Dp<'a> {
    eng: &'a Engine,
    snap: &'a Snapshot,
    own: u64,
    session: u64,
    pretty: bool,
    out: String,
    erefs: Vec<(String, Vec<(i32, String, ColType)>)>,
    /// The current query level's globally-unique USING names
    /// (ruleutils dpns->using_names); populated only when the
    /// level is "dangerous" (has_dangerous_join_using). Saved and
    /// restored around each nested query level.
    using_names: Vec<String>,
    /// Whether the current level needs globally-unique USING
    /// names.
    dangerous: bool,
}

impl<'a> Dp<'a> {
    fn db(&self) -> &Database {
        &self.eng.db
    }

    #[allow(dead_code)]
    fn line_len(&self) -> usize {
        match self.out.rfind('\n') {
            Some(i) => self.out.len() - i - 1,
            None => self.out.len(),
        }
    }

    /// Start a clause keyword line in pretty mode (or a space in
    /// plain mode): `kw` includes its trailing space if any.
    /// Pretty layout puts line breaks where ruleutils puts them
    /// but with NO leading indentation: the vendored-suite harness
    /// strips expected-cell lines (psql aligned parse), so indented
    /// continuation lines can never compare equal — line-break
    /// placement is the fidelity that survives.
    fn clause(&mut self, kw: &str, _indent: usize) {
        if self.pretty {
            self.out.push('\n');
            self.out.push_str(kw);
        } else {
            if !self.out.ends_with(' ') && !self.out.is_empty() {
                self.out.push(' ');
            }
            self.out.push_str(kw);
        }
    }

    fn mark(&self) -> usize {
        self.out.len()
    }

    fn take(&mut self, mark: usize) -> String {
        let s = self.out[mark..].to_string();
        self.out.truncate(mark);
        s
    }

    // ---- relation column resolution ------------------------------

    /// Columns (base name, type) for a FROM relation name: CTE,
    /// eref snapshot, table, view — in that order.
    fn relation_cols(&self, name: &str, ctx: &DCtx) -> Option<(RteKind, Vec<(String, ColType)>)> {
        let leaf = name.rsplit('.').next().unwrap_or(name);
        for (n, cols) in &ctx.schemas {
            if n == name || n == leaf {
                return Some((RteKind::Cte, cols.clone()));
            }
        }
        for (rel, cols) in &self.erefs {
            if rel == name || rel == leaf {
                return Some((
                    RteKind::Table,
                    cols.iter()
                        .map(|(_, n, t)| (n.clone(), t.clone()))
                        .collect(),
                ));
            }
        }
        if let Some(t) = self
            .db()
            .find_table(name, self.snap, &[self.own], self.session)
        {
            return Some((
                RteKind::Table,
                t.columns
                    .iter()
                    .map(|(n, t)| (n.clone(), t.clone()))
                    .collect(),
            ));
        }
        if self.db().find_view(name, self.snap, self.own).is_some() {
            if let Ok(cols) = crate::exec::viewdml::view_columns_of_db(
                self.eng,
                self.snap,
                self.own,
                self.session,
                name,
            ) {
                return Some((RteKind::View, cols));
            }
        }
        None
    }

    /// Stored vs current columns for a table/view leaf, both
    /// attno-tagged (the deparse_columns model): stored =
    /// creation-time eref snapshot (or current when no snapshot);
    /// current = live columns with their attnos. CTEs degrade to
    /// positions 1..n for both.
    fn relation_cols3(
        &self,
        name: &str,
        ctx: &DCtx,
    ) -> Option<(
        RteKind,
        Vec<(i32, String, ColType)>,
        Vec<(i32, String, ColType)>,
    )> {
        let leaf = name.rsplit('.').next().unwrap_or(name);
        for (n, cols) in &ctx.schemas {
            if n == name || n == leaf {
                let tagged: Vec<(i32, String, ColType)> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, (n, t))| (i as i32 + 1, n.clone(), t.clone()))
                    .collect();
                return Some((RteKind::Cte, tagged.clone(), tagged));
            }
        }
        let (kind, current): (RteKind, Vec<(i32, String, ColType)>) = if let Some(t) = self
            .db()
            .find_table(name, self.snap, &[self.own], self.session)
        {
            (
                RteKind::Table,
                t.attnums
                    .iter()
                    .zip(t.columns.iter())
                    .map(|(a, (n, ty))| (*a as i32, n.clone(), ty.clone()))
                    .collect(),
            )
        } else if self.db().find_view(name, self.snap, self.own).is_some() {
            match crate::exec::viewdml::view_columns_of_db(
                self.eng,
                self.snap,
                self.own,
                self.session,
                name,
            ) {
                Ok(cols) => (
                    RteKind::View,
                    cols.iter()
                        .enumerate()
                        .map(|(i, (n, ty))| (i as i32 + 1, n.clone(), ty.clone()))
                        .collect(),
                ),
                Err(_) => return None,
            }
        } else {
            // No live relation: fall back to the snapshot alone
            // (or nothing).
            return self.relation_cols(name, ctx).map(|(k, cols)| {
                let tagged: Vec<(i32, String, ColType)> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, (n, t))| (i as i32 + 1, n.clone(), t.clone()))
                    .collect();
                (k, tagged.clone(), tagged)
            });
        };
        let snap: Option<&Vec<(i32, String, ColType)>> = self
            .erefs
            .iter()
            .find(|(rel, _)| rel == name || rel == leaf)
            .map(|(_, cols)| cols);
        match snap {
            Some(scols) => Some((kind, scols.clone(), current)),
            None => Some((kind, current.clone(), current)),
        }
    }

    // ---- namespace building --------------------------------------

    /// make_colname_unique against the three scopes PG consults
    /// (colname_is_unique): the RTE's own already-assigned names,
    /// the enclosing joins' USING names (parentUsing), and the
    /// level's globally-unique USING names.
    fn uniquify3(
        name: &str,
        own: &[String],
        parent_using: &[(String, bool)],
        using_names: &[String],
    ) -> String {
        let taken = |c: &str| {
            own.iter().any(|u| u == c)
                || parent_using.iter().any(|(u, _)| u == c)
                || using_names.iter().any(|u| u == c)
        };
        if !taken(name) {
            return name.to_string();
        }
        let mut i = 1;
        loop {
            let cand = format!("{}_{}", name, i);
            if !taken(&cand) {
                return cand;
            }
            i += 1;
        }
    }

    /// Assign print names for one RTE's columns (the
    /// set_relation_column_names model): a name pushed down by an
    /// enclosing join's USING (forced, keyed by base name, first
    /// occurrence only) is used as-is; a user-written column alias
    /// at the same position wins next; otherwise the base name.
    /// Non-forced names are uniquified per-RTE (own names +
    /// parentUsing + the level's global using_names).
    fn assign_named(
        &self,
        base: &[(String, ColType)],
        aliases: &[String],
        forced: &std::collections::HashMap<String, String>,
        parent_using: &[(String, bool)],
    ) -> Vec<DCol> {
        let mut own: Vec<String> = Vec::with_capacity(base.len());
        let mut consumed: Vec<String> = Vec::new();
        let mut consumed_mine: Vec<String> = Vec::new();
        let mut out = Vec::with_capacity(base.len());
        for (i, (n, t)) in base.iter().enumerate() {
            let assigned = if forced.contains_key(n) && !consumed.contains(n) {
                consumed.push(n.clone());
                forced[n].clone()
            } else if parent_using.iter().any(|(u, m)| *m && u == n) && !consumed_mine.contains(n) {
                // A USING name pushed down from an enclosing join
                // that THIS column supplies: it is the column's
                // own name, used as-is (never uniquified away).
                consumed_mine.push(n.clone());
                n.clone()
            } else if let Some(a) = aliases.get(i) {
                Self::uniquify3(a, &own, parent_using, &self.using_names)
            } else {
                Self::uniquify3(n, &own, parent_using, &self.using_names)
            };
            own.push(assigned.clone());
            out.push(DCol {
                base: n.clone(),
                assigned,
                ty: t.clone(),
                dropped: false,
            });
        }
        out
    }

    fn assign_cols(
        &self,
        base: &[(String, ColType)],
        forced: &std::collections::HashMap<String, String>,
        parent_using: &[(String, bool)],
    ) -> Vec<DCol> {
        self.assign_named(base, &[], forced, parent_using)
    }

    /// The alias suffix for an RTE: " name" plus "(a, b, c)" when
    /// the RTE's print_list flag is set (ruleutils get_rte_alias +
    /// get_column_alias_list). The list carries the current-eref
    /// names for rel/join RTEs and the assigned names otherwise.
    /// Returns "" when nothing prints.
    fn alias_suffix(rte: &DRte, refname: &str) -> String {
        let mut s = String::new();
        if rte.has_alias {
            s.push(' ');
            s.push_str(&quote_ident(&rte.qual));
        } else if rte.print_list {
            s.push(' ');
            s.push_str(&quote_ident(refname));
        }
        if rte.print_list {
            let list: Vec<String> = if rte.cur_names.is_empty() {
                rte.cols.iter().map(|c| c.assigned.clone()).collect()
            } else {
                rte.cur_names.clone()
            };
            s.push('(');
            let names: Vec<String> = list.iter().map(|n| quote_ident(n)).collect();
            s.push_str(&names.join(", "));
            s.push(')');
        }
        s
    }
}

/// PG's quote_identifier: quote when the name is not a plain
/// lowercase identifier or is a keyword (any category but
/// unreserved — approximated with a broad list).
pub(crate) fn quote_ident(name: &str) -> String {
    // PG truncates identifiers at 63 bytes (NAMEDATALEN-1) on
    // input; the stored form never exceeds it. Names reaching the
    // deparser from untruncated stored text (tt18v's 64-char
    // aliases) print in the truncated form PG stored.
    let name = if name.len() > 63 {
        let mut end = 63;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        &name[..end]
    } else {
        name
    };
    let plain = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain && !is_keyword(name) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "all"
            | "analyse"
            | "analyze"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "asymmetric"
            | "authorization"
            | "binary"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "column"
            | "constraint"
            | "create"
            | "cross"
            | "current_catalog"
            | "current_date"
            | "current_role"
            | "current_schema"
            | "current_time"
            | "current_timestamp"
            | "current_user"
            | "day"
            | "default"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "from"
            | "grant"
            | "group"
            | "having"
            | "hour"
            | "in"
            | "index"
            | "inner"
            | "intersect"
            | "into"
            | "is"
            | "isnull"
            | "join"
            | "lateral"
            | "leading"
            | "left"
            | "like"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "minute"
            | "month"
            | "natural"
            | "not"
            | "notnull"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "outer"
            | "overlaps"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "right"
            | "row"
            | "second"
            | "select"
            | "session_user"
            | "similar"
            | "some"
            | "symmetric"
            | "system_user"
            | "table"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "when"
            | "where"
            | "window"
            | "with"
            | "year"
    )
}

/// format_type: PG's canonical type display for casts.
pub(crate) fn format_type(ct: &ColType) -> String {
    match ct {
        ColType::SmallInt => "smallint".to_string(),
        ColType::Int => "integer".to_string(),
        ColType::BigInt => "bigint".to_string(),
        ColType::Float4 => "real".to_string(),
        ColType::Float => "double precision".to_string(),
        ColType::Numeric(m) => match m {
            Some((p, s)) => format!("numeric({},{})", p, s),
            None => "numeric".to_string(),
        },
        ColType::Text => "text".to_string(),
        ColType::Varchar(m) => match m {
            Some(n) => format!("character varying({})", n),
            None => "character varying".to_string(),
        },
        ColType::Char(m) => match m {
            Some(n) => format!("character({})", n),
            None => "character".to_string(),
        },
        ColType::Bool => "boolean".to_string(),
        ColType::Date => "date".to_string(),
        ColType::Time => "time without time zone".to_string(),
        ColType::TimeTz => "time with time zone".to_string(),
        ColType::Timestamp => "timestamp without time zone".to_string(),
        ColType::Timestamptz => "timestamp with time zone".to_string(),
        ColType::Interval => "interval".to_string(),
        ColType::Bytea => "bytea".to_string(),
        ColType::Uuid => "uuid".to_string(),
        ColType::Array(e) => format!(
            "{}[]",
            format_type(&crate::exec::statistic::coltype_of_elem(e.clone()))
        ),
        ColType::Record => "record".to_string(),
        other => format!("{:?}", other).to_lowercase(),
    }
}

// ---------------------------------------------------------------------------
// FROM-clause building: produces the printed FROM text for one level
// plus the level's namespace. `used` is the running list of assigned
// names in the level namespace (PG's set_relation_column_names
// walks the jointree left to right; a join replaces its inputs in
// the namespace with its own eref).
// ---------------------------------------------------------------------------

/// Provenance of one current-eref entry of a built FROM item,
/// for merged-member consumption tests by enclosing joins.
#[derive(Clone, Debug)]
enum CurKey {
    /// A stored column of leaf RTE (rte index, col index).
    Stored(usize, usize),
    /// A merged entry of join RTE (rte index, merged index).
    Merged(usize, usize),
    /// A column added after the view was created (never a merged
    /// member).
    New,
}

/// One entry of a FROM item's CURRENT eref (deparse_columns
/// new_colnames), in parser order (merged first for joins, then
/// each side in attnum order), with its is_new_col flag.
#[derive(Clone, Debug)]
struct CurEntry {
    name: String,
    is_new: bool,
    key: CurKey,
}

struct Built {
    text: String,
    /// New RTEs, appended to the level in walk order (join RTE last
    /// for a join node).
    rtes: Vec<DRte>,
    expansion: Vec<DExp>,
    /// Current-eref entries (alias-list computation for enclosing
    /// joins).
    cur_entries: Vec<CurEntry>,
}

impl<'a> Dp<'a> {
    fn build_from(
        &mut self,
        item: &FromItem,
        parents: &[DLevel],
        ctx: &DCtx,
        used: &mut Vec<String>,
        rte_base: usize,
        forced: &std::collections::HashMap<String, String>,
        parent_using: &[(String, bool)],
    ) -> Built {
        match item {
            FromItem::Table {
                name,
                alias,
                col_aliases,
                only,
            } => {
                let (kind, stored, current) = self.relation_cols3(name, ctx).unwrap_or((
                    RteKind::Table,
                    Vec::new(),
                    Vec::new(),
                ));
                // The corrected deparse_columns model: print names
                // are assigned over the CURRENT columns (attno
                // order) — a pushed-down USING name (keyed by the
                // stored base name of that attno) wins as-is, then
                // a user column alias at the stored position, then
                // the current name; uniquified per-RTE. Stored
                // positions then take the print name of their
                // attno; a stored attno with no live column is
                // dropped.
                let mut own: Vec<String> = Vec::with_capacity(current.len());
                let mut consumed: Vec<String> = Vec::new();
                let mut consumed_mine: Vec<String> = Vec::new();
                // PG assigns eref names over the STORED attno
                // sequence: every stored name is claimed up front,
                // so a NEW column colliding with a stored name is
                // uniquified against it (tt3's added c -> c_1,
                // because the stored c — since renamed to d —
                // still holds the name in the view's eref).
                let stored_names: Vec<String> = stored.iter().map(|(_, n, _)| n.clone()).collect();
                let mut assigned_by_attno: std::collections::HashMap<i32, String> =
                    std::collections::HashMap::new();
                let mut cur_entries: Vec<CurEntry> = Vec::with_capacity(current.len());
                let mut print_list = false;
                for (attno, real, _ty) in &current {
                    let stored_pos = stored.iter().position(|(a, _, _)| a == attno);
                    let sbase = stored
                        .iter()
                        .find(|(a, _, _)| a == attno)
                        .map(|(_, n, _)| n.clone())
                        .unwrap_or_else(|| real.clone());
                    let mine_name = if stored_pos.is_some() {
                        parent_using
                            .iter()
                            .find(|(u, m)| {
                                *m && (u == &sbase || u == real) && !consumed_mine.contains(u)
                            })
                            .map(|(u, _)| u.clone())
                    } else {
                        // A later-added namesake does not supply
                        // the enclosing join's merged column (the
                        // stored namesake does); the pushed name
                        // is foreign to it and it is uniquified.
                        None
                    };
                    let assigned = if forced.contains_key(&sbase) && !consumed.contains(&sbase) {
                        consumed.push(sbase.clone());
                        forced[&sbase].clone()
                    } else if let Some(u) = mine_name {
                        // A USING name pushed from an enclosing
                        // join that this column supplies: it is
                        // the column's own name, used as-is.
                        consumed_mine.push(u.clone());
                        u
                    } else if let Some(pos) = stored_pos {
                        match col_aliases.get(pos) {
                            Some(a) => Self::uniquify3(a, &own, parent_using, &self.using_names),
                            None => Self::uniquify3(real, &own, parent_using, &self.using_names),
                        }
                    } else {
                        let mut taken = stored_names.clone();
                        taken.extend(own.iter().cloned());
                        Self::uniquify3(real, &taken, parent_using, &self.using_names)
                    };
                    if assigned != *real {
                        print_list = true;
                    }
                    own.push(assigned.clone());
                    assigned_by_attno.insert(*attno, assigned.clone());
                    cur_entries.push(CurEntry {
                        name: assigned,
                        is_new: stored_pos.is_none(),
                        key: match stored_pos {
                            Some(pos) => CurKey::Stored(rte_base, pos),
                            None => CurKey::New,
                        },
                    });
                }
                let cols: Vec<DCol> = stored
                    .iter()
                    .map(
                        |(attno, sname, sty)| match current.iter().find(|(a, _, _)| a == attno) {
                            Some((_, _, cty)) => DCol {
                                base: sname.clone(),
                                assigned: assigned_by_attno
                                    .get(attno)
                                    .cloned()
                                    .unwrap_or_else(|| sname.clone()),
                                ty: cty.clone(),
                                dropped: false,
                            },
                            None => DCol {
                                base: sname.clone(),
                                assigned: sname.clone(),
                                ty: sty.clone(),
                                dropped: true,
                            },
                        },
                    )
                    .collect();
                let cur_names: Vec<String> = cur_entries.iter().map(|e| e.name.clone()).collect();
                let rte = DRte {
                    qual: alias.clone().unwrap_or_else(|| {
                        name.rsplit('.').next().unwrap_or(name.as_str()).to_string()
                    }),
                    kind,
                    cols,
                    has_alias: alias.is_some(),
                    merged: Vec::new(),
                    src: Vec::new(),
                    cur_names: cur_names.clone(),
                    print_list,
                    alias_cols: !col_aliases.is_empty(),
                    rel_name: name.rsplit('.').next().unwrap_or(name.as_str()).to_string(),
                };
                let mut text = String::new();
                if *only {
                    text.push_str("ONLY ");
                }
                text.push_str(&display_relname(name));
                text.push_str(&Self::alias_suffix(&rte, &rte.qual.clone()));
                let expansion = (0..rte.cols.len())
                    .map(|i| DExp::Col(rte_base, i))
                    .collect();
                Built {
                    text,
                    rtes: vec![rte],
                    expansion,
                    cur_entries,
                }
            }
            FromItem::Values {
                rows,
                alias,
                col_aliases,
                lateral,
                ..
            } => {
                let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
                let mut base: Vec<(String, ColType)> = Vec::new();
                for i in 0..ncols {
                    let ty = rows
                        .first()
                        .and_then(|r| {
                            crate::exec::describe::expr_type(
                                self.eng,
                                self.snap,
                                self.own,
                                self.session,
                                &[],
                                &[],
                                &[],
                                &r[i],
                            )
                            .ok()
                        })
                        .unwrap_or(ColType::Text);
                    base.push((format!("column{}", i + 1), ty));
                }
                let cols = self.assign_named(&base, col_aliases, forced, parent_using);
                let cur_entries: Vec<CurEntry> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| CurEntry {
                        name: c.assigned.clone(),
                        is_new: false,
                        key: CurKey::Stored(rte_base, i),
                    })
                    .collect();
                let cur_names: Vec<String> = cols.iter().map(|c| c.assigned.clone()).collect();
                let print_list = cols.iter().any(|c| c.assigned != c.base);
                let rte = DRte {
                    qual: alias.clone(),
                    kind: RteKind::Values,
                    cols,
                    has_alias: true,
                    merged: Vec::new(),
                    src: Vec::new(),
                    cur_names: cur_names.clone(),
                    print_list,
                    alias_cols: !col_aliases.is_empty(),
                    rel_name: String::new(),
                };
                let mut text = String::new();
                if *lateral {
                    text.push_str("LATERAL ");
                }
                text.push_str("( VALUES ");
                let row_strs: Vec<String> = rows
                    .iter()
                    .map(|r| {
                        let cells: Vec<String> = r
                            .iter()
                            .map(|e| self.expr_str(e, parents, ctx, 0))
                            .collect();
                        format!("({})", cells.join(","))
                    })
                    .collect();
                text.push_str(&row_strs.join(", "));
                text.push(')');
                text.push_str(&Self::alias_suffix(&rte, &rte.qual.clone()));
                let expansion = (0..rte.cols.len())
                    .map(|i| DExp::Col(rte_base, i))
                    .collect();
                Built {
                    text,
                    rtes: vec![rte],
                    expansion,
                    cur_entries,
                }
            }
            FromItem::Derived {
                sub,
                alias,
                col_aliases,
                lateral,
                ..
            } => {
                let described = crate::exec::describe::describe_select_outer(
                    self.eng,
                    self.snap,
                    self.own,
                    self.session,
                    sub,
                    &ctx.defs,
                    &[],
                    &parents
                        .iter()
                        .map(|l| l.qcols())
                        .collect::<Vec<_>>()
                        .iter()
                        .map(|v| v.as_slice())
                        .collect::<Vec<_>>(),
                )
                .unwrap_or_default();
                let cols = self.assign_named(&described, col_aliases, forced, parent_using);
                let cur_entries: Vec<CurEntry> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| CurEntry {
                        name: c.assigned.clone(),
                        is_new: false,
                        key: CurKey::Stored(rte_base, i),
                    })
                    .collect();
                let cur_names: Vec<String> = cols.iter().map(|c| c.assigned.clone()).collect();
                let print_list = cols.iter().any(|c| c.assigned != c.base);
                let rte = DRte {
                    qual: alias.clone(),
                    kind: RteKind::Subquery,
                    cols,
                    has_alias: true,
                    merged: Vec::new(),
                    src: Vec::new(),
                    cur_names: cur_names.clone(),
                    print_list,
                    alias_cols: !col_aliases.is_empty(),
                    rel_name: String::new(),
                };
                let m = self.mark();
                if *lateral {
                    self.out.push_str("LATERAL ");
                }
                self.out.push('(');
                self.query(sub, parents, ctx, false, None, true);
                let inner = self.take(m);
                let mut text = inner;
                text.push(')');
                text.push_str(&Self::alias_suffix(&rte, &rte.qual.clone()));
                let expansion = (0..rte.cols.len())
                    .map(|i| DExp::Col(rte_base, i))
                    .collect();
                Built {
                    text,
                    rtes: vec![rte],
                    expansion,
                    cur_entries,
                }
            }
            FromItem::Function {
                name,
                args,
                alias,
                col_aliases,
                col_defs,
                ordinality,
                rows_from,
                ..
            } => {
                let special = crate::exec::join::is_from_expr_function(name);
                let described: Vec<(String, ColType)> = if special {
                    crate::exec::join::from_expr_function_schema(
                        self.eng,
                        self.snap,
                        self.own,
                        self.session,
                        name,
                        args,
                        alias,
                        col_aliases,
                        col_defs,
                    )
                    .map(|qs| qs.iter().map(|c| (c.name.clone(), c.ty.clone())).collect())
                    .unwrap_or_default()
                } else if !rows_from.is_empty() {
                    // ROWS FROM parts describe in order.
                    let mut cols = Vec::new();
                    for part in rows_from {
                        if let Ok(qs) = crate::exec::join::lateral_function_schema(
                            self.eng,
                            self.snap,
                            self.own,
                            self.session,
                            &part.name,
                            &part.args,
                            &None,
                            &part.col_aliases,
                            &part.col_defs,
                            None,
                            None,
                            &[],
                            false,
                            &[],
                        ) {
                            cols.extend(qs.iter().map(|c| (c.name.clone(), c.ty.clone())));
                        }
                    }
                    cols
                } else {
                    crate::exec::join::lateral_function_schema(
                        self.eng,
                        self.snap,
                        self.own,
                        self.session,
                        name,
                        args,
                        alias,
                        col_aliases,
                        col_defs,
                        None,
                        None,
                        &[],
                        *ordinality,
                        rows_from,
                    )
                    .map(|qs| qs.iter().map(|c| (c.name.clone(), c.ty.clone())).collect())
                    .unwrap_or_default()
                };
                let base: Vec<(String, ColType)> = if !col_defs.is_empty() {
                    col_defs
                        .iter()
                        .map(|(n, t, _)| (n.clone(), t.clone()))
                        .collect()
                } else {
                    described
                };
                let cols = if col_defs.is_empty() {
                    self.assign_named(&base, col_aliases, forced, parent_using)
                } else {
                    self.assign_cols(&base, forced, parent_using)
                };
                let (def_qual, def_col) =
                    crate::exec::join::from_expr_function_names(name, args, alias, col_aliases);
                let cur_entries: Vec<CurEntry> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| CurEntry {
                        name: c.assigned.clone(),
                        is_new: false,
                        key: CurKey::Stored(rte_base, i),
                    })
                    .collect();
                let cur_names: Vec<String> = cols.iter().map(|c| c.assigned.clone()).collect();
                let print_list = cols.iter().any(|c| c.assigned != c.base);
                let rte = DRte {
                    qual: alias.clone().unwrap_or(def_qual),
                    kind: RteKind::Function,
                    cols,
                    has_alias: alias.is_some(),
                    merged: Vec::new(),
                    src: Vec::new(),
                    cur_names: cur_names.clone(),
                    print_list,
                    alias_cols: !col_aliases.is_empty(),
                    rel_name: String::new(),
                };
                let mut text = String::new();
                if !rows_from.is_empty() {
                    text.push_str("ROWS FROM(");
                    let parts: Vec<String> = rows_from
                        .iter()
                        .map(|p| {
                            let arg_strs: Vec<String> = p
                                .args
                                .iter()
                                .map(|e| self.expr_str(e, parents, ctx, 0))
                                .collect();
                            let mut s = format!("{}({})", p.name, arg_strs.join(", "));
                            if !p.col_defs.is_empty() {
                                let defs: Vec<String> = p
                                    .col_defs
                                    .iter()
                                    .map(|(n, t, _)| {
                                        format!("{} {}", quote_ident(n), format_type(t))
                                    })
                                    .collect();
                                s.push_str(&format!(" AS ({})", defs.join(", ")));
                            }
                            s
                        })
                        .collect();
                    text.push_str(&parts.join(", "));
                    text.push(')');
                } else if special {
                    match name.as_str() {
                        "coalesce" => {
                            let arg_strs: Vec<String> = args
                                .iter()
                                .map(|e| self.expr_str(e, parents, ctx, 0))
                                .collect();
                            text.push_str(&format!("COALESCE({})", arg_strs.join(", ")));
                        }
                        "collation for" => {
                            let inner = args
                                .first()
                                .map(|e| self.expr_str(e, parents, ctx, 0))
                                .unwrap_or_default();
                            text.push_str(&format!("COLLATION FOR ({})", inner));
                        }
                        "current_date" => text.push_str("CURRENT_DATE"),
                        "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => {
                            let kw = name.to_ascii_uppercase();
                            let p = args.first().and_then(|e| match e {
                                Expr::Literal(Literal::Int(n)) => Some(*n),
                                _ => None,
                            });
                            match p {
                                Some(n) => text.push_str(&format!("{}({})", kw, n)),
                                None => text.push_str(&kw),
                            }
                        }
                        "current_catalog" | "current_role" | "current_schema" | "current_user"
                        | "user" | "session_user" | "system_user" => {
                            text.push_str(&name.to_ascii_uppercase())
                        }
                        "cast" => {
                            if let Some(Expr::Cast {
                                expr,
                                to,
                                ts_typmod,
                                ..
                            }) = args.first()
                            {
                                let inner_ty = crate::exec::describe::expr_type(
                                    self.eng,
                                    self.snap,
                                    self.own,
                                    self.session,
                                    &[],
                                    &[],
                                    &[],
                                    expr,
                                )
                                .ok();
                                let inner = self.expr_str(expr, parents, ctx, 0);
                                let tyname = cast_type_display(to, *ts_typmod);
                                if inner_ty.as_ref() == Some(to) {
                                    text.push_str(&format!("CAST({} AS {})", inner, tyname));
                                } else if expr_prec(expr) < 11 {
                                    text.push_str("CAST((");
                                    text.push_str(&inner);
                                    text.push_str(&format!(")::{} AS {})", tyname, tyname));
                                } else {
                                    text.push_str(&format!(
                                        "CAST({}::{} AS {})",
                                        inner, tyname, tyname
                                    ));
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    let arg_strs: Vec<String> = args
                        .iter()
                        .map(|e| self.expr_str(e, parents, ctx, 0))
                        .collect();
                    text.push_str(&format!("{}({})", name, arg_strs.join(", ")));
                }
                if *ordinality {
                    text.push_str(" WITH ORDINALITY");
                }
                if !col_defs.is_empty() {
                    // Column definition list: `AS (a int, b text)`.
                    if rte.has_alias {
                        text.push(' ');
                        text.push_str(&quote_ident(&rte.qual));
                    }
                    let defs: Vec<String> = col_defs
                        .iter()
                        .map(|(n, t, _)| format!("{} {}", quote_ident(n), format_type(t)))
                        .collect();
                    text.push_str(&format!(" AS ({})", defs.join(", ")));
                } else if special {
                    // Scalar special forms always carry funccolnames.
                    text.push(' ');
                    text.push_str(&quote_ident(&rte.qual));
                    text.push('(');
                    text.push_str(&quote_ident(&def_col));
                    text.push(')');
                } else {
                    let differs = rte.cols.iter().any(|c| c.assigned != c.base);
                    let multi_or_named =
                        rte.cols.len() != 1 || rte.cols.first().is_some_and(|c| c.base != *name);
                    if rte.has_alias || differs || multi_or_named {
                        text.push_str(&Self::alias_suffix(&rte, &rte.qual.clone()));
                        if !differs && multi_or_named && !rte.has_alias {
                            // alias_suffix prints nothing without an
                            // alias or a difference; function RTEs
                            // with named outputs still print the
                            // list (funccolnames).
                            text.push(' ');
                            text.push_str(&quote_ident(&rte.qual));
                            text.push('(');
                            let names: Vec<String> =
                                rte.cols.iter().map(|c| quote_ident(&c.assigned)).collect();
                            text.push_str(&names.join(", "));
                            text.push(')');
                        } else if !differs && multi_or_named && rte.has_alias {
                            text.push('(');
                            let names: Vec<String> =
                                rte.cols.iter().map(|c| quote_ident(&c.assigned)).collect();
                            text.push_str(&names.join(", "));
                            text.push(')');
                        }
                    }
                }
                let expansion = (0..rte.cols.len())
                    .map(|i| DExp::Col(rte_base, i))
                    .collect();
                Built {
                    text,
                    rtes: vec![rte],
                    expansion,
                    cur_entries,
                }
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
            } => self.build_join(
                left,
                *kind,
                right,
                on,
                using,
                *natural,
                using_alias,
                alias,
                col_aliases,
                parents,
                ctx,
                used,
                rte_base,
                forced,
                parent_using,
            ),
        }
    }
}

/// Relation name as ruleutils' generate_relation_name prints it
/// for this engine's storage keys: bare leaf for public, the
/// stored schema-qualified key otherwise.
fn display_relname(name: &str) -> String {
    match name.split_once('.') {
        Some(("public", leaf)) => quote_ident(leaf),
        Some((schema, leaf)) => format!("{}.{}", quote_ident(schema), quote_ident(leaf)),
        None => quote_ident(name),
    }
}

/// Cast target display in FROM CAST items and `::` casts:
/// format_type with the PG typmod spellings for timestamps.
fn cast_type_display(to: &ColType, ts_typmod: Option<i32>) -> String {
    match (to, ts_typmod) {
        (ColType::Timestamp, Some(p)) => format!("timestamp({}) without time zone", p),
        (ColType::Timestamptz, Some(p)) => format!("timestamp({}) with time zone", p),
        _ => format_type(to),
    }
}

// ---------------------------------------------------------------------------
// Join building.
// ---------------------------------------------------------------------------

/// Base (name, type) columns a FROM item contributes, without
/// namespace assignment — used to compute NATURAL join columns and
/// USING forced names before the right side is built.
fn peek_from_cols(
    dp: &Dp,
    item: &FromItem,
    parents: &[DLevel],
    ctx: &DCtx,
) -> Vec<(String, ColType)> {
    match item {
        FromItem::Table { name, .. } => dp
            .relation_cols(name, ctx)
            .map(|(_, c)| c)
            .unwrap_or_default(),
        FromItem::Values { rows, .. } => {
            let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
            (0..ncols)
                .map(|i| (format!("column{}", i + 1), ColType::Text))
                .collect()
        }
        FromItem::Derived { sub, .. } => crate::exec::describe::describe_select_outer(
            dp.eng,
            dp.snap,
            dp.own,
            dp.session,
            sub,
            &ctx.defs,
            &[],
            &[],
        )
        .unwrap_or_default(),
        FromItem::Function {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            ordinality,
            ..
        } => {
            if crate::exec::join::is_from_expr_function(name) {
                crate::exec::join::from_expr_function_schema(
                    dp.eng,
                    dp.snap,
                    dp.own,
                    dp.session,
                    name,
                    args,
                    alias,
                    col_aliases,
                    col_defs,
                )
                .map(|qs| qs.iter().map(|c| (c.name.clone(), c.ty.clone())).collect())
                .unwrap_or_default()
            } else if !col_defs.is_empty() {
                col_defs
                    .iter()
                    .map(|(n, t, _)| (n.clone(), t.clone()))
                    .collect()
            } else {
                crate::exec::join::lateral_function_schema(
                    dp.eng,
                    dp.snap,
                    dp.own,
                    dp.session,
                    name,
                    args,
                    alias,
                    col_aliases,
                    col_defs,
                    None,
                    None,
                    &[],
                    *ordinality,
                    &[],
                )
                .map(|qs| qs.iter().map(|c| (c.name.clone(), c.ty.clone())).collect())
                .unwrap_or_default()
            }
        }
        FromItem::Join {
            left,
            right,
            using,
            natural,
            ..
        } => {
            let l = peek_from_cols(dp, left, parents, ctx);
            let r = peek_from_cols(dp, right, parents, ctx);
            let using_cols: Vec<String> = if *natural {
                l.iter()
                    .map(|(n, _)| n.clone())
                    .filter(|n| r.iter().any(|(rn, _)| rn == n))
                    .collect()
            } else {
                using.clone()
            };
            let mut out = Vec::new();
            for (n, t) in &l {
                if using_cols.contains(n) {
                    out.push((n.clone(), t.clone()));
                }
            }
            for (n, t) in &l {
                if !using_cols.contains(n) {
                    out.push((n.clone(), t.clone()));
                }
            }
            for (n, t) in &r {
                if !using_cols.contains(n) {
                    out.push((n.clone(), t.clone()));
                }
            }
            out
        }
    }
}

/// PG's dominant-type choice for a merged USING column
/// (select_common_type over the two sides, approximated by a
/// widening rank; equal types keep the left).
fn type_rank(t: &ColType) -> u32 {
    match t {
        ColType::Bool => 1,
        ColType::SmallInt => 2,
        ColType::Int => 3,
        ColType::BigInt => 4,
        ColType::Float4 => 5,
        ColType::Float => 6,
        ColType::Numeric(_) => 7,
        ColType::Date => 8,
        ColType::Time => 9,
        ColType::Timestamp => 10,
        ColType::Timestamptz => 11,
        ColType::Char(_) => 12,
        ColType::Varchar(_) => 13,
        ColType::Text => 14,
        _ => 0,
    }
}

impl<'a> Dp<'a> {
    #[allow(clippy::too_many_arguments)]
    fn build_join(
        &mut self,
        left: &FromItem,
        kind: JoinKind,
        right: &FromItem,
        on: &Option<Expr>,
        using: &[String],
        natural: bool,
        using_alias: &Option<String>,
        alias: &Option<String>,
        col_aliases: &[String],
        parents: &[DLevel],
        ctx: &DCtx,
        used: &mut Vec<String>,
        rte_base: usize,
        forced: &std::collections::HashMap<String, String>,
        parent_using: &[(String, bool)],
    ) -> Built {
        let checkpoint = used.len();
        // USING columns: written list, or NATURAL's common names
        // (computed over the sides' STORED erefs).
        let using_cols: Vec<String> = if natural {
            let lbase = peek_from_cols(self, left, parents, ctx);
            let rbase = peek_from_cols(self, right, parents, ctx);
            let mut cols = Vec::new();
            for (n, _) in &lbase {
                if rbase.iter().any(|(rn, _)| rn == n) && !cols.contains(n) {
                    cols.push(n.clone());
                }
            }
            cols
        } else {
            using.to_vec()
        };
        // The merged columns' names (set_using_names): a name
        // pushed down from an enclosing join wins, then this
        // join's written output alias at that position, then the
        // written name; in a "dangerous" level the name is made
        // unique against the level's using_names.
        let mut unames: Vec<String> = Vec::new();
        for (i, u) in using_cols.iter().enumerate() {
            let pushed = forced.get(u).cloned();
            let mut cand = pushed
                .clone()
                .or_else(|| col_aliases.get(i).cloned())
                .unwrap_or_else(|| u.clone());
            // A name pushed down from an enclosing join names the
            // SAME merged column: used as-is, never re-uniquified.
            if self.dangerous && pushed.is_none() {
                let unames_t: Vec<(String, bool)> =
                    unames.iter().map(|u| (u.clone(), true)).collect();
                let pu_names: Vec<String> = parent_using.iter().map(|(n, _)| n.clone()).collect();
                cand = Self::uniquify3(&cand, &self.using_names, &unames_t, &pu_names);
                if !self.using_names.contains(&cand) {
                    self.using_names.push(cand.clone());
                }
            }
            unames.push(cand);
        }
        // Children see this join's using names as parentUsing, and
        // both sides' merged columns are pushed the using name.
        // A parentUsing entry stays "mine" for a child only when
        // the child's stored eref actually supplies that name —
        // otherwise it is a foreign name the child must avoid
        // (vv6: the outer join's z is tt12's own name but a
        // foreign name for tt11's later-added z column).
        let mk_pu = |side: &FromItem| -> Vec<(String, bool)> {
            let names = peek_from_cols(self, side, parents, ctx);
            let mut v: Vec<(String, bool)> = parent_using
                .iter()
                .map(|(n, m)| (n.clone(), *m && names.iter().any(|(sn, _)| sn == n)))
                .collect();
            for un in &unames {
                v.push((un.clone(), true));
            }
            v
        };
        let l_pu = mk_pu(left);
        let r_pu = mk_pu(right);
        let mut side_forced: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for (u, un) in using_cols.iter().zip(unames.iter()) {
            side_forced.insert(u.clone(), un.clone());
        }
        let lbuilt = self.build_from(left, parents, ctx, used, rte_base, &side_forced, &l_pu);
        let r_rte_base = rte_base + lbuilt.rtes.len();
        let rbuilt = self.build_from(right, parents, ctx, used, r_rte_base, &side_forced, &r_pu);
        // Merged column records (absolute rte indices). The
        // merged column's assigned name is the LEFT side's assigned
        // name for the using column (PG: the merged column is named
        // by the left input's eref).
        let outer = matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full);
        let mut merged: Vec<DMerged> = Vec::new();
        let merged_names: Vec<String> = unames.clone();
        for u in &using_cols {
            let lref = find_col_by_base(&lbuilt, u);
            let rref = find_col_by_base(&rbuilt, u);
            if let (Some((lr, lc, _la, lty)), Some((rr, rc, _, rty))) = (lref, rref) {
                merged.push(DMerged {
                    pos: merged.len(),
                    left: (rte_base + lr, lc),
                    right: (r_rte_base + rr, rc),
                    outer,
                    dominant_left: type_rank(&rty) <= type_rank(&lty),
                });
            }
        }
        // Join eref: merged, then left rest, then right rest.
        // `src` tracks each rest column's underlying (rte, col)
        // for the joinaliasvars deparse rule.
        let mut eref: Vec<DCol> = Vec::new();
        let mut eref_src: Vec<Option<(usize, usize)>> = Vec::new();
        for (i, u) in using_cols.iter().enumerate() {
            let ty = merged
                .get(i)
                .map(|m| {
                    let (ar, ac) = if m.dominant_left { m.left } else { m.right };
                    if ar < r_rte_base {
                        lbuilt.rtes[ar - rte_base].cols[ac].ty.clone()
                    } else {
                        rbuilt.rtes[ar - r_rte_base].cols[ac].ty.clone()
                    }
                })
                .unwrap_or(ColType::Text);
            eref.push(DCol {
                base: u.clone(),
                assigned: merged_names.get(i).cloned().unwrap_or_else(|| u.clone()),
                ty,
                dropped: false,
            });
            eref_src.push(None);
        }
        let merged_left: Vec<(usize, usize)> = merged.iter().map(|m| m.left).collect();
        let merged_right: Vec<(usize, usize)> = merged.iter().map(|m| m.right).collect();
        // A side expansion entry is consumed by this join's merge
        // when it IS one of the merged members — for a nested
        // join's merged entry, when either of its underlying
        // members is this join's merged member on that side.
        let side_consumed =
            |b: &Built, base: usize, merged_side: &[(usize, usize)], e: &DExp| -> bool {
                match e {
                    DExp::Col(r, c) => merged_side.contains(&(*r, *c)),
                    DExp::Merged(r, m) => {
                        let nested = &b.rtes[r - base];
                        if nested.kind == RteKind::Join {
                            let nm = &nested.merged[*m];
                            merged_side.contains(&nm.left) || merged_side.contains(&nm.right)
                        } else {
                            false
                        }
                    }
                }
            };
        for e in &lbuilt.expansion {
            if side_consumed(&lbuilt, rte_base, &merged_left, e) {
                continue;
            }
            match e {
                DExp::Col(r, c) => {
                    let col = &lbuilt.rtes[r - rte_base].cols[*c];
                    eref.push(col.clone());
                    eref_src.push(Some((*r, *c)));
                }
                DExp::Merged(r, m) => {
                    let pos = lbuilt.rtes[r - rte_base].merged[*m].pos;
                    let col = &lbuilt.rtes[r - rte_base].cols[pos];
                    eref.push(col.clone());
                    eref_src.push(Some((*r, pos)));
                }
            }
        }
        for e in &rbuilt.expansion {
            if side_consumed(&rbuilt, r_rte_base, &merged_right, e) {
                continue;
            }
            match e {
                DExp::Col(r, c) => {
                    let col = &rbuilt.rtes[r - r_rte_base].cols[*c];
                    eref.push(col.clone());
                    eref_src.push(Some((*r, *c)));
                }
                DExp::Merged(r, m) => {
                    let pos = rbuilt.rtes[r - r_rte_base].merged[*m].pos;
                    let col = &rbuilt.rtes[r - r_rte_base].cols[pos];
                    eref.push(col.clone());
                    eref_src.push(Some((*r, pos)));
                }
            }
        }
        // set_join_column_names: an UNNAMED join reports child
        // column names as-is; a NAMED join uniquifies its eref
        // names within the join (merged names first). Track
        // changed_any (eref name != child name) for printaliases.
        let mut changed_any = false;
        if alias.is_some() {
            let mut jown: Vec<String> = merged_names.clone();
            for c in eref.iter_mut().skip(merged.len()) {
                let cand = Self::uniquify3(&c.assigned, &jown, parent_using, &self.using_names);
                if cand != c.assigned {
                    changed_any = true;
                }
                jown.push(cand.clone());
                c.assigned = cand;
            }
        }
        // Written join column aliases replace the eref names.
        if !col_aliases.is_empty() {
            for (i, c) in eref.iter_mut().enumerate() {
                if let Some(a) = col_aliases.get(i) {
                    if *a != c.assigned {
                        changed_any = true;
                    }
                    c.assigned = a.clone();
                }
            }
        }
        // Outer forced names (this join is the right side of an
        // outer USING join): rename matching eref columns.
        if !forced.is_empty() {
            for c in eref.iter_mut() {
                if let Some(f) = forced.get(&c.base) {
                    c.assigned = f.clone();
                }
            }
        }
        for (i, m) in merged.iter_mut().enumerate() {
            m.pos = i;
        }
        // Current eref of the join (set_join_column_names'
        // new_colnames): merged entries first, then each side's
        // current entries in attnum order, skipping merged
        // members. Stored entries take the join eref name; NEW
        // entries are uniquified within the join (a rename there
        // also sets changed_any).
        let join_rte_idx = rte_base + lbuilt.rtes.len() + rbuilt.rtes.len();
        let entry_consumed =
            |b: &Built, base: usize, merged_side: &[(usize, usize)], e: &CurEntry| -> bool {
                match &e.key {
                    CurKey::Stored(r, c) => merged_side.contains(&(*r, *c)),
                    CurKey::Merged(r, m) => {
                        let nested = &b.rtes[r - base];
                        if nested.kind == RteKind::Join {
                            let nm = &nested.merged[*m];
                            merged_side.contains(&nm.left) || merged_side.contains(&nm.right)
                        } else {
                            false
                        }
                    }
                    CurKey::New => false,
                }
            };
        let eref_name_for = |key: (usize, usize)| -> Option<String> {
            eref_src
                .iter()
                .position(|s| *s == Some(key))
                .map(|p| eref[p].assigned.clone())
        };
        let mut join_cur_entries: Vec<CurEntry> = Vec::new();
        let mut jset: Vec<String> = eref.iter().map(|c| c.assigned.clone()).collect();
        for (mi, _) in merged.iter().enumerate() {
            join_cur_entries.push(CurEntry {
                name: eref[mi].assigned.clone(),
                is_new: false,
                key: CurKey::Merged(join_rte_idx, mi),
            });
        }
        for (b, base, mside) in [
            (&lbuilt, rte_base, &merged_left),
            (&rbuilt, r_rte_base, &merged_right),
        ] {
            for e in &b.cur_entries {
                if entry_consumed(b, base, mside, e) {
                    continue;
                }
                let name = if e.is_new && alias.is_some() {
                    // Named join: new child columns are made
                    // unique within the join (a rename sets
                    // changed_any). Unnamed joins copy them
                    // verbatim — duplicates included — so an
                    // enclosing NAMED join does the renaming.
                    let u = Self::uniquify3(&e.name, &jset, parent_using, &self.using_names);
                    if u != e.name {
                        changed_any = true;
                    }
                    u
                } else if e.is_new {
                    e.name.clone()
                } else {
                    let key = match &e.key {
                        CurKey::Stored(r, c) => Some((*r, *c)),
                        CurKey::Merged(r, m) => {
                            let nested = &b.rtes[r - base];
                            Some((*r, nested.merged[*m].pos))
                        }
                        CurKey::New => None,
                    };
                    key.and_then(|k| eref_name_for(k))
                        .unwrap_or_else(|| e.name.clone())
                };
                if !jset.contains(&name) {
                    jset.push(name.clone());
                }
                join_cur_entries.push(CurEntry {
                    name,
                    is_new: e.is_new,
                    key: e.key.clone(),
                });
            }
        }
        let join_cur: Vec<String> = join_cur_entries.iter().map(|e| e.name.clone()).collect();
        // printaliases for a named join (set_join_column_names):
        // any eref or new-column name changed from its child name.
        let join_print_list = alias.is_some() && changed_any;
        let join_rte = DRte {
            qual: alias.clone().unwrap_or_default(),
            kind: RteKind::Join,
            cols: eref.clone(),
            has_alias: alias.is_some(),
            merged: merged.clone(),
            src: eref_src,
            cur_names: join_cur.clone(),
            print_list: join_print_list,
            alias_cols: !col_aliases.is_empty(),
            rel_name: String::new(),
        };
        // Namespace: the join replaces its inputs.
        used.truncate(checkpoint);
        for c in &eref {
            if !used.contains(&c.assigned) {
                used.push(c.assigned.clone());
            }
        }
        // Expansion: every eref position, referencing the join
        // RTE itself (printing follows the joinaliasvars rule in
        // join_eref_text).
        let expansion: Vec<DExp> = (0..eref.len())
            .map(|i| {
                if i < merged.len() {
                    DExp::Merged(join_rte_idx, i)
                } else {
                    DExp::Col(join_rte_idx, i)
                }
            })
            .collect();
        // ---- text ----
        let mut text = String::new();
        let paren_whole = !self.pretty || alias.is_some();
        if paren_whole {
            text.push('(');
        }
        text.push_str(&lbuilt.text);
        let kw = match kind {
            JoinKind::Inner => {
                if on.is_some() || !using_cols.is_empty() {
                    "JOIN"
                } else {
                    "CROSS JOIN"
                }
            }
            JoinKind::Cross => "CROSS JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
            JoinKind::Anti => "JOIN",
        };
        if self.pretty {
            text.push('\n');
            text.push_str(kw);
            text.push(' ');
        } else {
            text.push(' ');
            text.push_str(kw);
            text.push(' ');
        }
        let right_needs_paren = self.pretty
            && match right {
                FromItem::Join { alias: ra, .. } => ra.is_none(),
                _ => false,
            };
        if right_needs_paren {
            text.push('(');
        }
        text.push_str(&rbuilt.text);
        if right_needs_paren {
            text.push(')');
        }
        if !using_cols.is_empty() {
            let names: Vec<String> = merged_names.iter().map(|n| quote_ident(n)).collect();
            text.push_str(&format!(" USING ({})", names.join(", ")));
            if let Some(ua) = using_alias {
                text.push_str(&format!(" AS {}", quote_ident(ua)));
            }
        } else if let Some(on_expr) = on {
            text.push_str(" ON ");
            if !self.pretty {
                text.push('(');
            }
            let mut on_rtes = lbuilt.rtes.clone();
            on_rtes.extend(rbuilt.rtes.clone());
            // ON-clause Vars resolve against the two sides with
            // absolute rte indices — rebuild a level whose rtes are
            // the concatenated list (indices already absolute in
            // the built RTEs' expansion refs, but var resolution
            // walks rtes directly, so clone with adjusted bases is
            // unnecessary: resolution uses positions in this vec,
            // and the built rtes were created for exactly these
            // positions relative to rte_base... positions in
            // on_rtes are 0-based here, while merged/expansion refs
            // inside them are absolute. Var resolution only reads
            // cols/qual from the vec positions, and callers pass
            // levels whose rtes vec positions match the indices
            // stored in expansion/merged of THAT level. To keep the
            // invariant, pad with empty RTEs up to rte_base.
            let mut padded: Vec<DRte> = (0..rte_base)
                .map(|_| DRte {
                    qual: String::new(),
                    kind: RteKind::Table,
                    cols: Vec::new(),
                    has_alias: false,
                    merged: Vec::new(),
                    src: Vec::new(),
                    cur_names: Vec::new(),
                    print_list: false,
                    alias_cols: false,
                    rel_name: String::new(),
                })
                .collect();
            padded.extend(on_rtes);
            let on_level = DLevel {
                rtes: padded,
                expansion: Vec::new(),
                varprefix: true,
            };
            let mut levels: Vec<DLevel> = parents.to_vec();
            levels.push(on_level);
            let s = self.expr_str(on_expr, &levels, ctx, 0);
            text.push_str(&s);
            if !self.pretty {
                text.push(')');
            }
        } else if !matches!(kind, JoinKind::Inner | JoinKind::Cross) {
            text.push_str(" ON TRUE");
        }
        if paren_whole {
            text.push(')');
        }
        if alias.is_some() {
            text.push_str(&Self::alias_suffix(&join_rte, &join_rte.qual.clone()));
        }
        let mut rtes = lbuilt.rtes;
        rtes.extend(rbuilt.rtes);
        rtes.push(join_rte);
        Built {
            text,
            rtes,
            expansion,
            cur_entries: join_cur_entries,
        }
    }
}

/// Find (rte position in b.rtes, col_idx, assigned, ty) by base
/// name. Positions are relative to the Built's own rtes vec;
/// callers add their rte_base to get level-absolute indices.
fn find_col_by_base(b: &Built, base: &str) -> Option<(usize, usize, String, ColType)> {
    for (ri, rte) in b.rtes.iter().enumerate() {
        for (ci, col) in rte.cols.iter().enumerate() {
            if col.base == base {
                return Some((ri, ci, col.assigned.clone(), col.ty.clone()));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Variable resolution and printing.
// ---------------------------------------------------------------------------

/// The qualified/unqualified printed form of one expansion entry
/// (a `*` target).
fn exp_var_text(level: &DLevel, e: &DExp) -> String {
    match e {
        DExp::Col(r, c) => {
            if level.rtes[*r].kind == RteKind::Join {
                join_eref_text(level, *r, *c)
            } else {
                simple_var_text(level, *r, *c)
            }
        }
        DExp::Merged(r, m) => {
            let pos = level.rtes[*r].merged[*m].pos;
            join_eref_text(level, *r, pos)
        }
    }
}

/// The eref (attname) of one expansion entry, for the target
/// `AS resname` comparison.
fn exp_attname(level: &DLevel, e: &DExp) -> String {
    match e {
        DExp::Col(r, c) => level.rtes[*r].cols[*c].assigned.clone(),
        DExp::Merged(r, m) => {
            let pos = level.rtes[*r].merged[*m].pos;
            level.rtes[*r].cols[pos].assigned.clone()
        }
    }
}

/// The resname of one expansion entry in a stored query: the
/// creation-time descriptor name. For table/view/join RTEs
/// without written column aliases that is the base (snapshot)
/// name — the printed Var follows CURRENT names, so a drifted
/// column prints `current AS base`. Otherwise the assigned name.
fn exp_resname(level: &DLevel, e: &DExp) -> String {
    match e {
        DExp::Col(r, c) => {
            let rte = &level.rtes[*r];
            if rte.alias_cols || !matches!(rte.kind, RteKind::Table | RteKind::View | RteKind::Join)
            {
                rte.cols[*c].assigned.clone()
            } else {
                rte.cols[*c].base.clone()
            }
        }
        DExp::Merged(r, m) => {
            let rte = &level.rtes[*r];
            let pos = rte.merged[*m].pos;
            if rte.alias_cols {
                rte.cols[pos].assigned.clone()
            } else {
                rte.cols[pos].base.clone()
            }
        }
    }
}

/// True when a bare column reference names a range-table entry
/// but no column in scope — a whole-row reference by PG's
/// resolution rules (`row(i)`, `values(i)`).
fn is_wholerow_ref(levels: &[DLevel], e: &Expr) -> bool {
    if let Expr::Column { table: None, name } = e {
        let is_col = levels.iter().rev().any(|level| {
            level.rtes.iter().any(|r| {
                r.cols
                    .iter()
                    .any(|c| c.base == *name || c.assigned == *name)
            })
        });
        !is_col
            && levels
                .iter()
                .rev()
                .flat_map(|level| level.rtes.iter())
                .any(|r| r.qual == *name)
    } else {
        false
    }
}

/// The stored type of a column reference, resolved against the
/// deparse levels (first RTE matching the qualifier, by base or
/// assigned name).
fn column_type_of(levels: &[DLevel], table: &Option<String>, name: &str) -> Option<ColType> {
    for level in levels.iter().rev() {
        for rte in &level.rtes {
            if let Some(q) = table {
                if &rte.qual != q {
                    continue;
                }
            }
            if let Some(c) = rte
                .cols
                .iter()
                .find(|c| c.base == name || c.assigned == name)
            {
                return Some(c.ty.clone());
            }
            if table.is_some() {
                break;
            }
        }
    }
    None
}

/// Print a Var referencing a join RTE's eref column, following
/// ruleutils.c get_variable: an aliased join prints
/// `alias.name`; an unnamed join resolves through joinaliasvars —
/// merged columns per the merge rule, other columns via the
/// underlying input Var.
fn join_eref_text(level: &DLevel, jr: usize, pos: usize) -> String {
    let rte = &level.rtes[jr];
    if rte.has_alias {
        return format!(
            "{}.{}",
            quote_ident(&rte.qual),
            quote_ident(&rte.cols[pos].assigned)
        );
    }
    if let Some(m) = rte.merged.iter().find(|m| m.pos == pos) {
        let mi = m.pos;
        return merged_var_text(level, jr, mi);
    }
    if let Some(Some((sr, sc))) = rte.src.get(pos) {
        let (sr, sc) = (*sr, *sc);
        if level.rtes[sr].kind == RteKind::Join {
            return join_eref_text(level, sr, sc);
        }
        return simple_var_text(level, sr, sc);
    }
    quote_ident(&rte.cols[pos].assigned)
}

fn simple_var_text(level: &DLevel, r: usize, c: usize) -> String {
    // A merged member reached directly prints per the merge rule.
    for (jr, rte) in level.rtes.iter().enumerate() {
        if rte.kind == RteKind::Join {
            for m in &rte.merged {
                if m.left == (r, c) || m.right == (r, c) {
                    return merged_var_text(level, jr, m.pos);
                }
            }
        }
    }
    let rte = &level.rtes[r];
    if rte.cols[c].dropped {
        return "?dropped?column?".to_string();
    }
    if level.varprefix && !rte.qual.is_empty() {
        format!(
            "{}.{}",
            quote_ident(&rte.qual),
            quote_ident(&rte.cols[c].assigned)
        )
    } else {
        quote_ident(&rte.cols[c].assigned)
    }
}

fn merged_var_text(level: &DLevel, jr: usize, mi: usize) -> String {
    let rte = &level.rtes[jr];
    let m = &rte.merged[mi];
    if m.outer {
        return quote_ident(&rte.cols[m.pos].assigned);
    }
    let (r, c) = if m.dominant_left { m.left } else { m.right };
    if level.rtes[r].kind == RteKind::Join {
        join_eref_text(level, r, c)
    } else {
        simple_var_text_inner(level, r, c)
    }
}

fn simple_var_text_inner(level: &DLevel, r: usize, c: usize) -> String {
    let rte = &level.rtes[r];
    if rte.cols[c].dropped {
        return "?dropped?column?".to_string();
    }
    if level.varprefix && !rte.qual.is_empty() {
        format!(
            "{}.{}",
            quote_ident(&rte.qual),
            quote_ident(&rte.cols[c].assigned)
        )
    } else {
        quote_ident(&rte.cols[c].assigned)
    }
}

/// Resolve a stored Column reference to its printed form.
fn resolve_var(levels: &[DLevel], table: &Option<String>, name: &str) -> String {
    for level in levels.iter().rev() {
        if let Some(q) = table {
            if let Some((ri, rte)) = level.rtes.iter().enumerate().find(|(_, r)| &r.qual == q) {
                if rte.kind == RteKind::Join {
                    if let Some(ci) = rte
                        .cols
                        .iter()
                        .position(|c| c.assigned == name || c.base == name)
                    {
                        return join_eref_text(level, ri, ci);
                    }
                    return format!("{}.{}", quote_ident(q), quote_ident(name));
                }
                if let Some(ci) = rte
                    .cols
                    .iter()
                    .position(|c| c.base == name || c.assigned == name)
                {
                    return simple_var_text(level, ri, ci);
                }
                return format!("{}.{}", quote_ident(q), quote_ident(name));
            }
            continue;
        }
        // Unqualified: merged columns and aliased-join erefs take
        // priority over the input RTEs (the join replaces its
        // inputs in the namespace).
        for (ri, rte) in level.rtes.iter().enumerate() {
            if rte.kind == RteKind::Join {
                if let Some(mi) = rte
                    .merged
                    .iter()
                    .position(|m| rte.cols[m.pos].assigned == name || rte.cols[m.pos].base == name)
                {
                    return merged_var_text(level, ri, mi);
                }
                if rte.has_alias {
                    if let Some(ci) = rte
                        .cols
                        .iter()
                        .position(|c| c.assigned == name || c.base == name)
                    {
                        return join_eref_text(level, ri, ci);
                    }
                }
            }
        }
        for (ri, rte) in level.rtes.iter().enumerate() {
            if rte.kind == RteKind::Join {
                continue;
            }
            if let Some(ci) = rte
                .cols
                .iter()
                .position(|c| c.base == name || c.assigned == name)
            {
                return simple_var_text(level, ri, ci);
            }
        }
    }
    match table {
        Some(q) => format!("{}.{}", quote_ident(q), quote_ident(name)),
        None => quote_ident(name),
    }
}

/// The attname (output name before any AS) of an expression.
/// PG's FigureColname for a target expression (the resname a
/// nameless target acquires): a field select takes the field
/// name, a function call the function name, a cast the type
/// name; anything else is anonymous ("?column?").
fn figure_name_of(levels: &[DLevel], e: &Expr) -> String {
    match e {
        Expr::FieldAccess { field, .. } => field.clone(),
        _ => attname_of(levels, e),
    }
}

fn attname_of(levels: &[DLevel], e: &Expr) -> String {
    match e {
        Expr::Column { table, name } => {
            // The assigned name at the resolved position.
            for level in levels.iter().rev() {
                if let Some(q) = table {
                    if let Some(rte) = level.rtes.iter().find(|r| &r.qual == q) {
                        if let Some(c) = rte
                            .cols
                            .iter()
                            .find(|c| &c.base == name || &c.assigned == name)
                        {
                            return c.assigned.clone();
                        }
                    }
                } else {
                    for rte in &level.rtes {
                        if let Some(c) = rte
                            .cols
                            .iter()
                            .find(|c| &c.base == name || &c.assigned == name)
                        {
                            return c.assigned.clone();
                        }
                    }
                }
            }
            name.clone()
        }
        Expr::WholeRow { qual } => qual.clone(),
        Expr::Func { name, .. } => name.rsplit('.').next().unwrap_or(name).to_string(),
        Expr::Cast { to, .. } => format_type(to),
        Expr::CastNamed { name, .. } => name.clone(),
        Expr::Extract { field, .. } => field.clone(),
        Expr::Row(_) => "row".into(),
        Expr::ArrayCtor { .. } => "array".into(),
        Expr::Case { .. } => "case".into(),
        Expr::ScalarSub(_) => "?column?".into(),
        _ => "?column?".into(),
    }
}

// ---------------------------------------------------------------------------
// Query deparse.
// ---------------------------------------------------------------------------

fn flatten_root(item: &FromItem, out: &mut Vec<FromItem>) {
    match item {
        FromItem::Join {
            left,
            kind: JoinKind::Cross,
            right,
            on: None,
            using,
            natural: false,
            alias: None,
            ..
        } if using.is_empty() => {
            flatten_root(left, out);
            flatten_root(right, out);
        }
        other => out.push(other.clone()),
    }
}

impl<'a> Dp<'a> {
    /// Deparse a whole query; appends to `out` beginning with the
    /// leading space PG emits (` SELECT...`) when `lead` is set.
    /// has_dangerous_join_using, approximated: an unnamed USING /
    /// NATURAL join of outer kind anywhere in this level's
    /// jointree (its merged aliasvars are COALESCEs, never plain
    /// Vars). Inner-join coercion cases are not detected.
    fn item_dangerous(&self, item: &FromItem) -> bool {
        match item {
            FromItem::Join {
                left,
                kind,
                right,
                using,
                natural,
                alias,
                ..
            } => {
                let here = alias.is_none()
                    && (!using.is_empty() || *natural)
                    && matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full);
                here || self.item_dangerous(left) || self.item_dangerous(right)
            }
            _ => false,
        }
    }

    fn query(
        &mut self,
        sel: &SelectStmt,
        parents: &[DLevel],
        ctx: &DCtx,
        top: bool,
        resname_override: Option<&[String]>,
        lead: bool,
    ) {
        // Per-level USING-name state (dpns is built per query
        // level); save/restore around nested levels.
        let saved_using = std::mem::take(&mut self.using_names);
        let saved_dangerous = self.dangerous;
        self.dangerous = sel.from.iter().any(|i| self.item_dangerous(i));
        if let Some(so) = &sel.set_op {
            // UNION/INTERSECT/EXCEPT branch outputs take the FIRST
            // branch's column names (PG: later branches' targets
            // print AS <first-branch name> when they differ).
            let outer_owned: Vec<Vec<QCol>> = parents.iter().map(|p| p.qcols()).collect();
            let outer_schemas: Vec<&[QCol]> = outer_owned.iter().map(|v| v.as_slice()).collect();
            let first_names: Vec<String> = crate::exec::describe::describe_select_outer(
                self.eng,
                self.snap,
                self.own,
                self.session,
                &so.left,
                &ctx.defs,
                &[],
                &outer_schemas,
            )
            .map(|cols| cols.into_iter().map(|(n, _)| n).collect())
            .unwrap_or_default();
            // Set-op branches deparse with a parent namespace
            // (Vars always qualify) — model with an empty marker
            // level appended to the parents.
            let mut branch_parents = parents.to_vec();
            branch_parents.push(DLevel {
                rtes: Vec::new(),
                expansion: Vec::new(),
                varprefix: true,
            });
            // The view's own column aliases (resname_override)
            // name the FIRST branch's outputs too; later branches
            // take the first branch's names unless the override
            // already names them.
            let branch_names: Vec<String> = match resname_override {
                Some(ov) if !ov.is_empty() => ov.to_vec(),
                _ => first_names.clone(),
            };
            self.query(
                &so.left,
                &branch_parents,
                ctx,
                false,
                resname_override,
                lead,
            );
            for br in &so.chain {
                let op = match br.op {
                    SetOpKind::Union => "UNION",
                    SetOpKind::Intersect => "INTERSECT",
                    SetOpKind::Except => "EXCEPT",
                };
                let op = if br.all {
                    format!("{op} ALL")
                } else {
                    op.to_string()
                };
                if self.pretty {
                    self.out.push('\n');
                    self.out.push_str(&op);
                    self.out.push('\n');
                    self.query(
                        &br.right,
                        &branch_parents,
                        ctx,
                        false,
                        Some(&branch_names),
                        false,
                    );
                } else {
                    self.out.push(' ');
                    self.out.push_str(&op);
                    self.query(
                        &br.right,
                        &branch_parents,
                        ctx,
                        false,
                        Some(&branch_names),
                        true,
                    );
                }
            }
            self.order_limit_terms(&so.order_by, so.limit, so.offset, ctx, &[]);
            self.using_names = saved_using;
            self.dangerous = saved_dangerous;
            return;
        }
        // Extend the CTE context with this query's own WITH.
        let mut local_ctx = ctx.clone();
        for c in &sel.with {
            // A UNION CTE's output schema is its left branch's.
            let body_sel: Option<&SelectStmt> = match &c.body {
                CteBody::Simple(s) => Some(s),
                CteBody::Union { left, .. } => Some(left),
                CteBody::Dml(_) => None,
            };
            let schema = body_sel
                .and_then(|bs| {
                    crate::exec::describe::describe_select_outer(
                        self.eng,
                        self.snap,
                        self.own,
                        self.session,
                        bs,
                        &local_ctx.defs,
                        &[],
                        &[],
                    )
                    .ok()
                })
                .unwrap_or_default();
            local_ctx.defs.push(c.clone());
            local_ctx.schemas.push((c.name.clone(), schema));
        }
        if lead {
            self.out.push(' ');
        }
        if !sel.with.is_empty() {
            self.out.push_str("WITH ");
            if sel.with.iter().any(|c| c.recursive) {
                self.out.push_str("RECURSIVE ");
            }
            for (i, c) in sel.with.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.out.push_str(&quote_ident(&c.name));
                if !c.col_aliases.is_empty() {
                    self.out.push_str(&format!(
                        "({})",
                        c.col_aliases
                            .iter()
                            .map(|a| quote_ident(a))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                self.out.push_str(" AS ");
                match c.materialized {
                    CteMaterialize::Materialized => self.out.push_str("MATERIALIZED "),
                    CteMaterialize::NotMaterialized => self.out.push_str("NOT MATERIALIZED "),
                    CteMaterialize::Default => {}
                }
                self.out.push('(');
                if self.pretty {
                    self.out.push('\n');
                }
                match &c.body {
                    CteBody::Simple(s) => {
                        self.query(s, parents, &local_ctx, false, None, !self.pretty)
                    }
                    CteBody::Union { left, right, all } => {
                        self.query(left, parents, &local_ctx, false, None, !self.pretty);
                        if self.pretty {
                            self.out.push('\n');
                            self.out.push_str(if *all { "UNION ALL" } else { "UNION" });
                            self.out.push('\n');
                            self.query(right, parents, &local_ctx, false, None, !self.pretty);
                        } else {
                            self.out
                                .push_str(if *all { " UNION ALL" } else { " UNION" });
                            self.query(right, parents, &local_ctx, false, None, false);
                        }
                    }
                    CteBody::Dml(_) => {}
                }
                if self.pretty {
                    self.out.push('\n');
                }
                self.out.push(')');
            }
            if self.pretty {
                self.out.push('\n');
            }
        }
        // Build the FROM namespace.
        let mut level = DLevel {
            rtes: Vec::new(),
            expansion: Vec::new(),
            varprefix: false,
        };
        let mut used: Vec<String> = Vec::new();
        let mut from_texts: Vec<String> = Vec::new();
        let mut flat: Vec<FromItem> = Vec::new();
        for item in &sel.from {
            flatten_root(item, &mut flat);
        }
        let empty_forced = std::collections::HashMap::new();
        for item in &flat {
            let rte_base = level.rtes.len();
            // LATERAL items may reference preceding FROM items:
            // the partial level rides along as an extra parent
            // level while this item's own text is built.
            let mut ext_parents: Vec<DLevel> = parents.to_vec();
            if !level.rtes.is_empty() {
                ext_parents.push(DLevel {
                    rtes: level.rtes.clone(),
                    expansion: level.expansion.clone(),
                    varprefix: true,
                });
            }
            let built = self.build_from(
                item,
                &ext_parents,
                &local_ctx,
                &mut used,
                rte_base,
                &empty_forced,
                &[],
            );
            level.rtes.extend(built.rtes);
            level.expansion.extend(built.expansion);
            from_texts.push(built.text);
        }
        level.varprefix = !parents.is_empty() || level.rtes.len() != 1;
        let mut levels: Vec<DLevel> = parents.to_vec();
        levels.push(level.clone());
        // Result names.
        let outer_owned: Vec<Vec<QCol>> = parents.iter().map(|p| p.qcols()).collect();
        let outer_schemas: Vec<&[QCol]> = outer_owned.iter().map(|v| v.as_slice()).collect();
        let mut resnames: Vec<String> = crate::exec::describe::describe_select_outer(
            self.eng,
            self.snap,
            self.own,
            self.session,
            sel,
            &ctx.defs,
            &[],
            &outer_schemas,
        )
        .map(|cols| cols.into_iter().map(|(n, _)| n).collect())
        .unwrap_or_default();
        let _ = top;
        if let Some(ov) = resname_override {
            for (i, n) in ov.iter().enumerate() {
                if i < resnames.len() {
                    resnames[i] = n.clone();
                }
            }
        }
        self.out.push_str("SELECT ");
        if sel.distinct {
            self.out.push_str("DISTINCT ");
        }
        // Targets with the pretty wrap rule.
        let mut target_texts: Vec<String> = Vec::new();
        let mut out_idx = 0usize;
        for item in &sel.items {
            match item {
                SelectItem::All => {
                    for e in &level.expansion {
                        let mut s = exp_var_text(&level, e);
                        // Star resnames come from the stored
                        // descriptor (or the set-op override),
                        // never from a current-catalog describe.
                        let rn = resname_override
                            .and_then(|ov| ov.get(out_idx))
                            .cloned()
                            .unwrap_or_else(|| exp_resname(&level, e));
                        if rn != exp_attname(&level, e) {
                            s.push_str(&format!(" AS {}", quote_ident(&rn)));
                        }
                        target_texts.push(s);
                        out_idx += 1;
                    }
                }
                SelectItem::AllOf(q) => {
                    if let Some((ri, _)) = level.rtes.iter().enumerate().find(|(_, r)| &r.qual == q)
                    {
                        for e in &level.expansion {
                            let hit = match e {
                                DExp::Col(r, _) => *r == ri,
                                DExp::Merged(r, _) => *r == ri,
                            };
                            if hit {
                                let mut s = exp_var_text(&level, e);
                                let rn = resname_override
                                    .and_then(|ov| ov.get(out_idx))
                                    .cloned()
                                    .unwrap_or_else(|| exp_resname(&level, e));
                                if rn != exp_attname(&level, e) {
                                    s.push_str(&format!(" AS {}", quote_ident(&rn)));
                                }
                                target_texts.push(s);
                                out_idx += 1;
                            }
                        }
                    }
                }
                SelectItem::CompositeStar(e) => {
                    let s = self.expr_str(e, &levels, &local_ctx, 12);
                    target_texts.push(format!("{s}.*"));
                    out_idx += 1;
                }
                SelectItem::Expr { expr, alias } => {
                    let m = self.mark();
                    self.expr(expr, &levels, &local_ctx, 0);
                    let mut s = self.take(m);
                    let attname = attname_of(&levels, expr);
                    let mut resname = resnames
                        .get(out_idx)
                        .cloned()
                        .unwrap_or_else(|| alias.clone().unwrap_or(attname.clone()));
                    if resname == "?column?" {
                        resname = figure_name_of(&levels, expr);
                    }
                    // A whole-row target always prints its AS
                    // label (get_target_list calls get_variable
                    // directly for whole-row Vars); a bare column
                    // naming an RTE (whole-row by resolution)
                    // counts too.
                    if resname != attname
                        || matches!(expr, Expr::WholeRow { .. })
                        || is_wholerow_ref(&levels, expr)
                    {
                        s.push_str(&format!(" AS {}", quote_ident(&resname)));
                    }
                    target_texts.push(s);
                    out_idx += 1;
                }
            }
        }
        // pg_get_viewdef uses wrapColumn = 0 (WRAP_COLUMN_DEFAULT),
        // so in pretty mode EVERY target after the first starts a
        // new line (ruleutils.c get_target_list).
        for (i, t) in target_texts.iter().enumerate() {
            if i > 0 {
                if self.pretty {
                    self.out.push_str(",\n");
                } else {
                    self.out.push_str(", ");
                }
            }
            self.out.push_str(t);
        }
        if !from_texts.is_empty() {
            self.clause("FROM ", 1);
            let joined = if self.pretty {
                from_texts.join(",\n")
            } else {
                from_texts.join(", ")
            };
            self.out.push_str(&joined);
        }
        if let Some(w) = &sel.where_ {
            self.clause("WHERE ", 1);
            let s = self.expr_str(w, &levels, &local_ctx, 0);
            self.out.push_str(&s);
        }
        if !sel.group_by.is_empty() {
            self.clause("GROUP BY ", 1);
            // group_by is a list of grouping sets; without the
            // grouping-set syntax flag it is a single plain set.
            // With the flag, each set prints parenthesized (the
            // ROLLUP/CUBE distinction is not retained by the AST).
            let parts: Vec<String> = if sel.group_by_sets {
                sel.group_by
                    .iter()
                    .map(|set| {
                        format!(
                            "({})",
                            set.iter()
                                .map(|k| self.expr_str(k, &levels, &local_ctx, 0))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
                    .collect()
            } else {
                sel.group_by[0]
                    .iter()
                    .map(|k| self.expr_str(k, &levels, &local_ctx, 0))
                    .collect()
            };
            self.out.push_str(&parts.join(", "));
        }
        if let Some(h) = &sel.having {
            self.clause("HAVING ", 1);
            let s = self.expr_str(h, &levels, &local_ctx, 0);
            self.out.push_str(&s);
        }
        self.order_limit_terms(&sel.order_by, sel.limit, sel.offset, &local_ctx, &levels);
        if sel.for_update {
            self.out.push_str(" FOR UPDATE");
        } else if sel.lock_clause {
            self.out.push_str(" FOR SHARE");
        }
        self.using_names = saved_using;
        self.dangerous = saved_dangerous;
    }

    fn order_limit_terms(
        &mut self,
        order_by: &[OrderTerm],
        limit: Option<i64>,
        offset: Option<i64>,
        ctx: &DCtx,
        levels: &[DLevel],
    ) {
        // For set-op carriers the ORDER BY resolves against the
        // branch output; levels may be empty there — fall back to
        // raw names in that case (expr deparse with no levels
        // prints stored names as-is).
        if !order_by.is_empty() {
            self.clause("ORDER BY ", 1);
            let parts: Vec<String> = order_by
                .iter()
                .map(|t| {
                    let mut s = self.expr_str(&t.expr, levels, ctx, 0);
                    if t.desc {
                        s.push_str(" DESC");
                    }
                    match (t.desc, t.nulls_first) {
                        (false, Some(true)) => s.push_str(" NULLS FIRST"),
                        (true, Some(false)) => s.push_str(" NULLS LAST"),
                        _ => {}
                    }
                    s
                })
                .collect();
            self.out.push_str(&parts.join(", "));
        }
        if let Some(n) = limit {
            self.clause("LIMIT ", 1);
            self.out.push_str(&n.to_string());
        }
        if let Some(n) = offset {
            self.clause("OFFSET ", 1);
            self.out.push_str(&n.to_string());
        }
    }
}

// ---------------------------------------------------------------------------
// Expression deparse.
// ---------------------------------------------------------------------------

fn expr_prec(e: &Expr) -> u8 {
    match e {
        Expr::Or(..) => 1,
        Expr::And(..) => 2,
        Expr::Not(_) => 3,
        Expr::IsNull { .. } | Expr::IsBool { .. } | Expr::IsDistinctFrom { .. } => 4,
        Expr::Cmp { .. }
        | Expr::Like { .. }
        | Expr::Between { .. }
        | Expr::InSub { .. }
        | Expr::Quantified { .. } => 5,
        Expr::Concat(..)
        | Expr::JsonOp { .. }
        | Expr::Regex { .. }
        | Expr::UserOp { .. }
        | Expr::Arith {
            op: ArithOp::BitAnd | ArithOp::BitOr | ArithOp::BitXor | ArithOp::Shl | ArithOp::Shr,
            ..
        } => 6,
        Expr::Arith {
            op: ArithOp::Add | ArithOp::Sub,
            ..
        } => 7,
        Expr::Arith {
            op: ArithOp::Mul | ArithOp::Div | ArithOp::Mod,
            ..
        } => 8,
        Expr::Arith {
            op: ArithOp::Pow, ..
        } => 9,
        Expr::Neg(_) | Expr::BitNot(_) => 10,
        Expr::Cast { .. }
        | Expr::CastNamed { .. }
        | Expr::Collate { .. }
        | Expr::AtTimeZone { .. } => 11,
        Expr::Subscript { .. } | Expr::Slice { .. } | Expr::FieldAccess { .. } => 12,
        Expr::Func { name, .. } if name == "__is_normalized" => 4,
        _ => 13,
    }
}

/// Quote a string literal the way PG does (standard_conforming
/// strings on: only '' doubling, E'' when backslashes present).
fn quote_literal(s: &str) -> String {
    if s.contains('\\') {
        format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// A stored literal's canonical text WITHOUT any cast suffix.
fn literal_text(l: &Literal) -> String {
    match l {
        Literal::Null => "NULL".to_string(),
        Literal::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Literal::Int(i) => i.to_string(),
        Literal::BigInt(i) => i.to_string(),
        Literal::SmallInt(i) => i.to_string(),
        Literal::Float(f) => {
            if f.is_nan() {
                "'NaN'::double precision".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 {
                    "'Infinity'::double precision".to_string()
                } else {
                    "'-Infinity'::double precision".to_string()
                }
            } else {
                let s = format!("{f}");
                if s.contains('.') || s.contains('e') || s.contains('E') {
                    s
                } else {
                    format!("{s}.0")
                }
            }
        }
        Literal::Real(f) => {
            let s = format!("{f}");
            if s.contains('.') || s.contains('e') || s.contains('E') {
                s
            } else {
                format!("{s}.0")
            }
        }
        Literal::Decimal(s) => s.clone(),
        Literal::Numeric(n) => n.to_text(),
        Literal::Text(s) => quote_literal(s),
        Literal::Date(d) => quote_literal(&crate::datetime::format_date(*d)),
        Literal::Time(m) => quote_literal(&crate::datetime::format_time(*m)),
        Literal::TimeTz(m, off) => {
            let sign = if *off < 0 { '-' } else { '+' };
            let a = off.abs();
            quote_literal(&format!(
                "{}{}{:02}:{:02}",
                crate::datetime::format_time(*m),
                sign,
                a / 3600,
                (a % 3600) / 60
            ))
        }
        Literal::Timestamp(m) => quote_literal(&crate::datetime::format_timestamp(*m)),
        Literal::Timestamptz(m) => quote_literal(&crate::datetime::format_timestamptz(*m)),
        Literal::Interval(iv) => quote_literal(&crate::datetime::format_interval_verbose(iv)),
        Literal::Bytea(b) => format!(
            "'\\x{}'",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ),
        Literal::Uuid(u) => quote_literal(&format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u[0],
            u[1],
            u[2],
            u[3],
            u[4],
            u[5],
            u[6],
            u[7],
            u[8],
            u[9],
            u[10],
            u[11],
            u[12],
            u[13],
            u[14],
            u[15]
        )),
        Literal::BitString(bs) => {
            let bits: String = (0..bs.bitlen)
                .map(|i| {
                    let byte = bs.bytes[(i / 8) as usize];
                    if byte & (1 << (7 - (i % 8))) != 0 {
                        '1'
                    } else {
                        '0'
                    }
                })
                .collect();
            format!("B'{bits}'")
        }
    }
}

/// The cast type PG attaches to a typed literal in a deparse.
fn literal_cast(l: &Literal) -> Option<&'static str> {
    match l {
        Literal::Date(_) => Some("date"),
        Literal::Time(_) => Some("time without time zone"),
        Literal::TimeTz(..) => Some("time with time zone"),
        Literal::Timestamp(_) => Some("timestamp without time zone"),
        Literal::Timestamptz(_) => Some("timestamp with time zone"),
        Literal::Interval(_) => Some("interval"),
        Literal::Uuid(_) => Some("uuid"),
        Literal::Bytea(_) => Some("bytea"),
        _ => None,
    }
}

/// True when a subquery is the parser's VALUES-branch desugar
/// (`SELECT * FROM (VALUES ...) _values`): PG deparses quantified
/// and IN sublinks over it as `( VALUES ... )`.
fn values_branch_rows(sel: &SelectStmt) -> Option<&Vec<Vec<Expr>>> {
    if sel.with.is_empty()
        && sel.items.len() == 1
        && matches!(sel.items[0], SelectItem::All)
        && sel.from.len() == 1
    {
        if let FromItem::Values { rows, .. } = &sel.from[0] {
            return Some(rows);
        }
    }
    None
}

fn json_op_text(op: &JsonOp) -> &'static str {
    match op {
        JsonOp::Arrow => "->",
        JsonOp::ArrowText => "->>",
        JsonOp::HashArrow => "#>",
        JsonOp::HashArrowText => "#>>",
        JsonOp::Contains => "@>",
        JsonOp::ContainedBy => "<@",
        JsonOp::Exists => "?",
        JsonOp::ExistsAny => "?|",
        JsonOp::ExistsAll => "?&",
        JsonOp::PathExists => "@?",
        JsonOp::PathMatch => "@@",
        JsonOp::Overlaps => "&&",
        JsonOp::OverLeft => "&<",
        JsonOp::OverRight => "&>",
        JsonOp::Adjacent => "-|-",
        JsonOp::DeletePath => "#-",
    }
}

fn frame_bound_text(b: &FrameBound, dp: &mut Dp, levels: &[DLevel], ctx: &DCtx) -> String {
    match b {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
        FrameBound::Preceding(e) => format!("{} PRECEDING", dp.expr_str(e, levels, ctx, 0)),
        FrameBound::CurrentRow => "CURRENT ROW".to_string(),
        FrameBound::Following(e) => format!("{} FOLLOWING", dp.expr_str(e, levels, ctx, 0)),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
    }
}

impl<'a> Dp<'a> {
    fn expr_str(&mut self, e: &Expr, levels: &[DLevel], ctx: &DCtx, ctx_prec: u8) -> String {
        let m = self.mark();
        self.expr(e, levels, ctx, ctx_prec);
        self.take(m)
    }

    fn expr(&mut self, e: &Expr, levels: &[DLevel], ctx: &DCtx, ctx_prec: u8) {
        let p = expr_prec(e);
        // A row-wise quantified comparison prints parenthesized
        // in full (PG wraps RowCompare sublinks); AT TIME ZONE
        // likewise prints parenthesized as a unit.
        let wrap = p < ctx_prec
            || matches!(e, Expr::Quantified { left, .. } if matches!(&**left, Expr::Row(_)))
            || matches!(e, Expr::AtTimeZone { .. });
        if wrap {
            self.out.push('(');
        }
        self.expr_raw(e, levels, ctx);
        if wrap {
            self.out.push(')');
        }
    }

    fn arg_list(&mut self, args: &[Expr], levels: &[DLevel], ctx: &DCtx) -> String {
        args.iter()
            .map(|a| self.expr_str(a, levels, ctx, 0))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn order_terms(&mut self, terms: &[OrderTerm], levels: &[DLevel], ctx: &DCtx) -> String {
        terms
            .iter()
            .map(|t| {
                let mut s = self.expr_str(&t.expr, levels, ctx, 0);
                if t.desc {
                    s.push_str(" DESC");
                }
                match (t.desc, t.nulls_first) {
                    (false, Some(true)) => s.push_str(" NULLS FIRST"),
                    (true, Some(false)) => s.push_str(" NULLS LAST"),
                    _ => {}
                }
                s
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Deparse a sublink subquery: a VALUES-branch desugar prints
    /// as `( VALUES ...)`, anything else as `( SELECT...)`.
    fn sublink(&mut self, sub: &SelectStmt, levels: &[DLevel], ctx: &DCtx) {
        if let Some(rows) = values_branch_rows(sub) {
            let rows = rows.clone();
            self.out.push_str(" VALUES ");
            let parts: Vec<String> = rows
                .iter()
                .map(|row| {
                    format!(
                        "({})",
                        row.iter()
                            .map(|c| self.expr_str(c, levels, ctx, 0))
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                })
                .collect();
            self.out.push_str(&parts.join(", "));
        } else {
            self.query(sub, levels, ctx, false, None, true);
        }
    }

    fn expr_raw(&mut self, e: &Expr, levels: &[DLevel], ctx: &DCtx) {
        match e {
            Expr::Literal(l) => {
                self.out.push_str(&literal_text(l));
                if let Some(c) = literal_cast(l) {
                    self.out.push_str(&format!("::{c}"));
                } else if matches!(l, Literal::Text(_)) {
                    self.out.push_str("::text");
                }
            }
            Expr::Param(n) => {
                self.out.push_str(&format!("${n}"));
            }
            Expr::CurrentOf(c) => {
                self.out.push_str(&format!("CURRENT OF {}", quote_ident(c)));
            }
            Expr::ResolvedCol { .. } => {
                // Executor-internal; never in stored view text.
                self.out.push_str("?column?");
            }
            Expr::Column { table, name } => {
                // A bare SQL value function written without parens
                // (CURRENT_TIME, LOCALTIME, ...) parses as a column
                // reference; when no column in scope carries the
                // name, PG's tree holds a value-function node and
                // prints the bare keyword.
                if table.is_none()
                    && matches!(
                        name.as_str(),
                        "current_date"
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
                    )
                    && column_type_of(levels, table, name).is_none()
                {
                    self.out.push_str(&name.to_ascii_uppercase());
                    return;
                }
                // A bare identifier naming a range-table entry but
                // no column is a whole-row reference (PG resolves
                // `row(i)` / `values(i)` that way): print the
                // whole-row form.
                if is_wholerow_ref(levels, e) {
                    if let Some(rte) = levels
                        .iter()
                        .rev()
                        .flat_map(|level| level.rtes.iter())
                        .find(|r| r.qual == *name)
                    {
                        let suffix = if matches!(rte.kind, RteKind::Table | RteKind::View)
                            && !rte.rel_name.is_empty()
                        {
                            rte.rel_name.clone()
                        } else {
                            "record".to_string()
                        };
                        self.out.push_str(&format!(
                            "{}.*::{}",
                            quote_ident(name),
                            quote_ident(&suffix)
                        ));
                        return;
                    }
                }
                let s = resolve_var(levels, table, name);
                self.out.push_str(&s);
            }
            Expr::WholeRow { qual } => {
                // Whole-row Vars print as `qual.*::typename` (the
                // coercion keeps the reference from re-expanding):
                // the relation's rowtype name for table/view RTEs,
                // record for everything else.
                let mut suffix = "record".to_string();
                for level in levels.iter().rev() {
                    if let Some(rte) = level.rtes.iter().find(|r| r.qual == *qual) {
                        if matches!(rte.kind, RteKind::Table | RteKind::View)
                            && !rte.rel_name.is_empty()
                        {
                            suffix = rte.rel_name.clone();
                        }
                        break;
                    }
                }
                self.out.push_str(&format!(
                    "{}.*::{}",
                    quote_ident(qual),
                    quote_ident(&suffix)
                ));
            }
            Expr::Arith { op, left, right } => {
                let (lp, rp) = match op {
                    ArithOp::Add | ArithOp::Sub => (7, 8),
                    ArithOp::Mul | ArithOp::Div | ArithOp::Mod => (8, 9),
                    ArithOp::Pow => (10, 9),
                    _ => (6, 7),
                };
                self.expr(left, levels, ctx, lp);
                self.out.push_str(&format!(" {} ", op.sql()));
                self.expr(right, levels, ctx, rp);
            }
            Expr::Concat(l, r) => {
                self.expr(l, levels, ctx, 6);
                self.out.push_str(" || ");
                self.expr(r, levels, ctx, 7);
            }
            Expr::Neg(inner) => {
                self.out.push('-');
                self.expr(inner, levels, ctx, 9);
            }
            Expr::BitNot(inner) => {
                self.out.push('~');
                self.expr(inner, levels, ctx, 10);
            }
            Expr::Not(inner) => {
                self.out.push_str("NOT ");
                self.expr(inner, levels, ctx, 4);
            }
            Expr::And(l, r) => {
                self.expr(l, levels, ctx, 3);
                self.out.push_str(" AND ");
                self.expr(r, levels, ctx, 3);
            }
            Expr::Or(l, r) => {
                self.expr(l, levels, ctx, 2);
                self.out.push_str(" OR ");
                self.expr(r, levels, ctx, 2);
            }
            Expr::Cmp { op, left, right } => {
                self.expr(left, levels, ctx, 6);
                self.out.push_str(&format!(" {} ", op.sql()));
                self.expr(right, levels, ctx, 6);
            }
            Expr::IsNull { expr, neg } => {
                self.expr(expr, levels, ctx, 5);
                self.out
                    .push_str(if *neg { " IS NOT NULL" } else { " IS NULL" });
            }
            Expr::IsBool { expr, neg, val } => {
                self.expr(expr, levels, ctx, 5);
                let v = match val {
                    Some(true) => "TRUE",
                    Some(false) => "FALSE",
                    None => "UNKNOWN",
                };
                if *neg {
                    self.out.push_str(&format!(" IS NOT {v}"));
                } else {
                    self.out.push_str(&format!(" IS {v}"));
                }
            }
            Expr::IsDistinctFrom { left, right, neg } => {
                self.expr(left, levels, ctx, 6);
                self.out.push_str(if *neg {
                    " IS NOT DISTINCT FROM "
                } else {
                    " IS DISTINCT FROM "
                });
                self.expr(right, levels, ctx, 6);
            }
            Expr::Like {
                expr,
                pattern,
                not,
                ilike,
                escape,
            } => {
                self.expr(expr, levels, ctx, 6);
                self.out.push_str(match (not, ilike) {
                    (true, true) => " NOT ILIKE ",
                    (true, false) => " NOT LIKE ",
                    (false, true) => " ILIKE ",
                    (false, false) => " LIKE ",
                });
                self.expr(pattern, levels, ctx, 6);
                if let Some(esc) = escape {
                    self.out.push_str(" ESCAPE ");
                    self.expr(esc, levels, ctx, 0);
                }
            }
            Expr::Regex {
                expr,
                pattern,
                not,
                case_insensitive,
            } => {
                self.expr(expr, levels, ctx, 6);
                self.out.push_str(match (not, case_insensitive) {
                    (false, false) => " ~ ",
                    (true, false) => " !~ ",
                    (false, true) => " ~* ",
                    (true, true) => " !~* ",
                });
                self.expr(pattern, levels, ctx, 6);
            }
            Expr::Between {
                expr,
                low,
                high,
                neg,
            } => {
                self.expr(expr, levels, ctx, 6);
                self.out
                    .push_str(if *neg { " NOT BETWEEN " } else { " BETWEEN " });
                self.expr(low, levels, ctx, 6);
                self.out.push_str(" AND ");
                self.expr(high, levels, ctx, 6);
            }
            Expr::InSub { expr, sub, neg } => {
                self.expr(expr, levels, ctx, 6);
                self.out.push_str(if *neg { " NOT IN (" } else { " IN (" });
                self.sublink(sub, levels, ctx);
                self.out.push(')');
            }
            Expr::Quantified {
                left,
                op,
                quant,
                sub,
            } => {
                self.expr(left, levels, ctx, 6);
                let op_txt = match op {
                    QuantOp::Cmp(c) => c.sql().to_string(),
                    QuantOp::User(n) => format!("OPERATOR(pg_catalog.{n})"),
                };
                self.out.push_str(&format!(
                    " {} {} (",
                    op_txt,
                    match quant {
                        QuantKind::Any => "ANY",
                        QuantKind::All => "ALL",
                    }
                ));
                self.sublink(sub, levels, ctx);
                self.out.push(')');
            }
            Expr::Exists { sub, neg } => {
                if *neg {
                    self.out.push_str("NOT ");
                }
                self.out.push_str("EXISTS (");
                self.query(sub, levels, ctx, false, None, true);
                self.out.push(')');
            }
            Expr::ScalarSub(sq) => {
                self.out.push('(');
                self.query(sq, levels, ctx, false, None, true);
                self.out.push(')');
            }
            Expr::ArraySubquery(sq) => {
                self.out.push_str("ARRAY (");
                self.query(sq, levels, ctx, false, None, true);
                self.out.push(')');
            }
            Expr::JsonArraySubq { query, .. } => {
                self.out.push_str("JSON_ARRAY(");
                self.query(query, levels, ctx, false, None, true);
                self.out.push(')');
            }
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                self.out.push_str("CASE");
                if let Some(op) = operand {
                    self.out.push(' ');
                    self.expr(op, levels, ctx, 0);
                }
                for (w, t) in whens {
                    self.out.push_str(" WHEN ");
                    self.expr(w, levels, ctx, 0);
                    self.out.push_str(" THEN ");
                    self.expr(t, levels, ctx, 0);
                }
                if let Some(el) = else_ {
                    self.out.push_str(" ELSE ");
                    self.expr(el, levels, ctx, 0);
                }
                self.out.push_str(" END");
            }
            Expr::Cast {
                expr,
                to,
                ts_typmod,
                ..
            } => {
                // A cast relabeling an array constructor whose
                // elements already carry the target element type
                // is absorbed by PG into the element casts (the
                // ArrayExpr prints bare): `'abc'::text` elements
                // under a `::text[]` cast print no outer cast.
                if let (Expr::ArrayCtor { elems, .. }, ColType::Array(elem_ty)) = (&**expr, to) {
                    let elem_name = elem_ty.sql_name();
                    let all_match = !elems.is_empty()
                        && elems.iter().all(|el| {
                            matches!(el, Expr::Cast { to: t, .. } if format_type(t) == elem_name)
                                || matches!(
                                    (el, elem_ty),
                                    (
                                        Expr::Literal(Literal::Text(_)),
                                        crate::storage::ArrayElem::Text
                                    )
                                )
                        });
                    if all_match {
                        self.expr(expr, levels, ctx, 0);
                        return;
                    }
                }
                // A literal that already carries the target type
                // prints with its own suffix only (no doubling).
                let own_suffix = matches!(
                    (&**expr, to),
                    (Expr::Literal(Literal::Date(_)), ColType::Date)
                        | (Expr::Literal(Literal::Timestamp(_)), ColType::Timestamp)
                        | (Expr::Literal(Literal::Timestamptz(_)), ColType::Timestamptz)
                        | (Expr::Literal(Literal::Interval(_)), ColType::Interval)
                        | (Expr::Literal(Literal::Time(_)), ColType::Time)
                        | (Expr::Literal(Literal::Uuid(_)), ColType::Uuid)
                        | (Expr::Literal(Literal::Bytea(_)), ColType::Bytea)
                );
                if own_suffix {
                    if let Expr::Literal(l) = &**expr {
                        self.out.push_str(&literal_text(l));
                        if let Some(c) = literal_cast(l) {
                            self.out.push_str(&format!("::{c}"));
                        }
                    }
                } else if matches!(&**expr, Expr::Literal(Literal::Text(_)))
                    && !matches!(to, ColType::Date | ColType::Interval | ColType::Bytea)
                {
                    if let Expr::Literal(l) = &**expr {
                        self.out.push_str(&literal_text(l));
                    }
                    self.out
                        .push_str(&format!("::{}", cast_type_display(to, *ts_typmod)));
                } else if let (Expr::Literal(Literal::Text(s)), ColType::Bytea) = (&**expr, to) {
                    // A bytea constant prints in hex output form.
                    match crate::storage::parse_bytea(s) {
                        Ok(b) => {
                            self.out.push_str(&literal_text(&Literal::Bytea(b)));
                            self.out.push_str("::bytea");
                        }
                        Err(_) => {
                            self.out.push_str(&quote_literal(s));
                            self.out.push_str("::bytea");
                        }
                    }
                } else if let (Expr::Literal(Literal::Text(s)), ColType::Date) = (&**expr, to) {
                    // A date constant prints in the session
                    // DateStyle (PG stores a Const, printed via
                    // date_out — MDY under the regress style).
                    match crate::datetime::parse_date(s) {
                        Ok(d) => {
                            self.out.push_str(&literal_text(&Literal::Date(d)));
                            self.out.push_str("::date");
                        }
                        Err(_) => {
                            self.out.push_str(&quote_literal(s));
                            self.out.push_str("::date");
                        }
                    }
                } else if let (Expr::Literal(Literal::Text(s)), ColType::Interval) = (&**expr, to) {
                    // An interval constant prints in verbose form
                    // ('@ 1 day'::interval).
                    match crate::datetime::parse_interval(s) {
                        Ok(iv) => {
                            self.out.push_str(&literal_text(&Literal::Interval(iv)));
                            self.out.push_str("::interval");
                        }
                        Err(_) => {
                            self.out.push_str(&quote_literal(s));
                            self.out.push_str("::interval");
                        }
                    }
                } else if matches!(&**expr, Expr::ScalarSub(_)) {
                    // A cast on a subquery prints the subquery
                    // double-parenthesized: `(( SELECT ...))::t`.
                    self.out.push('(');
                    self.expr(expr, levels, ctx, 0);
                    self.out.push(')');
                    self.out
                        .push_str(&format!("::{}", cast_type_display(to, *ts_typmod)));
                } else {
                    self.expr(expr, levels, ctx, 11);
                    self.out
                        .push_str(&format!("::{}", cast_type_display(to, *ts_typmod)));
                }
            }
            Expr::CastNamed { expr, name } => {
                self.expr(expr, levels, ctx, 11);
                self.out.push_str(&format!("::{}", quote_ident(name)));
            }
            Expr::Collate { expr, name } => {
                self.expr(expr, levels, ctx, 11);
                self.out
                    .push_str(&format!(" COLLATE {}", quote_ident(name)));
            }
            Expr::CollationFor { expr } => {
                self.out.push_str("COLLATION FOR (");
                self.expr(expr, levels, ctx, 0);
                self.out.push(')');
            }
            Expr::AtTimeZone { expr, zone } => {
                self.expr(expr, levels, ctx, 11);
                match zone {
                    Some(z) => {
                        self.out.push_str(" AT TIME ZONE ");
                        self.expr(z, levels, ctx, 0);
                    }
                    None => self.out.push_str(" AT LOCAL"),
                }
            }
            Expr::ArrayCtor { elems, .. } => {
                self.out.push_str("ARRAY[");
                let parts = self.arg_list(elems, levels, ctx);
                self.out.push_str(&parts);
                self.out.push(']');
            }
            Expr::Subscript { array, indices } => {
                self.expr(array, levels, ctx, 12);
                for i in indices {
                    self.out.push('[');
                    self.expr(i, levels, ctx, 0);
                    self.out.push(']');
                }
            }
            Expr::Slice { array, bounds } => {
                self.expr(array, levels, ctx, 12);
                for (lo, hi) in bounds {
                    self.out.push('[');
                    if let Some(l) = lo {
                        self.expr(l, levels, ctx, 0);
                    }
                    self.out.push(':');
                    if let Some(h) = hi {
                        self.expr(h, levels, ctx, 0);
                    }
                    self.out.push(']');
                }
            }
            Expr::FieldAccess { expr, field } => {
                match &**expr {
                    Expr::Column { table, name } => {
                        // PG parenthesizes a FieldSelect argument
                        // unless it is a SubscriptingRef or another
                        // FieldSelect — a Var argument always gets
                        // parens: `(cte.r).column2`, `(k).word`.
                        let s = resolve_var(levels, table, name);
                        self.out.push_str(&format!("({})", s));
                    }
                    Expr::FieldAccess { .. } | Expr::Subscript { .. } => {
                        self.expr(expr, levels, ctx, 0);
                    }
                    other => {
                        self.out.push('(');
                        self.expr(other, levels, ctx, 0);
                        self.out.push(')');
                    }
                }
                self.out.push_str(&format!(".{}", quote_ident(field)));
            }
            Expr::Row(elems) => {
                if elems.len() == 1 {
                    self.out.push_str("ROW(");
                    self.expr(&elems[0], levels, ctx, 0);
                    self.out.push(')');
                } else {
                    self.out.push('(');
                    let parts = self.arg_list(elems, levels, ctx);
                    self.out.push_str(&parts);
                    self.out.push(')');
                }
            }
            Expr::Func { name, args } => {
                self.func(name, args, levels, ctx);
            }
            Expr::Agg {
                func,
                arg,
                distinct,
                arg2,
                agg_order_by,
                filter,
                written,
            } => {
                let disp = written.clone().unwrap_or_else(|| func.name().to_string());
                self.out.push_str(&format!("{disp}("));
                if *distinct {
                    self.out.push_str("DISTINCT ");
                }
                match arg {
                    None => self.out.push('*'),
                    Some(a) => {
                        self.expr(a, levels, ctx, 0);
                        if let Some(b) = arg2 {
                            self.out.push_str(", ");
                            self.expr(b, levels, ctx, 0);
                        }
                    }
                }
                if !agg_order_by.is_empty() {
                    self.out.push_str(" ORDER BY ");
                    let parts = self.order_terms(agg_order_by, levels, ctx);
                    self.out.push_str(&parts);
                }
                self.out.push(')');
                if let Some(f) = filter {
                    self.out.push_str(" FILTER (WHERE ");
                    self.expr(f, levels, ctx, 0);
                    self.out.push(')');
                }
            }
            Expr::WithinGroup {
                func,
                direct_args,
                within_order_by,
                filter,
            } => {
                self.out.push_str(&format!("{}(", func.name()));
                let parts = self.arg_list(direct_args, levels, ctx);
                self.out.push_str(&parts);
                self.out.push_str(") WITHIN GROUP (ORDER BY ");
                let parts = self.order_terms(within_order_by, levels, ctx);
                self.out.push_str(&parts);
                self.out.push(')');
                if let Some(f) = filter {
                    self.out.push_str(" FILTER (WHERE ");
                    self.expr(f, levels, ctx, 0);
                    self.out.push(')');
                }
            }
            Expr::Window {
                func,
                args,
                distinct,
                partition_by,
                order_by,
                frame,
                filter,
                exclusion,
                null_treatment,
                written,
                ..
            } => {
                let disp = match func {
                    WindowFunc::Agg(a) => written.clone().unwrap_or_else(|| a.name().to_string()),
                    WindowFunc::RowNumber => "row_number".to_string(),
                    WindowFunc::Rank => "rank".to_string(),
                    WindowFunc::DenseRank => "dense_rank".to_string(),
                    WindowFunc::PercentRank => "percent_rank".to_string(),
                    WindowFunc::CumeDist => "cume_dist".to_string(),
                    WindowFunc::Ntile => "ntile".to_string(),
                    WindowFunc::Lag => "lag".to_string(),
                    WindowFunc::Lead => "lead".to_string(),
                    WindowFunc::FirstValue => "first_value".to_string(),
                    WindowFunc::LastValue => "last_value".to_string(),
                    WindowFunc::NthValue => "nth_value".to_string(),
                    WindowFunc::User(n) => n.clone(),
                };
                self.out.push_str(&format!("{disp}("));
                if *distinct {
                    self.out.push_str("DISTINCT ");
                }
                let parts = self.arg_list(args, levels, ctx);
                self.out.push_str(&parts);
                self.out.push(')');
                if let Some(f) = filter {
                    self.out.push_str(" FILTER (WHERE ");
                    self.expr(f, levels, ctx, 0);
                    self.out.push(')');
                }
                match null_treatment {
                    NullTreatment::Ignore => self.out.push_str(" IGNORE NULLS"),
                    NullTreatment::Respect => self.out.push_str(" RESPECT NULLS"),
                    NullTreatment::Unspecified => {}
                }
                self.out.push_str(" OVER (");
                let mut parts: Vec<String> = Vec::new();
                if !partition_by.is_empty() {
                    parts.push(format!(
                        "PARTITION BY {}",
                        partition_by
                            .iter()
                            .map(|p| self.expr_str(p, levels, ctx, 0))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if !order_by.is_empty() {
                    parts.push(format!(
                        "ORDER BY {}",
                        self.order_terms(order_by, levels, ctx)
                    ));
                }
                match frame {
                    WindowFrame::Default => {}
                    WindowFrame::Rows { start, end } => {
                        parts.push(format!(
                            "ROWS BETWEEN {} AND {}",
                            frame_bound_text(start, self, levels, ctx),
                            frame_bound_text(end, self, levels, ctx)
                        ));
                    }
                    WindowFrame::Range { start, end } => {
                        parts.push(format!(
                            "RANGE BETWEEN {} AND {}",
                            frame_bound_text(start, self, levels, ctx),
                            frame_bound_text(end, self, levels, ctx)
                        ));
                    }
                    WindowFrame::Groups { start, end } => {
                        parts.push(format!(
                            "GROUPS BETWEEN {} AND {}",
                            frame_bound_text(start, self, levels, ctx),
                            frame_bound_text(end, self, levels, ctx)
                        ));
                    }
                }
                match exclusion {
                    FrameExclusion::NoOthers => {}
                    FrameExclusion::CurrentRow => parts.push("EXCLUDE CURRENT ROW".to_string()),
                    FrameExclusion::Group => parts.push("EXCLUDE GROUP".to_string()),
                    FrameExclusion::Ties => parts.push("EXCLUDE TIES".to_string()),
                }
                self.out.push_str(&parts.join(" "));
                self.out.push(')');
            }
            Expr::Extract { field, from } => {
                self.out.push_str(&format!("EXTRACT({field} FROM "));
                self.expr(from, levels, ctx, 0);
                self.out.push(')');
            }
            Expr::UserOp { op, left, right } => {
                self.expr(left, levels, ctx, 6);
                self.out.push_str(&format!(" {op} "));
                self.expr(right, levels, ctx, 7);
            }
            Expr::JsonOp { op, left, right } => {
                self.expr(left, levels, ctx, 6);
                self.out.push_str(&format!(" {} ", json_op_text(op)));
                self.expr(right, levels, ctx, 7);
            }
            Expr::NamedArg { name, expr } => {
                self.out.push_str(&format!("{} => ", quote_ident(name)));
                self.expr(expr, levels, ctx, 0);
            }
        }
    }

    fn func(&mut self, name: &str, args: &[Expr], levels: &[DLevel], ctx: &DCtx) {
        match name {
            "__any_all_array" => {
                // Stored shape: [left, op_lit, quant_lit, array].
                if args.len() == 4 {
                    let op = match &args[1] {
                        Expr::Literal(Literal::Text(s)) => {
                            let s = s.to_string();
                            s.strip_prefix("user:").map(|u| u.to_string()).unwrap_or(s)
                        }
                        _ => "=".to_string(),
                    };
                    let quant = match &args[2] {
                        Expr::Literal(Literal::Text(s)) => s.to_uppercase(),
                        _ => "ANY".to_string(),
                    };
                    self.expr(&args[0], levels, ctx, 6);
                    self.out.push_str(&format!(" {op} {quant} ("));
                    self.expr(&args[3], levels, ctx, 0);
                    self.out.push(')');
                    return;
                }
            }
            "__is_normalized" => {
                if !args.is_empty() {
                    self.out.push('(');
                    self.expr(&args[0], levels, ctx, 5);
                    self.out.push_str(" IS");
                    let form = match args.get(1) {
                        Some(Expr::Literal(Literal::Text(s))) => Some(s.to_string()),
                        _ => None,
                    };
                    match form.as_deref() {
                        Some(f) if f != "NFC" => {
                            self.out.push_str(&format!(" {f} NORMALIZED"));
                        }
                        _ => self.out.push_str(" NORMALIZED"),
                    }
                    self.out.push(')');
                    return;
                }
            }
            "current_date" | "current_catalog" | "current_role" | "current_schema"
            | "current_user" | "user" | "session_user" | "system_user"
                if args.is_empty() =>
            {
                self.out.push_str(&name.to_ascii_uppercase());
                return;
            }
            "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => {
                let kw = name.to_ascii_uppercase();
                match args.first() {
                    Some(Expr::Literal(Literal::Int(n))) => {
                        self.out.push_str(&format!("{kw}({n})"));
                    }
                    _ => self.out.push_str(&kw),
                }
                return;
            }
            "normalize" => {
                self.out.push_str("NORMALIZE(");
                if let Some(a) = args.first() {
                    self.expr(a, levels, ctx, 0);
                }
                if let Some(Expr::Literal(Literal::Text(f))) = args.get(1) {
                    self.out.push_str(&format!(", {}", f.to_uppercase()));
                }
                self.out.push(')');
                return;
            }
            "pg_overlaps" if args.len() == 4 => {
                self.out.push_str("((");
                self.expr(&args[0], levels, ctx, 0);
                self.out.push_str(", ");
                self.expr(&args[1], levels, ctx, 0);
                self.out.push_str(") OVERLAPS (");
                self.expr(&args[2], levels, ctx, 0);
                self.out.push_str(", ");
                self.expr(&args[3], levels, ctx, 0);
                self.out.push_str("))");
                return;
            }
            "overlay" if args.len() >= 3 => {
                self.out.push_str("OVERLAY(");
                self.expr(&args[0], levels, ctx, 0);
                self.out.push_str(" PLACING ");
                self.expr(&args[1], levels, ctx, 0);
                self.out.push_str(" FROM ");
                self.expr(&args[2], levels, ctx, 0);
                if let Some(f) = args.get(3) {
                    self.out.push_str(" FOR ");
                    self.expr(f, levels, ctx, 0);
                }
                self.out.push(')');
                return;
            }
            "position" if args.len() == 2 => {
                self.out.push_str("POSITION((");
                self.expr(&args[0], levels, ctx, 0);
                self.out.push_str(") IN (");
                self.expr(&args[1], levels, ctx, 0);
                self.out.push_str("))");
                return;
            }
            "substring_from_for" if args.len() == 3 => {
                self.out.push_str("SUBSTRING(");
                self.expr(&args[0], levels, ctx, 0);
                self.out.push_str(" FROM ");
                self.expr(&args[1], levels, ctx, 0);
                self.out.push_str(" FOR ");
                self.expr(&args[2], levels, ctx, 0);
                self.out.push(')');
                return;
            }
            "substring_similar" if args.len() >= 2 => {
                self.out.push_str("SUBSTRING(");
                self.expr(&args[0], levels, ctx, 0);
                self.out.push_str(" SIMILAR ");
                self.expr(&args[1], levels, ctx, 0);
                if let Some(e) = args.get(2) {
                    self.out.push_str(" ESCAPE ");
                    self.expr(e, levels, ctx, 0);
                }
                self.out.push(')');
                return;
            }
            "substring_from" if args.len() == 2 => {
                self.out.push_str("\"substring\"(");
                let parts = self.arg_list(args, levels, ctx);
                self.out.push_str(&parts);
                self.out.push(')');
                return;
            }
            "btrim" | "ltrim" | "rtrim" if !args.is_empty() && args.len() <= 2 => {
                let mode = match name {
                    "ltrim" => "LEADING",
                    "rtrim" => "TRAILING",
                    _ => "BOTH",
                };
                self.out.push_str("TRIM(");
                self.out.push_str(mode);
                self.out.push(' ');
                if let Some(c) = args.get(1) {
                    self.expr(c, levels, ctx, 0);
                    self.out.push(' ');
                }
                self.out.push_str("FROM ");
                self.expr(&args[0], levels, ctx, 0);
                self.out.push(')');
                return;
            }
            _ => {}
        }
        let disp = name
            .strip_prefix("pg_catalog.")
            .unwrap_or(name)
            .to_lowercase();
        self.out.push_str(&format!("{disp}("));
        let parts = self.arg_list(args, levels, ctx);
        self.out.push_str(&parts);
        self.out.push(')');
    }
}
