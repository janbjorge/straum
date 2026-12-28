//! The tests of `client.rs`: requests written and replies read against
//! a fake Straum that answers on a local socket.

use std::thread;

use super::*;
use crate::testing::{
    GET_ROWS, GET_STATUS, GET_VIEWS, POST_ASK, POST_ASK_JSON, answering, args, server, serving,
};

/// What the user reads: a reply's body, or an error's words.
#[derive(Debug, PartialEq)]
enum Said {
    Body(String),
    Error(String),
}

fn said(result: Result<String, ClientError>) -> Said {
    match result {
        Ok(text) => Said::Body(text),
        Err(error) => Said::Error(error.to_string()),
    }
}

/// What the user reads of a status: its body, or an error's words.
fn said_status(result: Result<Status, ClientError>) -> Said {
    said(result.map(|status| status.text))
}

/// The body of a reply that was timed, without its timing.
fn text(result: Result<Timed, ClientError>) -> Result<String, ClientError> {
    Ok(result?.text)
}

#[test]
fn asks_for_the_status() {
    let reply = "HTTP/1.1 200 OK\r\ncontent-length: 11\r\nstraum-ready: true\r\n\r\nready: yes\n";
    let url = answering(GET_STATUS, reply);
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Body("ready: yes\n".to_owned())
    );
    let url = answering(GET_STATUS, "HTTP/1.1 200 OK\r\nstraum-ready: true\r\n\r\n");
    assert_eq!(
        said_status(status(&server(&format!("{url}/")), Output::Text)),
        Said::Body(String::new())
    );
    // HTTP/1.0 is HTTP/1.1's elder, and its 200 an answer too.
    let url = answering(
        GET_STATUS,
        "HTTP/1.0 200 OK\r\nstraum-ready: true\r\n\r\nready: yes\n",
    );
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Body("ready: yes\n".to_owned())
    );
    // Straum never sends chunks: a proxy stands between.
    let chunked =
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\nb\r\nready: yes\n\r\n0\r\n\r\n";
    let url = answering(GET_STATUS, chunked);
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Error(format!(
            "{url} sent a chunked reply, which Straum never sends; give the URL Straum \
             listens on, not a proxy's"
        ))
    );
    // A reply cut short is no answer, whatever its status said.
    let short = "HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nready: yes\n";
    let url = answering(GET_STATUS, short);
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Error(format!(
            "{url} sent 11 of the 20 bytes its reply said it would"
        ))
    );
}

/// The timeout of the tests that wait it out: a second, so they stay
/// quick.
const SHORT_TIMEOUT: Duration = Duration::from_secs(1);

/// Takes the connection, then neither reads nor answers for three
/// timeouts, well past when the client gives up.
fn hold_silent(stream: TcpStream) {
    thread::sleep(SHORT_TIMEOUT * 3);
    drop(stream);
}

/// Reads the request, then answers with a body that is not UTF-8.
fn reply_not_utf8(mut stream: TcpStream) {
    let mut buf = [0u8; 1024];
    let _ = stream.read(&mut buf);
    let mut reply = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
    reply.push(0xff);
    let _ = stream.write_all(&reply);
}

/// A server that takes the connection and never answers is given the
/// timeout, and the error says no reply came within it, with no hint
/// about the URL, which was right.
#[test]
fn a_silent_server_is_given_the_timeout() {
    let holder = serving(hold_silent);
    let url = holder.url.clone();
    let timeout = SHORT_TIMEOUT;
    let clock = Instant::now();
    let silent = Server {
        url: url.clone(),
        timeout,
    };
    let said = status(&silent, Output::Text).unwrap_err().to_string();
    assert!(clock.elapsed() >= timeout, "{:?}", clock.elapsed());
    assert!(clock.elapsed() < timeout * 2, "{:?}", clock.elapsed());
    assert_eq!(
        said,
        format!("asking {url} for its status: no reply came within 1 s")
    );
    holder.thread.join().unwrap();
}

#[test]
fn a_reply_that_is_not_utf8_is_an_error() {
    let holder = serving(reply_not_utf8);
    let url = holder.url.clone();
    let said = status(&server(&url), Output::Text).unwrap_err().to_string();
    let not_text = format!("asking {url} for its status: stream did not contain valid UTF-8\n");
    assert!(said.starts_with(&not_text), "{said}");
    holder.thread.join().unwrap();
}

