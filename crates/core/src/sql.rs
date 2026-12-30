//! Finding statements in a script: where each one starts and ends, and which one the caret is in.
use std::{collections::HashMap, ops::Range};

/// The byte ranges of the statements in `sql`, without the `;`. Quotes, backticks and comments may hold a `;`.
/// A piece with only comments or spaces is not a statement.
// shortcut: no `DELIMITER` command, and where a routine body ends is not worked out (`end` and `begin` can be column
// names): the pieces from `first_body` on must not run on their own.
// `backslash_escapes` is true for MySQL/MariaDB, where `--` starts a comment only before a space; SQLite always does.
pub fn split(sql: &str, backslash_escapes: bool) -> Vec<Range<usize>> {
    #[derive(PartialEq)]
    enum S {
        Code,
        Quote(char),
        Line,
        Block,
    }
    let mut out = Vec::new();
    let (mut state, mut start, mut has_code) = (S::Code, 0, false);
    let mut it = sql.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match state {
            S::Code => match c {
                '\'' | '"' | '`' => {
                    state = S::Quote(c);
                    has_code = true;
                }
                // SQLite's `[a name]`.
                '[' if !backslash_escapes => {
                    state = S::Quote(']');
                    has_code = true;
                }
                '#' => state = S::Line,
                '-' if dash_comment(&sql[i..], backslash_escapes) => state = S::Line,
                '/' if it.peek().is_some_and(|&(_, n)| n == '*') => {
                    // MySQL runs what is inside `/*! */`, so a statement made only of one is still a statement.
                    has_code |= backslash_escapes && executable_comment(&sql[i..]);
                    it.next();
                    state = S::Block;
                }
                ';' => {
                    if has_code {
                        out.push(start..i);
                    }
                    (start, has_code) = (i + 1, false);
                }
                c if !c.is_whitespace() => has_code = true,
                _ => {}
            },
            S::Quote(q) => {
                if c == '\\' && backslash_escapes && q != '`' {
                    it.next();
                } else if c == q {
                    state = S::Code;
                }
            }
            S::Line => {
                if c == '\n' {
                    state = S::Code;
                }
            }
            S::Block => {
                if c == '*' && it.peek().is_some_and(|&(_, n)| n == '/') {
                    it.next();
                    state = S::Code;
                }
            }
        }
    }
    if has_code {
        out.push(start..sql.len());
    }
    // Leading comments and blank lines belong to nobody: trim them off the start of each statement.
    out.into_iter().map(|r| trim_start(sql, r, backslash_escapes)).collect()
}

fn dash_comment(rest: &str, mysql: bool) -> bool {
    rest.strip_prefix("--")
        .is_some_and(|after| !mysql || after.chars().next().is_none_or(char::is_whitespace))
}

/// `/*!` (MySQL and MariaDB) or `/*M!` (MariaDB).
fn executable_comment(rest: &str) -> bool {
    rest.starts_with("/*!") || rest.starts_with("/*M!")
}

/// A `CREATE` (or `ALTER`) `TRIGGER`, `PROCEDURE`, `FUNCTION` or `EVENT`, or MariaDB's `BEGIN NOT ATOMIC`: its body
/// holds `;`, so a selection of one is not split.
pub fn is_routine(sql: &str) -> bool {
    let first = first_word(sql);
    // Checked before reading the whole statement, which can be a megabyte of INSERT.
    ["create", "alter", "begin"]
        .iter()
        .any(|w| first.eq_ignore_ascii_case(w))
        && tokenize(sql).is_some_and(|t| routine_at(&t))
}

/// Whether these tokens open a routine body.
fn routine_at(toks: &[Tok]) -> bool {
    let any = |t: &Tok, words: &[&str]| words.iter().any(|k| is_kw(t, k));
    match toks.first() {
        Some(t) if is_kw(t, "begin") => toks.get(1).is_some_and(|t| is_kw(t, "not")),
        Some(t) if any(t, &["create", "alter"]) => toks
            .iter()
            .skip(1)
            .take(12)
            .take_while(|t| !any(t, &["table", "view", "index"]))
            .any(|t| any(t, &["trigger", "procedure", "function", "event"])),
        _ => false,
    }
}

/// Whether a routine body, or a `DELIMITER` line, is anywhere in a piece: a statement before it may lack its `;`.
/// Matching too much only asks for a selection.
fn holds_body(piece: &str) -> bool {
    // MariaDB runs these on their own, outside any routine.
    if ["if", "while", "loop", "repeat", "for", "case"]
        .iter()
        .any(|w| first_word(piece).eq_ignore_ascii_case(w))
    {
        return true;
    }
    if piece.lines().any(|l| first_word(l).eq_ignore_ascii_case("delimiter")) {
        return true;
    }
    // A cheap look first: most pieces, a long INSERT included, are never read token by token.
    let low = piece.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let maybe = (has(&["create", "alter"]) && has(&["trigger", "procedure", "function", "event"]))
        || (has(&["begin"]) && has(&["not"]));
    maybe && tokenize(piece).is_none_or(|t| (0..t.len()).any(|i| routine_at(&t[i..])))
}

/// Where the first routine or `DELIMITER` line starts. From there on the pieces `split` finds may be lines of a body,
/// and the server runs several statements sent together, so only a selection can say what is meant.
pub fn first_body(sql: &str, backslash_escapes: bool) -> Option<usize> {
    split(sql, backslash_escapes)
        .into_iter()
        .find(|r| holds_body(&sql[r.clone()]))
        .map(|r| r.start)
}

/// The statement's first word, comments aside. It reads only that far: statements can be megabytes long.
pub fn first_word(sql: &str) -> &str {
    let rest = &sql[trim_start(sql, 0..sql.len(), false)];
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    &rest[..end]
}

