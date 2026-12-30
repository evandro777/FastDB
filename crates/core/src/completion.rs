//! Small, tolerant SQL completion for the editor. It deliberately understands common query shapes rather than
//! trying to parse every dialect.
use std::ops::Range;

use crate::db::Kind;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    Table,
    Field,
    Function,
    Keyword,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Suggestion {
    pub name: String,
    pub category: Category,
    pub replace: Range<usize>,
}

#[derive(Clone, Debug)]
struct Token {
    value: String,
}

/// Candidates at a UTF-8 byte caret. Metadata is passed in so this stays independent of the UI and driver.
pub fn complete(
    text: &str,
    caret: usize,
    kind: Kind,
    // The database `tables` belong to.
    db: &str,
    tables: &[String],
    fields: &[(String, String)],
    limit: usize,
) -> Vec<Suggestion> {
    let caret = floor_char_boundary(text, caret.min(text.len()));
    if !code_at(text, caret, kind) {
        return Vec::new();
    }
    let (start, prefix) = identifier_start(text, caret);
    let statement = statement_at(text, caret, kind);
    let before = tokens(&text[statement.start..start.max(statement.start)], kind);
    let all_tokens = tokens(&text[statement], kind);
    let mut candidates = Vec::new();
    let last = before.last().map(|t| t.value.to_ascii_lowercase());

    let takes_table = |word: Option<&str>| {
        word.is_some_and(|w| {
            ["from", "join", "update", "into"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k))
        })
    };
    // `FROM shop.`: only this database's tables are known.
    let database_dot = last.as_deref() == Some(".")
        && takes_table(before.iter().rev().nth(2).map(|t| t.value.as_str()))
        && before
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|t| t.value.eq_ignore_ascii_case(db));

    if database_dot || takes_table(last.as_deref()) {
        candidates.extend(tables.iter().map(|name| (name.as_str(), Category::Table)));
    } else if last.as_deref() == Some(".") {
        let qualifier = before.iter().rev().nth(1).map(|t| t.value.as_str()).unwrap_or("");
        let table = table_bindings(&all_tokens)
            .into_iter()
            .find_map(|(table, alias)| {
                (table.eq_ignore_ascii_case(qualifier)
                    || alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(qualifier)))
                .then_some(table)
            })
            .unwrap_or_else(|| qualifier.to_string());
        candidates.extend(
            fields
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(&table))
                .map(|(_, name)| (name.as_str(), Category::Field)),
        );
    } else {
        let aliases = table_bindings(&all_tokens);
        let scoped = fields.iter().filter(|(table, _)| {
            aliases.is_empty()
                || aliases.iter().any(|(name, alias)| {
                    name.eq_ignore_ascii_case(table) || alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(table))
                })
        });
        candidates.extend(scoped.map(|(_, name)| (name.as_str(), Category::Field)));
        candidates.extend(tables.iter().map(|name| (name.as_str(), Category::Table)));
        candidates.extend(functions(kind).iter().map(|&name| (name, Category::Function)));
        candidates.extend(KEYWORDS.iter().map(|&name| (name, Category::Keyword)));
    }

    // A word typed in full gets no popup: it would take the Enter meant for a new line, and offering only the longer
    // names (`users` after `user`) would write another one.
    let typed = prefix.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    let mut matches = Vec::new();
    for (name, category) in candidates {
        let folded = (!name.is_ascii()).then(|| name.to_lowercase());
        let compared = folded.as_deref().unwrap_or(name);
        if compared.eq_ignore_ascii_case(&typed) {
            return Vec::new();
        }
        if matches.len() < limit
            && compared
                .get(..typed.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(&typed))
            && seen.insert(folded.unwrap_or_else(|| name.to_ascii_lowercase()))
        {
            matches.push((name, category));
        }
    }
    matches
        .into_iter()
        .map(|(name, category)| Suggestion {
            name: name.to_owned(),
            category,
            replace: start..caret,
        })
        .collect()
}

/// Table names needed to suggest fields in the statement containing the caret.
pub fn referenced_tables(text: &str, caret: usize, kind: Kind) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    table_bindings(&tokens(&text[statement_at(text, caret, kind)], kind))
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| seen.insert(name.to_lowercase()))
        .collect()
}

