//! Running a tab's SQL: which statements, their `:name` values, the question about a missing WHERE, Stop, and what
//! the answer puts on screen.
use super::*;

/// What Run sends: a selection (a routine body unsplit), else every statement, else the one under the caret.
/// `None`: it reaches a routine body, which only a selection of it alone can run (see `sql::first_body`).
fn chosen_ranges(
    text: &str,
    selection: Option<std::ops::Range<usize>>,
    caret: usize,
    all: bool,
    esc: bool,
) -> Option<Vec<std::ops::Range<usize>>> {
    let (part, one, offset) = match selection {
        Some(sel) if sql::is_routine(&text[sel.clone()]) => return Some(Vec::from([sel])),
        Some(sel) => (&text[sel.clone()], false, sel.start),
        None => (text, !all, 0),
    };
    let ranges: Vec<_> = if one {
        sql::at(part, caret, esc).into_iter().collect()
    } else {
        sql::split(part, esc)
    };
    // What comes before the first body runs as usual.
    let body = sql::first_body(part, esc);
    if body.is_some_and(|b| ranges.iter().any(|r| r.start >= b)) {
        return None;
    }
    Some(ranges.into_iter().map(|r| r.start + offset..r.end + offset).collect())
}

#[cfg(test)]
pub(super) fn chosen_statements(
    text: &str,
    selection: Option<std::ops::Range<usize>>,
    caret: usize,
    all: bool,
    esc: bool,
) -> Option<Vec<String>> {
    Some(
        chosen_ranges(text, selection, caret, all, esc)?
            .into_iter()
            .map(|r| text[r].trim().to_owned())
            .collect(),
    )
}

pub(super) fn run(app: &mut App, ui: &Main, all: bool) {
    run_query(app, ui, all, true);
}

pub(super) fn run_script(app: &mut App, ui: &Main) {
    run_query(app, ui, true, false);
}

fn run_query(app: &mut App, ui: &Main, all: bool, use_selection: bool) {
    if app.tabs[app.active].running {
        return;
    }
    app.close_completion();
    // A value being typed becomes pending, and `submit` then refuses to run over it.
    commit_typing(app, ui);
    let tab = &app.tabs[app.active];
    let esc = tab
        .conn
        .as_ref()
        .and_then(|id| app.cfg(id))
        .is_none_or(|c| c.kind.backslash_escapes());
    let buf = &tab.editor.buf;
    let selection = if use_selection { buf.selection() } else { None };
    let Some(ranges) = chosen_ranges(buf.text(), selection, buf.cursor(), all, esc) else {
        app.tab().status_left = ui.global::<Tr>().invoke_select_routine();
        refresh_result(app, ui);
        return;
    };
    if ranges.is_empty() {
        app.tab().status_left = ui.global::<Tr>().invoke_nothing_to_run();
        refresh_result(app, ui);
        return;
    }
    let statements: Vec<_> = ranges.iter().map(|r| buf.text()[r.clone()].trim().to_owned()).collect();
    let browse = tab
        .browse
        .as_ref()
        .filter(|(q, ..)| statements.len() == 1 && statements[0] == q.trim_end_matches(';').trim())
        .map(|(_, d, t)| (d.clone(), t.clone()));
    let job = Job {
        statements,
        database: tab.db.clone(),
        browse,
        origin: Some((buf.revision(), ranges)),
    };
    let asked = params_to_ask(&job.statements, esc, &app.bind_values);
    // A run `submit` would refuse anyway does not ask for values first. A `:name` left in the SQL only fails on the
    // server, so nothing with one gets past here unless `submit` is sure to refuse it.
    if asked.is_empty() || tab.conn.is_none() || tab.pending() > 0 {
        run_job(app, ui, job);
        return;
    }
    let tab_id = tab.id;
    let fields: Vec<Param> = asked
        .iter()
        .map(|(name, value)| Param {
            name: name.into(),
            value: value.into(),
        })
        .collect();
    app.binding = Some((tab_id, job, asked));
    ui.set_params(model(fields));
    ui.set_params_open(true);
}