/// Whether the statement only reads, so a cut result can be killed on the server. Errs towards no: not killing costs
/// time, killing a statement that writes loses the writes.
pub fn only_reads(sql: &str) -> bool {
    let first = first_word(sql);
    first.eq_ignore_ascii_case("select")
        || first.eq_ignore_ascii_case("with")
            && tokens(sql, true).is_some_and(|t| {
                !t.iter()
                    .any(|t| ["insert", "update", "delete", "replace"].iter().any(|w| is_kw(t, w)))
            })
}

/// Whether an UPDATE or DELETE may affect every row because it has no outer WHERE clause.
/// Executable MySQL comments make the statement uncertain, so they trigger the guard too.
pub fn needs_where_confirmation(sql: &str, mysql: bool) -> bool {
    let mut toks = Vec::new();
    let mut executable = Vec::new();
    let mut depth = 0usize;
    let mut it = sql.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match c {
            c if c.is_whitespace() => {}
            '#' if mysql => while it.next_if(|&(_, n)| n != '\n').is_some() {},
            '-' if dash_comment(&sql[i..], mysql) => while it.next_if(|&(_, n)| n != '\n').is_some() {},
            '/' if it.peek().is_some_and(|&(_, n)| n == '*') => {
                it.next();
                let start = it.peek().map(|&(at, _)| at).unwrap_or(sql.len());
                let is_exec = mysql && (sql[i..].starts_with("/*!") || sql[i..].starts_with("/*M!"));
                let mut end = sql.len();
                while let Some((at, ch)) = it.next() {
                    if ch == '*' && it.peek().is_some_and(|&(_, n)| n == '/') {
                        end = at;
                        it.next();
                        break;
                    }
                }
                if is_exec {
                    let body = sql[start..end]
                        .strip_prefix('!')
                        .or_else(|| sql[start..end].strip_prefix("M!"))
                        .unwrap_or(&sql[start..end]);
                    let body = body.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start();
                    executable.push(body.to_string());
                }
            }
            // `[where]` is a quoted name in SQLite, not a WHERE.
            '\'' | '"' | '`' | '[' if c != '[' || !mysql => {
                let close = if c == '[' { ']' } else { c };
                let mut name = String::new();
                let mut closed = false;
                while let Some((_, q)) = it.next() {
                    if mysql && c != '`' && q == '\\' {
                        if let Some((_, escaped)) = it.next() {
                            name.push(escaped);
                        }
                    } else if q == close && c != '[' && it.peek().is_some_and(|&(_, n)| n == c) {
                        it.next();
                        name.push(c);
                    } else if q == close {
                        closed = true;
                        break;
                    } else {
                        name.push(q);
                    }
                }
                if !closed {
                    let first = first_word(sql);
                    return first.eq_ignore_ascii_case("UPDATE") || first.eq_ignore_ascii_case("DELETE");
                }
                toks.push((Tok::Quoted(name), depth));
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' => {
                let mut word = String::from(c);
                while let Some((_, n)) = it.next_if(|(_, n)| n.is_alphanumeric() || *n == '_' || *n == '$') {
                    word.push(n);
                }
                toks.push((Tok::Word(word), depth));
            }
            '(' => {
                toks.push((Tok::Punct(c), depth));
                depth += 1;
            }
            ')' => {
                depth = depth.saturating_sub(1);
                toks.push((Tok::Punct(c), depth));
            }
            c => toks.push((Tok::Punct(c), depth)),
        }
    }

    // MariaDB runs what follows `ANALYZE` (or MySQL `EXPLAIN ANALYZE`) and `SET STATEMENT … FOR`: look past them.
    let word = |at: usize, kw: &str| toks.get(at).is_some_and(|(t, _)| is_kw(t, kw));
    let next_of = |from: usize, words: &[&str]| {
        (from..toks.len()).find(|&i| toks[i].1 == 0 && words.iter().any(|w| is_kw(&toks[i].0, w)))
    };
    let mut start = 0;
    loop {
        let past = if word(start, "analyze") || word(start, "explain") && word(start + 1, "analyze") {
            next_of(start + 1, &["with", "update", "delete", "select", "insert", "replace"])
        } else if word(start, "set") && word(start + 1, "statement") {
            next_of(start + 2, &["for"]).map(|i| i + 1)
        } else {
            None
        };
        let Some(past) = past else { break };
        start = past;
    }
    let toks = &toks[start..];

    let first = toks.first().filter(|(_, d)| *d == 0).map(|(t, _)| t);
    let verb = if first.is_some_and(|t| is_kw(t, "update") || is_kw(t, "delete")) {
        Some(0)
    } else if first.is_some_and(|t| is_kw(t, "with")) {
        toks.iter()
            .enumerate()
            .skip(1)
            .position(|(_, (t, d))| {
                *d == 0
                    && ["select", "insert", "replace", "update", "delete", "values"]
                        .iter()
                        .any(|w| is_kw(t, w))
            })
            .map(|i| i + 1)
    } else {
        None
    };
    let dangerous = verb.is_some_and(|i| {
        let (t, _) = &toks[i];
        (is_kw(t, "update") || is_kw(t, "delete"))
            && !toks.iter().skip(i + 1).any(|(t, d)| *d == 0 && is_kw(t, "where"))
    });
    if dangerous
        || (!executable.is_empty()
            && verb.is_some_and(|i| {
                let (t, _) = &toks[i];
                is_kw(t, "update") || is_kw(t, "delete")
            }))
    {
        return true;
    }
    executable.iter().any(|body| needs_where_confirmation(body, mysql))
}

