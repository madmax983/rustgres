/// v2.68: UPDATABLE_VIEWS RESIDUE — Cluster D (view column
/// defaults reach the INSERT NEW row) and Cluster W (whole-row
/// OLD/NEW/EXCLUDED are the VIEW row, not the base row).
/// Ground truth: PG19 src/test/regress/sql/updatable_views.sql
/// (base_tab_def sections, rw_view1/rw_view2 MERGE RETURNING,
/// uv_iocu_view whole-row section) + rewriteHandler.c.
use super::*;
use crate::sql::parse_statement;

fn engine() -> Engine {
    Engine::new()
}

fn run(eng: &mut Engine, sql: &str) -> Result<ExecResult, ExecError> {
    let stmt = parse_statement(sql).map_err(|e| exec_err(e.code, e.message))?;
    let snap = eng.take_snapshot();
    let mut writes = Vec::new();
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: &snap,
        own: 9,
        write_xid: 9,
        all_xids: vec![9],
        level: IsolationLevel::ReadCommitted,
        writes: &mut writes,
        session: 0,
        role: "postgres",
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn text_rows(rs: &[Row]) -> Vec<Vec<String>> {
    rs.iter()
        .map(|r| {
            r.iter()
                .map(|v| v.to_text().unwrap_or_else(|| "NULL".to_string()))
                .collect()
        })
        .collect()
}

fn rows(eng: &mut Engine, sql: &str) -> Vec<Vec<String>> {
    match run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message)) {
        ExecResult::Select { rows, .. } => text_rows(&rows),
        other => panic!("expected Select for {sql}, got {other:?}"),
    }
}

fn dml_rows(eng: &mut Engine, sql: &str) -> Vec<Vec<String>> {
    match run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message)) {
        ExecResult::Dml { rows, .. } => text_rows(&rows),
        other => panic!("expected Dml for {sql}, got {other:?}"),
    }
}

fn sorted(mut v: Vec<Vec<String>>) -> Vec<Vec<String>> {
    v.sort();
    v
}

fn srows(v: Vec<Vec<&str>>) -> Vec<Vec<String>> {
    v.into_iter()
        .map(|r| r.into_iter().map(|s| s.to_string()).collect())
        .collect()
}

const DEF_SETUP: &str = "create table base_tab_def (a int, b text default 'Table default', \
    c text default 'Table default', d text, e text)";

fn def_view(eng: &mut Engine) {
    run(eng, DEF_SETUP).unwrap();
    run(
        eng,
        "create view base_tab_def_view as select * from base_tab_def",
    )
    .unwrap();
    run(
        eng,
        "alter view base_tab_def_view alter b set default 'View default'",
    )
    .unwrap();
    run(
        eng,
        "alter view base_tab_def_view alter d set default 'View default'",
    )
    .unwrap();
}

#[test]
fn cluster_d_auto_view_positional_defaults() {
    let mut eng = engine();
    def_view(&mut eng);
    // Positional omission: view defaults fill b and d, the base
    // default fills c (no view default), e stays NULL.
    run(&mut eng, "insert into base_tab_def_view values (11)").unwrap();
    run(&mut eng, "insert into base_tab_def_view values (12), (13)").unwrap();
    let got = rows(&mut eng, "select * from base_tab_def order by a");
    assert_eq!(
        got,
        vec![
            vec![
                "11",
                "View default",
                "Table default",
                "View default",
                "NULL"
            ],
            vec![
                "12",
                "View default",
                "Table default",
                "View default",
                "NULL"
            ],
            vec![
                "13",
                "View default",
                "Table default",
                "View default",
                "NULL"
            ],
        ]
    );
}

#[test]
fn cluster_d_instead_trigger_new_carries_view_defaults_only() {
    let mut eng = engine();
    def_view(&mut eng);
    run(
        &mut eng,
        "create function btd_instrig() returns trigger as $$ begin \
         insert into base_tab_def values (new.a, new.b, new.c, new.d, new.e); \
         return new; end; $$ language plpgsql",
    )
    .unwrap();
    run(
        &mut eng,
        "create trigger btd_trig instead of insert on base_tab_def_view \
         for each row execute function btd_instrig()",
    )
    .unwrap();
    run(&mut eng, "insert into base_tab_def_view values (11)").unwrap();
    // NEW: b/d take the view defaults; c/e are NULL — the base
    // default for c must NOT leak into NEW.
    let got = rows(&mut eng, "select * from base_tab_def order by a");
    assert_eq!(
        got,
        vec![vec!["11", "View default", "NULL", "View default", "NULL"]]
    );
}

