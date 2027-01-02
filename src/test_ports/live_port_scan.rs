#![cfg(test)]

//! The scan behind
//! `test_ports::tests::nothing_names_the_live_runner_port_without_a_reason`:
//! every place in the crate that names the live primary runner's port, 9876, or
//! takes it from something that gives it.
//!
//! The box a suite runs on can have a live runner on 9876 that hosts other
//! people's sessions. A test reaches it through a fixture that registers a
//! primary there, through a state built without `cfg(test)` (every test under
//! `tests/`), or through production code that dials the constant instead of
//! `SupervisorState::runner_api_port`, whatever the test's fixture says. So the
//! scan reads production code too. It reports:
//!
//! * in all code, the names `default_primary`, `DEFAULT_RUNNER_API_PORT` and
//!   `RUNNER_API_PORT`, the number 9876 (`9876`, `9_876`, `9876u16`), and a
//!   string literal that holds 9876 as a whole number: a URL or an address to
//!   dial, or JSON that parses to a runner's config;
//! * under `tests/`, `SupervisorState::new`, which gives a test there the live
//!   port without naming it, and the supervisor binary's `CARGO_BIN_EXE_…` name,
//!   which boots a supervisor that polls it unless its settings say otherwise.
//!   (`SupervisorConfig::from_args` would too; `config::tests` already fails an
//!   integration test that calls it.)
//!
//! [`permitted`] lists the items that may, each with its reason and the exact
//! number of mentions it holds, so one more in a permitted item fails as well.
//!
//! What it does not see: a port computed at run time (`9875 + 1`) or written in
//! another radix, a name renamed where it is imported (the `use` itself is
//! seen), an `impl`, `trait` or `mod` header and its attributes, and where a
//! permitted item passes the value on. What an item is, is
//! [`super::bind_scan::walk`]'s to say.

pub(crate) mod permitted;

use super::bind_scan::{crate_files, walk};
use crate::source_scan::{TokenKind, TokenTree};
use permitted::{Permitted, Why};
use std::collections::BTreeMap;
use std::path::Path;

/// One place that names the live port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mention {
    pub(crate) line: usize,
    /// The item it is in: a function's name, the name of another item, or `use`.
    pub(crate) item: String,
    /// What was found there.
    pub(crate) what: &'static str,
}

/// Names that give the live port wherever they stand.
const NAMES: [&str; 3] = [
    "default_primary",
    "DEFAULT_RUNNER_API_PORT",
    "RUNNER_API_PORT",
];

/// Scan one source file. `integration` is whether it is under `tests/`. `None`
/// when the file does not lex or its delimiters do not balance.
pub(crate) fn scan(text: &str, integration: bool) -> Option<Vec<Mention>> {
    let mut found = Vec::new();
    walk(text, integration, &mut |item| {
        mentions(item.trees, &item.name, integration, &mut found);
    })?;
    found.sort_by_key(|m| m.line);
    Some(found)
}

fn mentions(trees: &[TokenTree<'_>], item: &str, integration: bool, out: &mut Vec<Mention>) {
    for (i, tree) in trees.iter().enumerate() {
        if let Some(what) = mention(trees, i, integration) {
            out.push(Mention {
                line: tree.line(),
                item: item.to_string(),
                what,
            });
        }
        mentions(tree.inner(), item, integration, out);
    }
}

/// What the token at `i` is, when it gives the live port.
fn mention(trees: &[TokenTree<'_>], i: usize, integration: bool) -> Option<&'static str> {
    let token = trees[i].leaf()?;
    match token.kind {
        TokenKind::Ident => {
            if let Some(name) = NAMES.iter().find(|name| trees[i].is_ident(name)) {
                return Some(name);
            }
            if !integration {
                return None;
            }
            let state_new = trees[i].is_ident("SupervisorState")
                && trees.get(i + 1).is_some_and(|t| t.is_punct("::"))
                && trees.get(i + 2).is_some_and(|t| t.is_ident("new"));
            state_new.then_some("SupervisorState::new")
        }
        TokenKind::Number => is_live_port_number(token.text).then_some("the number 9876"),
        TokenKind::Str => {
            if integration && token.text.contains("CARGO_BIN_EXE_qontinui-supervisor") {
                return Some("the supervisor binary");
            }
            holds_live_port(token.text).then_some("a string with 9876")
        }
        _ => None,
    }
}

/// Whether a number literal's text is the decimal integer 9876, with any `_`
/// separators and integer suffix.
fn is_live_port_number(literal: &str) -> bool {
    let digits = literal.replace('_', "");
    digits
        .strip_prefix("9876")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['u', 'i']))
}

/// Whether `text` holds 9876 with no digit on either side of it.
fn holds_live_port(text: &str) -> bool {
    text.match_indices("9876").any(|(at, port)| {
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
        !digit(text[..at].chars().next_back()) && !digit(text[at + port.len()..].chars().next())
    })
}

/// The mentions in every `.rs` file under `root`'s `src/` and `tests/`, keyed as
/// [`crate_files`] keys them; `None` for what could not be read or lexed.
pub(crate) fn scan_crate(root: &Path) -> BTreeMap<String, Option<Vec<Mention>>> {
    crate_files(root)
        .into_iter()
        .map(|(key, file)| {
            let integration = key.starts_with("tests/");
            let found = file.and_then(|f| scan(&f.text, integration));
            (key, found)
        })
        .collect()
}

/// What is wrong between the mentions a scan found and the `table` that permits
/// them: a file the scan could not read, a mention no row permits, a count that
/// differs from its row's (none left included), and a [`Why::Live`] item whose
/// name does not say so.
pub(crate) fn problems(
    scanned: BTreeMap<String, Option<Vec<Mention>>>,
    table: &[Permitted],
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut found: Vec<BTreeMap<String, usize>> = vec![BTreeMap::new(); table.len()];
    for (path, mentions) in scanned {
        let Some(mentions) = mentions else {
            problems.push(format!("{path}: the scan could not read it"));
            continue;
        };
        for mention in mentions {
            let row = table.iter().position(|row| {
                row.file == path
                    && (row.items.is_empty()
                        || row.items.iter().any(|(item, _)| *item == mention.item))
            });
            match row {
                Some(at) => *found[at].entry(mention.item).or_default() += 1,
                None => problems.push(format!(
                    "{path}:{} {}: {}, and no row permits it",
                    mention.line, mention.item, mention.what
                )),
            }
        }
    }
    for (row, found) in table.iter().zip(&found) {
        let file = row.file;
        if row.reason.is_empty() {
            problems.push(format!("{file}: its row gives no reason"));
        }
        if row.items.is_empty() && found.is_empty() {
            problems.push(format!(
                "{file}: no longer names the live port; drop its row"
            ));
        }
        for (item, expected) in row.items {
            let count = found.get(*item).copied().unwrap_or(0);
            if count != *expected || count == 0 {
                problems.push(format!(
                    "{file} {item}: {count} mention(s), and its row has {expected}. Check that \
                     its reason ({}) holds for each, then correct the number, or drop the item \
                     at 0",
                    row.reason
                ));
            }
        }
        let named_live = |(item, _): &(&str, usize)| item.contains("live");
        if row.why == Why::Live && (row.items.is_empty() || !row.items.iter().all(named_live)) {
            problems.push(format!(
                "{file}: reaches the live port, so the name of each item has to say `live`"
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests;
