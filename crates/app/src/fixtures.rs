//! Canned data for `scripts/ui-snapshot.sh` (`FASTDB_FIXTURES=empty|single|many`): every page can be rendered with zero,
//! one or many of everything without connecting to a server or touching the real system. Debug builds only.
use std::rc::Rc;

use fastdb_core::{
    completion::{Category, Suggestion},
    db::{Cell, ConnConfig, Kind, RowSet, edits::TableRef},
    settings::SavedTab,
};
use slint::ComponentHandle;

use crate::{App, Confirm, ConnNode, DbNode, GridModel, Main, QueryTab, RowsData, Shown, Tr};

/// 0 empty, 1 single, 2 many; `None` when the variable is unset or unknown.
pub fn mode() -> Option<usize> {
    match std::env::var("FASTDB_FIXTURES").ok()?.as_str() {
        "empty" => Some(0),
        "single" => Some(1),
        "many" => Some(2),
        _ => None,
    }
}

fn conn(id: &str, name: &str, kind: Kind) -> ConnConfig {
    ConnConfig {
        id: id.into(),
        name: name.into(),
        kind,
        host: if kind == Kind::Sqlite {
            String::new()
        } else {
            "db.internal".into()
        },
        port: kind.default_port(),
        user: "app".into(),
        path: if kind == Kind::Sqlite {
            "/home/ana/notes.sqlite".into()
        } else {
            String::new()
        },
        ..Default::default()
    }
}

fn db(name: &str, tables: &[&str]) -> DbNode {
    DbNode {
        name: name.into(),
        expanded: !tables.is_empty(),
        loaded: true,
        tables: tables.iter().map(|t| t.to_string()).collect(),
        ..Default::default()
    }
}

fn s(v: &str) -> Cell {
    Some(v.to_string())
}

fn grid(columns: &[&str], rows: Vec<Vec<Cell>>, kind: Kind, key: bool, cut: bool) -> Rc<GridModel> {
    let names: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
    let table = TableRef {
        db: "shop".into(),
        table: "customers".into(),
        columns: names.clone(),
        pk: if key { vec![0] } else { vec![] },
        original_columns: (0..names.len()).collect(),
        locked: vec![],
        key_hidden: false,
        no_transaction: false,
        untyped_key: false,
        unsafe_key: false,
    };
    let set = RowSet {
        binary: vec![false; names.len()],
        repr: vec![],
        columns: names,
        rows,
        truncated: cut,
    };
    Rc::new(GridModel::new(RowsData::new(set, key.then_some(table), kind)))
}

