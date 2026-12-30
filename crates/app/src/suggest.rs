//! Editor suggestions in the window: loading the schema they need, showing them and taking one. What to suggest is
//! worked out by `fastdb_core::completion`.
use super::*;

fn request_completion_schema(app: &mut App, requested: Vec<String>) {
    let Some(conn) = app.tab().conn.clone() else { return };
    let db = app.tab().db.clone();
    if db.is_empty() {
        return;
    }
    let Some(node) = app.nodes.get_mut(&conn) else { return };
    let Some(dbi) = node.dbs.iter().position(|d| d.name == db) else {
        return;
    };
    let schema = &mut node.dbs[dbi];
    if schema.schema_loading {
        return;
    }
    let requested: Vec<String> = requested
        .into_iter()
        .filter(|table| {
            !schema
                .schema_columns_loaded
                .iter()
                .any(|loaded| loaded.eq_ignore_ascii_case(table))
        })
        .collect();
    let load_tables = !schema.schema_loaded;
    if !load_tables && requested.is_empty() {
        return;
    }
    let Some(session) = node.session.as_ref() else { return };
    app.schema_generation = app.schema_generation.wrapping_add(1).max(1);
    let generation = app.schema_generation;
    schema.schema_generation = generation;
    schema.schema_loading = true;
    let conn_id = conn.clone();
    let db_name = db.clone();
    let requested_for_job = requested.clone();
    session.submit(move |driver| {
        let result = driver.map_err(str::to_string).and_then(|driver| {
            let tables = load_tables
                .then(|| driver.tables(&db_name))
                .transpose()
                .map_err(|e| e.to_string())?;
            let targets: Vec<String> = requested_for_job
                .iter()
                .filter(|name| {
                    tables
                        .as_ref()
                        .is_none_or(|all| all.iter().any(|table| table.eq_ignore_ascii_case(name)))
                })
                .cloned()
                .collect();
            let mut fields = Vec::new();
            for table in &targets {
                for column in driver.columns(&db_name, table).map_err(|e| e.to_string())? {
                    fields.push((table.clone(), column.name));
                }
            }
            Ok((tables, fields))
        });
        Event::CompletionSchema {
            conn: conn_id,
            db: db_name,
            generation,
            requested,
            result,
        }
    });
}

pub(super) fn update_completion(app: &mut App, ui: &Main, automatic: bool) {
    let (text, caret, selection, kind, conn, db) = {
        let tab = &app.tabs[app.active];
        let conn = tab.conn.clone();
        let kind = conn.as_deref().and_then(|id| app.cfg(id)).map(|c| c.kind);
        (
            tab.editor.buf.text().to_string(),
            tab.editor.buf.cursor(),
            tab.editor.buf.selection(),
            kind,
            conn,
            tab.db.clone(),
        )
    };
    app.completion_dismissed = false;
    let Some(kind) = kind else {
        app.completion.clear();
        app.completion_open = false;
        return;
    };
    let prefix_len = text[..caret]
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '$')
        .count();
    let explicit = !automatic;
    let dot = text[..caret].ends_with('.');
    let eligible = selection.is_none() && (explicit || prefix_len >= 2 || dot);
    if selection.is_some() || (automatic && prefix_len < 2 && !dot) {
        app.completion.clear();
        app.completion_open = false;
    } else {
        let (tables, fields) = conn
            .as_ref()
            .and_then(|id| app.nodes.get(id))
            .and_then(|n| n.dbs.iter().find(|d| d.name == db))
            .filter(|d| d.schema_loaded)
            .map(|d| (d.tables.as_slice(), d.schema.as_slice()))
            .unwrap_or_default();
        app.completion = completion::complete(&text, caret, kind, &db, tables, fields);
        app.completion.truncate(7);
        app.completion_open = explicit || !app.completion.is_empty();
        ui.set_completion_index(0);
    }
    if eligible {
        request_completion_schema(app, completion::referenced_tables(&text, caret, kind));
    }
    refresh_editor(app, ui);
}

pub(super) fn accept_completion(app: &mut App, ui: &Main, index: usize) {
    let Some(suggestion) = app.completion.get(index).cloned() else {
        return;
    };
    let kind = app.tabs[app.active]
        .conn
        .as_deref()
        .and_then(|id| app.cfg(id))
        .map(|c| c.kind)
        .unwrap_or_default();
    let editor = &mut app.tab().editor;
    let name = completion::insert_text(editor.buf.text(), &suggestion, kind);
    editor.buf.select(suggestion.replace);
    editor.insert(&name);
    edited(app, ui);
}