/// What Run asks about. A selected routine is sent unsplit, and MySQL runs whatever statements follow it, so its
/// later pieces are checked too. Where the body ends is not worked out: a body's own write may ask once, harmlessly.
pub fn run_needs_where_confirmation(sql: &str, mysql: bool) -> bool {
    if needs_where_confirmation(sql, mysql) {
        return true;
    }
    if !is_routine(sql) {
        return false;
    }
    // MariaDB runs `BEGIN NOT ATOMIC`, `IF`, `WHILE`… at once, and their writes may follow `THEN` or `DO`: look from
    // each one. The first piece is spared unless it is a block itself, since `AFTER UPDATE ON t` is not a write.
    let block = first_word(sql).eq_ignore_ascii_case("begin");
    split(sql, mysql).into_iter().enumerate().any(|(n, r)| {
        let piece = &sql[r];
        let low = piece.to_ascii_lowercase();
        needs_where_confirmation(piece, mysql)
            || (block || n > 0)
                && low
                    .match_indices("delete")
                    .chain(low.match_indices("update"))
                    .any(|(i, _)| needs_where_confirmation(&piece[i..], mysql))
    })
}

fn trim_start(sql: &str, r: Range<usize>, mysql: bool) -> Range<usize> {
    let mut at = r.start;
    loop {
        let rest = &sql[at..r.end];
        let t = rest.trim_start();
        at = r.end - t.len();
        if dash_comment(t, mysql) || t.starts_with('#') {
            at += t.find('\n').unwrap_or(t.len());
        } else if t.starts_with("/*") && !(mysql && executable_comment(t)) {
            at += t.find("*/").map_or(t.len(), |e| e + 2);
        } else {
            return at..r.end;
        }
    }
}

/// The `:name` bind parameters of `sql`, in order, as (bytes of `:name`, name). What is in a quote or a comment is
/// not one (the same rules as `split`), nor is a `:` stuck to a word or another `:` (`label:BEGIN`, `a::int`).
pub fn params(sql: &str, backslash_escapes: bool) -> Vec<(Range<usize>, &str)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut it = sql.char_indices().peekable();
    let mut before = ' ';
    while let Some((i, c)) = it.next() {
        match c {
            '\'' | '"' | '`' => {
                while let Some((_, q)) = it.next() {
                    if q == '\\' && backslash_escapes && c != '`' {
                        it.next();
                    } else if q == c {
                        break;
                    }
                }
            }
            '[' if !backslash_escapes => while it.next().is_some_and(|(_, c)| c != ']') {},
            '#' => while it.next().is_some_and(|(_, c)| c != '\n') {},
            '-' if dash_comment(&sql[i..], backslash_escapes) => while it.next().is_some_and(|(_, c)| c != '\n') {},
            '/' if it.peek().is_some_and(|&(_, n)| n == '*') => {
                it.next();
                while let Some((_, c)) = it.next() {
                    if c == '*' && it.next_if(|&(_, n)| n == '/').is_some() {
                        break;
                    }
                }
            }
            ':' if before != ':' && !word(before) => {
                let rest = &sql[i + 1..];
                if rest.starts_with(|c: char| c.is_alphabetic() || c == '_') {
                    let len = rest.find(|c| !word(c)).unwrap_or(rest.len());
                    out.push((i..i + 1 + len, &rest[..len]));
                    while it.next_if(|&(at, _)| at <= i + len).is_some() {}
                    // The name's last letter: a `:` stuck to it is not another parameter.
                    before = 'a';
                    continue;
                }
            }
            _ => {}
        }
        before = c;
    }
    out
}

/// `sql` with each parameter replaced by its value, written as typed. A name without a value stays.
pub fn bind(sql: &str, backslash_escapes: bool, values: &HashMap<String, String>) -> String {
    let mut out = sql.to_string();
    // From the end, so the earlier ranges stay right.
    for (range, name) in params(sql, backslash_escapes).into_iter().rev() {
        if let Some(value) = values.get(name) {
            out.replace_range(range, value);
        }
    }
    out
}

/// What a new layout must keep: each word (its case may change), each quoted text and comment byte for byte, and
/// each other character. Spaces between them are the layout. Also the byte range of each.
fn pieces(sql: &str, backslash_escapes: bool) -> Vec<(Range<usize>, String)> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut out = Vec::new();
    let mut it = sql.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if c.is_whitespace() {
            continue;
        }
        let mut end = i + c.len_utf8();
        match c {
            // `[a name]` is a quoted name in SQLite.
            '\'' | '"' | '`' | '[' if c != '[' || !backslash_escapes => {
                let close = if c == '[' { ']' } else { c };
                while let Some((at, q)) = it.next() {
                    end = at + q.len_utf8();
                    if q == '\\' && backslash_escapes && c != '`' {
                        if let Some((at, escaped)) = it.next() {
                            end = at + escaped.len_utf8();
                        }
                    } else if q == close {
                        // A doubled quote is part of the text: `'it' 's'` must not pass for `'it''s'`.
                        match it.next_if(|&(_, n)| n == close && close != ']') {
                            Some((at, n)) => end = at + n.len_utf8(),
                            None => break,
                        }
                    }
                }
            }
            '/' if it.peek().is_some_and(|&(_, n)| n == '*') => {
                end = sql[i + 2..].find("*/").map_or(sql.len(), |n| i + n + 4);
            }
            '#' => end = sql[i..].find('\n').map_or(sql.len(), |n| i + n),
            '-' if dash_comment(&sql[i..], backslash_escapes) => {
                end = sql[i..].find('\n').map_or(sql.len(), |n| i + n);
            }
            c if word(c) => {
                end = sql[i..].find(|c| !word(c)).map_or(sql.len(), |n| i + n);
            }
            _ => {}
        }
        while it.next_if(|&(at, _)| at < end).is_some() {}
        let text = &sql[i..end];
        let kept = if word(c) {
            text.to_lowercase()
        } else if text.starts_with("/*") && !executable_comment(text) {
            // A plain comment may be indented again; what the server runs (`/*! */`) may not change.
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            text.trim_end().to_string()
        };
        out.push((i..end, kept));
    }
    out
}

