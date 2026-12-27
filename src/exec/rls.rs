// v1.95: row-level security (PG19 rewrite/rowsecurity.c,
// utils/misc/rls.c `check_enable_rls`, commands/policy.c).
//
// Policies live on `storage::Table` (`policies`, `rls_enabled`,
// `rls_forced`) and are evaluated here:
//
// - Visibility (SELECT / UPDATE / DELETE target rows, and every
//   non-target table scan): the applicable policies for the command
//   form one security-qual group — permissive USING exprs OR together,
//   restrictive USING exprs AND on top; no applicable permissive
//   policy means default-deny (no row is visible). UPDATE/DELETE
//   targets whose statement requires SELECT perms (a WHERE clause or
//   RETURNING) AND a second group built from the SELECT policies
//   (rowsecurity.c). SELECT ... FOR UPDATE (need_prov scans) ANDs an
//   UPDATE group the same way.
// - New-row checks (INSERT / UPDATE / COPY FROM): WITH CHECK exprs
//   (falling back to USING) combine identically; a failure is 42501
//   "new row violates row-level security policy ...".
//
// Exemptions (check_enable_rls): BYPASSRLS roles and superusers
// always bypass; the table owner bypasses unless the table is FORCE
// ROW LEVEL SECURITY. When RLS would apply but the session's
// `row_security` GUC is off, the statement errors 42501 instead
// ("query would be affected by row-level security policy ..."). The
// GUC reaches exec through a statement-scoped thread-local installed
// by the server (the v1.94 extra_float_digits pattern), defaulting
// to on.
use super::*;
use crate::sql::{PolicyCmd, PolicyDef};
use std::cell::{Cell, RefCell};