/// The statement the caret is writing, empty when it is in none. Not `sql::at`, which picks a neighbour to run.
fn statement_at(text: &str, caret: usize, kind: Kind) -> Range<usize> {
    crate::sql::split(text, kind.backslash_escapes())
        .into_iter()
        .find(|r| r.start <= caret && caret <= r.end)
        .unwrap_or(caret..caret)
}

fn floor_char_boundary(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Past the `\` at `at` and the whole character after it, which may be several bytes.
fn after_escape(text: &str, at: usize) -> usize {
    at + 1 + text[at + 1..].chars().next().map_or(0, char::len_utf8)
}

/// What accepting a suggestion writes over `replace`: a table or column name that is not a plain word gets quotes,
/// unless the person already typed the opening one.
// shortcut: a reserved word used as a name (`order`) stays unquoted; add the engines' lists if that bites.
pub fn insert_text(text: &str, suggestion: &Suggestion, kind: Kind) -> String {
    let name = &suggestion.name;
    let plain = name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$');
    let opened = text
        .get(..suggestion.replace.start)
        .is_some_and(|before| before.ends_with(if kind == Kind::Sqlite { '"' } else { '`' }));
    if matches!(suggestion.category, Category::Table | Category::Field) && !plain && !opened {
        kind.quote(name)
    } else {
        name.clone()
    }
}

fn code_at(text: &str, caret: usize, kind: Kind) -> bool {
    let (mut quote, mut line, mut block) = (None, false, false);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < caret {
        if line {
            if bytes[i] == b'\n' {
                line = false;
            }
            i += 1;
        } else if block {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block = false;
                i += 2;
            } else {
                i += 1;
            }
        } else if let Some(q) = quote {
            if bytes[i] == b'\\' && kind != Kind::Sqlite && q != b'`' {
                i = after_escape(text, i).min(caret);
            } else if bytes[i] == if q == b'[' { b']' } else { q } {
                quote = None;
                i += 1;
            } else {
                i += text[i..].chars().next().unwrap().len_utf8();
            }
        } else if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') || bytes[i] == b'#' {
            line = true;
            i += if bytes[i] == b'#' { 1 } else { 2 };
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block = true;
            i += 2;
        } else if matches!(bytes[i], b'\'' | b'"' | b'`') || (bytes[i] == b'[' && kind == Kind::Sqlite) {
            quote = Some(bytes[i]);
            i += 1;
        } else {
            i += text[i..].chars().next().unwrap().len_utf8();
        }
    }
    // Inside an open quoted name the person is still typing a name; inside a string they are not.
    let in_string = quote.is_some_and(|q| q == b'\'' || (q == b'"' && kind != Kind::Sqlite));
    !line && !block && !in_string
}

fn identifier_start(text: &str, caret: usize) -> (usize, &str) {
    let mut start = caret;
    for (i, c) in text[..caret].char_indices().rev() {
        if c.is_alphanumeric() || c == '_' || c == '$' {
            start = i;
        } else {
            break;
        }
    }
    (start, &text[start..caret])
}

fn tokens(text: &str, kind: Kind) -> Vec<Token> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // The character, not the byte: part of a letter read as one would leave `i` inside it.
        let c = text[i..].chars().next().unwrap();
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == '-' && bytes.get(i + 1) == Some(&b'-') || c == '#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if c == '\'' || (c == '"' && kind != Kind::Sqlite) {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && kind != Kind::Sqlite {
                    i = after_escape(text, i);
                } else if bytes[i] == c as u8 {
                    i += 1;
                    break;
                } else {
                    i += text[i..].chars().next().unwrap().len_utf8();
                }
            }
            continue;
        }
        let start = i;
        if c == '`' || c == '"' || (c == '[' && kind == Kind::Sqlite) {
            let quote = if c == '[' { b']' } else { c as u8 };
            i += 1;
            let name_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += text[i..].chars().next().unwrap().len_utf8();
            }
            let value = text[name_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            out.push(Token { value });
        } else if c.is_alphanumeric() || c == '_' || c == '$' {
            i += text[i..].chars().next().unwrap().len_utf8();
            while i < bytes.len() {
                let ch = text[i..].chars().next().unwrap();
                if !(ch.is_alphanumeric() || ch == '_' || ch == '$') {
                    break;
                }
                i += ch.len_utf8();
            }
            out.push(Token {
                value: text[start..i].into(),
            });
        } else {
            i += c.len_utf8();
            out.push(Token { value: c.to_string() });
        }
    }
    out
}