/// `b'01'` and `@@name` must stay glued, which `pieces` cannot tell; an unclosed quote is not worth laying out.
fn must_stay_as_typed(sql: &str, backslash_escapes: bool) -> bool {
    tokens(sql, backslash_escapes).is_none_or(|toks| {
        toks.windows(2).any(|w| match w {
            [Tok::Word(b), Tok::Str] => b.eq_ignore_ascii_case("b"),
            [Tok::Punct('@'), Tok::Punct('@')] => true,
            _ => false,
        })
    })
}

/// MySQL reads these as functions only when the `(` touches the name ("Function Name Parsing" in its manual).
const GLUED_FUNCTIONS: &[&str] = &[
    "adddate",
    "bit_and",
    "bit_or",
    "bit_xor",
    "cast",
    "count",
    "curdate",
    "curtime",
    "date_add",
    "date_sub",
    "extract",
    "group_concat",
    "max",
    "mid",
    "min",
    "now",
    "position",
    "session_user",
    "std",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "subdate",
    "substr",
    "substring",
    "sum",
    "sysdate",
    "system_user",
    "trim",
    "var_pop",
    "var_samp",
    "variance",
];

/// The query laid out over several lines with upper-case keywords. Strings and quoted names keep their case.
/// `None`: the layout would change what the statement does, so it is left alone.
pub fn format(sql: &str, indent: u8, backslash_escapes: bool) -> Option<String> {
    use sqlformat::{Dialect, FormatOptions, Indent, QueryParams};
    if must_stay_as_typed(sql, backslash_escapes) {
        return None;
    }
    let options = FormatOptions {
        indent: Indent::Spaces(indent),
        uppercase: Some(true),
        // SQLite's `[a name]`: the generic dialect pads it with spaces, which become part of the name.
        dialect: if backslash_escapes {
            Dialect::Generic
        } else {
            Dialect::SQLServer
        },
        ..Default::default()
    };
    // The library reads the `=:` of `id=:id` as an operator and splits the parameter, so give each one a space.
    let mut spaced = sql.to_string();
    for (range, _) in params(sql, backslash_escapes).into_iter().rev() {
        if !sql[..range.start].ends_with(|c: char| c.is_whitespace() || c == '(') {
            spaced.insert(range.start, ' ');
        }
    }
    let mut out = sqlformat::format(&spaced, &QueryParams::None, &options);
    // The library is not trusted: it has split numbers and names, and rewritten a string that followed `'a\\'`.
    let (before, after) = (pieces(sql, backslash_escapes), pieces(&out, backslash_escapes));
    if !before.iter().map(|p| &p.1).eq(after.iter().map(|p| &p.1)) {
        return None;
    }
    // Two repairs, from the end so the earlier ranges stay right.
    for i in (0..after.len()).rev() {
        // It breaks `COUNT(` into `COUNT (` when the arguments go on lines of their own.
        if backslash_escapes
            && after.get(i + 1).is_some_and(|open| open.1 == "(")
            && GLUED_FUNCTIONS.contains(&after[i].1.as_str())
            && before[i].0.end == before[i + 1].0.start
        {
            out.replace_range(after[i].0.end..after[i + 1].0.start, "");
        }
        // It upper-cases a table called `status` or `events`, and on Linux MySQL table names differ by case.
        // shortcut: not the second table of `FROM a, status`; parse the list if that bites.
        let names_table = i > 0 && ["from", "join", "into", "update", "table", "."].contains(&after[i - 1].1.as_str())
            || after.get(i + 1).is_some_and(|dot| dot.1 == ".");
        let typed = &sql[before[i].0.clone()];
        if names_table && typed.eq_ignore_ascii_case(&out[after[i].0.clone()]) {
            out.replace_range(after[i].0.clone(), typed);
        }
    }
    Some(out)
}

/// What a plain `SELECT … FROM one_table [WHERE|ORDER BY|LIMIT …]` reads, so its result can be edited.
#[derive(Debug, PartialEq)]
pub struct Source {
    pub db: Option<String>,
    pub table: String,
    /// `None` for `SELECT *`; otherwise one entry per selected item: the column name when the item is a bare column
    /// (so a computed value or an alias, which may even reuse a real column's name, is `None` and stays read-only).
    pub columns: Option<Vec<Option<String>>>,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Quoted(String),
    Str,
    Punct(char),
}

// shortcut: a backslash escapes in both string quotes here, as MySQL does. SQLite reads it literally, so
// `single_table` refuses any backslash there.
fn tokenize(sql: &str) -> Option<Vec<Tok>> {
    tokens(sql, false)
}

/// `mysql`: `"x"` is a string, not a name, and `--` starts a comment only before a space.
fn tokens(sql: &str, mysql: bool) -> Option<Vec<Tok>> {
    let mut out = Vec::new();
    let mut it = sql.chars().peekable();
    while let Some(c) = it.next() {
        // The same rule as `dash_comment`, which `split` and the others use.
        let dashes = c == '-' && {
            let mut ahead = it.clone();
            ahead.next() == Some('-') && (!mysql || ahead.next().is_none_or(char::is_whitespace))
        };
        match c {
            c if c.is_whitespace() => {}
            '#' => while it.next_if(|&n| n != '\n').is_some() {},
            '-' if dashes => while it.next_if(|&n| n != '\n').is_some() {},
            '/' if it.peek() == Some(&'*') => {
                it.next();
                loop {
                    match it.next()? {
                        '*' if it.peek() == Some(&'/') => {
                            it.next();
                            break;
                        }
                        _ => {}
                    }
                }
            }
            '\'' | '"' | '`' => {
                let mut name = String::new();
                loop {
                    match it.next()? {
                        '\\' if c != '`' => {
                            it.next()?;
                        }
                        q if q == c && it.peek() == Some(&c) => {
                            it.next();
                            name.push(c);
                        }
                        q if q == c => break,
                        o => name.push(o),
                    }
                }
                let string = c == '\'' || (c == '"' && mysql);
                out.push(if string { Tok::Str } else { Tok::Quoted(name) });
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' => {
                let mut w = String::from(c);
                while let Some(n) = it.next_if(|n| n.is_alphanumeric() || *n == '_' || *n == '$') {
                    w.push(n);
                }
                out.push(Tok::Word(w));
            }
            c => out.push(Tok::Punct(c)),
        }
    }
    Some(out)
}