thread_local! {
    /// Session `row_security` GUC for the statement being executed.
    static ROW_SECURITY: Cell<bool> = const { Cell::new(true) };
    /// The connection's session user (login role), installed by the
    /// server per statement; `current_user`/`current_role` read
    /// Q.role, `session_user` reads this (falling back to Q.role when
    /// unset, e.g. in unit tests).
    static SESSION_USER: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(crate) fn set_session_user(name: &str) {
    SESSION_USER.with(|s| *s.borrow_mut() = Some(name.to_string()));
}

thread_local! {
    /// v2.47: WHERE CURRENT OF resolution for the UPDATE / DELETE
    /// statement being executed: (table name, ctid page offset of the
    /// cursor's current row). Installed by the server after it
    /// validates the cursor (PG19 execCurrent.c semantics); the
    /// executor matches exactly that row.
    static CURRENT_OF_ROW: RefCell<Option<(String, u32)>> = const { RefCell::new(None) };
}

pub(crate) fn set_current_of_row(v: Option<(String, u32)>) {
    CURRENT_OF_ROW.with(|c| *c.borrow_mut() = v);
}

pub(crate) fn current_of_row() -> Option<(String, u32)> {
    CURRENT_OF_ROW.with(|c| c.borrow().clone())
}

thread_local! {
    /// v2.37: tables whose policy expressions are currently being
    /// evaluated on this thread (PG19 rewriteHandler.c `activeRIRs`).
    /// A policy qual that (transitively, including through views)
    /// scans a table already on the stack is infinite recursion:
    /// 42P17, PG's exact message. Sequential scans never nest, so
    /// ordinary self-joins and repeated scans of one RLS table in a
    /// single statement are unaffected.
    static POLICY_EVAL_TABLES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// RAII entry into policy-expression evaluation for `table`.
pub(crate) struct PolicyEvalGuard;

pub(crate) fn enter_policy_eval(table_name: &str) -> Result<PolicyEvalGuard, ExecError> {
    POLICY_EVAL_TABLES.with(|s| {
        let mut stack = s.borrow_mut();
        if stack.iter().any(|t| t == table_name) {
            return Err(exec_err(
                "42P17",
                format!(
                    "infinite recursion detected in policy for relation \"{}\"",
                    table_name
                ),
            ));
        }
        stack.push(table_name.to_string());
        Ok(PolicyEvalGuard)
    })
}

impl Drop for PolicyEvalGuard {
    fn drop(&mut self) {
        POLICY_EVAL_TABLES.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

thread_local! {
    /// v2.63: set while a WITH CHECK / USING-as-check group is being
    /// evaluated against a NEW row (INSERT/UPDATE candidate). PG19
    /// evaluates such quals with the candidate tuple's ctid still
    /// unassigned — ItemPointerSetInvalid, i.e. (InvalidBlockNumber,
    /// 0) = (4294967295, 0) (the rowsecurity suite's current_check_2
    /// policy comment states this explicitly). eval_ctid consults
    /// this flag when no provenance is in scope.
    static NEW_ROW_CTID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn set_new_row_ctid(on: bool) {
    NEW_ROW_CTID.with(|c| c.set(on));
}

pub(crate) fn new_row_ctid() -> bool {
    NEW_ROW_CTID.with(|c| c.get())
}

pub(crate) fn session_user_name(fallback: &str) -> String {
    SESSION_USER.with(|s| s.borrow().clone().unwrap_or_else(|| fallback.to_string()))
}

thread_local! {
    /// v1.96: per-statement GUC snapshot installed by the server for
    /// current_setting() (session.gucs + computed values like `role`).
    static CURRENT_SETTINGS: RefCell<std::collections::HashMap<String, String>> =
        RefCell::new(std::collections::HashMap::new());
}

pub fn set_current_settings(map: std::collections::HashMap<String, String>) {
    CURRENT_SETTINGS.with(|c| *c.borrow_mut() = map);
}

pub(crate) fn installed_guc(name: &str) -> Option<String> {
    CURRENT_SETTINGS.with(|c| c.borrow().get(name).cloned())
}

/// v2.37: set_config() writes into the statement-scoped snapshot so
/// current_setting() later in the same statement observes it.
pub(crate) fn set_installed_guc(name: &str, value: &str) {
    CURRENT_SETTINGS.with(|c| {
        c.borrow_mut().insert(name.to_string(), value.to_string());
    });
}

/// Install the session's `row_security` GUC for one statement
/// (server.rs calls this next to the extra_float_digits install).
pub fn set_row_security(on: bool) {
    ROW_SECURITY.with(|c| c.set(on));
}

pub(crate) fn row_security_on() -> bool {
    ROW_SECURITY.with(|c| c.get())
}

/// Whether RLS applies to `t` for `role` under this snapshot. When it
/// would apply but `row_security` is off, this raises PG19's 42501
/// instead of returning true (rls.c `check_enable_rls`).
pub(crate) fn rls_applies(
    eng: &Engine,
    ctx_snap: &Snapshot,
    ctx_own: u64,
    t: &Table,
    table_name: &str,
    role: &str,
) -> Result<bool, ExecError> {
    if !t.rls_enabled {
        return Ok(false);
    }
    // BYPASSRLS users (superusers included) always bypass.
    if crate::storage::role_bypassrls_snap(&eng.db, role, ctx_snap, ctx_own) {
        return Ok(false);
    }
    // Owners bypass unless FORCE ROW LEVEL SECURITY.
    if t.owner == role && !t.rls_forced {
        return Ok(false);
    }
    if !row_security_on() {
        return Err(exec_err(
            "42501",
            format!(
                "query would be affected by row-level security policy for table \"{}\"",
                table_name
            ),
        ));
    }
    Ok(true)
}

/// The policies of `t` applicable to `role` for command `cmd`
/// (policy.c / rowsecurity.c `get_policies_for_relation`): the policy's
/// command is ALL or `cmd`, and its TO list is PUBLIC (empty) or names
/// the role or one of its groups (role_closure is transitive).
fn applicable_policies<'t>(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    t: &'t Table,
    cmd: PolicyCmd,
    role: &str,
) -> Vec<&'t PolicyDef> {
    let closure = crate::storage::role_closure(&eng.db, role, snap, own);
    t.policies
        .iter()
        .filter(|p| {
            (p.cmd == PolicyCmd::All || p.cmd == cmd)
                && (p.roles.is_empty() || p.roles.iter().any(|r| closure.iter().any(|c| c == r)))
        })
        .collect()
}

/// Evaluate one policy-expr group against a row: (OR of permissive)
/// AND (AND of restrictive). `expr_of` picks USING or WITH CHECK per
/// policy. An empty permissive set is default-deny (false). A policy
/// whose picked expr is absent counts as `true` (PG19: a NULL qual is
/// unrestricted).
/// v2.37: PG19 evaluates a policy's qual against the policy's own
/// RTE — the row is addressable under the table's own (bare) name
/// regardless of the alias the query gave the table (parse analysis
/// binds policy vars to the RTE, not to the query's range table).
/// When the incoming binding uses a different qualifier, append a
/// hidden copy of the columns qualified by the bare table name so
/// whole-row (`t`) and qualified (`t.col`) references in policy
/// expressions resolve. Returns the (possibly augmented) pair.
fn policy_scope_augment<'a>(
    table_name: &str,
    schema: &'a [QCol],
    cells: &'a [Value],
) -> (std::borrow::Cow<'a, [QCol]>, std::borrow::Cow<'a, [Value]>) {
    let bare = table_name.rsplit('.').next().unwrap_or(table_name);
    if schema.iter().any(|c| c.qual == bare) {
        return (
            std::borrow::Cow::Borrowed(schema),
            std::borrow::Cow::Borrowed(cells),
        );
    }
    let mut s2: Vec<QCol> = schema.to_vec();
    for c in schema {
        let mut c2 = c.clone();
        c2.qual = bare.to_string();
        c2.hidden = true;
        s2.push(c2);
    }
    let mut v2: Vec<Value> = cells.to_vec();
    v2.extend_from_slice(cells);
    (std::borrow::Cow::Owned(s2), std::borrow::Cow::Owned(v2))
}

/// v2.47: does this policy expression reference a system column
/// (ctid / tableoid / xmin / xmax / cmin / cmax)? Such quals can
/// only be evaluated when the row's provenance is in scope.
fn expr_uses_syscol(e: &Expr) -> bool {
    let mut found = false;
    expr_walk(e, &mut |x| {
        if let Expr::Column { name, .. } = x {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "ctid" | "tableoid" | "xmin" | "xmax" | "cmin" | "cmax"
            ) {
                found = true;
            }
        }
    });
    found
}

/// v2.47: any policy on `t` whose USING / WITH CHECK expression
/// references a system column (see expr_uses_syscol).
pub(crate) fn table_policies_use_syscols(t: &Table) -> bool {
    t.policies.iter().any(|p| {
        p.using_expr.as_ref().is_some_and(|e| expr_uses_syscol(e))
            || p.check_expr.as_ref().is_some_and(|e| expr_uses_syscol(e))
    })
}

fn eval_group(
    q: &mut Q,
    table_name: &str,
    schema: &[QCol],
    cells: &[Value],
    policies: &[&PolicyDef],
    expr_of: impl Fn(&PolicyDef) -> Option<&Expr>,
    prov: Option<&[RowProv]>,
) -> Result<bool, ExecError> {
    let (schema2, cells2) = policy_scope_augment(table_name, schema, cells);
    let frame = Scope {
        schema: &schema2,
        row: &cells2,
        // v2.47: provenance in scope so policy quals may reference
        // system columns (PG19 evaluates quals on the full tuple).
        prov,
    };
    let scopes = [frame];
    let mut any_permissive = false;
    let mut permissive_ok = false;
    for p in policies.iter().filter(|p| p.permissive) {
        any_permissive = true;
        let v = match expr_of(p) {
            Some(e) => check_bool(eval_expr(q, &scopes, e)?, "policy")?,
            None => true,
        };
        if v {
            permissive_ok = true;
        }
    }
    if !any_permissive || !permissive_ok {
        return Ok(false);
    }
    for p in policies.iter().filter(|p| !p.permissive) {
        let v = match expr_of(p) {
            Some(e) => check_bool(eval_expr(q, &scopes, e)?, "policy")?,
            None => true,
        };
        if !v {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Filter `rows` (already MVCC-visible) through the USING groups for
/// `cmds` on table `t`. Each command contributes one ANDed group.
/// `t` is the table the rows came from (for a partitioned parent, the
/// parent — PG19 applies the parent's policies to its partitions).
/// v2.63: the role RLS is applied for at this scan — inside a
/// (non-security-invoker) view expansion, PG applies the view's
/// internal relations' policies for the VIEW OWNER (the RTE
/// checkAsUser), not the invoking role. View expansion installs
/// that owner in `priv_role_override` (join.rs build_source).
pub(crate) fn rls_eff_role<'q>(q: &'q Q<'_, '_>) -> &'q str {
    q.priv_role_override.as_deref().unwrap_or(q.role)
}

pub(crate) fn rls_filter_qrows(
    q: &mut Q,
    t: &Table,
    table_name: &str,
    cmds: &[PolicyCmd],
    schema: &[QCol],
    rows: Vec<QRow>,
) -> Result<Vec<QRow>, ExecError> {
    let role = rls_eff_role(q);
    if !rls_applies(q.eng, q.snap, q.own, t, table_name, role)? {
        return Ok(rows);
    }
    let _policy_guard = enter_policy_eval(table_name)?;
    let groups: Vec<Vec<&PolicyDef>> = cmds
        .iter()
        .map(|c| applicable_policies(q.eng, q.snap, q.own, t, *c, role))
        .collect();
    let mut out = Vec::new();
    for row in rows {
        let mut keep = true;
        for g in &groups {
            // v2.47: hand the row's provenance to the qual
            // evaluation (system-column references in policies).
            let prov = if row.prov.is_empty() {
                None
            } else {
                Some(row.prov.as_slice())
            };
            if !eval_group(
                q,
                table_name,
                schema,
                &row.cells,
                g,
                |p| p.using_expr.as_ref(),
                prov,
            )? {
                keep = false;
                break;
            }
        }
        if keep {
            out.push(row);
        }
    }
    Ok(out)
}

/// Precomputes the statement-invariant part of the UPDATE/DELETE
/// target-visibility check: whether RLS applies at all, and (if so)
/// the applicable-policy groups for each of `cmds`. `q.role`/`q.snap`/
/// `q.own`/`t` do not change across the rows of one statement, so
/// callers compute this once before their per-row loop instead of
/// repeating `rls_applies` (a role lookup) and `applicable_policies`
/// (a role-membership closure walk) on every candidate row.  `None`
/// means RLS does not apply: every row is visible.
pub(crate) fn rls_visibility_groups<'t>(
    q: &mut Q,
    t: &'t Table,
    table_name: &str,
    cmds: &[PolicyCmd],
) -> Result<Option<Vec<Vec<&'t PolicyDef>>>, ExecError> {
    let role = rls_eff_role(q);
    if !rls_applies(q.eng, q.snap, q.own, t, table_name, role)? {
        return Ok(None);
    }
    Ok(Some(
        cmds.iter()
            .map(|c| applicable_policies(q.eng, q.snap, q.own, t, *c, role))
            .collect(),
    ))
}

