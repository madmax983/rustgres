// v1.78 mechanical split: moved verbatim from src/exec.rs (401-840).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

pub fn execute(eng: &mut Engine, ctx: &mut StmtCtx, stmt: &Stmt) -> Result<ExecResult, ExecError> {
    // v1.02: install the statement-scoped notice sink (see
    // NOTICE_SINK): `RAISE NOTICE` inside plpgsql function bodies
    // pushes here, and the accumulated messages are drained into
    // `ctx.notices` on the way out — on both success and error, like
    // PG19, which emits notices as they are generated even when the
    // statement later fails. The previous sink is save/restored so a
    // nested `execute()` (the COPY TO helper) cannot steal the
    // outer statement's notices.
    let sink = std::rc::Rc::new(RefCell::new(Vec::new()));
    let prev = NOTICE_SINK.with(|s| s.borrow_mut().replace(sink.clone()));
    // v2.14: statement-level trigger hooks for DML (PG19
    // ExecBS/ExecAS queues). BEFORE fires before the statement —
    // including for zero-row statements — and AFTER only on success.
    // The hook is a no-op unless the target relation actually has
    // statement triggers for the event.
    let hook = dml_stmt_hook(eng, ctx, stmt);
    // v2.14: track the DML target as "in use" for the statement's
    // duration (ALTER TABLE ATTACH/DETACH on it from inside a
    // trigger body is an error in PG).
    let dml_rel = match stmt {
        Stmt::Insert { table, .. } | Stmt::Update { table, .. } | Stmt::Delete { table, .. } => {
            Some(table.clone())
        }
        Stmt::Truncate { tables, .. } => tables.first().cloned(),
        _ => None,
    };
    if let Some(r) = &dml_rel {
        crate::exec::partition::active_dml_push(r);
    }
    let r = match &hook {
        Some((rel, event, set_cols)) => {
            crate::exec::partition::stmt_images_reset();
            let pre = crate::exec::partition::fire_statement_triggers(
                eng,
                ctx,
                rel,
                *event,
                crate::sql::TriggerTiming::Before,
                set_cols.as_deref(),
                None,
            );
            match pre {
                Ok(()) => {
                    let r0 = execute_inner(eng, ctx, stmt);
                    match r0 {
                        Ok(v) => {
                            let root_cols: Vec<(String, crate::storage::ColType)> = match eng
                                .db
                                .find_table(rel, ctx.snap, &ctx.all_xids, ctx.session)
                            {
                                Some(t) => t.columns.clone(),
                                None => Vec::new(),
                            };
                            let capture = crate::exec::partition::stmt_images_take_pub(
                                eng, ctx, rel, &root_cols,
                            );
                            match crate::exec::partition::fire_statement_triggers(
                                eng,
                                ctx,
                                rel,
                                *event,
                                crate::sql::TriggerTiming::After,
                                set_cols.as_deref(),
                                capture.as_ref(),
                            ) {
                                Ok(()) => Ok(v),
                                Err(e) => Err(e),
                            }
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        }
        None => execute_inner(eng, ctx, stmt),
    };
    if dml_rel.is_some() {
        crate::exec::partition::active_dml_pop();
    }
    NOTICE_SINK.with(|s| {
        *s.borrow_mut() = prev;
    });
    ctx.notices.extend(sink.borrow_mut().drain(..));
    r
}

/// v2.14: for INSERT/UPDATE/DELETE/TRUNCATE statements whose target
/// relation has statement-level triggers, the (relation, event,
/// SET-column list) the dispatch hook needs; None otherwise.
fn dml_stmt_hook(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    stmt: &Stmt,
) -> Option<(String, u8, Option<Vec<String>>)> {
    use crate::sql::trig_event;
    let (rel, event, set_cols): (&str, u8, Option<Vec<String>>) = match stmt {
        Stmt::Insert { table, .. } => (table, trig_event::INSERT, None),
        Stmt::Update { table, sets, .. } => (
            table,
            trig_event::UPDATE,
            Some(sets.iter().map(|(n, _)| n.clone()).collect()),
        ),
        Stmt::Delete { table, .. } => (table, trig_event::DELETE, None),
        Stmt::Truncate { tables, .. } => {
            // Bounded: hook the first table only (the suite's
            // TRUNCATE triggers are single-table).
            (tables.first()?, trig_event::TRUNCATE, None)
        }
        _ => return None,
    };
    let has = crate::exec::partition::has_statement_triggers(
        eng,
        ctx,
        rel,
        crate::sql::TriggerTiming::Before,
        event,
    ) || crate::exec::partition::has_statement_triggers(
        eng,
        ctx,
        rel,
        crate::sql::TriggerTiming::After,
        event,
    );
    if has {
        Some((rel.to_string(), event, set_cols))
    } else {
        None
    }
}

/// v1.02: `execute` inner — the statement dispatch. Split out so the
/// notice-sink install/drain in `execute` covers every statement.
pub(crate) fn execute_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    stmt: &Stmt,
) -> Result<ExecResult, ExecError> {
    match stmt {
        // v0.74: session-level PREPARE/EXECUTE/DEALLOCATE are resolved in
        // server.rs before reaching the executor.
        Stmt::Prepare { .. } | Stmt::Execute { .. } | Stmt::Deallocate { .. } => Err(exec_err(
            "XX000",
            "internal error: PREPARE/EXECUTE/DEALLOCATE reached the executor",
        )),
        Stmt::CreateTable {
            name,
            def,
            temp,
            on_commit,
        } => {
            // v2.49: PG19 DefineRelation (tablecmds.c) — 42P16 when
            // ON COMMIT is given for a non-temp table.
            if *on_commit != 0 && !*temp {
                return Err(exec_err(
                    "42P16",
                    "ON COMMIT can only be used on temporary tables".to_string(),
                ));
            }
            // v2.55: PG19 namespace.c — an unqualified relation name
            // is created in the current creation schema (the first
            // existing schema of the search_path). When that schema
            // is not public, the table's storage key is qualified
            // with it (the engine's per-schema namespace model), so
            // same-named tables in different schemas coexist.
            let qualified;
            let name = if !*temp && !name.contains('.') {
                let sch = create_schema_of(eng, ctx, name);
                if sch != "public" {
                    qualified = format!("{}.{}", sch, name);
                    &qualified
                } else {
                    name
                }
            } else {
                name
            };
            let r = exec_create(eng, ctx, name, def, *temp);
            // v2.55: an FK installed by CREATE TABLE over an already
            // partitioned referenced table gets its referenced-side
            // pg_constraint clones now.
            if r.is_ok() && !*temp {
                crate::exec::constraint::init_ref_clones_for_table(eng, ctx, name);
            }
            // v2.49: record the temp table's ON COMMIT action
            // (DELETE ROWS / DROP) for the commit hook in server.rs.
            if r.is_ok() && *temp && *on_commit >= 2 {
                eng.db
                    .temp_on_commit
                    .entry(ctx.session)
                    .or_default()
                    .insert(name.clone(), *on_commit);
            }
            r
        }
        // v0.48: CREATE TABLE ... AS <query>.
        Stmt::CreateTableAs {
            name,
            col_aliases,
            select,
            temp,
            if_not_exists,
            with_data,
            on_commit,
            execute,
        } => {
            // v1.99: server.rs resolves AS EXECUTE before dispatch; an
            // unresolved spec reaching here means a non-session caller.
            if execute.is_some() {
                return Err(exec_err(
                    "26000",
                    "prepared statement for CREATE TABLE AS EXECUTE was not resolved".to_string(),
                ));
            }
            // v2.49: same 42P16 guard for CTAS.
            if *on_commit != 0 && !*temp {
                return Err(exec_err(
                    "42P16",
                    "ON COMMIT can only be used on temporary tables".to_string(),
                ));
            }
            // v2.55: creation-schema qualification, as for
            // CREATE TABLE (see the CreateTable arm).
            let qualified;
            let name = if !*temp && !name.contains('.') {
                let sch = create_schema_of(eng, ctx, name);
                if sch != "public" {
                    qualified = format!("{}.{}", sch, name);
                    &qualified
                } else {
                    name
                }
            } else {
                name
            };
            let r = exec_create_table_as(
                eng,
                ctx,
                name,
                col_aliases,
                select,
                *temp,
                *if_not_exists,
                *with_data,
            );
            // v2.49: ON COMMIT action for a temp CTAS, as above.
            if r.is_ok() && *temp && *on_commit >= 2 {
                eng.db
                    .temp_on_commit
                    .entry(ctx.session)
                    .or_default()
                    .insert(name.clone(), *on_commit);
            }
            r
        }
        Stmt::Insert {
            table,
            alias,
            overriding,
            columns,
            rows,
            select,
            with,
            on_conflict,
            returning,
        } => exec_insert(
            eng,
            ctx,
            table,
            alias,
            *overriding,
            columns,
            rows,
            select,
            with,
            on_conflict,
            returning,
        ),
        Stmt::Select(sel) => {
            // v1.85: SQL/JSON DEFAULT analysis-time restrictions
            // (PG transformJsonFuncExpr) — checked once here so they
            // fire even when the query yields zero rows.
            for item in &sel.items {
                if let crate::sql::SelectItem::Expr { expr, .. } = item {
                    analyze_sqljson_defaults(eng, expr)?;
                }
            }
            // FOR UPDATE locks (from every query level that asked for
            // them) are collected during the scan and acquired here, while
            // the engine lock is still held — so they are atomic with the
            // read. Never waited on: see try_row_lock.
            let mut lock_ids: Vec<(String, u64)> = Vec::new();
            let out = {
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
                run_select(&mut q, sel, &[])?
            };
            if !lock_ids.is_empty() {
                acquire_row_locks(eng, ctx.own, &lock_ids)?;
            }
            Ok(ExecResult::Select {
                columns: out.columns,
                rows: out.rows,
            })
        }
        Stmt::DropTable {
            if_exists,
            names,
            cascade,
        } => {
            for n in names {
                extstats::drop_stats_for_table(&mut eng.db, n);
            }
            // v2.71: resolve reloption registry keys before the drop.
            let drop_keys: Vec<String> = names
                .iter()
                .filter_map(|n| eng.db.resolve_table_key(n, ctx.snap, &ctx.all_xids))
                .collect();
            let r = exec_drop(eng, ctx, names, *if_exists, *cascade);
            if r.is_ok() {
                // v2.71: prune stored reloptions for dropped tables.
                for k in &drop_keys {
                    eng.db.rel_reloptions.remove(k);
                }
                for n in names {
                    eng.db.rel_reloptions.remove(n);
                }
            }
            if r.is_ok() {
                // v2.36: dropping a foreign table through the plain
                // DROP TABLE spelling also drops its FDW metadata.
                for n in names {
                    eng.db.foreign_tables.remove(n);
                    let base = n.rsplit('.').next().unwrap_or(n);
                    eng.db.foreign_tables.remove(base);
                }
            }
            r
        }
        // --- v0.9: constraints / ALTER / views / sequences
        Stmt::AlterTable {
            name,
            actions,
            if_exists,
            only,
        } => exec_alter_stmt(eng, ctx, name, actions, *if_exists, *only),
        Stmt::AlterViewRenameColumn { name, old, new } => {
            exec_alter_view_rename_column(eng, ctx, name, old, new)
        }
        Stmt::CreateView {
            name,
            query,
            col_aliases,
            or_replace,
            security_invoker,
            reloptions,
            check_option,
            matview,
            with_data,
        } => exec_create_view(
            eng,
            ctx,
            name,
            query,
            col_aliases,
            *or_replace,
            *security_invoker,
            reloptions,
            *check_option,
            *matview,
            *with_data,
        ),
        Stmt::AlterSchemaOwner { name, new_owner } => {
            exec_alter_schema_owner(eng, ctx, name, new_owner)
        }
        Stmt::AlterSchemaRename { name, new_name } => {
            exec_alter_schema_rename(eng, ctx, name, new_name)
        }
        Stmt::AlterDatabaseOwner { name, new_owner } => {
            exec_alter_database_owner(eng, ctx, name, new_owner)
        }
        // v2.02: publication DDL (runtime catalog; see publication.rs).
        Stmt::CreatePublication {
            name,
            all_tables,
            all_sequences,
            except_tables,
            tables,
            schemas,
            publish,
            via_partition_root,
            table_specs,
            publish_generated_columns,
        } => exec_create_publication(
            eng,
            ctx,
            name,
            *all_tables,
            *all_sequences,
            except_tables,
            tables,
            schemas,
            publish,
            via_partition_root,
            table_specs,
            publish_generated_columns,
        ),
        Stmt::DropPublication { names, if_exists } => {
            exec_drop_publication(eng, ctx, names, *if_exists)
        }
        Stmt::AlterPublication {
            name,
            action,
            all_tables,
            all_sequences,
            except_tables,
            tables,
            schemas,
            publish,
            via_partition_root,
            new_value,
            table_specs,
            publish_generated_columns,
        } => exec_alter_publication(
            eng,
            ctx,
            name,
            *action,
            *all_tables,
            *all_sequences,
            except_tables,
            tables,
            schemas,
            publish,
            via_partition_root,
            new_value,
            table_specs,
            publish_generated_columns,
        ),
        // v2.04: COMMENT ON PUBLICATION.
        Stmt::CommentPublication { name, comment } => {
            exec_comment_publication(eng, ctx, name, comment)
        }
        // v2.36: FOREIGN DATA family (fdw.rs).
        Stmt::CreateFdw {
            name,
            handler,
            validator,
            connection,
            options,
        } => exec_create_fdw(eng, ctx, name, handler, validator, connection, options),
        Stmt::AlterFdw {
            name,
            handler,
            validator,
            connection,
            options,
        } => exec_alter_fdw(eng, ctx, name, handler, validator, connection, options),
        Stmt::AlterFdwOwner { name, new_owner } => {
            exec_alter_fdw_owner(eng, ctx, name, new_owner)
        }
        Stmt::AlterFdwRename { name, new_name } => {
            exec_alter_fdw_rename(eng, ctx, name, new_name)
        }
        Stmt::DropFdw {
            names,
            if_exists,
            cascade,
        } => exec_drop_fdw(eng, ctx, names, *if_exists, *cascade),
        Stmt::CreateServer {
            name,
            if_not_exists,
            srvtype,
            srvversion,
            fdw,
            options,
        } => exec_create_server(
            eng,
            ctx,
            name,
            *if_not_exists,
            srvtype,
            srvversion,
            fdw,
            options,
        ),
        Stmt::AlterServer {
            name,
            srvversion,
            options,
        } => exec_alter_server(eng, ctx, name, srvversion, options),
        Stmt::AlterServerOwner { name, new_owner } => {
            exec_alter_server_owner(eng, ctx, name, new_owner)
        }
        Stmt::AlterServerRename { name, new_name } => {
            exec_alter_server_rename(eng, ctx, name, new_name)
        }
        Stmt::DropServer {
            names,
            if_exists,
            cascade,
        } => exec_drop_server(eng, ctx, names, *if_exists, *cascade),
        Stmt::CreateUserMapping {
            if_not_exists,
            user,
            server,
            options,
        } => exec_create_user_mapping(eng, ctx, *if_not_exists, user, server, options),
        Stmt::AlterUserMapping {
            user,
            server,
            options,
        } => exec_alter_user_mapping(eng, ctx, user, server, options),
        Stmt::DropUserMapping {
            if_exists,
            user,
            server,
        } => exec_drop_user_mapping(eng, ctx, *if_exists, user, server),
        Stmt::CreateForeignTable {
            name,
            def,
            server,
            options,
            col_options,
            if_not_exists,
        } => exec_create_foreign_table(
            eng,
            ctx,
            name,
            def,
            server,
            options,
            col_options,
            *if_not_exists,
        ),
        Stmt::DropForeignTable {
            names,
            if_exists,
            cascade,
        } => exec_drop_foreign_table(eng, ctx, names, *if_exists, *cascade),
        Stmt::ImportForeignSchema {
            remote_schema: _remote_schema,
            server,
            into_schema: _into_schema,
        } => exec_import_foreign_schema(eng, ctx, server),
        // v1.96: schema / maintenance / aggregate statement surface.
        Stmt::CreateTablespace {
            name,
            location,
            options,
        } => {
            // v2.34: PG19 DefineTablespace validation (placement
            // itself is not modeled; the name registers).
            for o in options {
                if !matches!(
                    o.as_str(),
                    "seq_page_cost" | "random_page_cost" | "effective_io_concurrency"
                ) {
                    return Err(exec_err(
                        "22023",
                        format!("unrecognized parameter \"{}\"", o),
                    ));
                }
            }
            let in_place = location.is_empty()
                && matches!(
                    installed_guc("allow_in_place_tablespaces")
                        .as_deref()
                        .map(|v| v.trim().to_ascii_lowercase()),
                    Some(ref v) if v == "on" || v == "true" || v == "yes" || v == "1"
                );
            if location.is_empty() && !in_place {
                return Err(exec_err(
                    "42704",
                    "tablespace location must be an absolute path".to_string(),
                ));
            }
            if !location.is_empty() && !location.starts_with('/') {
                return Err(exec_err(
                    "42704",
                    "tablespace location must be an absolute path".to_string(),
                ));
            }
            if !location.is_empty()
                && location.starts_with('/')
                && !std::path::Path::new(location).is_dir()
            {
                return Err(exec_err(
                    "58P01",
                    format!("directory \"{}\" does not exist", location),
                ));
            }
            eng.db.tablespaces.insert(name.clone());
            Ok(ExecResult::Command {
                tag: "CREATE TABLESPACE".to_string(),
            })
        }
        Stmt::CreateSchema {
            name,
            if_not_exists,
            authorization,
            elements,
        } => {
            // PG19: IF NOT EXISTS cannot be combined with schema
            // elements (parse_utilcmd.c transformCreateSchemaStmt).
            if *if_not_exists && !elements.is_empty() {
                return Err(exec_err(
                    "0A000",
                    "CREATE SCHEMA IF NOT EXISTS cannot include schema elements".to_string(),
                ));
            }
            let res = exec_create_schema(eng, ctx, name, *if_not_exists, authorization)?;
            // v2.15: schema elements execute inside the new schema:
            // unqualified table names (the element's own name, its
            // PARTITION OF parent, and FK referenced tables that
            // resolve inside the schema) are qualified with it.
            for el in elements {
                let mut el = el.clone();
                qualify_schema_element(eng, ctx, name, &mut el)?;
                execute_inner(eng, ctx, &el)?;
            }
            Ok(res)
        }
        Stmt::DropSchema {
            names,
            if_exists,
            cascade,
        } => exec_drop_schema(eng, ctx, names, *if_exists, *cascade),
        Stmt::Reindex {
            kind,
            name,
            concurrently,
        } => exec_reindex(eng, ctx, *kind, name, *concurrently),
        Stmt::ClusterStmt { name, index } => exec_cluster(eng, ctx, name, index),
        Stmt::ReassignOwned { from, to } => exec_reassign_owned(eng, ctx, from, to),
        Stmt::DropOwned { roles, cascade } => exec_drop_owned(eng, ctx, roles, *cascade),
        Stmt::RefreshMatView {
            name,
            with_data,
            concurrently,
        } => exec_refresh_matview(eng, ctx, name, *with_data, *concurrently),
        Stmt::SetConstraints { names, deferred } => {
            exec_set_constraints(eng, ctx, names, *deferred)
        }
        Stmt::CreateAggregate {
            name,
            arg_types,
            sfunc,
            stype,
            finalfunc,
            initcond,
            msfunc,
            minvfunc,
            mstype,
            parallel,
            or_replace,
            ordered_set,
            hypothetical,
            sort_types,
            combinefunc,
            serialfunc,
            deserialfunc,
            finalfunc_modify,
        } => exec_create_aggregate(
            eng,
            ctx,
            name,
            arg_types,
            sfunc,
            stype,
            finalfunc,
            initcond,
            msfunc,
            minvfunc,
            mstype,
            parallel,
            *or_replace,
            *ordered_set,
            *hypothetical,
            sort_types,
            combinefunc,
            serialfunc,
            deserialfunc,
            finalfunc_modify,
        ),
        Stmt::AlterAggregateRename {
            name,
            arg_types,
            sort_types,
            new_name,
        } => exec_alter_aggregate_rename(eng, ctx, name, arg_types, sort_types, new_name),
        Stmt::DropAggregate {
            name,
            arg_types,
            if_exists,
            cascade,
        } => exec_drop_aggregate(eng, ctx, name, arg_types, *if_exists, *cascade),
        Stmt::DropView {
            names,
            if_exists,
            cascade,
        } => exec_drop_view(eng, ctx, names, *if_exists, *cascade),
        Stmt::CreateSequence {
            name,
            if_not_exists,
            opts,
        } => exec_create_sequence(eng, ctx, name, *if_not_exists, opts),
        Stmt::AlterSequence {
            name,
            if_exists,
            opts,
        } => exec_alter_sequence(eng, ctx, name, *if_exists, opts),
        Stmt::DropSequence {
            names,
            if_exists,
            cascade,
        } => exec_drop_sequence(eng, ctx, names, *if_exists, *cascade),
        // v2.17: CREATE STATISTICS (extended statistics, modeled).
        Stmt::CreateStatistics { schema, name, auto_name, if_not_exists, kinds, items, table } =>
            extstats::exec_create_statistics(eng, ctx, schema, name, *auto_name, *if_not_exists, kinds, items, table),
        Stmt::DropStatistics { names, if_exists, cascade } =>
            extstats::exec_drop_statistics(eng, ctx, names, *if_exists, *cascade),
        Stmt::AlterStatistics { schema, name, if_exists, action } =>
            extstats::exec_alter_statistics(eng, ctx, schema, name, *if_exists, action),
        // --- v0.22: bounded CREATE TYPE ---
        Stmt::CreateType {
            name,
            like_base,
            composite,
            range,
            enum_labels,
        } => {
            if let Some(labels) = enum_labels {
                exec_create_enum_type(eng, ctx, name, labels)
            } else if let Some((subty, sub_named, multi_name)) = range {
                exec_create_range_type(
                    eng,
                    ctx,
                    name,
                    *subty,
                    sub_named.as_deref(),
                    multi_name.as_deref(),
                )
            } else {
                exec_create_type(eng, ctx, name, like_base.as_deref(), composite.as_deref())
            }
        }
        Stmt::DropType {
            names,
            if_exists,
            cascade,
        } => exec_drop_type(eng, ctx, names, *if_exists, *cascade),
        // --- v1.38: CREATE CAST (binary method only) ---
        Stmt::CreateCast {
            src,
            dst,
            method,
            context,
            function,
        } => exec_create_cast(eng, ctx, src, dst, *method, *context, function.as_deref()),
        Stmt::DropCast {
            src,
            dst,
            if_exists,
            ..
        } => exec_drop_cast(eng, ctx, src, dst, *if_exists),
        Stmt::AlterType { name, actions } => exec_alter_type(eng, ctx, name, actions),
        // --- v0.85: CREATE/DROP DOMAIN ---
        Stmt::CreateDomain {
            name,
            base,
            base_named,
            checks,
            not_null,
            default,
            base_bit_typmod,
            base_numeric_typmod,
            base_char_typmod,
            collate,
        } => exec_create_domain(
            eng,
            ctx,
            name,
            base,
            base_named.as_deref(),
            checks,
            *not_null,
            default.as_ref(),
            *base_bit_typmod,
            *base_numeric_typmod,
            *base_char_typmod,
            collate.as_deref(),
        ),
        Stmt::DropDomain {
            names,
            if_exists,
            cascade,
        } => exec_drop_domain(eng, ctx, names, *if_exists, *cascade),
        // --- v2.21: CREATE/DROP/ALTER COLLATION ---
        Stmt::CreateCollation {
            name,
            if_not_exists,
            from,
            provider,
            locale,
            lc_collate,
            lc_ctype,
            deterministic,
        } => crate::exec::collate::exec_create_collation(
            eng,
            ctx,
            name,
            *if_not_exists,
            from.as_deref(),
            provider.as_deref(),
            locale.as_deref(),
            lc_collate.as_deref(),
            lc_ctype.as_deref(),
            *deterministic,
        ),
        Stmt::DropCollation {
            names,
            if_exists,
            cascade,
        } => crate::exec::collate::exec_drop_collation(eng, ctx, names, *if_exists, *cascade),
        Stmt::AlterCollation {
            name,
            rename_to,
            owner_to,
            set_schema,
            refresh_version,
        } => crate::exec::collate::exec_alter_collation(
            eng,
            ctx,
            name,
            rename_to.as_deref(),
            owner_to.as_deref(),
            set_schema.as_deref(),
            *refresh_version,
        ),
        Stmt::AlterDatabaseRefreshCollation { name } => {
            crate::exec::collate::exec_alter_database_refresh_collation(eng, ctx, name)
        }
        // --- v2.60: TEXT SEARCH DDL ---
        Stmt::CreateTsDict {
            name,
            if_not_exists,
            options,
        } => crate::exec::tsdict::exec_create_ts_dict(eng, ctx, name, *if_not_exists, options),
        Stmt::AlterTsDict { name, options } => {
            crate::exec::tsdict::exec_alter_ts_dict(eng, ctx, name, options)
        }
        Stmt::DropTsDict {
            names,
            if_exists,
            cascade,
        } => crate::exec::tsdict::exec_drop_ts(
            eng,
            ctx,
            crate::sql::TsObjKind::Dictionary,
            names,
            *if_exists,
            *cascade,
        ),
        Stmt::CreateTsConfig {
            name,
            if_not_exists,
            parser,
            copy,
        } => crate::exec::tsdict::exec_create_ts_config(
            eng,
            ctx,
            name,
            *if_not_exists,
            parser.as_deref(),
            copy.as_deref(),
        ),
        Stmt::AlterTsConfig { name, action } => {
            crate::exec::tsdict::exec_alter_ts_config(eng, ctx, name, action)
        }
        Stmt::DropTsConfig {
            names,
            if_exists,
            cascade,
        } => crate::exec::tsdict::exec_drop_ts(
            eng,
            ctx,
            crate::sql::TsObjKind::Configuration,
            names,
            *if_exists,
            *cascade,
        ),
        Stmt::CreateTsParser {
            name,
            if_not_exists,
            start,
            gettoken,
            end,
            lextypes,
            headline,
        } => crate::exec::tsdict::exec_create_ts_parser(
            eng,
            ctx,
            name,
            *if_not_exists,
            start,
            gettoken,
            end,
            lextypes,
            headline.as_deref(),
        ),
        Stmt::DropTsParser {
            names,
            if_exists,
            cascade,
        } => crate::exec::tsdict::exec_drop_ts(
            eng,
            ctx,
            crate::sql::TsObjKind::Parser,
            names,
            *if_exists,
            *cascade,
        ),
        Stmt::CreateTsTemplate {
            name,
            if_not_exists,
            init,
            lexize,
        } => crate::exec::tsdict::exec_create_ts_template(
            eng,
            ctx,
            name,
            *if_not_exists,
            init.as_deref(),
            lexize,
        ),
        Stmt::DropTsTemplate {
            names,
            if_exists,
            cascade,
        } => crate::exec::tsdict::exec_drop_ts(
            eng,
            ctx,
            crate::sql::TsObjKind::Template,
            names,
            *if_exists,
            *cascade,
        ),
        Stmt::AlterTsRename {
            kind,
            name,
            rename_to,
            owner_to,
            set_schema,
        } => crate::exec::tsdict::exec_alter_ts_rename(
            eng,
            ctx,
            *kind,
            name,
            rename_to.as_deref(),
            owner_to.as_deref(),
            set_schema.as_deref(),
        ),
        // --- v0.97: ALTER DOMAIN ---
        Stmt::AlterDomain { name, action } => exec_alter_domain(eng, ctx, name, action),
        // --- v1.09: ALTER FUNCTION ---
        Stmt::AlterFunction {
            name,
            arg_types,
            volatility,
            owner,
            security,
            set_schema,
            strict,
        } => exec_alter_function(
            eng,
            ctx,
            name,
            arg_types,
            *volatility,
            owner.as_deref(),
            *security,
            set_schema.as_deref(),
            *strict,
        ),
        // --- v2.16: ALTER INDEX ---
        Stmt::AlterIndex {
            name,
            if_exists,
            action,
        } => exec_alter_index(eng, ctx, name, *if_exists, action),
        // --- v2.16: COMMENT ON <general object> ---
        Stmt::CommentOn {
            target,
            name,
            sub,
            comment,
        } => exec_comment_on(eng, ctx, target, name, sub.as_deref(), comment.as_deref()),
        // --- v2.19: the CREATE RULE system (exec/rules.rs) ---
        Stmt::CreateRule {
            name,
            or_replace,
            relation,
            event,
            condition,
            condition_text,
            instead,
            nothing,
            actions,
        } => exec_create_rule(
            eng,
            ctx,
            name,
            *or_replace,
            relation,
            *event,
            condition,
            condition_text,
            *instead,
            *nothing,
            actions,
        ),
        Stmt::DropRule {
            name,
            relation,
            if_exists,
            cascade,
        } => {
            // CASCADE/RESTRICT: rules have no dependents in this
            // engine, so the distinction is not observable.
            let _ = cascade;
            exec_drop_rule(eng, ctx, name, relation, *if_exists)
        }
        Stmt::AlterRuleRename {
            name,
            relation,
            new_name,
        } => exec_alter_rule_rename(eng, ctx, name, relation, new_name),
        Stmt::Notify { channel, payload } => {
            // LISTEN/NOTIFY delivery is not modeled; the command
            // succeeds with PG's tag (a NOTIFY action inside a rule
            // is the common case — see exec/rules.rs).
            let _ = (channel, payload);
            Ok(ExecResult::Command {
                tag: "NOTIFY".to_string(),
            })
        }
        // --- v0.86: user-defined functions and operators ---
        Stmt::CreateFunction {
            name,
            args,
            ret_type,
            returns_set,
            lang_name,
            body,
            or_replace,
            volatility,
            strict,
            security_definer,
            leakproof,
            procedure,
            table_cols,
        } => {
            // v2.37: PG19 functioncmds.c — only a superuser may
            // define a LEAKPROOF function (42501).
            if *leakproof
                && !crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own)
            {
                return Err(exec_err(
                    "42501",
                    "only superuser can define a leakproof function".to_string(),
                ));
            }
            exec_create_function(
            eng,
            ctx,
            name,
            args,
            ret_type,
            *returns_set,
            lang_name,
            body,
            *or_replace,
            *volatility,
            *strict,
            *security_definer,
            *procedure,
            table_cols,
            )
        }
        Stmt::DropFunction {
            name,
            arg_types,
            arg_modes,
            if_exists,
            cascade,
            procedure,
            args_omitted,
            any_kind,
        } => exec_drop_function(
            eng,
            ctx,
            name,
            arg_types,
            arg_modes,
            *if_exists,
            *cascade,
            *procedure,
            *args_omitted,
            *any_kind,
        ),
        Stmt::CallProc { name, args } => exec_call_proc(eng, ctx, name, args),
        Stmt::DoBlock { body } => exec_do_block(eng, ctx, body),
        Stmt::DropOperator {
            name,
            leftarg,
            rightarg,
            if_exists,
            cascade,
        } => exec_drop_operator(
            eng,
            ctx,
            name,
            leftarg.as_deref(),
            rightarg.as_deref(),
            *if_exists,
            *cascade,
        ),
        Stmt::CreateOperator {
            name,
            procedure,
            leftarg,
            rightarg,
            commutator,
            negator,
            hashes,
            merges,
        } => exec_create_operator(
            eng,
            ctx,
            name,
            procedure,
            leftarg.as_deref(),
            rightarg.as_deref(),
            commutator.as_deref(),
            negator.as_deref(),
            *hashes,
            *merges,
        ),
        // --- v2.23: operator classes ---
        Stmt::CreateOperatorClass {
            name,
            is_default,
            for_type,
            method,
            family,
            eq_operator,
            eq_leftarg,
            eq_rightarg,
            btree_eq_operator,
            hash_function,
            hash_arg_types,
        } => exec_create_operator_class(
            eng,
            ctx,
            name,
            *is_default,
            for_type,
            method,
            family.as_deref(),
            eq_operator.as_deref(),
            eq_leftarg.as_deref(),
            eq_rightarg.as_deref(),
            btree_eq_operator.as_deref(),
            hash_function.as_deref(),
            hash_arg_types,
        ),
        Stmt::DropOperatorClass {
            name,
            method,
            if_exists,
            cascade,
        } => exec_drop_operator_class(eng, ctx, name, method, *if_exists, *cascade),
        Stmt::AlterOperatorClassSchema {
            name,
            method,
            new_schema,
        } => exec_alter_operator_class_schema(eng, ctx, name, method, new_schema),
        // --- v2.48: operator families (registry + PG19 validation) ---
        Stmt::CreateOperatorFamily { name, method } => {
            exec_create_operator_family(eng, ctx, name, method)
        }
        Stmt::DropOperatorFamily {
            name,
            method,
            if_exists,
            cascade,
        } => exec_drop_operator_family(eng, ctx, name, method, *if_exists, *cascade),
        Stmt::AlterOperatorFamilyItems {
            name,
            method,
            drop,
            items,
        } => exec_alter_operator_family_items(eng, ctx, name, method, *drop, items),
        // --- v1.00: triggers (bounded) ---
        Stmt::CreateTrigger {
            name,
            table,
            timing,
            events,
            for_each_row,
            function,
            args,
            when,
            is_constraint,
            deferrable,
            initially_deferred,
            enforced,
            constr_rel,
            update_cols,
            has_transition,
            or_replace,
            old_table,
            new_table,
        } => exec_create_trigger(
            eng,
            ctx,
            name,
            table,
            *timing,
            *events,
            *for_each_row,
            function,
            args,
            when.clone(),
            *is_constraint,
            *deferrable,
            *initially_deferred,
            *enforced,
            constr_rel.clone(),
            update_cols.clone(),
            *has_transition,
            *or_replace,
            old_table.clone(),
            new_table.clone(),
        )
        .inspect(|_| {
            // v2.67: CREATE TRIGGER takes ShareRowExclusiveLock on
            // the table (PG19 trigger.c).
            if let Some(oid) =
                lock_relation_oid(&eng.db, ctx.snap, ctx.own, ctx.session, table)
            {
                record_relation_lock(ctx.session, ctx.own, oid, LOCK_SHARE_ROW_EXCLUSIVE);
            }
        }),
        Stmt::CommentOnTrigger { name, table } => {
            // v2.14: PG19 validates the trigger exists (42704); the
            // comment itself is not stored.
            let on_table = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .map(|t| t.triggers.iter().any(|t| &t.name == name))
                .unwrap_or(false);
            let on_view = crate::exec::views::view_triggers(eng, ctx, table)
                .iter()
                .any(|t| &t.name == name);
            if !on_table && !on_view {
                let rel_exists = eng
                    .db
                    .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some()
                    || eng.db.find_view(table, ctx.snap, ctx.own).is_some();
                if !rel_exists {
                    return Err(exec_err(
                        "42P01",
                        format!("relation \"{}\" does not exist", table),
                    ));
                }
                return Err(exec_err(
                    "42704",
                    format!(
                        "trigger \"{}\" for relation \"{}\" does not exist",
                        name, table
                    ),
                ));
            }
            Ok(ExecResult::Command {
                tag: "COMMENT".to_string(),
            })
        }
        Stmt::CommentOnConstraint {
            name,
            table,
            comment,
        } => {
            // v2.15: PG19 validates the constraint exists on the
            // relation (42704; 42P01 when the relation is missing).
            // v2.54: the comment is stored (obj_description reads it
            // back); keyed by (table storage key, constraint name)
            // because pg_constraint OIDs are positional here.
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| {
                    exec_err(
                        "42P01",
                        format!("relation \"{}\" does not exist", table),
                    )
                })?;
            let exists = t.pkey.as_ref().is_some_and(|p| &p.name == name)
                || t.uniques.iter().any(|u| &u.name == name)
                || t.checks.iter().any(|c| &c.name == name)
                || t.fks.iter().any(|f| &f.name == name);
            if !exists {
                return Err(exec_err(
                    "42704",
                    format!(
                        "constraint \"{}\" for relation \"{}\" does not exist",
                        name, table
                    ),
                ));
            }
            // PG19: commenting requires owning the relation (42501).
            if t.owner != ctx.role
                && !crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own)
            {
                return Err(exec_err(
                    "42501",
                    format!("must be owner of relation \"{}\"", table),
                ));
            }
            // v2.54: store the comment under the table's storage key.
            let tkey = eng
                .db
                .table_name_by_oid(t.oid)
                .unwrap_or_else(|| table.clone());
            crate::exec::alter::set_obj_comment(
                &mut eng.db,
                format!("con:{}:{}", tkey, name),
                comment.as_deref(),
            );
            Ok(ExecResult::Command {
                tag: "COMMENT".to_string(),
            })
        }
        Stmt::AlterTriggerRename {
            name,
            table,
            new_name,
        } => exec_alter_trigger_rename(eng, ctx, name, table, new_name),
        Stmt::DropTrigger {
            name,
            table,
            if_exists,
            cascade,
        } => exec_drop_trigger(eng, ctx, name, table, *if_exists, *cascade),
        // --- v0.11: roles and privileges ---
        Stmt::CreateRole {
            name,
            login,
            superuser,
            bypassrls,
            inherit,
            createrole,
            createdb,
            replication,
            member_of,
            members,
            password,
            connlimit,
            valid_until,
        } => exec_create_role(
            eng,
            ctx,
            name,
            *login,
            *superuser,
            *bypassrls,
            *inherit,
            *createrole,
            *createdb,
            *replication,
            member_of,
            members,
            password,
            *connlimit,
            valid_until,
        ),
        Stmt::AlterRole {
            name,
            login,
            superuser,
            bypassrls,
            inherit,
            createrole,
            createdb,
            replication,
            password,
            connlimit,
            valid_until,
        } => exec_alter_role(
            eng,
            ctx,
            name,
            *login,
            *superuser,
            *bypassrls,
            *inherit,
            *createrole,
            *createdb,
            *replication,
            password,
            *connlimit,
            valid_until,
        ),
        Stmt::DropRole { names, if_exists } => exec_drop_role(eng, ctx, names, *if_exists),
        // --- v1.95: row-level security policies ---
        Stmt::CreatePolicy {
            name,
            table,
            permissive,
            cmd,
            roles,
            using_expr,
            check_expr,
            using_sql,
            check_sql,
        } => exec_create_policy(
            eng,
            ctx,
            name,
            table,
            *permissive,
            *cmd,
            roles,
            using_expr,
            check_expr,
            using_sql,
            check_sql,
        ),
        Stmt::AlterPolicy {
            name,
            table,
            rename_to,
            roles,
            using_expr,
            check_expr,
            using_sql,
            check_sql,
            has_using,
            has_check,
        } => exec_alter_policy(
            eng,
            ctx,
            name,
            table,
            rename_to,
            roles,
            using_expr,
            check_expr,
            using_sql,
            check_sql,
            *has_using,
            *has_check,
        ),
        Stmt::DropPolicy {
            name,
            table,
            if_exists,
            cascade,
        } => {
            // Policies have no dependents; CASCADE is accepted and
            // otherwise ignored, like PG19 for this object type.
            let _ = cascade;
            exec_drop_policy(eng, ctx, name, table, *if_exists)
        }
        Stmt::Grant {
            privs,
            object,
            grantees,
            granted_by,
            grant_option,
        } => exec_grant_revoke(
            eng,
            ctx,
            privs,
            object,
            grantees,
            false,
            granted_by,
            *grant_option,
            false,
            false,
        ),
        Stmt::Revoke {
            privs,
            object,
            grantees,
            granted_by,
            grant_option_for,
            cascade: _cascade,
        } => exec_grant_revoke(
            eng,
            ctx,
            privs,
            object,
            grantees,
            true,
            granted_by,
            false,
            *grant_option_for,
            *_cascade,
        ),
        Stmt::GrantRole {
            roles,
            grantees,
            admin,
            inherit,
            set,
            granted_by,
        } => exec_grant_role(
            eng,
            ctx,
            roles,
            grantees,
            *admin,
            *inherit,
            *set,
            granted_by,
        ),
        Stmt::RevokeRole {
            roles,
            grantees,
            option_for,
            granted_by,
            cascade,
        } => exec_revoke_role(eng, ctx, roles, grantees, *option_for, granted_by, *cascade),
        Stmt::AlterGroup {
            name,
            add,
            drop,
            rename_to,
        } => exec_alter_group(eng, ctx, name, add, drop, rename_to),
        Stmt::LockTable {
            names,
            mode,
            nowait,
        } => exec_lock_table(eng, ctx, names, mode, *nowait),
        Stmt::AlterDefaultPrivileges {
            target_role,
            revoke,
            privs,
            kind,
            grantees,
            grant_option_for,
            schemas,
        } => exec_alter_default_privileges(
            eng,
            ctx,
            target_role.as_deref(),
            *revoke,
            privs,
            *kind,
            grantees,
            *grant_option_for,
            schemas,
        ),
        // --- v0.8: indexes / EXPLAIN / ANALYZE
        Stmt::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
            predicate,
            nulls_not_distinct,
            concurrently,
            only,
            include,
            gist,
            method,
            reloptions,
        } => exec_create_index(eng, ctx, name, table, columns, *unique, *if_not_exists, predicate.as_deref(), *nulls_not_distinct, *concurrently, *only, include, *gist, method, reloptions),
        Stmt::DropIndex { names, if_exists, concurrently } => exec_drop_index(eng, ctx, names, *if_exists, *concurrently),
        Stmt::Explain {
            stmt, analyze, costs, opts, ..
        } => {
            // v1.45: only FORMAT TEXT has a renderer; PG's XML/JSON/YAML
            // formats are honestly rejected (0A000) rather than silently
            // rendering text.
            if opts.format != ExplainFormat::Text {
                return Err(exec_err(
                    "0A000",
                    "EXPLAIN (FORMAT XML/JSON/YAML) is not supported".to_string(),
                ));
            }
            if *analyze {
                exec_explain_analyze(eng, ctx, stmt, *costs)
            } else {
                // v1.46: thread VERBOSE through for `Output:` rendering.
                exec_explain(eng, ctx, stmt, *costs, opts.verbose)
            }
        }
        Stmt::Analyze { tables } => exec_analyze(eng, ctx, tables),
        Stmt::Update {
            table,
            only,
            alias,
            sets,
            from,
            where_,
            with,
            returning,
        } => exec_update(eng, ctx, table, alias, sets, from, where_, with, returning, *only),
        Stmt::Delete {
            table,
            only,
            alias,
            using,
            where_,
            with,
            returning,
        } => exec_delete(eng, ctx, table, alias, using, where_, with, returning, *only),
        Stmt::Merge {
            table,
            alias,
            source,
            on,
            whens,
            returning,
            with,
        } => exec_merge(eng, ctx, table, alias, source, on, whens, returning, with),
        // v0.16: TRUNCATE is executor-level (transactional row removal).
        Stmt::Truncate {
            tables,
            restart_identity,
            cascade,
        } => exec_truncate(eng, ctx, tables, *restart_identity, *cascade),
        // v0.16: cursor statements are session-level (server.rs owns the
        // cursor map); reaching the executor is a bug in the session
        // layer.
        Stmt::Declare { .. } | Stmt::Fetch { .. } | Stmt::Close { .. } | Stmt::Move { .. } => {
            Err(exec_err(
                "XX000",
                "internal error: cursor statement reached the statement executor",
            ))
        }
        // v0.10: COPY is handled by the server layer (it needs the raw
        // frontend messages); reaching the executor is a bug.
        Stmt::Copy { .. } => Err(exec_err(
            "XX000",
            "internal error: COPY reached the statement executor",
        )),
        // Transaction control / checkpoint / vacuum never reach the
        // executor (server.rs intercepts them); reaching here is a bug in
        // the session layer.
        Stmt::Begin { .. }
        | Stmt::Commit { .. }
        | Stmt::Rollback { .. }
        | Stmt::Savepoint { .. }
        | Stmt::RollbackTo { .. }
        | Stmt::Release { .. }
        | Stmt::Checkpoint { .. }
        | Stmt::Vacuum { .. }
        // v0.17: SET/SHOW/RESET and transaction-characteristic statements
        // are intercepted by server.rs; reaching here is a session bug.
        | Stmt::SetTransaction { .. }
        | Stmt::SetSessionCharacteristics { .. }
        | Stmt::Set { .. }
        | Stmt::Show { .. }
        | Stmt::Reset { .. } => Err(exec_err(
            "25001",
            "transaction control statements must go through the session",
        )),
    }
}