#[test]
fn cluster_d_do_instead_rule_new_carries_view_defaults_only() {
    let mut eng = engine();
    def_view(&mut eng);
    run(
        &mut eng,
        "create rule btd_rule as on insert to base_tab_def_view \
         do instead insert into base_tab_def values (new.a, new.b, new.c, new.d, new.e)",
    )
    .unwrap();
    run(&mut eng, "insert into base_tab_def_view values (11)").unwrap();
    let got = rows(&mut eng, "select * from base_tab_def order by a");
    assert_eq!(
        got,
        vec![vec!["11", "View default", "NULL", "View default", "NULL"]]
    );
}

#[test]
fn cluster_d_do_also_rule_original_keeps_base_default_new_does_not() {
    let mut eng = engine();
    def_view(&mut eng);
    run(
        &mut eng,
        "create rule btd_rule as on insert to base_tab_def_view \
         do also insert into base_tab_def values (new.a, new.b, new.c, new.d, new.e)",
    )
    .unwrap();
    run(&mut eng, "insert into base_tab_def_view values (11)").unwrap();
    // Two rows: the original (auto-updatable rewrite; c lands on
    // the base default) and the rule action's row (NEW.c is NULL).
    let got = rows(
        &mut eng,
        "select * from base_tab_def order by a, c nulls last",
    );
    assert_eq!(
        got,
        vec![
            vec![
                "11",
                "View default",
                "Table default",
                "View default",
                "NULL"
            ],
            vec!["11", "View default", "NULL", "View default", "NULL"],
        ]
    );
}

#[test]
fn cluster_d_do_also_rule_explicit_default_is_view_default_or_null() {
    let mut eng = engine();
    run(&mut eng, "create table bt_hist (a int, b text)").unwrap();
    run(
        &mut eng,
        "create table bt (a int primary key, b text default 'Unspecified')",
    )
    .unwrap();
    run(
        &mut eng,
        "insert into bt select i, 'Row ' || i from generate_series(-2, 2) g(i)",
    )
    .unwrap();
    run(
        &mut eng,
        "create view rwv as select *, 'Const' as c, (select concat('b: ', b)) as d \
         from bt where a > 0",
    )
    .unwrap();
    run(
        &mut eng,
        "create rule bt_log as on insert to rwv do also \
         insert into bt_hist (a, b) values (new.a, new.b)",
    )
    .unwrap();
    // Bug #17633 shape: explicit DEFAULT in a view insert resolves
    // to the view's default (none here) — NEW.b is NULL, never the
    // base table's 'Unspecified'.
    run(
        &mut eng,
        "insert into rwv values (9, default), (10, default)",
    )
    .unwrap();
    let got = rows(&mut eng, "select a, b from bt_hist order by a");
    assert_eq!(got, vec![vec!["9", "NULL"], vec!["10", "NULL"]]);
}

fn merge_setup(eng: &mut Engine) {
    run(
        eng,
        "create table mbt (a int primary key, b text default 'Unspecified')",
    )
    .unwrap();
    run(
        eng,
        "insert into mbt select i, 'Row ' || i from generate_series(-2, 2) g(i)",
    )
    .unwrap();
    run(
        eng,
        "create view rw_view1 as select *, 'Const' as c, \
         (select concat('b: ', b)) as d from mbt where a > 0",
    )
    .unwrap();
}

#[test]
fn cluster_w_merge_returning_old_new_are_view_rows() {
    let mut eng = engine();
    merge_setup(&mut eng);
    let got = dml_rows(
        &mut eng,
        "merge into rw_view1 t \
         using (values (0, 'ROW 0'), (1, 'ROW 1'), (2, 'ROW 2'), (3, 'ROW 3')) as v(a,b) \
         on t.a = v.a \
         when matched and t.a <= 1 then update set b = v.b \
         when matched then delete \
         when not matched and a > 0 then insert (a) values (v.a) \
         returning merge_action(), old, new, old.*, new.*",
    );
    // old/new are the VIEW rowtype (a, b, c='Const', d='b: ...');
    // the absent image (old of INSERT, new of DELETE) is NULL in
    // every field, constants included.
    assert_eq!(
        sorted(got),
        sorted(srows(vec![
            vec![
                "UPDATE",
                "(1,\"Row 1\",Const,\"b: Row 1\")",
                "(1,\"ROW 1\",Const,\"b: ROW 1\")",
                "1",
                "Row 1",
                "Const",
                "b: Row 1",
                "1",
                "ROW 1",
                "Const",
                "b: ROW 1",
            ],
            vec![
                "DELETE",
                "(2,\"Row 2\",Const,\"b: Row 2\")",
                "NULL",
                "2",
                "Row 2",
                "Const",
                "b: Row 2",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
            ],
            vec![
                "INSERT",
                "NULL",
                "(3,Unspecified,Const,\"b: Unspecified\")",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "3",
                "Unspecified",
                "Const",
                "b: Unspecified",
            ],
        ]))
    );
}

