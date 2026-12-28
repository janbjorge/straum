//! Every view and ask that Straum refuses, with every error it gives. The
//! cases are in `refused_views.txt` and `refused_asks.txt`.

use std::fmt::Write;

use straum_domain::Literal;
use straum_notation::{Error, parse, parse_ask};

use crate::common::{JAN, base, edit, strings};

/// The end of each error about a construct outside Straum SQL. The lists
/// leave it out.
const SUBSET: &str = ", the PostgreSQL subset made only for Straum";

/// A line of a list that writes a view or an ask, that text, and its errors.
struct Case<'list> {
    line: &'list str,
    text: String,
    errors: Vec<&'list str>,
}

/// The cases of a list. A list of views starts with one view. A `-` line
/// names a part of it, and each `+` line is a case with other text for that
/// part. A `?` line is an ask, after the number of its parameters. Each `!`
/// line is one error of the case above it. A case with none is correct.
fn cases(list: &str) -> Vec<Case<'_>> {
    let mut view = String::new();
    let mut part = "";
    let mut cases: Vec<Case> = Vec::new();
    for line in list.lines() {
        let rest = line.get(1..).unwrap_or_default().trim_start();
        let text = match line.chars().next() {
            None | Some('#') => continue,
            Some('-') => {
                part = rest;
                continue;
            }
            Some('!') => {
                cases.last_mut().unwrap().errors.push(rest);
                continue;
            }
            Some('+') => edit(&view, part, rest),
            Some('?') => rest.to_owned(),
            Some(_) => {
                view.push_str(line);
                view.push('\n');
                continue;
            }
        };
        cases.push(Case {
            line,
            text,
            errors: Vec::new(),
        });
    }
    cases
}

/// Compares the errors of each case, in order, with the errors that `read`
/// gives. A failure shows each wrong case as the list must write it.
fn compare(list: &str, read: fn(&str) -> Vec<String>) {
    let mut wrong = String::new();
    for case in cases(list) {
        let mut errors = read(&case.text);
        for error in &mut errors {
            *error = error.replace(SUBSET, "");
        }
        if errors != case.errors {
            writeln!(wrong, "{}", case.line).unwrap();
            for error in errors {
                writeln!(wrong, "! {error}").unwrap();
            }
        }
    }
    assert!(wrong.is_empty(), "the list must say:\n{wrong}");
}

#[test]
fn every_refused_view_names_its_errors() {
    compare(include_str!("refused_views.txt"), |view| {
        match parse(view) {
            Ok(_) => Vec::new(),
            Err(Error::Sql(errors)) => strings(&errors),
            Err(Error::Spec(errors)) => strings(&errors),
        }
    });
}

#[test]
fn every_refused_ask_names_its_errors() {
    compare(include_str!("refused_asks.txt"), |ask| {
        let (count, query) = ask.split_once(' ').unwrap_or((ask, ""));
        let mut parameters = Vec::new();
        for number in 0..count.parse().unwrap() {
            parameters.push(Literal::Int(JAN + number));
        }
        match parse_ask(query, &parameters) {
            Ok(_) => Vec::new(),
            Err(errors) => strings(&errors),
        }
    });
}

/// What the lists can not write: the full text of an error, a spec of other
/// statements, each error on its own line, and a deep nest.
#[test]
fn other_specs_are_refused() {
    let shown = |spec: &str| parse(spec).unwrap_err().to_string();
    assert_eq!(
        shown("SELECT 1;\nCREATE TABLE t (a int)"),
        "line 1: statement `SELECT 1` is not in Straum SQL, the PostgreSQL subset made only for \
         Straum\nline 2: statement `CREATE TABLE t (a INT)` is not in Straum SQL, the PostgreSQL \
         subset made only for Straum"
    );
    assert_eq!(
        shown(&base("count(*) AS n", "count(*) AS a, count(*) AS name")),
        "t: a declared twice\nt: name declared twice"
    );
    let deep = format!("{}1{}", "(".repeat(500), ")".repeat(500));
    assert_eq!(
        shown(&base("f.a AS a", &format!("{deep} AS a"))),
        "sql parser error: recursion limit exceeded"
    );
}