/// Each parameter of the statements once, in the order first seen, with the value it was last given.
pub(super) fn params_to_ask(
    statements: &[String],
    esc: bool,
    remembered: &std::collections::HashMap<String, String>,
) -> Values {
    let mut asked = Values::new();
    for statement in statements {
        for (_, name) in sql::params(statement, esc) {
            if !asked.iter().any(|(n, _)| n == name) {
                asked.push((name.to_string(), remembered.get(name).cloned().unwrap_or_default()));
            }
        }
    }
    asked
}

/// The parameters dialog was accepted: put the values into the statements and run them.
pub(super) fn run_bound(app: &mut App, ui: &Main) {
    let Some((tab_id, mut job, values)) = app.binding.take() else {
        return;
    };
    let values: std::collections::HashMap<String, String> = values.into_iter().collect();
    app.bind_values.extend(values.clone());
    // The tab asked about is the one that runs.
    if app.tabs[app.active].id != tab_id {
        return;
    }
    let esc = app.tabs[app.active]
        .conn
        .as_ref()
        .and_then(|id| app.cfg(id))
        .is_none_or(|c| c.kind.backslash_escapes());
    for statement in &mut job.statements {
        *statement = sql::bind(statement, esc, &values);
    }
    run_job(app, ui, job);
}

/// Runs a job of the active tab, asking first about an `UPDATE` or `DELETE` without `WHERE`.
fn run_job(app: &mut App, ui: &Main, job: Job) {
    let tab = &app.tabs[app.active];
    let mysql = tab
        .conn
        .as_ref()
        .and_then(|id| app.cfg(id))
        .is_some_and(|cfg| cfg.kind.backslash_escapes());
    if job
        .statements
        .iter()
        .any(|s| sql::run_needs_where_confirmation(s, mysql))
    {
        let tr = ui.global::<Tr>();
        ask(
            app,
            ui,
            Confirm::RunWithoutWhere { tab: tab.id, job },
            tr.invoke_no_where_title(),
            tr.invoke_no_where_body(),
            tr.invoke_no_where_label(),
        );
        return;
    }
    submit(app, ui, app.active, job);
}

/// Sends a job to the tab's session, opening one when it has none.
pub(super) fn submit(app: &mut App, ui: &Main, tab_index: usize, job: Job) {
    let tr = ui.global::<Tr>();
    let weak = app.weak.clone();
    let tab = &app.tabs[tab_index];
    if tab.running {
        return;
    }
    if tab.pending() > 0 {
        app.tabs[tab_index].status_left = tr.invoke_finish_pending();
        refresh_result(app, ui);
        return;
    }
    let Some(cfg) = tab.conn.as_ref().and_then(|id| app.cfg(id)).cloned() else {
        app.tabs[tab_index].status_left = tr.invoke_no_connection();
        refresh_result(app, ui);
        return;
    };
    let password = app.typed_passwords.get(&cfg.id).cloned();
    let tab = &mut app.tabs[tab_index];
    tab.last = Some(Rc::new(job.clone()));
    tab.run += 1;
    tab.running = true;
    let (id, run_no) = (tab.id, tab.run);
    let session = tab.session.get_or_insert_with(|| Session::open(cfg, weak, password));
    let stop = session.stop_requested.clone();
    // Cleared here and not by the job: a Stop pressed while the session connects must still count.
    stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let Job {
        statements,
        database,
        browse,
        ..
    } = job;
    session.submit(move |d| {
        let mut moved = None;
        let result = d
            .map_err(|e| worker::RunFailure::from(e.to_owned()))
            .and_then(|d| worker::run_script(d, &database, &statements, &stop, browse, &mut moved));
        Event::Ran {
            tab: id,
            run: run_no,
            result,
            in_transaction: false,
            database: moved,
        }
    });
    app.save_settings();
    refresh_tabs(app, ui);
    ui.set_running(true);
}