#[test]
fn cluster_w_merge_returning_new_inside_values_subquery() {
    let mut eng = engine();
    run(
        &mut eng,
        "create table vbt (a int primary key, b text default 'Unspecified')",
    )
    .unwrap();
    run(
        &mut eng,
        "insert into vbt select i, 'Row ' || i from generate_series(-2, 2) g(i)",
    )
    .unwrap();
    run(
        &mut eng,
        "create view rw1 as select b as bb, a as aa, 'Const1' as c from vbt where a > 0",
    )
    .unwrap();
    run(
        &mut eng,
        "create view rw2 as select aa as aaa, bb as bbb, c as c1, 'Const2' as c2 \
         from rw1 where aa < 10",
    )
    .unwrap();
    // Census idx 10: (SELECT new FROM (VALUES ((SELECT new))))
    // must resolve — new is the rw2 view row.
    let got = dml_rows(
        &mut eng,
        "merge into rw2 t \
         using (values (1, 'r1')) as v(a,b) on aaa = v.a \
         when matched then update set bbb = v.b \
         returning old, (select new from (values ((select new))))",
    );
    assert_eq!(
        got,
        vec![vec!["(1,\"Row 1\",Const1,Const2)", "(1,r1,Const1,Const2)"]]
    );
}

/// Cluster M setup: the updatable_views.sql INSTEAD OF trigger
/// section — rw_view1 (not auto-updatable: OFFSET 0) carries the
/// full trigger set; rw_view2 is a plain view over it.
fn merge_trig_setup(eng: &mut Engine) {
    run(
        eng,
        "create table mt_base (a int primary key, b text default 'Unspecified')",
    )
    .unwrap();
    run(
        eng,
        "insert into mt_base select i, 'Row ' || i from generate_series(-2, 2) g(i)",
    )
    .unwrap();
    run(
        eng,
        "create view rw_view1 as select *, 'Const1' as c1 from mt_base where a > 0 offset 0",
    )
    .unwrap();
    run(
        eng,
        "create view rw_view2 as select *, 'Const2' as c2 from rw_view1 where a < 10",
    )
    .unwrap();
    run(
        eng,
        "create function rw_view1_trig_fn() returns trigger as $$ begin \
         if tg_op = 'INSERT' then \
           insert into mt_base values (new.a, new.b); \
           new.c1 = 'Trigger Const1'; return new; \
         elsif tg_op = 'UPDATE' then \
           update mt_base set b = new.b where a = old.a; \
           new.c1 = 'Trigger Const1'; return new; \
         elsif tg_op = 'DELETE' then \
           delete from mt_base where a = old.a; return old; \
         end if; end; $$ language plpgsql",
    )
    .unwrap();
    run(
        eng,
        "create trigger rw_view1_ins_trig instead of insert on rw_view1 \
         for each row execute function rw_view1_trig_fn()",
    )
    .unwrap();
    run(
        eng,
        "create trigger rw_view1_upd_trig instead of update on rw_view1 \
         for each row execute function rw_view1_trig_fn()",
    )
    .unwrap();
    run(
        eng,
        "create trigger rw_view1_del_trig instead of delete on rw_view1 \
         for each row execute function rw_view1_trig_fn()",
    )
    .unwrap();
}

