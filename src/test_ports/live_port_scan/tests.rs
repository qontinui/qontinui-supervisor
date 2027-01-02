#![cfg(test)]
//! The live-port scan over in-memory sources: each spelling it must report in
//! each kind of code, and the look-alikes it must not.

use super::*;

/// Where a source file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Code {
    Src,
    Integration,
}

const ALL: [Code; 2] = [Code::Src, Code::Integration];

/// `(line, item, what)` of each mention in `src`, read as `code`.
fn found(src: &str, code: Code) -> Vec<(usize, String, &'static str)> {
    scan(src, code == Code::Integration)
        .expect("the fixture lexes")
        .into_iter()
        .map(|m| (m.line, m.item, m.what))
        .collect()
}

/// `expression`, on line 2 of a function named `site`.
fn in_a_function(expression: &str) -> String {
    format!("fn site() {{\n    let x = {expression};\n}}\n")
}

#[track_caller]
fn reported(expression: &str, what: &'static str, codes: &[Code]) {
    for code in ALL {
        let expected = if codes.contains(&code) {
            vec![(2, "site".to_string(), what)]
        } else {
            vec![]
        };
        assert_eq!(
            found(&in_a_function(expression), code),
            expected,
            "{expression} in {code:?}"
        );
    }
}

#[test]
fn a_name_that_gives_the_port_is_reported_in_all_code() {
    reported("RunnerConfig::default_primary()", "default_primary", &ALL);
    reported(
        "crate::config::DEFAULT_RUNNER_API_PORT",
        "DEFAULT_RUNNER_API_PORT",
        &ALL,
    );
    reported("dial(RUNNER_API_PORT)", "RUNNER_API_PORT", &ALL);
}

#[test]
fn the_number_is_reported_in_all_code_however_it_is_spelled() {
    for spelling in ["9876", "9_876", "9876u16", "9876_u16", "9876i64"] {
        reported(spelling, "the number 9876", &ALL);
        reported(
            &format!("RunnerConfig {{ port: {spelling}, ..base }}"),
            "the number 9876",
            &ALL,
        );
    }
}

#[test]
fn a_string_with_the_port_is_reported_in_all_code() {
    for literal in [
        r#""http://127.0.0.1:9876/drain""#,
        r#""9876""#,
        r##"r#"{"port": 9876}"#"##,
    ] {
        reported(literal, "a string with 9876", &ALL);
    }
}

#[test]
fn what_gives_an_integration_test_the_live_port_is_reported_there_only() {
    for expression in [
        "SupervisorState::new(config)",
        "<SupervisorState>::new(config)",
        "{ use state::SupervisorState as S; S::new(config) }",
    ] {
        reported(expression, "SupervisorState", &[Code::Integration]);
    }
    reported(
        r#"Command::new(env!("CARGO_BIN_EXE_qontinui-supervisor"))"#,
        "the supervisor binary",
        &[Code::Integration],
    );
}

#[test]
fn a_look_alike_is_not_reported() {
    for expression in [
        "98765",
        "19876",
        "9876.5",
        "0x9876",
        r#""port 98765""#,
        r#""19876""#,
        "RunnerConfig::test_primary()",
        "SharedState::clone(x)",
        "state.runner_api_port",
        "test_ports::unheld_port()",
        "1 /* 9876, RUNNER_API_PORT */",
    ] {
        reported(expression, "", &[]);
    }
    for code in ALL {
        let src = "//! :9876\n/// default_primary on 9876\nfn f() {} // 9876\n";
        assert_eq!(found(src, code), vec![], "{code:?}");
    }
}

/// A mention is attributed to its item, one in the item's attributes included.
#[test]
fn a_mention_is_attributed_to_its_item() {
    let src = "use crate::config::{A, RUNNER_API_PORT};\n\
               const PORT: u16 = 9876;\n\
               fn url() -> &'static str { \"http://127.0.0.1:9876\" }\n\
               impl T {\n    fn method(&self) { dial(9876) }\n}\n\
               #[case(9876)]\nfn case(port: u16) {}\n\
               mod inner {\n    fn f() { dial(\"127.0.0.1:9876\") }\n}\n";
    let items: Vec<(usize, String)> = found(src, Code::Src)
        .into_iter()
        .map(|(line, item, _)| (line, item))
        .collect();
    assert_eq!(
        items,
        [
            (1, "use"),
            (2, "PORT"),
            (3, "url"),
            (5, "method"),
            (7, "case"),
            (10, "f")
        ]
        .map(|(line, item)| (line, item.to_string()))
    );
}

#[test]
fn a_file_that_does_not_lex_is_not_an_empty_answer() {
    assert_eq!(scan("fn f() { \"never closed", true), None);
    assert_eq!(scan("fn f() {", true), None);
}

/// The problems of one in-memory file, `src/a.rs`, against `table`.
fn problems_of(src: &str, table: &[Permitted]) -> Vec<String> {
    problems(
        BTreeMap::from([("src/a.rs".to_string(), scan(src, false))]),
        table,
    )
}

const fn row_for(items: &'static [(&'static str, usize)], why: Why) -> Permitted {
    Permitted {
        file: "src/a.rs",
        items,
        why,
        reason: "a fixture",
    }
}

#[track_caller]
fn one_problem(src: &str, table: &[Permitted], says: &str) {
    let problems = problems_of(src, table);
    assert!(
        problems.len() == 1 && problems[0].contains(says),
        "{src}: {problems:?}"
    );
}

#[test]
fn a_row_permits_its_items_at_their_exact_count_and_no_other() {
    let once = "fn site() { dial(9876) }";
    let table = [row_for(&[("site", 1)], Why::Data)];
    assert_eq!(problems_of(once, &table), Vec::<String>::new());
    one_problem(once, &[], "src/a.rs:1 site: the number 9876");
    one_problem(
        "fn site() { dial(9876); dial(RUNNER_API_PORT) }",
        &table,
        "site: 2 mention(s), and its row has 1",
    );
    one_problem("fn site() {}", &table, "site: 0 mention(s)");
    one_problem(
        "fn site() { dial(9876) }\nfn other() { dial(9876) }",
        &table,
        "src/a.rs:2 other",
    );
    one_problem(
        "fn site() {}",
        &[row_for(&[], Why::Data)],
        "no longer names",
    );
}

#[test]
fn an_item_that_reaches_the_live_port_says_so_in_its_name() {
    let live = [row_for(&[("dials_the_live_runner", 1)], Why::Live)];
    let src = "fn dials_the_live_runner() { dial(9876) }";
    assert_eq!(problems_of(src, &live), Vec::<String>::new());
    one_problem(
        "fn site() { dial(9876) }",
        &[row_for(&[("site", 1)], Why::Live)],
        "has to say `live`",
    );
}

#[test]
fn a_file_the_scan_could_not_read_is_a_problem() {
    one_problem("fn f() {", &[], "could not read");
}