#[test]
fn asks_for_the_views() {
    let url = answering(GET_VIEWS, "HTTP/1.1 200 OK\r\n\r\nview trips\n");
    assert_eq!(
        said(views(&server(&url), Output::Text)),
        Said::Body("view trips\n".to_owned())
    );
    let url = answering(
        GET_STATUS,
        "HTTP/1.1 503 Service Unavailable\r\n\r\nnot ready: loading\n",
    );
    let answered =
        format!("{url} answered \"HTTP/1.1 503 Service Unavailable\"\nnot ready: loading");
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Error(answered)
    );
    // Not ready in either HTTP/1, and nothing else is.
    for (status_line, not_ready) in [
        ("HTTP/1.0 503 Service Unavailable", true),
        ("HTTP/1.1 503 Service Unavailable", true),
        ("HTTP/1.1 500 Internal Server Error", false),
    ] {
        let refused = ClientError::Refused {
            url: url.clone(),
            status_line: status_line.to_owned(),
            body: String::new(),
        };
        assert_eq!(refused.is_not_ready(), not_ready, "{status_line}");
    }
}

#[test]
fn asks_for_a_views_rows() {
    let url = answering(GET_ROWS, "HTTP/1.1 200 OK\r\n\r\ntrips\n");
    let all = RowWindow::default();
    assert_eq!(
        said(text(rows(&server(&url), "trips", all))),
        Said::Body("trips\n".to_owned())
    );
    for name in ["trips HTTP/1.1", "a/b", "tri\rps", "trips;", "", "Trips"] {
        let error = format!("{name:?} is not a view's name");
        assert_eq!(
            said(text(rows(&server("http://127.0.0.1:1"), name, all))),
            Said::Error(error)
        );
    }
    // Nothing listens on port 1.
    let error = rows(&server("http://127.0.0.1:1"), "trips", all).unwrap_err();
    let asking = "asking http://127.0.0.1:1 for its rows: ";
    let said = error.to_string();
    assert!(said.starts_with(asking), "{said}");
    assert!(
        said.ends_with("\ntry: --url URL, or set STRAUM_URL"),
        "{said}"
    );
}

#[test]
fn asks_for_the_rows_a_window_picks() {
    let asked = [
        (Some(-20), None, "?start=-20"),
        (Some(5), Some(10), "?start=5&count=10"),
        (None, Some(0), "?count=0"),
    ];
    for (start, count, query) in asked {
        let request = GET_ROWS.replacen("trips", &format!("trips{query}"), 1);
        let url = answering(&request, "HTTP/1.1 200 OK\r\n\r\nsome\n");
        let window = RowWindow { start, count };
        assert_eq!(
            said(text(rows(&server(&url), "trips", window))),
            Said::Body("some\n".to_owned()),
            "{query}"
        );
    }
}

/// The fake answers one `GET /status` only, so the client asks once.
#[test]
fn says_whether_straum_is_ready() {
    let ready = "HTTP/1.1 200 OK\r\nStraum-Ready: true\r\n\r\nready: yes\n";
    let url = answering(GET_STATUS, ready);
    let said = status(&server(&url), Output::Text).unwrap();
    assert_eq!((said.text.as_str(), said.ready), ("ready: yes\n", true));
    let loading = "HTTP/1.1 200 OK\r\nstraum-ready: false\r\n\r\nready: no\n";
    let url = answering(GET_STATUS, loading);
    assert!(!status(&server(&url), Output::Text).unwrap().ready);
}

/// A status that does not say whether Straum is ready is no answer.
#[test]
fn a_status_without_readiness_is_an_error() {
    for reply in [
        "HTTP/1.1 200 OK\r\n\r\nready: yes\n",
        "HTTP/1.1 200 OK\r\nstraum-ready: yes\r\n\r\nready: yes\n",
    ] {
        let url = answering(GET_STATUS, reply);
        let error = status(&server(&url), Output::Text).unwrap_err();
        assert!(!error.is_not_ready(), "{error}");
        assert_eq!(
            error.to_string(),
            format!(
                "{url} sent a status without a straum-ready header of true or false; give \
                 the URL of a Straum of this version"
            )
        );
    }
}

