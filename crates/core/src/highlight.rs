//! Syntax highlighting with syntect, boiled down to a handful of roles the window maps to colors (so a change of theme
//! needs no new parse). Only the lines in view are parsed: the parser state is saved every `STRIDE` lines, so showing
//! line 90 000 starts from the nearest save and an edit throws away only the saves after it.
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    sync::OnceLock,
};

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

/// What a stretch of text is, for coloring. The numbers are the `role` the window's `Syntax` global switches on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Role {
    #[default]
    Plain = 0,
    /// Comments: present, but not the point.
    Muted = 1,
    /// Strings.
    Code = 4,
    /// Numbers and other constants.
    Number = 6,
    Keyword = 7,
}

static SET: OnceLock<SyntaxSet> = OnceLock::new();

/// Loads the bundled grammars on a thread (a few tens of milliseconds that start-up should not wait for) and calls
/// `done` when they are ready. Until then text is shown plain.
pub fn load_in_background(done: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        SET.get_or_init(SyntaxSet::load_defaults_newlines);
        done();
    });
}

pub fn syntax_set() -> Option<&'static SyntaxSet> {
    SET.get()
}

/// Loads the grammars on the calling thread, for tests of code that needs them.
#[cfg(test)]
pub fn syntax_set_for_tests() {
    SET.get_or_init(SyntaxSet::load_defaults_newlines);
}

/// Parser states are kept for every this-many lines. Small, because each key typed parses again from the nearest one.
const STRIDE: usize = 16;
/// A view this many lines past the last saved state does not parse all the way from there (that is whole seconds in a
/// file of 100 000 lines): it starts afresh `WARMUP` lines above itself. shortcut: a block comment that began further
/// up is then not seen until the next one starts; parse on a thread to be exact.
const MAX_GAP: usize = 2000;
const WARMUP: usize = 100;
/// A longer line (a dump's one-line INSERT) is left plain: it would be parsed again on every key.
const MAX_COLOR_LINE: usize = 10_000;

#[derive(Clone)]
struct Snapshot {
    parse: ParseState,
    stack: ScopeStack,
}

type Tokens = Vec<(Range<usize>, Role)>;

/// The tokens of the lines last asked for, so asking again after a keystroke parses only from the line that changed.
struct Cached {
    first: usize,
    lines: Vec<Tokens>,
}

pub struct Highlighter {
    set: &'static SyntaxSet,
    syntax: &'static SyntaxReference,
    /// `snapshots[&k]` is the state at the start of line `k * STRIDE`. Sparse: only where a view has been.
    snapshots: BTreeMap<usize, Snapshot>,
    cached: Option<Cached>,
    /// The role of a scope, found once. None: the scope says nothing, so an outer one decides.
    roles: HashMap<Scope, Option<Role>>,
}

impl Highlighter {
    /// For the file `name` (its extension picks the grammar). None while the grammars are loading, and for a file
    /// with no grammar of its own (plain text).
    pub fn new(name: &str) -> Option<Self> {
        let set = syntax_set()?;
        let ext = name.rsplit_once('.').map_or(name, |(_, e)| e);
        let syntax = set.find_syntax_by_extension(ext)?;
        // The state at the top of the file is always known, and exact.
        let top = Snapshot {
            parse: ParseState::new(syntax),
            stack: ScopeStack::new(),
        };
        Some(Self {
            set,
            syntax,
            snapshots: BTreeMap::from([(0, top)]),
            cached: None,
            roles: HashMap::new(),
        })
    }

    /// The text from `line` on has changed: forget what was worked out from it. The state at the start of `line` itself
    /// does not depend on it, and neither do the tokens of the lines above.
    pub fn invalidate_from(&mut self, line: usize) {
        self.snapshots.retain(|k, _| k * STRIDE <= line);
        match &mut self.cached {
            Some(c) if line > c.first => c.lines.truncate(line - c.first),
            _ => self.cached = None,
        }
    }

    /// Roles for lines `lines`, as byte ranges relative to the start of each line. `range_of(i)` gives the bytes of
    /// line `i` in `text` (without its line ending). Adjacent ranges of one role are merged.
    pub fn lines(&mut self, text: &str, lines: Range<usize>, range_of: impl Fn(usize) -> Range<usize>) -> Vec<Tokens> {
        let mut out = Vec::with_capacity(lines.len());
        let mut from = lines.start;
        // What an earlier call already worked out for the top of this view is reused as it is.
        if let Some(c) = &self.cached
            && c.first <= lines.start
        {
            let have_to = (c.first + c.lines.len()).min(lines.end);
            if have_to > lines.start {
                out.extend_from_slice(&c.lines[lines.start - c.first..have_to - c.first]);
                from = have_to;
            }
        }
        if from < lines.end {
            out.extend(self.parse(text, from..lines.end, range_of));
        }
        self.cached = Some(Cached {
            first: lines.start,
            lines: out.clone(),
        });
        out
    }