/// Row-visibility test for one row against pre-computed USING groups
/// from [`rls_visibility_groups`] (used by UPDATE/DELETE target
/// collection in dml.rs, which builds its own Q).
pub(crate) fn rls_row_visible(
    q: &mut Q,
    table_name: &str,
    schema: &[QCol],
    cells: &[Value],
    groups: &[Vec<&PolicyDef>],
    prov: Option<RowProv>,
) -> Result<bool, ExecError> {
    let _policy_guard = enter_policy_eval(table_name)?;
    let prov_slice: &[RowProv] = match &prov {
        Some(p) => std::slice::from_ref(p),
        None => &[],
    };
    let prov_opt = if prov.is_some() {
        Some(prov_slice)
    } else {
        None
    };
    for g in groups {
        if !eval_group(
            q,
            table_name,
            schema,
            cells,
            g,
            |p| p.using_expr.as_ref(),
            prov_opt,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Evaluate the USING group of `cmd` as a WITH CHECK against `cells`
/// (ON CONFLICT's existing-row test, PG19 WCO_RLS_CONFLICT_CHECK):
/// an invisible existing row is an error, not a silent skip.
pub(crate) fn rls_check_using_as_check(
    q: &mut Q,
    t: &Table,
    table_name: &str,
    cmd: PolicyCmd,
    schema: &[QCol],
    cells: &[Value],
) -> Result<(), ExecError> {
    if !rls_applies(q.eng, q.snap, q.own, t, table_name, q.role)? {
        return Ok(());
    }
    let group = applicable_policies(q.eng, q.snap, q.own, t, cmd, q.role);
    check_one_group(q, t, table_name, &group, schema, cells, true, |p| {
        p.using_expr.as_ref()
    })
}

/// WITH CHECK validation for one new row (INSERT/UPDATE/COPY).
/// `cmd` is Insert or Update. When `also_select` (RETURNING present),
/// the SELECT policies' USING exprs form an additional check group
/// (rowsecurity.c). `conflict_flavor` selects the ON CONFLICT error
/// text ("(USING expression)").
pub(crate) fn rls_check_new_row(
    q: &mut Q,
    t: &Table,
    table_name: &str,
    cmd: PolicyCmd,
    also_select: bool,
    conflict_flavor: bool,
    schema: &[QCol],
    cells: &[Value],
) -> Result<(), ExecError> {
    if !rls_applies(q.eng, q.snap, q.own, t, table_name, q.role)? {
        return Ok(());
    }
    // Group 1: the command's own policies, WITH CHECK (fallback USING).
    let group = applicable_policies(q.eng, q.snap, q.own, t, cmd, q.role);
    check_one_group(
        q,
        t,
        table_name,
        &group,
        schema,
        cells,
        conflict_flavor,
        |p| p.check_expr.as_ref().or(p.using_expr.as_ref()),
    )?;
    // Group 2: SELECT policies as checks (RETURNING requires the new
    // row to remain visible).
    if also_select {
        let sel = applicable_policies(q.eng, q.snap, q.own, t, PolicyCmd::Select, q.role);
        check_one_group(
            q,
            t,
            table_name,
            &sel,
            schema,
            cells,
            conflict_flavor,
            |p| p.using_expr.as_ref(),
        )?;
    }
    Ok(())
}

fn check_one_group(
    q: &mut Q,
    _t: &Table,
    table_name: &str,
    policies: &[&PolicyDef],
    schema: &[QCol],
    cells: &[Value],
    conflict_flavor: bool,
    expr_of: impl Fn(&PolicyDef) -> Option<&Expr>,
) -> Result<(), ExecError> {
    let _policy_guard = enter_policy_eval(table_name)?;
    // v2.63: these quals run against a candidate (new) row — its
    // ctid is the invalid (4294967295, 0) until PG assigns one.
    let prev_new_row_ctid = new_row_ctid();
    set_new_row_ctid(true);
    let r = check_one_group_inner(
        q,
        table_name,
        policies,
        schema,
        cells,
        conflict_flavor,
        expr_of,
    );
    set_new_row_ctid(prev_new_row_ctid);
    r
}

fn check_one_group_inner(
    q: &mut Q,
    table_name: &str,
    policies: &[&PolicyDef],
    schema: &[QCol],
    cells: &[Value],
    conflict_flavor: bool,
    expr_of: impl Fn(&PolicyDef) -> Option<&Expr>,
) -> Result<(), ExecError> {
    let (schema2, cells2) = policy_scope_augment(table_name, schema, cells);
    let frame = Scope {
        schema: &schema2,
        row: &cells2,
        prov: None,
    };
    let scopes = [frame];
    let permissives: Vec<&&PolicyDef> = policies.iter().filter(|p| p.permissive).collect();
    let fail = |name: Option<&str>| -> ExecError {
        let msg = match (name, conflict_flavor) {
            (Some(n), true) => format!(
                "new row violates row-level security policy \"{}\" (USING expression) for table \"{}\"",
                n, table_name
            ),
            (Some(n), false) => format!(
                "new row violates row-level security policy \"{}\" for table \"{}\"",
                n, table_name
            ),
            (None, true) => format!(
                "new row violates row-level security policy (USING expression) for table \"{}\"",
                table_name
            ),
            (None, false) => format!(
                "new row violates row-level security policy for table \"{}\"",
                table_name
            ),
        };
        exec_err("42501", msg)
    };
    if permissives.is_empty() {
        return Err(fail(None));
    }
    let mut ok = false;
    for p in &permissives {
        let v = match expr_of(p) {
            Some(e) => check_bool(eval_expr(q, &scopes, e)?, "policy")?,
            None => true,
        };
        if v {
            ok = true;
            break;
        }
    }
    if !ok {
        // Name the policy when exactly one permissive policy was in
        // play (PG19 names the failing WCO's policy).
        let name = if permissives.len() == 1 {
            Some(permissives[0].name.as_str())
        } else {
            None
        };
        return Err(fail(name));
    }
    for p in policies.iter().filter(|p| !p.permissive) {
        let v = match expr_of(p) {
            Some(e) => check_bool(eval_expr(q, &scopes, e)?, "policy")?,
            None => true,
        };
        if !v {
            return Err(fail(Some(p.name.as_str())));
        }
    }
    Ok(())
}

/// v2.47: does any SELECT policy apply to this role on this table?
/// Used by the ON CONFLICT DO UPDATE new-row check to decide
/// whether the SELECT-policy WCO group participates at all.
pub(crate) fn has_applicable_select_policy(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    t: &Table,
    role: &str,
) -> bool {
    !applicable_policies(eng, snap, own, t, PolicyCmd::Select, role).is_empty()
}

/// rls_check_using_as_check for callers holding a StmtCtx.
pub(crate) fn rls_check_using_as_check_ctx(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    t: &Table,
    table_name: &str,
    cmd: PolicyCmd,
    schema: &[QCol],
    cells: &[Value],
) -> Result<(), ExecError> {
    if !rls_applies(eng, ctx.snap, ctx.own, t, table_name, ctx.role)? {
        return Ok(());
    }
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: ctx.read_only,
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
        write: Some(qwrite_from_ctx(
            &mut *ctx.writes,
            ctx.write_xid,
            ctx.level,
            ctx.default_toast_compression,
        )),
    };
    rls_check_using_as_check(&mut q, t, table_name, cmd, schema, cells)
}

/// rls_check_new_row for callers holding a StmtCtx (INSERT/COPY in
/// dml.rs): builds a Q from the statement context.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rls_check_new_row_ctx(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    t: &Table,
    table_name: &str,
    cmd: PolicyCmd,
    also_select: bool,
    conflict_flavor: bool,
    schema: &[QCol],
    cells: &[Value],
) -> Result<(), ExecError> {
    if !rls_applies(eng, ctx.snap, ctx.own, t, table_name, ctx.role)? {
        return Ok(());
    }
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: ctx.read_only,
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
        write: Some(qwrite_from_ctx(
            &mut *ctx.writes,
            ctx.write_xid,
            ctx.level,
            ctx.default_toast_compression,
        )),
    };
    rls_check_new_row(
        &mut q,
        t,
        table_name,
        cmd,
        also_select,
        conflict_flavor,
        schema,
        cells,
    )
}