pub fn apply(app: &mut App, ui: &Main, mode: usize) {
    let tr = ui.global::<Tr>();
    app.cols = 90;
    if mode == 0 {
        return;
    }
    let sqlite = conn("f3", "notes.sqlite", Kind::Sqlite);
    if mode == 1 {
        app.settings.connections = vec![sqlite];
        app.nodes.insert(
            "f3".into(),
            ConnNode {
                dbs: vec![db("main", &["notes"])],
                ..Default::default()
            },
        );
        app.side = Some("f3".into());
        let t: &mut QueryTab = app.tab();
        t.conn = Some("f3".into());
        t.db = "main".into();
        t.editor
            .load("SELECT id, title\nFROM notes\nWHERE pinned = 1; -- the pinned ones");
        t.shown = Shown::Rows(grid(
            &["id", "title"],
            vec![vec![s("7"), s("Buy flour")]],
            Kind::Sqlite,
            false,
            false,
        ));
        t.status_right = tr.invoke_took_ms(3);
        return;
    }

    app.settings.connections = vec![
        conn("f1", "shop (production)", Kind::MariaDb),
        conn("f2", "analytics, a connection with a long name", Kind::MySql),
        sqlite,
    ];
    app.nodes.insert(
        "f1".into(),
        ConnNode {
            dbs: vec![
                db("information_schema", &[]),
                db(
                    "shop",
                    &[
                        "customers",
                        "order_items",
                        "orders",
                        "products",
                        "a_really_long_table_name_that_does_not_fit_the_sidebar",
                        "refunds",
                    ],
                ),
                db("shop_staging", &[]),
            ],
            ..Default::default()
        },
    );
    app.nodes.insert(
        "f2".into(),
        ConnNode {
            error: Some("Connection refused (os error 111)".into()),
            ..Default::default()
        },
    );
    app.side = Some("f1".into());
    app.selected = Some(crate::Node::Table(0, 1, 0));

    // Tab 1: a script with an error.
    let t: &mut QueryTab = app.tab();
    (t.conn, t.db) = (Some("f1".into()), "shop".into());
    t.editor.load(
        "-- Customers who ordered this month\nSELECT c.id, c.name, SUM(o.total) AS spent\nFROM customers c\nJOIN orders o ON o.customer_id = c.id\nWHERE o.created_at >= '2026-11-01'\n  AND c.country IN ('BR', 'PT')\nGROUP BY c.id, c.name\nORDER BY spent DESC\nLIMIT 50;\n\nDELETE FROM refunds WHERE id = 42;",
    );
    let buf = &t.editor.buf;
    let ranges = fastdb_core::sql::split(buf.text(), true);
    t.result_job = Some(Rc::new(crate::Job {
        statements: ranges
            .iter()
            .map(|range| buf.text()[range.clone()].trim().into())
            .collect(),
        database: "shop".into(),
        browse: None,
        origin: Some((buf.revision(), ranges)),
    }));
    t.shown = Shown::Error(crate::worker::RunFailure {
        message: "Unknown column 'o.customer_id' in 'on clause'".into(),
        statement: Some(0),
    });

    // Tab 2: the customers table, with edits waiting for Apply.
    let names = [
        "Ana Souza",
        "Bruno Lima",
        "Carla Dias",
        "Davi Rocha",
        "Eva Martins",
        "Fábio Nunes",
    ];
    let rows: Vec<Vec<Cell>> = (0..40usize)
        .map(|i| {
            vec![
                Some((i + 1).to_string()),
                if i == 7 {
                    s("Maria Fernanda de Albuquerque Cavalcanti Pneumonoultramicroscopicsilicovolcanoconiosis")
                } else {
                    s(names[i % 6])
                },
                s(&format!("user{}@example.com", i + 1)),
                Some(format!("{}.{:02}", (i * 37) % 900 + 10, (i * 13) % 100)),
                s(&format!("2026-0{}-{:02} 10:2{}:01", i % 9 + 1, i % 27 + 1, i % 10)),
                if i % 4 == 0 { s("VIP") } else { None },
            ]
        })
        .collect();
    let g = grid(
        &["id", "name", "email", "balance", "created_at", "notes"],
        rows,
        Kind::MariaDb,
        true,
        false,
    );
    g.set_cell(1, 1, s("Bruno Lima-Santos"));
    g.set_cell(2, 3, s("0.00"));
    g.set_cell(2, 5, None);
    g.add_row();
    g.delete_row(4);
    g.delete_row(5);
    let sql = Kind::MariaDb.browse_sql("shop", "customers", 1000);
    app.add_tab(Some("f1".into()), "shop".into(), &sql, Some("customers".into()));
    let t = app.tab();
    t.browse = Some((sql.clone(), "shop".into(), "customers".into()));
    t.result_job = Some(Rc::new(crate::Job {
        statements: vec![sql],
        database: "shop".into(),
        browse: Some(("shop".into(), "customers".into())),
        origin: None,
    }));
    t.result_statement = Some(0);
    t.shown = Shown::Rows(g);
    t.status_right = tr.invoke_took_ms(34);

    // Tab 3: a long name, running.
    app.add_tab(
        Some("f1".into()),
        "shop".into(),
        "SELECT SLEEP(30);",
        Some("a_really_long_table_name_that_does_not_fit_the_sidebar".into()),
    );
    app.tab().running = true;
    app.active = 1;
}