fn table_bindings(tokens: &[Token]) -> Vec<(String, Option<String>)> {
    let mut refs = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let word = tokens[i].value.to_ascii_lowercase();
        if matches!(word.as_str(), "from" | "join" | "update" | "into")
            && let Some(table) = tokens.get(i + 1)
        {
            let qualified = tokens.get(i + 2).is_some_and(|t| t.value == ".");
            let table = if qualified {
                tokens.get(i + 3).unwrap_or(table)
            } else {
                table
            };
            let alias_at = if qualified { i + 4 } else { i + 2 };
            let mut alias = None;
            if tokens.get(alias_at).is_some_and(|t| t.value.eq_ignore_ascii_case("as")) {
                if let Some(found) = tokens.get(alias_at + 1) {
                    alias = Some(found.value.clone());
                }
            } else if let Some(found) = tokens.get(alias_at).filter(|t| !is_clause(&t.value)) {
                alias = Some(found.value.clone());
            }
            refs.push((table.value.clone(), alias));
        }
        i += 1;
    }
    refs
}

fn is_clause(word: &str) -> bool {
    [
        "where", "on", "join", "left", "right", "inner", "outer", "cross", "group", "order", "limit", "set", "values",
    ]
    .iter()
    .any(|w| word.eq_ignore_ascii_case(w))
}

fn functions(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Sqlite => &[
            "AVG", "COUNT", "COALESCE", "LOWER", "MAX", "MIN", "NULLIF", "ROUND", "SUM", "UPPER",
        ],
        Kind::MySql | Kind::MariaDb => &[
            "AVG", "COALESCE", "COUNT", "CONCAT", "IFNULL", "LOWER", "MAX", "MIN", "NOW", "ROUND", "SUM", "UPPER",
        ],
    }
}