/// v2.02: MERGE per-action USING check (PG19 WCO_RLS_MERGE_UPDATE_CHECK
/// / WCO_RLS_MERGE_DELETE_CHECK, rowsecurity.c + nodeModifyTable.c):
/// once a WHEN clause for an UPDATE or DELETE action fires on a target
/// row, the action command's USING group is checked against the
/// EXISTING row as a WithCheckOption — a failure is an error 42501
/// "target row violates row-level security policy ... (USING
/// expression)", never a silent skip (unlike plain UPDATE/DELETE,
/// where the same group filters). Permissive policies combine (no
/// policy name in the message, per execMain.c); a failing restrictive
/// policy is named.
pub(crate) fn rls_check_merge_using(
    q: &mut Q,
    t: &Table,
    table_name: &str,
    cmd: PolicyCmd,
    schema: &[QCol],
    cells: &[Value],
) -> Result<(), ExecError> {
    if !rls_applies(q.eng, q.snap, q.own, t, table_name, q.role)? {
        return Ok(());
    }
    let _policy_guard = enter_policy_eval(table_name)?;
    let group = applicable_policies(q.eng, q.snap, q.own, t, cmd, q.role);
    let fail = |name: Option<&str>| -> ExecError {
        let msg = match name {
            Some(n) => format!(
                "target row violates row-level security policy \"{}\" (USING expression) for table \"{}\"",
                n, table_name
            ),
            None => format!(
                "target row violates row-level security policy (USING expression) for table \"{}\"",
                table_name
            ),
        };
        exec_err("42501", msg)
    };
    let (schema2, cells2) = policy_scope_augment(table_name, schema, cells);
    let frame = Scope {
        schema: &schema2,
        row: &cells2,
        prov: None,
    };
    let scopes = [frame];
    let permissives: Vec<&&PolicyDef> = group.iter().filter(|p| p.permissive).collect();
    if permissives.is_empty() {
        return Err(fail(None));
    }
    let mut ok = false;
    for p in &permissives {
        let v = match p.using_expr.as_ref() {
            Some(e) => check_bool(eval_expr(q, &scopes, e)?, "policy")?,
            None => true,
        };
        if v {
            ok = true;
            break;
        }
    }
    if !ok {
        return Err(fail(None));
    }
    for p in group.iter().filter(|p| !p.permissive) {
        let v = match p.using_expr.as_ref() {
            Some(e) => check_bool(eval_expr(q, &scopes, e)?, "policy")?,
            None => true,
        };
        if !v {
            return Err(fail(Some(p.name.as_str())));
        }
    }
    Ok(())
}

