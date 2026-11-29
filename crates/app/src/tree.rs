//! The sidebar: which connection it shows, the schema tree under it and what a click there does.
use super::*;

pub(super) fn refresh_tree(app: &mut App, ui: &Main) {
    let tr = ui.global::<Tr>();
    let (loading, none) = (tr.invoke_loading(), tr.invoke_no_tables());
    let (rows, nodes) = flatten(
        &app.settings.connections,
        &app.nodes,
        app.side.as_deref(),
        app.selected,
        &loading,
        &none,
    );
    app.rows = nodes;
    // A pick that no longer has a row (its connection was refreshed or deleted) must not be used as an index later.
    if app.selected.is_some_and(|s| !app.rows.contains(&s)) {
        app.selected = None;
    }
    sync_rows(&app.tree_model, rows);
}

/// Brings the tree's model to `rows` by changing only the rows that differ. The model is never replaced: a new model
/// makes Slint rebuild every row's widgets, and a widget that is rebuilt between the two clicks of a double-click never
/// sees the first one.
fn sync_rows(tree: &VecModel<TreeRow>, rows: Vec<TreeRow>) {
    let keep = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        match tree.row_data(i) {
            Some(old) if old == row => {}
            Some(_) => tree.set_row_data(i, row),
            None => tree.push(row),
        }
    }
    while tree.row_count() > keep {
        tree.remove(tree.row_count() - 1);
    }
}

/// The tree as a flat list of rows, with what each one stands for. Pure, so it is tested without a window.
pub(super) fn flatten(
    conns: &[ConnConfig],
    nodes: &std::collections::HashMap<String, ConnNode>,
    current: Option<&str>,
    selected: Option<Node>,
    loading: &str,
    none: &str,
) -> (Vec<TreeRow>, Vec<Node>) {
    let (mut rows, mut refs) = (Vec::new(), Vec::new());
    let mut push = |kind: i32, label: &str, depth: i32, expanded: bool, busy: bool, error: bool, node: Node| {
        rows.push(TreeRow {
            kind,
            label: label.into(),
            depth,
            expanded,
            busy,
            selected: selected == Some(node) && node != Node::Text,
            error,
        });
        refs.push(node);
    };
    let default = ConnNode::default();
    // Only the connection picked above the tree: its databases are the top level.
    if let Some((ci, cfg)) = conns.iter().enumerate().find(|(_, c)| Some(c.id.as_str()) == current) {
        let n = nodes.get(&cfg.id).unwrap_or(&default);
        if n.loading {
            push(3, loading, 0, false, false, false, Node::Text);
        }
        if let Some(e) = &n.error {
            push(3, e, 0, false, false, true, Node::Text);
        }
        for (di, d) in n.dbs.iter().enumerate() {
            push(1, &d.name, 0, d.expanded, d.loading, false, Node::Db(ci, di));
            if !d.expanded {
                continue;
            }
            if d.loading {
                push(3, loading, 1, false, false, false, Node::Text);
            }
            if let Some(e) = &d.error {
                push(3, e, 1, false, false, true, Node::Text);
            }
            if d.loaded && d.error.is_none() && d.tables.is_empty() {
                push(3, none, 1, false, false, false, Node::Text);
            }
            for (ti, t) in d.tables.iter().enumerate() {
                push(2, t, 1, false, false, false, Node::Table(ci, di, ti));
            }
        }
    }
    (rows, refs)
}