const KEYWORDS: &[&str] = &[
    "AND",
    "AS",
    "BY",
    "DELETE",
    "FROM",
    "GROUP BY",
    "HAVING",
    "INSERT INTO",
    "JOIN",
    "LIMIT",
    "ORDER BY",
    "SELECT",
    "SET",
    "UPDATE",
    "VALUES",
    "WHERE",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// `complete` in the database `shop`.
    fn complete(
        text: &str,
        caret: usize,
        kind: Kind,
        tables: &[String],
        fields: &[(String, String)],
    ) -> Vec<Suggestion> {
        super::complete(text, caret, kind, "shop", tables, fields, 7)
    }

    #[test]
    fn the_limit_counts_unique_matches_and_keeps_the_exact_match_rule() {
        let sql = "SELECT * FROM ca";
        let mut tables = vec!["cars".into(), "CARS".into(), "cats".into(), "carts".into()];
        let found = super::complete(sql, sql.len(), Kind::MariaDb, "shop", &tables, &[], 2);
        assert_eq!(
            found.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["cars", "cats"]
        );
        tables.push("CA".into());
        assert!(super::complete(sql, sql.len(), Kind::MariaDb, "shop", &tables, &[], 2).is_empty());
    }

    #[test]
    fn after_the_database_and_a_dot_come_its_tables() {
        let tables = ["customers".into()];
        let found = |sql: &str| complete(sql, sql.len(), Kind::MariaDb, &tables, &[]);
        assert_eq!(found("SELECT * FROM `Shop`.cu")[0].name, "customers");
        assert!(found("SELECT * FROM other.cu").is_empty());
        assert!(found("SELECT shop.cu").is_empty(), "only where a table goes");
    }

    #[test]
    fn filters_candidates_and_replaces_a_unicode_identifier() {
        let sql = "SELECT 名a FROM users";
        let at = "SELECT 名".len();
        let found = complete(
            sql,
            at,
            Kind::Sqlite,
            &["users".into()],
            &[("users".into(), "名字段".into())],
        );
        assert_eq!(found[0].name, "名字段");
        assert_eq!(&sql[found[0].replace.clone()], "名");
    }

    #[test]
    fn suggests_tables_after_from_and_ignores_literals_and_comments() {
        let tables = vec!["users".into(), "usage".into()];
        let found = complete("SELECT 'FROM fake' FROM us", 25, Kind::Sqlite, &tables, &[]);
        assert!(found.iter().any(|s| s.name == "users" && s.category == Category::Table));
        assert!(!found.iter().any(|s| s.name == "COUNT"));
    }

    #[test]
    fn resolves_a_table_alias_and_does_not_complete_inside_a_string_or_comment() {
        let sql = "SELECT u.na FROM users u";
        let caret = "SELECT u.na".len();
        let found = complete(
            sql,
            caret,
            Kind::Sqlite,
            &["users".into()],
            &[("users".into(), "name".into()), ("users".into(), "note".into())],
        );
        assert_eq!(found.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["name"]);
        assert!(complete("SELECT 'na'", 10, Kind::Sqlite, &[], &[]).is_empty());
        assert!(complete("SELECT na -- note", 12, Kind::Sqlite, &[], &[]).is_empty());
        assert!(complete("SELECT \"SE", 10, Kind::MariaDb, &[], &[]).is_empty());
    }

    #[test]
    fn a_quoted_name_hides_no_comment_and_can_still_be_completed() {
        let tables = ["users".into()];
        for (sql, kind) in [
            ("SELECT `a#b` FROM us", Kind::MariaDb),
            ("SELECT [a--b] FROM us", Kind::Sqlite),
            ("SELECT \"a--b\" FROM us", Kind::Sqlite),
            ("SELECT * FROM `us", Kind::MariaDb),
            ("SELECT * FROM \"us", Kind::Sqlite),
        ] {
            let found = complete(sql, sql.len(), kind, &tables, &[]);
            assert!(found.iter().any(|s| s.name == "users"), "{sql}");
        }
    }

    #[test]
    fn no_letter_makes_the_caret_anywhere_panic() {
        for sql in [
            "SELECT `ת` FROM ת WHERE ת = 'ת' -- ת",
            "SELECT [ת] FROM t, שנת /* ת */",
            "SELECT 😀\u{a0}e\u{301} × ÷ ת",
        ] {
            for caret in (0..=sql.len()).filter(|&i| sql.is_char_boundary(i)) {
                for kind in [Kind::Sqlite, Kind::MariaDb] {
                    complete(sql, caret, kind, &[], &[]);
                    referenced_tables(sql, caret, kind);
                }
            }
        }
    }

    #[test]
    fn a_backslash_before_a_wide_letter_does_not_panic() {
        for sql in [
            r"SELECT 'C:\Über', na",
            "SELECT 'C:\\Über';\nSELECT na",
            r#"SELECT "\é", na"#,
        ] {
            complete(sql, sql.len(), Kind::MariaDb, &[], &[]);
            referenced_tables(sql, sql.len(), Kind::MariaDb);
        }
    }

    #[test]
    fn a_word_typed_in_full_is_not_offered_back() {
        let sql = "SELECT * FROM t where";
        assert!(complete(sql, sql.len(), Kind::MariaDb, &[], &[]).is_empty());
        let sql = "DELETE FROM user";
        let tables = ["user".into(), "users".into()];
        assert!(
            complete(sql, sql.len(), Kind::MariaDb, &tables, &[]).is_empty(),
            "not `users`"
        );
    }

    #[test]
    fn only_a_name_that_needs_quotes_gets_them() {
        let insert = |text: &str, name: &str, category, kind| {
            let replace = text.len()..text.len();
            let suggestion = Suggestion {
                name: name.into(),
                category,
                replace,
            };
            insert_text(text, &suggestion, kind)
        };
        let t = Category::Table;
        assert_eq!(insert("FROM ", "order items", t, Kind::MariaDb), "`order items`");
        assert_eq!(insert("FROM ", "order-items", t, Kind::Sqlite), "\"order-items\"");
        assert_eq!(insert("FROM ", "ações_2", t, Kind::MariaDb), "ações_2");
        assert_eq!(insert("FROM `", "order items", t, Kind::MariaDb), "order items");
        assert_eq!(insert("", "GROUP BY", Category::Keyword, Kind::MariaDb), "GROUP BY");
    }

    #[test]
    fn reads_the_statement_under_the_caret_not_the_last_one() {
        let sql = "SELECT 0;\nSELECT u.na FROM users u;\nSELECT 1 FROM other";
        let caret = sql.find(" FROM users").unwrap();
        let found = complete(sql, caret, Kind::Sqlite, &[], &[("users".into(), "name".into())]);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].name.as_str(), &sql[found[0].replace.clone()]), ("name", "na"));
        assert_eq!(referenced_tables(sql, caret, Kind::Sqlite), ["users"]);
    }
}