    /// Parses from the nearest saved state (or afresh, for a view far from any) and returns the tokens of `lines`.
    fn parse(&mut self, text: &str, lines: Range<usize>, range_of: impl Fn(usize) -> Range<usize>) -> Vec<Tokens> {
        let nearest = self
            .snapshots
            .range(..=lines.start / STRIDE)
            .next_back()
            .map(|(k, _)| *k);
        let k = match nearest {
            Some(k) if lines.start - k * STRIDE <= MAX_GAP => k,
            _ => {
                let k = lines.start.saturating_sub(WARMUP) / STRIDE;
                let fresh = Snapshot {
                    parse: ParseState::new(self.syntax),
                    stack: ScopeStack::new(),
                };
                self.snapshots.insert(k, fresh);
                k
            }
        };
        let Snapshot { mut parse, mut stack } = self.snapshots[&k].clone();
        let mut out = Vec::with_capacity(lines.len());
        for line in k * STRIDE..lines.end {
            if line % STRIDE == 0 {
                self.snapshots.entry(line / STRIDE).or_insert_with(|| Snapshot {
                    parse: parse.clone(),
                    stack: stack.clone(),
                });
            }
            let range = range_of(line);
            if range.len() > MAX_COLOR_LINE {
                // The state carries over as if the line were not there.
                if line >= lines.start {
                    out.push(Vec::new());
                }
                continue;
            }
            // The grammars are written for lines that end in a line break.
            let mut s = String::with_capacity(range.len() + 1);
            s.push_str(&text[range.clone()]);
            s.push('\n');
            // A line the regex engine gives up on (too much backtracking) is left plain, and the state carries on.
            let ops = parse.parse_line(&s, self.set).unwrap_or_default();
            let mut tokens: Vec<(Range<usize>, Role)> = Vec::new();
            let mut at = 0;
            let mut role = self.role_of(&stack);
            for (pos, op) in ops {
                let pos = pos.min(range.len());
                if pos > at {
                    push_merged(&mut tokens, at..pos, role);
                    at = pos;
                }
                let _ = stack.apply(&op);
                role = self.role_of(&stack);
            }
            if range.len() > at {
                push_merged(&mut tokens, at..range.len(), role);
            }
            if line >= lines.start {
                out.push(tokens);
            }
        }
        out
    }

    /// The role of the innermost scope on the stack that has one.
    fn role_of(&mut self, stack: &ScopeStack) -> Role {
        for scope in stack.as_slice().iter().rev() {
            let role = *self
                .roles
                .entry(*scope)
                .or_insert_with(|| classify(&scope.build_string()));
            if let Some(role) = role {
                return role;
            }
        }
        Role::Plain
    }
}

fn push_merged(tokens: &mut Vec<(Range<usize>, Role)>, range: Range<usize>, role: Role) {
    match tokens.last_mut() {
        Some((last, r)) if *r == role && last.end == range.start => last.end = range.end,
        _ => tokens.push((range, role)),
    }
}