#[test]
fn only_a_503_says_not_ready() {
    let loading = "HTTP/1.1 503 Service Unavailable\r\n\r\nnot ready: loading\n";
    // Only a 503 says not ready; an ask refused for itself is a 400.
    let url = answering(GET_VIEWS, loading);
    assert!(
        views(&server(&url), Output::Text)
            .unwrap_err()
            .is_not_ready()
    );
    assert!(!ClientError::NotAViewName("x".into()).is_not_ready());
}

#[test]
fn json_asks_straum_for_json_and_passes_it_through() {
    let json_status = "GET /status HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\naccept: application/json\r\n\r\n";
    let url = answering(
        json_status,
        "HTTP/1.1 200 OK\r\nstraum-ready: true\r\n\r\n{\"ready\":true}\n",
    );
    let body = Said::Body("{\"ready\":true}\n".to_owned());
    assert_eq!(said_status(status(&server(&url), Output::Json)), body);
    let json_views = "GET /views HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\naccept: application/json\r\n\r\n";
    let url = answering(json_views, "HTTP/1.1 200 OK\r\n\r\n{\"views\":[]}");
    let body = Said::Body("{\"views\":[]}".to_owned());
    assert_eq!(said(views(&server(&url), Output::Json)), body);
    assert!(views(&server("http://127.0.0.1:1"), Output::Json).is_err());
    let url = answering(POST_ASK_JSON, "HTTP/1.1 200 OK\r\n\r\n{\"rows\":[]}");
    let parameters = args("7 paid true");
    let body = Said::Body("{\"rows\":[]}".to_owned());
    let answered = ask(&server(&url), "SELECT \"x\"", &parameters, Output::Json);
    assert_eq!(said(text(answered)), body);
}

#[test]
fn an_answer_comes_with_how_long_it_took() {
    let reply = "HTTP/1.1 200 OK\r\nServer-Timing: parse;dur=0.031, total;dur=2.950\r\n\r\n    1\n";
    let url = answering(POST_ASK, reply);
    let sent = Instant::now();
    let answered = ask(
        &server(&url),
        "SELECT \"x\"",
        &args("7 paid true"),
        Output::Text,
    )
    .unwrap();
    let waited = sent.elapsed();
    assert_eq!(answered.text, "    1\n");
    let Timing {
        round_trip,
        in_straum,
    } = answered.timing;
    assert_eq!(in_straum, "parse;dur=0.031, total;dur=2.950");
    assert!(round_trip > Duration::ZERO && round_trip <= waited);
}

#[test]
fn a_timing_is_written_as_a_line() {
    let line = |in_straum: &str| {
        let timing = Timing {
            round_trip: Duration::from_micros(3412),
            in_straum: in_straum.to_owned(),
        };
        timing.to_string()
    };
    assert_eq!(
        line("parse;dur=0.031, answer;dur=2.480, total;dur=2.950"),
        "Time: 3.412 ms (in Straum: parse 0.031, answer 2.480, total 2.950)"
    );
    assert_eq!(line(""), "Time: 3.412 ms");
}

#[test]
fn an_ask_refused_says_why() {
    let url = answering(
        POST_ASK,
        "HTTP/1.1 400 Bad Request\r\n\r\nkind asked twice\ntrips asked twice\n",
    );
    let refused =
        format!("{url} answered \"HTTP/1.1 400 Bad Request\"\nkind asked twice\ntrips asked twice");
    let answered = ask(
        &server(&url),
        "SELECT \"x\"",
        &args("7 paid true"),
        Output::Text,
    );
    assert_eq!(said(text(answered)), Said::Error(refused));
    // Nothing listens on port 1.
    let error = ask(
        &server("http://127.0.0.1:1"),
        "SELECT",
        &args(""),
        Output::Text,
    )
    .unwrap_err();
    let asking = "asking http://127.0.0.1:1 for an answer: ";
    let said = error.to_string();
    assert!(said.starts_with(asking), "{said}");
    assert!(
        said.ends_with("\ntry: --url URL, or set STRAUM_URL"),
        "{said}"
    );
}