/// rls_check_merge_using for callers holding a StmtCtx (MERGE).
pub(crate) fn rls_check_merge_using_ctx(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    t: &Table,
    table_name: &str,
    cmd: PolicyCmd,
    schema: &[QCol],
    cells: &[Value],
) -> Result<(), ExecError> {
    if !rls_applies(eng, ctx.snap, ctx.own, t, table_name, ctx.role)? {
        return Ok(());
    }
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: ctx.read_only,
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
        write: Some(qwrite_from_ctx(
            &mut *ctx.writes,
            ctx.write_xid,
            ctx.level,
            ctx.default_toast_compression,
        )),
    };
    rls_check_merge_using(&mut q, t, table_name, cmd, schema, cells)
}

// ---------------------------------------------------------------------------
// Policy DDL (commands/policy.c). Mutations stage through
// commit_table_version, exactly like CREATE/DROP TRIGGER.
// ---------------------------------------------------------------------------

/// Resolve the target table for policy DDL: 42P01 when missing, 42809
/// when the name is a view (policy.c: "\"%s\" is not a table").
fn policy_target_table(eng: &Engine, ctx: &StmtCtx, table: &str) -> Result<Table, ExecError> {
    if let Some(t) = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
    {
        return Ok(t.clone());
    }
    if eng.db.find_view(table, ctx.snap, ctx.own).is_some() {
        return Err(exec_err("42809", format!("\"{}\" is not a table", table)));
    }
    Err(exec_err(
        "42P01",
        format!("relation \"{}\" does not exist", table),
    ))
}