/// What a scope name means for the colors, or None when it means nothing by itself (`source.rust`, `meta.block`).
fn classify(scope: &str) -> Option<Role> {
    let starts = |prefix: &str| scope.starts_with(prefix);
    // A quote mark is `punctuation.definition.string...`, so it falls through to the string around it.
    Some(if starts("comment") {
        Role::Muted
    } else if starts("string") {
        Role::Code
    } else if starts("constant") {
        Role::Number
    } else if starts("keyword") || starts("storage") {
        Role::Keyword
    } else {
        return None;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_very_long_line_is_left_plain() {
        let mut h = highlighter("query.sql");
        let text = format!("SELECT {}", "1,".repeat(MAX_COLOR_LINE));
        assert!(h.lines(&text, 0..1, |_| 0..text.len())[0].is_empty());
    }

    fn highlighter(name: &str) -> Highlighter {
        SET.get_or_init(SyntaxSet::load_defaults_newlines);
        Highlighter::new(name).unwrap_or_else(|| panic!("no grammar for {name}"))
    }

    /// (text, role) pairs of each line, for reading a test.
    fn marked(h: &mut Highlighter, text: &str) -> Vec<Vec<(String, Role)>> {
        let starts: Vec<Range<usize>> = {
            let mut at = 0;
            text.split('\n')
                .map(|l| {
                    let r = at..at + l.len();
                    at += l.len() + 1;
                    r
                })
                .collect()
        };
        let all = h.lines(text, 0..starts.len(), |i| starts[i].clone());
        all.into_iter()
            .zip(&starts)
            .map(|(tokens, r)| {
                tokens
                    .into_iter()
                    .map(|(t, role)| (text[r.start + t.start..r.start + t.end].to_string(), role))
                    .collect()
            })
            .collect()
    }

    fn role_of(tokens: &[(String, Role)], text: &str) -> Role {
        tokens
            .iter()
            .find(|(t, _)| t.contains(text))
            .unwrap_or_else(|| panic!("{text:?} not in {tokens:?}"))
            .1
    }

    #[test]
    fn a_block_comment_carries_its_state_across_lines() {
        let mut h = highlighter("query.sql");
        let lines = marked(&mut h, "/* a\nSELECT 1\n*/\nSELECT 2");
        assert_eq!(role_of(&lines[1], "SELECT"), Role::Muted);
        assert_eq!(role_of(&lines[3], "SELECT"), Role::Keyword, "the comment is closed");
    }

    #[test]
    fn sql_keywords_strings_numbers_and_comments() {
        let mut h = highlighter("query.sql");
        let lines = marked(
            &mut h,
            "SELECT name FROM t WHERE id = 42 AND n = 'x' -- why\n/* block */ DELETE FROM t",
        );
        assert_eq!(role_of(&lines[0], "SELECT"), Role::Keyword);
        assert_eq!(role_of(&lines[0], "42"), Role::Number);
        assert_eq!(role_of(&lines[0], "x"), Role::Code);
        assert_eq!(role_of(&lines[0], "why"), Role::Muted);
        assert_eq!(role_of(&lines[1], "block"), Role::Muted);
        assert_eq!(role_of(&lines[1], "DELETE"), Role::Keyword);
    }

    #[test]
    fn unknown_extensions_have_no_highlighter() {
        SET.get_or_init(SyntaxSet::load_defaults_newlines);
        assert!(Highlighter::new("notes.zzz").is_none());
    }

    #[test]
    fn a_view_far_down_matches_parsing_from_the_top_and_an_edit_invalidates_it() {
        let text: String = (0..300)
            .map(|i| if i == 10 { "/*".to_string() } else { format!("item {i}") })
            .collect::<Vec<_>>()
            .join("\n");
        let starts: Vec<Range<usize>> = {
            let mut at = 0;
            text.split('\n')
                .map(|l| {
                    let r = at..at + l.len();
                    at += l.len() + 1;
                    r
                })
                .collect()
        };
        let mut from_top = highlighter("query.sql");
        let all = from_top.lines(&text, 0..300, |i| starts[i].clone());
        let mut jumped = highlighter("query.sql");
        let tail = jumped.lines(&text, 250..260, |i| starts[i].clone());
        assert_eq!(tail, all[250..260], "line 250 is inside the comment opened on line 10");
        assert!(tail[0].iter().all(|(_, r)| *r == Role::Muted));
        // Taking the comment away at line 10 changes everything after it.
        jumped.invalidate_from(10);
        let text2 = text.replacen("/*", "--", 1);
        let after = jumped.lines(&text2, 250..251, |i| starts[i].clone());
        assert_eq!(
            role_of(
                &after[0]
                    .iter()
                    .map(|(r, role)| (
                        text2[starts[250].start + r.start..starts[250].start + r.end].to_string(),
                        *role
                    ))
                    .collect::<Vec<_>>(),
                "item"
            ),
            Role::Plain
        );
    }

    fn lines_of(text: &str) -> Vec<Range<usize>> {
        let mut at = 0;
        text.split('\n')
            .map(|l| {
                let r = at..at + l.len();
                at += l.len() + 1;
                r
            })
            .collect()
    }

    #[test]
    fn a_far_view_starts_afresh_instead_of_parsing_everything_above() {
        let text: String = (0..(MAX_GAP + 500))
            .map(|i| format!("-- note {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let starts = lines_of(&text);
        let mut h = highlighter("query.sql");
        let far = MAX_GAP + 400;
        let tokens = h.lines(&text, far..far + 3, |i| starts[i].clone());
        assert_eq!(tokens.len(), 3);
        assert!(tokens[0].iter().any(|(_, r)| *r == Role::Muted));
        // It parsed from about WARMUP lines above, not from the top: no state was saved between the two.
        let between = h
            .snapshots
            .keys()
            .filter(|&&k| k > 0 && k * STRIDE < far - WARMUP - STRIDE)
            .count();
        assert_eq!(between, 0);
    }

    #[test]
    fn showing_the_same_lines_again_after_an_edit_reuses_the_ones_above_it() {
        let text: String = (0..60).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let starts = lines_of(&text);
        let mut h = highlighter("query.sql");
        let first = h.lines(&text, 0..40, |i| starts[i].clone());
        h.invalidate_from(30);
        // Lines 0..30 must come from the cache: a range function that panics for them proves nothing parsed them.
        let again = h.lines(&text, 0..40, |i| {
            assert!(i >= 16, "line {i} was parsed again");
            starts[i].clone()
        });
        assert_eq!(first, again);
        // An edit above the view throws everything away.
        h.invalidate_from(0);
        assert!(h.cached.is_none());
    }
}