pub(super) fn stop(app: &mut App, ui: &Main) {
    let tab = app.tab();
    if let (true, Some(s)) = (tab.running, &tab.session) {
        s.stop();
    }
    ui.set_running(app.tabs[app.active].running);
}

fn took(ui: &Main, elapsed: Duration) -> SharedString {
    let tr = ui.global::<Tr>();
    let ms = elapsed.as_millis();
    if ms < 1000 {
        tr.invoke_took_ms(ms as i32)
    } else {
        tr.invoke_took_s(format!("{:.1}", elapsed.as_secs_f64()).into())
    }
}

/// Whether a run may have changed which tables and columns exist, so completion must read them again. What a `/*! … */`
/// comment runs (database dumps) is not read word by word: any such comment counts.
pub(super) fn changes_schema(statements: &[String]) -> bool {
    statements.iter().any(|s| {
        let word = sql::first_word(s);
        s.contains("/*!")
            || s.contains("/*M!")
            || ["create", "alter", "drop", "rename", "truncate", "use", "call"]
                .iter()
                .any(|w| word.eq_ignore_ascii_case(w))
    })
}

#[allow(clippy::too_many_arguments)] // the fields of `Event::Ran`
pub(super) fn ran(
    app: &mut App,
    ui: &Main,
    tab_id: u64,
    run_no: u64,
    result: Result<worker::RunOutput, worker::RunFailure>,
    in_transaction: bool,
    database: Option<String>,
) {
    if !app.tabs.iter().any(|tab| tab.id == tab_id && tab.run == run_no) {
        return;
    }
    let tr = ui.global::<Tr>();
    let Some(kind) = app
        .tabs
        .iter()
        .find(|t| t.id == tab_id)
        .and_then(|t| t.conn.as_ref())
        .and_then(|id| app.cfg(id))
        .map(|c| c.kind)
    else {
        return;
    };
    // Failed and stopped runs too: the statements before the end may have run.
    if app
        .tabs
        .iter()
        .any(|t| t.id == tab_id && t.last.as_ref().is_some_and(|j| changes_schema(&j.statements)))
        && let Some(conn) = app.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.conn.clone())
        && let Some(node) = app.nodes.get_mut(&conn)
    {
        app.schema_generation = app.schema_generation.wrapping_add(1).max(1);
        for db in &mut node.dbs {
            db.forget_schema(app.schema_generation);
        }
    }
    let status =
        |ui: &Main, out: &worker::RunOutput| (tr.invoke_statements(out.statements as i32), took(ui, out.elapsed));
    let Some(tab) = app.tab_by_id(tab_id) else { return };
    tab.running = false;
    tab.result_job = tab.last.clone();
    tab.result_statement = None;
    // Saving the connection drops the session while it runs: its transaction went with it.
    tab.in_transaction = in_transaction && tab.session.is_some();
    if let Some(db) = database {
        tab.db = db;
    }
    match result {
        Ok(out) => {
            let (left, right) = status(ui, &out);
            if let Some(set) = out.rows {
                tab.result_statement = out.row_statement;
                let grid = GridModel::new(RowsData::new(set, out.table, kind));
                tab.status_left = SharedString::default();
                tab.status_right = right;
                tab.shown = Shown::Rows(Rc::new(grid));
            } else {
                tab.shown = Shown::Message(tr.invoke_affected(out.affected as i32).into());
                tab.status_left = left;
                tab.status_right = right;
            }
        }
        // Stop leaves an empty message: nothing failed.
        Err(e) if e.message.is_empty() => {
            // The old result is replaced: it belongs to a statement that is no longer the one on screen.
            tab.shown = Shown::Message(tr.invoke_stopped().into());
            tab.status_left = SharedString::default();
            tab.status_right = SharedString::default();
        }
        Err(mut e) => {
            if e.message == db::LOST {
                e.message = tr.invoke_lost().into();
            }
            tab.shown = Shown::Error(e);
            tab.status_left = SharedString::default();
            tab.status_right = SharedString::default();
        }
    }
    refresh_tabs(app, ui);
    refresh_toolbar(app, ui);
    refresh_result(app, ui);
}