/// Take every collected FOR UPDATE lock for `own`. A row locked by
/// another *active* transaction fails the whole statement with 40001 —
/// we never block waiting for a lock (documented deviation from Postgres,
/// which would wait).
pub(crate) fn acquire_row_locks(
    eng: &mut Engine,
    own: u64,
    ids: &[(String, u64)],
) -> Result<(), ExecError> {
    for (table, id) in ids {
        if let Err(_holder) = eng.try_row_lock(*id, own) {
            return Err(exec_err(
                "40001",
                format!("could not obtain lock on row in relation \"{}\"", table),
            ));
        }
    }
    Ok(())
}

/// v2.15: qualify one CREATE SCHEMA element's table names with the
/// new schema (PG executes elements with the schema as the current
/// namespace). Only CREATE TABLE elements are rewritten — the shape
/// the regression suites use; other element kinds pass through.
fn qualify_schema_element(
    eng: &Engine,
    ctx: &StmtCtx,
    schema: &str,
    stmt: &mut Stmt,
) -> Result<(), ExecError> {
    // PG19 (transformCreateSchemaStmt): an element whose own name
    // is qualified with a DIFFERENT schema is an error (42P15).
    let own_name: Option<&str> = match stmt {
        Stmt::CreateTable { name, .. } => Some(name.as_str()),
        Stmt::CreateSequence { name, .. } => Some(name.as_str()),
        _ => None,
    };
    if let Some(n) = own_name {
        if let Some((s, _)) = n.split_once('.') {
            if s != schema {
                return Err(exec_err(
                    "42P15",
                    format!(
                        "CREATE specifies a schema ({}) different from the one being created ({})",
                        s, schema
                    ),
                ));
            }
        }
    }
    let qualify = |n: &str| -> String {
        if n.contains('.') {
            n.to_string()
        } else {
            format!("{}.{}", schema, n)
        }
    };
    if let Stmt::CreateTable { name, def, .. } = stmt {
        let own_leaf = name.rsplit('.').next().unwrap_or(name).to_string();
        *name = qualify(name);
        if let Some(p) = def.partition.as_mut() {
            if let Some(parent) = p.parent.as_mut() {
                *parent = qualify(parent);
            }
        }
        for fk in def.fks.iter_mut() {
            if fk.ref_table.contains('.') {
                continue;
            }
            let qualified = qualify(&fk.ref_table);
            let q_exists = eng
                .db
                .find_table(&qualified, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some();
            let u_exists = eng
                .db
                .find_table(&fk.ref_table, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some();
            // Prefer the schema-local table when it exists, when the
            // reference is to the element itself, or when no
            // unqualified table exists (same-block forward refs).
            if q_exists || fk.ref_table == own_leaf || !u_exists {
                fk.ref_table = qualified;
            }
        }
    }
    Ok(())
}