/// Opens a dialog or popup directly (`FASTDB_PAGE=completion|history|settings|about|cell|connect|apply|confirm|rename|find|replace|params`),
/// for the same script.
pub fn open_page(app: &mut App, ui: &Main) {
    match std::env::var("FASTDB_PAGE").as_deref() {
        Ok("completion") => {
            let names = ["customers", "created_at", "COALESCE", "COUNT", "country", "customer_id"];
            app.completion = names
                .iter()
                .enumerate()
                .take(mode().unwrap_or(0) * 5)
                .map(|(i, name)| Suggestion {
                    name: (*name).into(),
                    category: match i {
                        0 => Category::Table,
                        1 | 4 | 5 => Category::Field,
                        2 | 3 => Category::Function,
                        _ => Category::Keyword,
                    },
                    replace: 0..0,
                })
                .collect();
            app.completion_open = true;
        }
        Ok("history") => {
            if app.settings.connections.is_empty() {
                let sqlite = conn("history", "archive.sqlite", Kind::Sqlite);
                app.settings.connections.push(sqlite);
                app.nodes.insert(
                    "history".into(),
                    ConnNode {
                        dbs: vec![db("main", &[])],
                        ..Default::default()
                    },
                );
            }
            let conn = app.settings.connections[0].id.clone();
            let count = match mode().unwrap_or(0) {
                0 => 0,
                1 => 1,
                _ => 8,
            };
            app.closed = (0..count)
                .map(|i| SavedTab {
                    conn: conn.clone(),
                    db: if app.settings.connections[0].kind == Kind::Sqlite {
                        "main"
                    } else {
                        "shop"
                    }
                    .into(),
                    title: (i % 2 == 0).then(|| format!("Review query {}", i + 1)),
                    text: format!("SELECT * FROM example_table_{};", i + 1),
                })
                .collect();
            crate::refresh_tabs(app, ui);
            ui.set_closed_tabs_open(true);
        }
        Ok("settings") => ui.set_settings_open(true),
        Ok("about") => ui.set_about_open(true),
        Ok("connect") => {
            // With several connections it is an edit, the taller form (it also offers to remove the password).
            let editing = (app.settings.connections.len() > 1).then_some(0);
            crate::open_connection_dialog(app, ui, editing);
            ui.set_c_name("shop (production)".into());
            ui.set_c_host("db.internal".into());
            ui.set_c_user("app".into());
            ui.set_c_test_message("Access denied for user 'app'@'10.0.0.8' (using password: YES)".into());
        }
        Ok(page @ ("cell" | "value")) => {
            ui.set_cell_readonly(page == "value");
            ui.set_cell_title("data".into());
            ui.set_cell_text(
                "[{\"integrationId\":\"department-1\",\"name\":\"S\\u00e3o Paulo\"},\n {\"integrationId\":\"department-2\",\"name\":\"SAO PAULO\"}]".into(),
            );
            ui.set_cell_open(true);
        }
        Ok("running") => {
            if app.tab().grid().is_some() {
                app.tab().running = true;
                crate::refresh_tabs(app, ui);
                crate::refresh_toolbar(app, ui);
            }
        }
        Ok("error") if app.settings.connections.len() > 1 => crate::activate(app, ui, 0),
        Ok("transaction") if app.tab().grid().is_some() => {
            app.tab().in_transaction = true;
            crate::refresh_tabs(app, ui);
            crate::refresh_toolbar(app, ui);
        }
        Ok("tabs") => ui.set_open_list(true),
        Ok("sql") => crate::inspect_result_sql(app, ui, false),
        Ok("error" | "transaction") => {}
        Ok("apply") => crate::apply_request(app, ui),
        Ok("discard") => crate::discard_request(app, ui),
        Ok("confirm") => {
            let tr = ui.global::<Tr>();
            crate::ask(
                app,
                ui,
                Confirm::RunWithoutWhere {
                    tab: app.tabs[app.active].id,
                    job: crate::Job {
                        statements: vec!["DELETE FROM orders".into()],
                        database: "shop".into(),
                        browse: None,
                        origin: None,
                    },
                },
                tr.invoke_no_where_title(),
                tr.invoke_no_where_body(),
                tr.invoke_no_where_label(),
            );
        }
        Ok("rename") => crate::rename_tab(app, ui, 0),
        Ok(page @ ("find" | "replace")) => {
            let text = match mode().unwrap_or(0) {
                0 => "",
                1 => "SELECT total FROM orders",
                _ => "SELECT id, total FROM orders\nWHERE total > 10 -- orders worth a look\nORDER BY total;\n",
            };
            app.tab().editor.load(text);
            // Selected, so the bar opens with it in its box, as Ctrl+F does with a selection.
            app.tab().editor.find("total", true, true);
            let replacing = page == "replace";
            // Later: the editor has no size until the first layout, so nothing in view could be marked.
            let weak = ui.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(100), move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.invoke_app_key("f".into(), true, false, false);
                if replacing {
                    ui.invoke_app_key("h".into(), true, false, false);
                }
            });
        }
        Ok("params") => {
            let count = [0, 1, 8][mode().unwrap_or(0).min(2)];
            let fields: Vec<crate::Param> = (0..count)
                .map(|i| crate::Param {
                    name: [
                        "id", "status", "since", "until", "limit", "customer", "country", "total",
                    ][i]
                        .into(),
                    value: if i == 0 { "42".into() } else { Default::default() },
                })
                .collect();
            ui.set_params(crate::model(fields));
            ui.set_params_open(true);
        }
        Ok("main") | Err(_) => {}
        Ok(other) => {
            panic!(
                "FASTDB_PAGE={other} is not main, completion, history, settings, about, cell, connect, apply, confirm, rename, find, replace or params"
            )
        }
    }
}
