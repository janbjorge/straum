//! `GET /llms.txt` and `GET /` end to end: the text that tells an agent
//! how to ask, the example ask of each view, the root that gives the same
//! text to a client that prefers markdown, and each while the tables
//! still load.

use std::net::SocketAddr;

use serde_json::Value;
use straum_domain::Literal;

use crate::fake::{HOUR, JAN_1, LIMITS, SPEC, fake, int, trip, writer, writer_with};
use crate::{Reply, call, header, request, serve, started};

/// The `Link` header of each reply on `/` that is not 404.
const LINK: &str = r#"</llms.txt>; rel="alternate"; type="text/markdown""#;

/// `Accept` headers that put markdown before HTML.
const PREFERS_MARKDOWN: [&str; 8] = [
    "text/markdown",
    "Text/Markdown; charset=utf-8",
    // The same weight: the range listed first wins.
    "text/markdown, text/html",
    "text/markdown, text/html, */*",
    "text/html;q=0.5, text/markdown",
    "text/html;q=0.9, text/markdown;q=0.91",
    "text/markdown, */*;q=0.8",
    // `text/*` gives markdown 1, which is more than 0.1.
    "text/html;q=0.1, text/*",
];

/// `Accept` headers that do not put markdown before HTML.
const PREFERS_HTML: [&str; 12] = [
    "*/*",
    "text/*",
    "text/html",
    "text/html, text/markdown;q=0.1",
    "text/markdown;q=0.1, text/html",
    "text/html, text/markdown",
    "text/markdown;q=0",
    "text/markdown;q=0, */*",
    "text/markdown;q=2",
    "text/markdown;q=nan",
    "application/json",
    // A browser.
    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
];

fn root(address: SocketAddr, accept: &str) -> Reply {
    request(address, "GET", "/", Some(accept), "")
}

#[test]
fn llms_txt_tells_an_agent_how_to_ask_each_view() {
    let (_writer, server) = started(writer());
    let reply = call(server.address, "GET", "/llms.txt", "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        header(&reply.head, "content-type").as_deref(),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(reply.body, include_str!("llms.txt"));
    server.stop();
}

/// The query and the parameters of an example ask, as `POST /ask` reads
/// them.
fn example(line: &str) -> (String, Vec<Literal>) {
    let sent: Value = serde_json::from_str(line).unwrap();
    let query = sent["query"].as_str().unwrap().to_owned();
    let mut parameters = Vec::new();
    for parameter in sent["parameters"].as_array().unwrap() {
        let literal = match parameter {
            Value::String(text) => Literal::Text(text.clone()),
            Value::Number(number) => Literal::Int(number.as_i64().unwrap()),
            other => panic!("not a parameter of an example: {other}"),
        };
        parameters.push(literal);
    }
    (query, parameters)
}

/// Each example ask reads as Straum SQL, fits the spec, and gets an
/// answer. So an example that no longer fits its view fails here.
#[test]
fn the_example_ask_of_each_view_is_answered() {
    let (_writer, server) = started(writer());
    let text = call(server.address, "GET", "/llms.txt", "").body;
    let spec = straum_notation::parse(SPEC).unwrap();
    let mut examples = 0;
    for line in text.lines() {
        if !line.starts_with(r#"{"query": "#) {
            continue;
        }
        examples += 1;
        let (query, parameters) = example(line);
        let ask = straum_notation::parse_ask(&query, &parameters).unwrap();
        spec.check_ask(&ask).unwrap();
        let answer = call(server.address, "POST", "/ask", line);
        assert_eq!(answer.status, 200, "{line}: {}", answer.body);
    }
    assert_eq!(examples, 1, "{text}");
    server.stop();
}

/// A time past the last one that a bound can write, such as a sentinel
/// row in the year 9999, still gives an example ask that is answered.
#[test]
fn the_example_ask_with_a_sentinel_time_is_answered() {
    let mut source = fake();
    // 9999-12-31T00:00:00Z.
    let sentinel = 253_402_214_400;
    source
        .trips
        .push(trip((sentinel - JAN_1) / HOUR, 1, 1, int(1)));
    let (_writer, server) = started(writer_with(LIMITS, source));
    let text = call(server.address, "GET", "/llms.txt", "").body;
    let line = text.lines().find(|line| line.starts_with(r#"{"query": "#));
    let line = line.unwrap();
    let answer = call(server.address, "POST", "/ask", line);
    assert_eq!(answer.status, 200, "{line}: {}", answer.body);
    server.stop();
}

/// Only a load knows the types, so both routes refuse as `GET /views`
/// does until every table is loaded.
#[test]
fn llms_txt_waits_for_every_table() {
    let mut writer = writer();
    let server = serve(writer.app().clone());
    let loading = (503, "not ready: loading\n");
    let reply = call(server.address, "GET", "/llms.txt", "");
    assert_eq!((reply.status, reply.body.as_str()), loading);
    let reply = root(server.address, "text/markdown");
    assert_eq!((reply.status, reply.body.as_str()), loading);
    assert_eq!(header(&reply.head, "link").as_deref(), Some(LINK));
    assert_eq!(header(&reply.head, "vary").as_deref(), Some("Accept"));
    writer.step().unwrap();
    assert_eq!(call(server.address, "GET", "/llms.txt", "").status, 200);
    server.stop();
}

#[test]
fn the_root_gives_the_text_as_markdown_to_a_client_that_prefers_it() {
    let (_writer, server) = started(writer());
    let text = call(server.address, "GET", "/llms.txt", "").body;
    for accept in PREFERS_MARKDOWN {
        let reply = root(server.address, accept);
        assert_eq!(reply.status, 200, "{accept}");
        assert_eq!(reply.body, text, "{accept}");
        let content_type = header(&reply.head, "content-type");
        let markdown = "text/markdown; charset=utf-8";
        assert_eq!(content_type.as_deref(), Some(markdown), "{accept}");
        assert_eq!(header(&reply.head, "vary").as_deref(), Some("Accept"));
        assert_eq!(header(&reply.head, "link").as_deref(), Some(LINK));
    }
    server.stop();
}

/// A client that does not prefer markdown gets what `/` gave before:
/// 404. The reply still says that it depends on `Accept`.
#[test]
fn the_root_gives_no_markdown_to_a_client_that_prefers_html() {
    let (_writer, server) = started(writer());
    let mut replies = vec![("no Accept", call(server.address, "GET", "/", ""))];
    for accept in PREFERS_HTML {
        replies.push((accept, root(server.address, accept)));
    }
    for (accept, reply) in replies {
        let not_found = (404, "no / here\n");
        assert_eq!((reply.status, reply.body.as_str()), not_found, "{accept}");
        assert_eq!(header(&reply.head, "vary").as_deref(), Some("Accept"));
        assert_eq!(header(&reply.head, "link"), None, "{accept}");
    }
    server.stop();
}

/// `/` answers only GET and HEAD, and its 405 names the text too.
#[test]
fn the_root_refuses_another_method_and_links_the_text() {
    let server = serve(writer().app().clone());
    let reply = call(server.address, "POST", "/", "");
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (405, "use GET, HEAD\n")
    );
    assert_eq!(header(&reply.head, "allow").as_deref(), Some("GET, HEAD"));
    assert_eq!(header(&reply.head, "link").as_deref(), Some(LINK));
    server.stop();
}