fn is_kw(t: &Tok, kw: &str) -> bool {
    matches!(t, Tok::Word(w) if w.eq_ignore_ascii_case(kw))
}

fn ident(t: Option<&Tok>) -> Option<&str> {
    match t? {
        Tok::Word(w) | Tok::Quoted(w) => Some(w),
        _ => None,
    }
}

/// Functions that fold many rows into one, from the MySQL, MariaDB and SQLite manuals.
// shortcut: SQLite's two-argument `max(a, b)` is refused too, and a user-defined aggregate is not seen.
const AGGREGATES: &[&str] = &[
    "avg",
    "bit_and",
    "bit_or",
    "bit_xor",
    "count",
    "group_concat",
    "json_arrayagg",
    "json_group_array",
    "json_group_object",
    "json_objectagg",
    "jsonb_group_array",
    "jsonb_group_object",
    "max",
    "median",
    "min",
    "std",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "string_agg",
    "sum",
    "total",
    "var_pop",
    "var_samp",
    "variance",
];

fn calls_aggregate(toks: &[Tok]) -> bool {
    toks.windows(2)
        .any(|w| w[1] == Tok::Punct('(') && AGGREGATES.iter().any(|a| is_kw(&w[0], a)))
}

/// The table a statement reads when it is one `SELECT` of one table, with no join, grouping, union or alias:
/// then each row of the result is one row of that table. `None` for anything else.
pub fn single_table(sql: &str, mysql: bool) -> Option<Source> {
    // The server runs what is inside these, a `UNION` included, and `tokens` skips them as comments.
    if mysql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return None;
    }
    // On SQLite `'C:\'` is a whole string, which `tokens` would read on past, hiding a `UNION` after it. So would
    // the `'` or `--` inside a `[name]`, which `tokens` does not know.
    if !mysql && sql.contains(['\\', '[']) {
        return None;
    }
    let toks = tokens(sql, mysql)?;
    let distinct = toks
        .get(1)
        .is_some_and(|t| ["distinct", "distinctrow", "all"].iter().any(|k| is_kw(t, k)));
    if !is_kw(toks.first()?, "select") || distinct {
        return None;
    }
    let (mut depth, mut items, mut cur, mut i) = (0i32, Vec::new(), Vec::new(), 1);
    let from = loop {
        let t = toks.get(i)?;
        match t {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') => depth -= 1,
            Tok::Punct(',') if depth == 0 => {
                items.push(std::mem::take(&mut cur));
                i += 1;
                continue;
            }
            _ if depth == 0 && is_kw(t, "from") => break i,
            _ => {}
        }
        cur.push(t.clone());
        i += 1;
    };
    items.push(cur);
    let first = ident(toks.get(from + 1))?.to_string();
    let (db, table, mut j) = if toks.get(from + 2) == Some(&Tok::Punct('.')) {
        (Some(first), ident(toks.get(from + 3))?.to_string(), from + 4)
    } else {
        (None, first, from + 2)
    };
    // After the table only a filter, an order or a limit may follow: an alias, a comma or a join means other rows.
    if toks
        .get(j)
        .is_some_and(|t| !["where", "order", "limit"].iter().any(|k| is_kw(t, k)))
    {
        return None;
    }
    let banned = [
        "join",
        "union",
        "intersect",
        "except",
        "group",
        "having",
        "into",
        "for",
        "window",
        "straight_join",
    ];
    while let Some(t) = toks.get(j) {
        // An aggregate in the `ORDER BY` folds the rows into one just as one in the list does.
        if banned.iter().any(|k| is_kw(t, k)) || is_kw(t, "order") && calls_aggregate(&toks[j..]) {
            return None;
        }
        j += 1;
    }
    if items.iter().any(|item| calls_aggregate(item)) {
        return None;
    }
    let is_star = |it: &[Tok]| match it {
        [Tok::Punct('*')] => true,
        [q, Tok::Punct('.'), Tok::Punct('*')] => ident(Some(q)).is_some_and(|q| q.eq_ignore_ascii_case(&table)),
        _ => false,
    };
    let columns = if items.len() == 1 && is_star(&items[0]) {
        None
    } else if items.iter().any(|it| is_star(it)) {
        return None;
    } else {
        Some(
            items
                .iter()
                .map(|it| match it.as_slice() {
                    [c] => ident(Some(c)).map(str::to_string),
                    [q, Tok::Punct('.'), c] if ident(Some(q)).is_some_and(|q| q.eq_ignore_ascii_case(&table)) => {
                        ident(Some(c)).map(str::to_string)
                    }
                    _ => None,
                })
                .collect(),
        )
    };
    Some(Source { db, table, columns })
}

/// The statement the caret (a byte offset) is in. Between two statements it takes the one that ended on the caret's
/// line, else the next one; after the last one, the last one.
pub fn at(sql: &str, caret: usize, backslash_escapes: bool) -> Option<Range<usize>> {
    at_in(sql, caret, &split(sql, backslash_escapes))
}