#[test]
fn cluster_m_merge_through_view_fires_underlying_instead_triggers() {
    let mut eng = engine();
    merge_trig_setup(&mut eng);
    // Census idx 17: MERGE into rw_view2 routes one level down and
    // fires rw_view1's per-action INSTEAD OF triggers; RETURNING
    // old/new/t.* are rw_view2 rows (trigger-returned images).
    let got = dml_rows(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched and t.a <= 1 then delete \
         when matched then update set b = s.b \
         when not matched and s.a > 0 then insert values (s.a, s.b) \
         returning merge_action(), s.*, old, new, t.*",
    );
    assert_eq!(
        got,
        srows(vec![
            vec![
                "DELETE",
                "1",
                "R1",
                "(1,\"Row 1\",Const1,Const2)",
                "NULL",
                "1",
                "Row 1",
                "Const1",
                "Const2",
            ],
            vec![
                "UPDATE",
                "2",
                "R2",
                "(2,\"Row 2\",Const1,Const2)",
                "(2,R2,\"Trigger Const1\",Const2)",
                "2",
                "R2",
                "Trigger Const1",
                "Const2",
            ],
            vec![
                "INSERT",
                "3",
                "R3",
                "NULL",
                "(3,R3,\"Trigger Const1\",Const2)",
                "3",
                "R3",
                "Trigger Const1",
                "Const2",
            ],
        ])
    );
    // Census idx 18: base content after the MERGE.
    let got = rows(&mut eng, "select * from mt_base order by a");
    assert_eq!(
        got,
        srows(vec![
            vec!["-2", "Row -2"],
            vec!["-1", "Row -1"],
            vec!["0", "Row 0"],
            vec!["2", "R2"],
            vec!["3", "R3"],
        ])
    );
    // Census idx 19 shape: NOT MATCHED BY SOURCE updates fire the
    // UPDATE trigger too.
    let got = dml_rows(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'r'||x from generate_series(0,2) x) as s(a,b) on t.a = s.a \
         when matched then update set b = s.b \
         when not matched and s.a > 0 then insert values (s.a, s.b) \
         when not matched by source then update set b = 'Not matched by source' \
         returning merge_action(), old, new",
    );
    assert_eq!(
        sorted(got),
        sorted(srows(vec![
            vec![
                "UPDATE",
                "(2,R2,Const1,Const2)",
                "(2,r2,\"Trigger Const1\",Const2)",
            ],
            vec![
                "UPDATE",
                "(3,R3,Const1,Const2)",
                "(3,\"Not matched by source\",\"Trigger Const1\",Const2)",
            ],
            vec!["INSERT", "NULL", "(1,r1,\"Trigger Const1\",Const2)"],
        ]))
    );
}

#[test]
fn cluster_m_merge_partial_instead_set_errors_per_missing_action() {
    let mut eng = engine();
    merge_trig_setup(&mut eng);
    run(&mut eng, "drop trigger rw_view1_del_trig on rw_view1").unwrap();
    // DELETE action has no trigger and rw_view1 is not
    // auto-updatable: PG's error_view_not_updatable shape.
    let e = run(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched and t.a <= 1 then delete \
         when matched then update set b = s.b \
         when not matched and s.a > 0 then insert values (s.a, s.b)",
    )
    .unwrap_err();
    assert_eq!(e.code, "55000");
    assert_eq!(e.message, "cannot delete from view \"rw_view1\"");
    // The same MERGE without a DELETE action succeeds.
    run(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched then update set b = s.b \
         when not matched and s.a > 0 then insert values (s.a, s.b)",
    )
    .unwrap();
    run(&mut eng, "drop trigger rw_view1_ins_trig on rw_view1").unwrap();
    let e = run(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched then update set b = s.b \
         when not matched and s.a > 0 then insert values (s.a, s.b)",
    )
    .unwrap_err();
    assert_eq!(e.code, "55000");
    assert_eq!(e.message, "cannot insert into view \"rw_view1\"");
    // UPDATE-only still fires the remaining UPDATE trigger.
    run(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched then update set b = s.b",
    )
    .unwrap();
    let got = rows(&mut eng, "select * from mt_base order by a");
    assert_eq!(
        got,
        srows(vec![
            vec!["-2", "Row -2"],
            vec!["-1", "Row -1"],
            vec!["0", "Row 0"],
            vec!["1", "R1"],
            vec!["2", "R2"],
            vec!["3", "R3"],
        ])
    );
}

#[test]
fn cluster_m_merge_instead_trigger_on_auto_view_itself() {
    let mut eng = engine();
    merge_trig_setup(&mut eng);
    // An INSTEAD OF UPDATE trigger on the auto-updatable rw_view2
    // itself: a MERGE whose actions are all covered fires it
    // instead of the auto rewrite; mixing in an uncovered INSERT
    // action is PG's 0A000 "cannot merge into view".
    run(
        &mut eng,
        "create trigger rw_view2_upd_trig instead of update on rw_view2 \
         for each row execute function rw_view1_trig_fn()",
    )
    .unwrap();
    let e = run(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched then update set b = s.b \
         when not matched and s.a > 0 then insert values (s.a, s.b)",
    )
    .unwrap_err();
    assert_eq!(e.code, "0A000");
    assert_eq!(e.message, "cannot merge into view \"rw_view2\"");
    run(
        &mut eng,
        "merge into rw_view2 t \
         using (select x, 'R'||x from generate_series(0,3) x) as s(a,b) on t.a = s.a \
         when matched then update set b = s.b",
    )
    .unwrap();
    let got = rows(&mut eng, "select * from mt_base order by a");
    assert_eq!(
        got,
        srows(vec![
            vec!["-2", "Row -2"],
            vec!["-1", "Row -1"],
            vec!["0", "Row 0"],
            vec!["1", "R1"],
            vec!["2", "R2"],
        ])
    );
}