#[test]
fn a_parameter_says_its_type() {
    let cases = [
        ("7", "7"),
        ("-7", "-7"),
        ("+7", "7"),
        ("0", "0"),
        ("-0", "-0"),
        // An integer past an i64 goes as written, for Straum to read exactly.
        ("9223372036854775808", "9223372036854775808"),
        ("-9223372036854775809", "-9223372036854775809"),
        ("+9223372036854775808", "9223372036854775808"),
        // An integer as JSON writes one, else a string.
        ("007", "\"007\""),
        ("-007", "\"-007\""),
        ("+007", "\"+007\""),
        ("00", "\"00\""),
        ("-", "\"-\""),
        ("+", "\"+\""),
        ("+-7", "\"+-7\""),
        ("--7", "\"--7\""),
        ("true", "true"),
        ("false", "false"),
        ("paid", "\"paid\""),
        ("2026-01-01T00:00:00Z", "\"2026-01-01T00:00:00Z\""),
        ("1.5", "1.5"),
        ("-0.05", "-0.05"),
        // A decimal as JSON writes one, else a string.
        ("1.", "\"1.\""),
        (".5", "\".5\""),
        ("00.5", "\"00.5\""),
        ("+1.5", "\"+1.5\""),
        ("1.2.3", "\"1.2.3\""),
        ("1e5", "\"1e5\""),
        ("True", "\"True\""),
        ("", "\"\""),
        // Quotes make a string of an integer or a boolean.
        ("'7'", "\"7\""),
        ("'true'", "\"true\""),
        ("'1.5'", "\"1.5\""),
        ("''", "\"\""),
        ("'", "\"'\""),
        ("it's", "\"it's\""),
        ("a\"b\\c", "\"a\\\"b\\\\c\""),
        ("a\nb\u{1}", "\"a\\nb\\u0001\""),
        ("blåbær", "\"blåbær\""),
        // A quoted word, as the shell splits one, is one string.
        ("'Staten Island'", "\"Staten Island\""),
    ];
    for (text, json) in cases {
        assert_eq!(parameter(text), json, "{text}");
    }
}

#[test]
fn the_address_of_a_url_with_a_port_is_taken() {
    for (url, address) in [
        ("http://127.0.0.1:8080", "127.0.0.1:8080"),
        ("http://localhost:8080/", "localhost:8080"),
        ("http://[::1]:8080", "[::1]:8080"),
    ] {
        assert_eq!(address_of(url), Some(address), "{url}");
    }
    for bad in [
        "https://x:1",
        "x:1",
        "http://",
        "http:///",
        "http://x:1/status",
        // A URL with no port, or a sign-in part, or no host.
        "http://localhost",
        "http://localhost/",
        "http://x:",
        "http://:1",
        "http://x:port",
        "http://[::1]",
        "http://user@x:1",
        "http://user:pw@x:1/",
    ] {
        assert_eq!(address_of(bad), None, "{bad}");
    }
}

#[test]
fn status_errors() {
    let url = answering(
        GET_STATUS,
        "HTTP/1.1 404 Not Found\r\n\r\nno /status here\n",
    );
    let answered = format!("{url} answered \"HTTP/1.1 404 Not Found\"\nno /status here");
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Error(answered)
    );
    let url = answering(GET_STATUS, "HTTP/1.1 404 Not Found\r\n\r\n");
    let answered = format!("{url} answered \"HTTP/1.1 404 Not Found\"");
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Error(answered)
    );
    let url = answering(GET_STATUS, "garbage");
    assert_eq!(
        said_status(status(&server(&url), Output::Text)),
        Said::Error(format!("{url} sent no HTTP reply"))
    );
    // Nothing listens on port 1.
    let error = status(&server("http://127.0.0.1:1"), Output::Text).unwrap_err();
    let asking = "asking http://127.0.0.1:1 for its status: ";
    let said = error.to_string();
    assert!(said.starts_with(asking), "{said}");
    assert!(
        said.ends_with("\ntry: --url URL, or set STRAUM_URL"),
        "{said}"
    );
    // A server that answers, even with a refusal, needs no such hint.
    let url = answering(GET_STATUS, "HTTP/1.1 404 Not Found\r\n\r\n");
    assert!(
        !status(&server(&url), Output::Text)
            .unwrap_err()
            .to_string()
            .contains("STRAUM_URL")
    );
}