/// Like `at`, using the ranges already parsed for this text and dialect.
pub fn at_in(sql: &str, caret: usize, all: &[Range<usize>]) -> Option<Range<usize>> {
    // `end + 1` so a caret right after the `;` still belongs to the statement it closes.
    let mut i = all.partition_point(|r| caret > r.end + 1);
    if i == all.len() {
        return all.last().cloned();
    }
    // Spaces or a comment after a `;` are still that line: running the next line's statement from there can delete.
    if i > 0 && caret < all[i].start && !sql[all[i - 1].end..caret].contains('\n') {
        i -= 1;
    }
    Some(all[i].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_updates_and_deletes_without_an_outer_where() {
        let guard = |s: &str| needs_where_confirmation(s, false);
        for sql in [
            "UPDATE t SET x = 1",
            "delete from t",
            "WITH c AS (SELECT 1) UPDATE t SET x=1",
            "UPDATE t SET x = (SELECT y FROM z WHERE z.id=t.id)",
            "WITH c AS (SELECT * FROM x WHERE y=1) DELETE FROM t",
            "UPDATE t SET x = `where`",
        ] {
            assert!(guard(sql), "{sql}");
        }
        for sql in [
            "UPDATE t SET x = 1 WHERE id = 2",
            "DELETE FROM t WHERE id IN (SELECT id FROM x)",
            "UPDATE t SET x = 'WHERE' /* WHERE */ WHERE id=1",
            "SELECT 'UPDATE t SET x=1'",
            "CREATE TRIGGER tr AFTER UPDATE ON t BEGIN DELETE FROM x; END",
        ] {
            assert!(!guard(sql), "{sql}");
        }
        for (sql, asks) in [
            ("ANALYZE DELETE FROM n", true),
            ("analyze format=json update n set a = 1", true),
            ("EXPLAIN ANALYZE DELETE FROM n", true),
            ("SET STATEMENT max_statement_time=10 FOR DELETE FROM n", true),
            ("set statement a=1 for analyze delete from n", true),
            ("ANALYZE DELETE FROM n WHERE a = 1", false),
            // These two do not run the statement.
            ("EXPLAIN DELETE FROM n", false),
            ("ANALYZE TABLE n", false),
        ] {
            assert_eq!(needs_where_confirmation(sql, true), asks, "{sql}");
        }
        assert!(needs_where_confirmation("/*!40000 UPDATE t SET x=1 */", true));
        assert!(needs_where_confirmation("UPDATE t SET x=1 --no filter\n", true));
        assert!(needs_where_confirmation("UPDATE t SET x=1 -- WHERE id=1\n", true));
        assert!(!needs_where_confirmation(
            "UPDATE t SET x=1 WHERE id=1 -- no more\n",
            true
        ));
        assert!(guard("UPDATE t SET [where] = 1"));
        assert!(!guard("UPDATE t SET x = 1 WHERE [id] = 2"));
        assert!(run_needs_where_confirmation(
            "CREATE PROCEDURE p() SELECT 1; DELETE FROM orders;",
            true
        ));
        assert!(!run_needs_where_confirmation(
            "CREATE TRIGGER tr AFTER UPDATE ON t BEGIN DELETE FROM x; END",
            false
        ));
        // MariaDB runs this block at once.
        assert!(run_needs_where_confirmation(
            "BEGIN NOT ATOMIC DELETE FROM orders; END",
            true
        ));
        assert!(!run_needs_where_confirmation(
            "BEGIN NOT ATOMIC DELETE FROM orders WHERE id = 1; END",
            true
        ));
        assert!(run_needs_where_confirmation(
            "BEGIN NOT ATOMIC IF 1 THEN UPDATE orders SET a = 1; END IF; END",
            true
        ));
        for after_a_routine in [
            "BEGIN NOT ATOMIC DELETE FROM orders; END",
            "IF 1 THEN DELETE FROM orders; END IF",
        ] {
            let sql = format!("CREATE PROCEDURE p() SELECT 1; {after_a_routine}");
            assert!(run_needs_where_confirmation(&sql, true), "{sql}");
        }
    }

    #[test]
    fn only_a_statement_that_cannot_write_counts_as_reading() {
        for sql in [
            "-- x\nSELECT 1",
            "WITH c AS (SELECT 1) SELECT * FROM c WHERE a = 'delete'",
        ] {
            assert!(only_reads(sql), "{sql}");
        }
        for sql in [
            "WITH c AS (SELECT 1) DELETE FROM t",
            "with c as (select 1) update t set a = 1",
            "WITH c AS (SELECT 'open",
            "CALL p()",
        ] {
            assert!(!only_reads(sql), "{sql}");
        }
    }

    #[test]
    fn what_the_server_runs_or_folds_is_not_one_table() {
        // The server reads these as a `UNION`: editing a row of `u` would write to `t`.
        for sql in [
            "SELECT * FROM t WHERE id = 1 --1 UNION SELECT * FROM u",
            "SELECT * FROM t WHERE id = 99 /*! UNION SELECT * FROM u */",
            "SELECT * FROM t WHERE id = 99 /*M! UNION SELECT * FROM u */",
        ] {
            assert_eq!(single_table(sql, true), None, "{sql}");
        }
        assert!(single_table("SELECT * FROM t WHERE id = 1 --1 UNION SELECT * FROM u", false).is_some());
        let hidden = r"SELECT * FROM t WHERE a = 'C:\' UNION SELECT * FROM u -- don't";
        assert_eq!(single_table(hidden, false), None);
        let bracket = "SELECT * FROM t WHERE [it's] = 1 UNION SELECT * FROM u -- '";
        assert_eq!(single_table(bracket, false), None);
        let backtick = r"SELECT * FROM t WHERE `a\` = 1 UNION SELECT * FROM u -- `";
        assert_eq!(single_table(backtick, true), None);
        assert!(single_table("SELECT * FROM t -- UNION\nWHERE id = 1", true).is_some());
        for sql in [
            "SELECT id, name, MAX(price) FROM t",
            "SELECT id, count (*) FROM t",
            "SELECT * FROM t ORDER BY SUM(price)",
        ] {
            assert_eq!(single_table(sql, true), None, "{sql}");
        }
        for sql in [
            "SELECT id, upper(name), `max` FROM t",
            "SELECT * FROM t WHERE price = (SELECT MAX(price) FROM t) ORDER BY id",
        ] {
            assert!(single_table(sql, true).is_some(), "{sql}");
        }
    }

    #[test]
    fn single_table_reads_plain_selects_only() {
        let src = |s: &str| single_table(s, false);
        let quoted = "SELECT id, \"name\" FROM t";
        assert_eq!(
            single_table(quoted, true).unwrap().columns,
            Some(vec![Some("id".into()), None]),
            "a MySQL string must not be written to the column it spells"
        );
        assert_eq!(
            src("select * from `shop`.orders where id > 3 order by id limit 5;"),
            Some(Source {
                db: Some("shop".into()),
                table: "orders".into(),
                columns: None
            })
        );
        let s = src("SELECT id, o.name, CONCAT(a, b) AS c, name AS id, 'x' FROM o").unwrap();
        assert_eq!(
            s.columns,
            Some(vec![Some("id".into()), Some("name".into()), None, None, None]),
            "an alias or an expression is never a plain column"
        );
        assert!(src("SELECT id FROM t WHERE x IN (SELECT y FROM u)").is_some());
        for no in [
            "SELECT * FROM a JOIN b ON a.id = b.id",
            "SELECT * FROM a, b",
            "SELECT * FROM a x",
            "SELECT * FROM a AS x",
            "SELECT id, COUNT(*) FROM a GROUP BY id",
            "SELECT * FROM a UNION SELECT * FROM b",
            "SELECT DISTINCT id FROM a",
            "SELECT *, id FROM a",
            "SELECT * FROM (SELECT 1) t",
            "SELECT 1",
            "UPDATE a SET x = 1",
            "SELECT 'unterminated FROM a",
        ] {
            assert!(src(no).is_none(), "{no}");
        }
    }

    #[test]
    fn format_breaks_lines_and_upcases_keywords_only() {
        let out = format("select a,b from t where name='Bob' and x=1", 4, false).unwrap();
        assert!(
            format("select a from t where x=1 and y=2", 2, false)
                .unwrap()
                .contains("\n  x"),
            "two spaces"
        );
        assert!(out.contains("\n    "), "four spaces");
        assert!(out.lines().count() > 3, "{out}");
        assert!(
            out.contains("SELECT") && out.contains("FROM") && out.contains("WHERE"),
            "{out}"
        );
        assert!(out.contains("'Bob'"), "{out}");
    }

    #[test]
    fn format_refuses_what_it_would_change() {
        for sql in [
            "select 0x41",
            "select 1E5",
            "select b'01'",
            "select @@autocommit",
            "select 'open",
            "select 1 as a$b",
            // The library lays out the string after a `\\` as code, spaces and all.
            r"insert into n values ('C:\\', 'x  y(z)')",
            r#"insert into n values ("a\\", 'y  z(w)')"#,
        ] {
            assert_eq!(format(sql, 4, true), None, "{sql}");
        }
        for sql in [
            "select a, count(*) from t where x != 1 and y <=> 2 -- end\norder by a;\nselect 2",
            "select /* it's */ 'it\\'s  x', `a``b`, a.b, -1.5 from t where n in (:id, 2)",
            "select 1 /* a long\n     comment */, 2",
        ] {
            assert!(format(sql, 4, true).is_some(), "{sql}");
        }
        let out = format("select a from status join db.events e on e.id = status.id", 4, true).unwrap();
        for name in ["status\n", "db.events", "status.id"] {
            assert!(out.contains(name), "{name:?} in {out}");
        }
        assert!(out.contains("SELECT") && out.contains("JOIN"), "{out}");
        assert_eq!(pieces("'it''s'", true).len(), 1);
        assert_eq!(pieces("'it' 's'", true).len(), 2);
        let out = format("select group_concat(a order by a separator ', ') from t", 4, true).unwrap();
        assert!(out.contains("GROUP_CONCAT(a"), "{out}");
        let kept = "select '0x41 b', x'41', 1e5, 1.5e-3, a1, @x -- 0x41";
        assert!(format(kept, 4, true).is_some());
        let out = format("select [my col] from [order items]", 4, false).unwrap();
        assert!(out.contains("[my col]") && out.contains("[order items]"), "{out}");
    }

    fn parts(s: &str) -> Vec<&str> {
        split(s, true).into_iter().map(|r| s[r].trim()).collect()
    }

    #[test]
    fn splits_on_semicolons_outside_quotes_and_comments() {
        assert_eq!(
            parts("SELECT 1; SELECT ';'; -- x; y\nSELECT `a;b`"),
            ["SELECT 1", "SELECT ';'", "SELECT `a;b`"]
        );
        assert_eq!(parts("/* a; */ SELECT 1;;  ;"), ["SELECT 1"]);
        assert_eq!(parts("   -- only a comment"), Vec::<&str>::new());
    }

    #[test]
    fn backslash_escape_depends_on_the_engine() {
        assert_eq!(split(r"SELECT 'a\'; b'", true).len(), 1);
        assert_eq!(split(r"SELECT 'a\'; SELECT 2", false).len(), 2);
    }

    #[test]
    fn a_commented_out_statement_never_runs() {
        let s = "--old; DELETE FROM t";
        assert!(split(s, false).is_empty(), "SQLite: all one comment");
        // MySQL needs the space, so there `--old` is code and the server rejects it.
        assert_eq!(parts(s), ["--old", "DELETE FROM t"]);
    }

    #[test]
    fn finds_where_routine_bodies_start() {
        for body in [
            "CREATE TRIGGER x AFTER INSERT ON t BEGIN\n UPDATE s SET end = 1;\n DELETE FROM b;\nEND",
            "CREATE PROCEDURE p() BEGIN SELECT begin FROM s; END",
            "DELIMITER //\nCREATE PROCEDURE p() BEGIN DELETE FROM b; END //\nDELIMITER ;",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN DELETE FROM b; END",
            "BEGIN NOT ATOMIC DELETE FROM b; END",
        ] {
            let script = format!("SELECT 1;\n{body};\nDELETE FROM c");
            assert_eq!(first_body(&script, true), Some(10), "{body}");
        }
        // The statement before it has no `;`, so the routine does not start its own piece.
        for script in [
            "USE shop\nDELIMITER //\nCREATE PROCEDURE p() BEGIN\n DELETE FROM a;\n DELETE FROM b;\nEND //",
            "SELECT 1\nCREATE TRIGGER x AFTER INSERT ON t BEGIN\n DELETE FROM a;\n DELETE FROM b;\nEND;",
            "ALTER EVENT e DO BEGIN\n DELETE FROM b;\nEND",
            "IF 1 THEN\n DELETE FROM b;\nEND IF",
        ] {
            assert_eq!(first_body(script, true), Some(0), "{script}");
        }
        assert_eq!(first_body("BEGIN; DELETE FROM a; COMMIT", true), None, "a transaction");
        let plain = "ALTER TABLE t ADD procedure_id INT; DROP TRIGGER x; SELECT 'x' WHERE a IS NOT NULL";
        assert_eq!(first_body(plain, true), None);
        assert_eq!(first_body("CREATE TABLE t (a); SELECT 'create trigger'", true), None);
        assert_eq!(first_word("-- c\n/* d */ BeGiN;"), "BeGiN");
    }

    #[test]
    fn routines_are_recognised() {
        assert!(is_routine(
            "-- x\nCREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1; END"
        ));
        assert!(is_routine("create definer=`a`@`%` procedure p() begin select 1; end"));
        assert!(!is_routine("CREATE TABLE t (a); SELECT 1"));
        assert!(!is_routine("SELECT 1"));
    }

    #[test]
    fn finds_the_statement_under_the_caret() {
        let s = "SELECT 1;\nSELECT 2;";
        assert_eq!(&s[at(s, 3, false).unwrap()], "SELECT 1");
        assert_eq!(&s[at(s, 9, false).unwrap()], "SELECT 1"); // right after the first `;`
        assert_eq!(&s[at(s, 12, false).unwrap()], "SELECT 2");
        assert_eq!(&s[at(s, s.len(), false).unwrap()], "SELECT 2");
        assert!(at("  ", 1, false).is_none());
    }

    #[test]
    fn the_rest_of_a_line_belongs_to_the_statement_that_ended_on_it() {
        let s = "SELECT 1;  -- check\n\nDELETE FROM t; SELECT 3";
        let pick = |caret| &s[at(s, caret, true).unwrap()];
        for caret in [10, s.find('\n').unwrap()] {
            assert_eq!(pick(caret), "SELECT 1", "{caret}");
        }
        assert_eq!(
            pick(s.find('\n').unwrap() + 1),
            "DELETE FROM t",
            "a blank line takes the next one"
        );
        assert_eq!(pick(s.find("SELECT 3").unwrap()), "SELECT 3");
        assert_eq!(pick(s.len() - 2), "SELECT 3");
    }

    #[test]
    fn parameters_are_found_only_in_code() {
        let names = |s: &str, esc| {
            params(s, esc)
                .into_iter()
                .map(|(_, n)| n.to_string())
                .collect::<Vec<_>>()
        };
        let sql = "SELECT ':a', \":b\", `:c`, a::int, x := 1, lbl:BEGIN -- :d\n# :e\n/* :f */ WHERE id=:id OR p IN(:id,:_p2) :é";
        assert_eq!(names(sql, true), ["id", "id", "_p2", "é"]);
        assert_eq!(
            names("SELECT 'a\\' , :x , '", true),
            [""; 0],
            "MySQL: the quote is escaped"
        );
        assert_eq!(names("SELECT 'a\\' , :x , '", false), ["x"], "SQLite: it is not");
        assert_eq!(
            names("SELECT 1 --:x", true),
            ["x"],
            "MySQL: `--` needs a space to be a comment"
        );
        assert_eq!(names("SELECT 1 --:x", false), [""; 0]);
        assert_eq!(names(":a:b : c :1", false), ["a"]);
        let values = HashMap::from([
            ("id".to_string(), "42".to_string()),
            ("n".to_string(), "'O''B'".to_string()),
        ]);
        assert_eq!(
            bind("SELECT :n, ':id' WHERE a=:id OR b=:id AND c=:other", false, &values),
            "SELECT 'O''B', ':id' WHERE a=42 OR b=42 AND c=:other"
        );
        let formatted = format(
            "select :a,:b from t where id=:c and n in(:d,:e) and x>=:f limit :g",
            4,
            false,
        )
        .unwrap();
        assert_eq!(
            names(&formatted, false),
            ["a", "b", "c", "d", "e", "f", "g"],
            "{formatted}"
        );
    }

    #[test]
    fn a_bracketed_name_is_one_name_on_sqlite_only() {
        let split_by = "SELECT [a;b] FROM t";
        assert_eq!((split(split_by, false).len(), split(split_by, true).len()), (1, 2));
        let sql = "SELECT [:x] FROM t WHERE y = :y";
        let names = |mysql| params(sql, mysql).into_iter().map(|(_, n)| n).collect::<Vec<_>>();
        assert_eq!(names(false), ["y"]);
        assert_eq!(names(true), ["x", "y"]);
    }

    #[test]
    fn a_mysql_executable_comment_is_a_statement() {
        let s = "/*!40014 SET X=0 */;\n/*M!100100 SET Y=0 */;\nSELECT 1";
        assert_eq!(parts(s), ["/*!40014 SET X=0 */", "/*M!100100 SET Y=0 */", "SELECT 1"]);
        assert_eq!(split(s, false).len(), 1, "SQLite: only a comment");
    }
}