/// Validate a policy's TO roles exist (policy.c: 42704) and the
/// command/expression-shape rules (42601).
fn validate_policy_shape(
    eng: &Engine,
    ctx: &StmtCtx,
    cmd: PolicyCmd,
    roles: &[String],
    using_expr: &Option<Expr>,
    check_expr: &Option<Expr>,
    alter: bool,
) -> Result<(), ExecError> {
    for r in roles {
        if eng.db.find_role(r, ctx.snap, ctx.own).is_none() {
            return Err(exec_err("42704", format!("role \"{}\" does not exist", r)));
        }
    }
    // v2.37: PG19 rejects aggregates and window functions in policy
    // expressions at CREATE/ALTER POLICY (rewriteHandler via
    // checkExprHasAgg / window walker over the qual).
    for e in [using_expr, check_expr].into_iter().flatten() {
        if crate::exec::contains_agg(e) {
            return Err(exec_err(
                "42803",
                "aggregate functions are not allowed in policy expressions".to_string(),
            ));
        }
        if crate::exec::contains_window(e) {
            return Err(exec_err(
                "42P20",
                "window functions are not allowed in policy expressions".to_string(),
            ));
        }
    }
    match cmd {
        PolicyCmd::Insert => {
            if using_expr.is_some() {
                return Err(exec_err(
                    "42601",
                    "only WITH CHECK expression allowed for INSERT".to_string(),
                ));
            }
        }
        PolicyCmd::Select | PolicyCmd::Delete => {
            if check_expr.is_some() {
                return Err(if alter {
                    exec_err(
                        "42601",
                        "only USING expression allowed for SELECT, DELETE".to_string(),
                    )
                } else {
                    exec_err(
                        "42601",
                        "WITH CHECK cannot be applied to SELECT or DELETE".to_string(),
                    )
                });
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn exec_create_policy(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    table: &str,
    permissive: bool,
    cmd: PolicyCmd,
    roles: &[String],
    using_expr: &Option<Expr>,
    check_expr: &Option<Expr>,
    using_sql: &Option<String>,
    check_sql: &Option<String>,
) -> Result<ExecResult, ExecError> {
    require_table_owner(eng, ctx, table)?;
    // v1.96: USAGE on cast targets in USING / WITH CHECK (PG19).
    if let Some(e) = using_expr {
        check_expr_cast_usages(eng, ctx, e)?;
    }
    if let Some(e) = check_expr {
        check_expr_cast_usages(eng, ctx, e)?;
    }
    let t = policy_target_table(eng, ctx, table)?;
    validate_policy_shape(eng, ctx, cmd, roles, using_expr, check_expr, false)?;
    if t.policies.iter().any(|p| p.name == name) {
        return Err(exec_err(
            "42710",
            format!("policy \"{}\" for table \"{}\" already exists", name, table),
        ));
    }
    let prev = t.clone();
    let mut next = t;
    next.policies.push(PolicyDef {
        name: name.to_string(),
        permissive,
        cmd,
        roles: roles.to_vec(),
        using_expr: using_expr.clone(),
        check_expr: check_expr.clone(),
        using_sql: using_sql.clone(),
        check_sql: check_sql.clone(),
    });
    commit_table_version(eng, ctx, table, prev, next);
    Ok(ExecResult::Command {
        tag: "CREATE POLICY".to_string(),
    })
}

pub(crate) fn exec_alter_policy(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    table: &str,
    rename_to: &Option<String>,
    roles: &Option<Vec<String>>,
    using_expr: &Option<Expr>,
    check_expr: &Option<Expr>,
    using_sql: &Option<String>,
    check_sql: &Option<String>,
    has_using: bool,
    has_check: bool,
) -> Result<ExecResult, ExecError> {
    require_table_owner(eng, ctx, table)?;
    if let Some(e) = using_expr {
        check_expr_cast_usages(eng, ctx, e)?;
    }
    if let Some(e) = check_expr {
        check_expr_cast_usages(eng, ctx, e)?;
    }
    let t = policy_target_table(eng, ctx, table)?;
    let idx = t
        .policies
        .iter()
        .position(|p| p.name == name)
        .ok_or_else(|| {
            exec_err(
                "42704",
                format!("policy \"{}\" for table \"{}\" does not exist", name, table),
            )
        })?;
    let prev = t.clone();
    let mut next = t;
    if let Some(new_name) = rename_to {
        if next.policies.iter().any(|p| p.name == *new_name) {
            return Err(exec_err(
                "42710",
                format!(
                    "policy \"{}\" for table \"{}\" already exists",
                    new_name, table
                ),
            ));
        }
        next.policies[idx].name = new_name.clone();
    } else {
        let pol = &next.policies[idx];
        let eff_using = if has_using {
            using_expr.clone()
        } else {
            pol.using_expr.clone()
        };
        let eff_check = if has_check {
            check_expr.clone()
        } else {
            pol.check_expr.clone()
        };
        let eff_roles = roles.clone().unwrap_or_else(|| pol.roles.clone());
        validate_policy_shape(eng, ctx, pol.cmd, &eff_roles, &eff_using, &eff_check, true)?;
        let pol = &mut next.policies[idx];
        pol.roles = eff_roles;
        pol.using_expr = eff_using;
        pol.check_expr = eff_check;
        if has_using {
            pol.using_sql = using_sql.clone();
        }
        if has_check {
            pol.check_sql = check_sql.clone();
        }
    }
    commit_table_version(eng, ctx, table, prev, next);
    Ok(ExecResult::Command {
        tag: "ALTER POLICY".to_string(),
    })
}

pub(crate) fn exec_drop_policy(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    table: &str,
    if_exists: bool,
) -> Result<ExecResult, ExecError> {
    require_table_owner(eng, ctx, table)?;
    // PG19: DROP POLICY on a missing table is 42P01 even with IF EXISTS
    // (IF EXISTS covers the policy, not the relation).
    let t = policy_target_table(eng, ctx, table)?;
    if !t.policies.iter().any(|p| p.name == name) {
        if if_exists {
            ctx.notices.push(format!(
                "policy \"{}\" for table \"{}\" does not exist, skipping",
                name, table
            ));
            return Ok(ExecResult::Command {
                tag: "DROP POLICY".to_string(),
            });
        }
        return Err(exec_err(
            "42704",
            format!("policy \"{}\" for table \"{}\" does not exist", name, table),
        ));
    }
    let prev = t.clone();
    let mut next = t;
    next.policies.retain(|p| p.name != name);
    commit_table_version(eng, ctx, table, prev, next);
    Ok(ExecResult::Command {
        tag: "DROP POLICY".to_string(),
    })
}

/// v2.37: does this policy qual SQL reference relation `bare` as a
/// FROM/JOIN target? Token-level scan of the stored qual text —
/// PG19 records the same fact in pg_depend at parse-analysis time
/// (find_expr_references_walker over the qual's range table).
pub(crate) fn qual_references_rel(sql: &str, bare: &str) -> bool {
    let Ok(toks) = crate::sql::tokenize(sql) else {
        return false;
    };
    let mut i = 0;
    while i < toks.len() {
        if let crate::sql::Token::Ident(w) = &toks[i] {
            if w == "from" || w == "join" {
                // Exactly one dotted name: Ident (Dot Ident)* — an
                // alias or following keyword is NOT part of it.
                let mut j = i + 1;
                let mut last: Option<&str> = None;
                if j < toks.len() {
                    if let crate::sql::Token::Ident(n) | crate::sql::Token::QIdent(n) = &toks[j] {
                        last = Some(n);
                        j += 1;
                        while j + 1 < toks.len() && toks[j] == crate::sql::Token::Dot {
                            if let crate::sql::Token::Ident(n) | crate::sql::Token::QIdent(n) =
                                &toks[j + 1]
                            {
                                last = Some(n);
                            }
                            j += 2;
                        }
                    }
                }
                if last == Some(bare) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// v2.37: (table, policy) pairs whose quals reference relation
/// `target` — the pg_depend edges PG19 checks on DROP TABLE / DROP
/// VIEW: RESTRICT fails 2BP01, CASCADE drops the policies. The
/// target's own policies are excluded (they die with the relation).
pub(crate) fn policies_referencing_rel(
    eng: &Engine,
    ctx: &StmtCtx,
    target: &str,
) -> Vec<(String, String)> {
    let bare = target.rsplit('.').next().unwrap_or(target);
    let mut out = Vec::new();
    for tname in eng.db.tables.keys() {
        if tname.rsplit('.').next().unwrap_or(tname) == bare {
            continue;
        }
        let Some(t) = eng
            .db
            .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
        else {
            continue;
        };
        for p in &t.policies {
            let hit = [p.using_sql.as_deref(), p.check_sql.as_deref()]
                .into_iter()
                .flatten()
                .any(|sql| qual_references_rel(sql, bare));
            if hit {
                out.push((tname.clone(), p.name.clone()));
            }
        }
    }
    out
}

/// v2.37: remove a policy without the DROP POLICY ownership checks
/// (CASCADE drops from DROP TABLE / DROP VIEW drive it).
pub(crate) fn drop_policy_internal(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    policy: &str,
) -> Result<(), ExecError> {
    let Some(t) = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(());
    };
    if !t.policies.iter().any(|p| p.name == policy) {
        return Ok(());
    }
    let prev = t.clone();
    let mut next = t;
    next.policies.retain(|p| p.name != policy);
    commit_table_version(eng, ctx, table, prev, next);
    Ok(())
}

/// v1.95: ALTER TABLE {ENABLE|DISABLE|FORCE|NO FORCE} ROW LEVEL
/// SECURITY. Exactly one of `enabled` / `forced` is Some.
pub(crate) fn alter_set_rls(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    enabled: Option<bool>,
    forced: Option<bool>,
) -> Result<ExecResult, ExecError> {
    let t = policy_target_table(eng, ctx, name)?;
    let mut next = t;
    if let Some(e) = enabled {
        next.rls_enabled = e;
    }
    if let Some(f) = forced {
        next.rls_forced = f;
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}