#[test]
fn cluster_m_merge_check_option_of_outer_view_enforced() {
    let mut eng = engine();
    run(&mut eng, "create table co_base (a int, b int)").unwrap();
    run(
        &mut eng,
        "create view rw_view1 as select a from co_base where a < b",
    )
    .unwrap();
    run(
        &mut eng,
        "create function co_trig_fn() returns trigger as $$ begin \
         if tg_op = 'INSERT' then \
           insert into co_base values (new.a, 10); return new; \
         elsif tg_op = 'UPDATE' then \
           update co_base set a = new.a where a = old.a; return new; \
         elsif tg_op = 'DELETE' then \
           delete from co_base where a = old.a; return old; \
         end if; end; $$ language plpgsql",
    )
    .unwrap();
    run(
        &mut eng,
        "create trigger rw_view1_trig instead of insert or update or delete on rw_view1 \
         for each row execute function co_trig_fn()",
    )
    .unwrap();
    run(
        &mut eng,
        "create view rw_view2 as select * from rw_view1 where a > 0 with local check option",
    )
    .unwrap();
    // Census idx 49/50 family: rw_view2's LOCAL CHECK OPTION gates
    // the MERGE actions on the way through to rw_view1's triggers.
    run(
        &mut eng,
        "merge into rw_view2 t using (values (6)) as v(a) on t.a = v.a \
         when not matched then insert values (v.a)",
    )
    .unwrap();
    // 60 lands outside rw_view1 (a < b fails against b=10) but the
    // LOCAL check on rw_view2 (a > 0) passes — PG allows it.
    run(
        &mut eng,
        "merge into rw_view2 t using (values (60)) as v(a) on t.a = v.a \
         when not matched then insert values (v.a)",
    )
    .unwrap();
    let got = rows(&mut eng, "select * from co_base order by a");
    assert_eq!(got, srows(vec![vec!["6", "10"], vec!["60", "10"]]));
    // The failing actions raise 44000. (Their trigger writes are
    // undone by statement rollback in the server; this harness has
    // no rollback layer, so no content is asserted after them.)
    let e = run(
        &mut eng,
        "merge into rw_view2 t using (values (-5)) as v(a) on t.a = v.a \
         when not matched then insert values (v.a)",
    )
    .unwrap_err();
    assert_eq!(e.code, "44000");
    let e = run(
        &mut eng,
        "merge into rw_view2 t using (values (6)) as v(a) on t.a = v.a \
         when matched then update set a = t.a - 10",
    )
    .unwrap_err();
    assert_eq!(e.code, "44000");
}

#[test]
fn cluster_w_on_conflict_excluded_is_view_row() {
    let mut eng = engine();
    run(&mut eng, "create table uv_tab (a int unique, b text)").unwrap();
    run(
        &mut eng,
        "create view uv_view as select b as bb, a as aa, uv_tab::text as cc from uv_tab",
    )
    .unwrap();
    run(&mut eng, "insert into uv_view (aa, bb) values (1, 'x')").unwrap();
    // excluded.* renders the proposed VIEW row (bb, aa, cc) with
    // cc computed over the proposed base row.
    run(
        &mut eng,
        "insert into uv_view (aa, bb) values (1, 'y') \
         on conflict (aa) do update set bb = 'Rejected: ' || excluded.* \
         where excluded.aa > 0 and excluded.bb != '' and excluded.cc is not null",
    )
    .unwrap();
    let got = rows(&mut eng, "select bb, aa, cc from uv_view");
    assert_eq!(
        got,
        vec![vec![
            "Rejected: (y,1,\"(1,y)\")",
            "1",
            "(1,\"Rejected: (y,1,\"\"(1,y)\"\")\")"
        ]]
    );
    // DO SELECT: uv_view.* = excluded.* matches the existing row
    // when the proposed row equals it.
    let got = dml_rows(
        &mut eng,
        "insert into uv_view (aa, bb) values (1, 'Rejected: (y,1,\"(1,y)\")') \
         on conflict (aa) do select where uv_view.* = excluded.* returning *",
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0][0], "Rejected: (y,1,\"(1,y)\")");
}