/// Lists the databases of a connection (once), on the connection's own session.
pub(super) fn ensure_databases(app: &mut App, ui: &Main, id: &str) {
    let Some(cfg) = app.cfg(id).cloned() else { return };
    let weak = app.weak.clone();
    let password = app.typed_passwords.get(id).cloned();
    let node = app.nodes.entry(id.to_string()).or_default();
    if node.loading || !node.dbs.is_empty() {
        return;
    }
    node.loading = true;
    node.error = None;
    if node.session.is_none() {
        // Never repeats, also across nodes that replace each other.
        static RUN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        node.run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let run = node.run;
    let session = node.session.get_or_insert_with(|| Session::open(cfg, weak, password));
    let conn = id.to_string();
    session.submit(move |d| Event::Databases {
        conn,
        run,
        result: d.map_err(str::to_string).and_then(|d| d.databases()),
    });
    refresh_tree(app, ui);
}

pub(super) fn load_tables(app: &mut App, ui: &Main, ci: usize, di: usize) {
    let id = app.settings.connections[ci].id.clone();
    let Some(node) = app.nodes.get_mut(&id) else { return };
    let run = node.run;
    let db = &mut node.dbs[di];
    if db.loading {
        return;
    }
    db.loading = true;
    db.error = None;
    let name = db.name.clone();
    if let Some(s) = &node.session {
        s.submit(move |d| Event::Tables {
            conn: id,
            run,
            db: name.clone(),
            result: d.map_err(str::to_string).and_then(|d| d.tables(&name)),
        });
    }
    refresh_tree(app, ui);
}

/// The tree gave a click on row `i`: a connection or database opens or closes, a table is picked.
pub(super) fn tree_clicked(app: &mut App, ui: &Main, i: usize) {
    let Some(&node) = app.rows.get(i) else { return };
    app.selected = Some(node);
    match node {
        Node::Db(ci, di) => {
            let id = app.settings.connections[ci].id.clone();
            let d = &mut app.nodes.get_mut(&id).expect("a database row has its connection").dbs[di];
            d.expanded = !d.expanded;
            if d.expanded && !d.loaded {
                load_tables(app, ui, ci, di);
            }
        }
        Node::Table(..) | Node::Text => {}
    }
    refresh_tree(app, ui);
}

/// Opens the rows of a table in a tab of its own (the tab that already shows it is brought forward and run again).
pub(super) fn browse(app: &mut App, ui: &Main, ci: usize, di: usize, ti: usize) {
    let cfg = &app.settings.connections[ci];
    let (id, kind) = (cfg.id.clone(), cfg.kind);
    let db = &app.nodes[&id].dbs[di];
    let (db_name, table) = (db.name.clone(), db.tables[ti].clone());
    // One more than is shown: see `worker::run_script`.
    let sql = kind.browse_sql(&db_name, &table, BROWSE_ROWS + 1);
    remember_scroll(app, ui);
    let job = Job {
        statements: vec![sql.clone()],
        database: db_name.clone(),
        browse: Some((db_name.clone(), table.clone())),
    };
    let existing = app.tabs.iter().position(|t| {
        t.conn.as_ref() == Some(&id)
            && t.browse
                .as_ref()
                .is_some_and(|(_, d, tb)| *d == db_name && *tb == table)
    });
    match existing {
        Some(i) => app.active = i,
        None => {
            app.add_tab(Some(id), db_name.clone(), &sql, Some(table.clone()));
            app.tab().browse = Some((sql, db_name, table));
        }
    }
    arrive(app, ui);
    // The browse query itself, not `run`: an existing tab's editor may hold anything by now.
    submit(app, ui, app.active, job);
}

pub(super) fn tree_action(app: &mut App, ui: &Main, i: usize, action: i32) {
    let Some(&node) = app.rows.get(i) else { return };
    match (action, node) {
        // Refresh a database: list its tables again.
        (0, Node::Db(ci, di)) => {
            let id = app.settings.connections[ci].id.clone();
            app.schema_generation = app.schema_generation.wrapping_add(1).max(1);
            let d = &mut app.nodes.get_mut(&id).expect("a database row has its connection").dbs[di];
            d.forget_schema(app.schema_generation);
            (d.loaded, d.expanded) = (false, true);
            load_tables(app, ui, ci, di);
        }
        (3, Node::Table(ci, di, ti)) => browse(app, ui, ci, di, ti),
        (4, node) => {
            app.selected = Some(node);
            new_tab(app, ui);
        }
        _ => {}
    }
    refresh_tree(app, ui);
}

/// The sidebar shows another connection: its databases are listed (once, then they are remembered), and it is the one
/// shown on the next start.
pub(super) fn show_connection(app: &mut App, ui: &Main, id: Option<String>) {
    remember_scroll(app, ui);
    app.selected = None;
    app.side = id.clone();
    if let Some(id) = &id {
        app.settings.last_connection.clone_from(id);
        app.save_settings();
        ensure_databases(app, ui, id);
    }
    app.sync_tabs();
    arrive(app, ui);
}

/// Reload: the connection starts over with a new session, so a dropped one is reconnected.
pub(super) fn reload_connection(app: &mut App, ui: &Main) {
    let Some(id) = app.side.clone() else { return };
    app.nodes.insert(id.clone(), ConnNode::default());
    ensure_databases(app, ui, &id);
    refresh_tree(app, ui);
}
