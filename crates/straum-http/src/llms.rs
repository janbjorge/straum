//! `GET /llms.txt` and `GET /`: how to ask this Straum, written for an
//! agent. `routes.rs` hands both routes here. Each reads what the app
//! holds, as `GET /views` does, on a blocking thread. `write` turns it into
//! markdown: how to ask, the answers and errors, the endpoints, then each
//! view as `views.rs` writes it, with an example ask. The guide holds each
//! rule, so the text links to it. `GET /` gives the same text to a client
//! whose `Accept` prefers markdown to HTML, and 404 to any other (ADR-0023).

use std::fmt::Write as _;
use std::sync::Arc;

use hyper::header::{HeaderValue, LINK, VARY};
use hyper::{Method, StatusCode};
use straum_app::{App, Held, HeldView};
use tokio::sync::Semaphore;

use crate::json::quoted;
use crate::routes::{self, Format, Reply};
use crate::time::rfc3339;
use crate::views;

const MARKDOWN: &str = "text/markdown; charset=utf-8";

/// Where a reply on `/` tells a client to find the text.
const TO_THE_TEXT: &str = r#"</llms.txt>; rel="alternate"; type="text/markdown""#;

/// The part of the text that is the same for each spec.
const HOW_TO_ASK: &str = r#"# Straum

> This Straum keeps aggregates of PostgreSQL tables in memory, and it
> answers asks from them.

This text tells an agent how to ask this Straum. It lists the views that
this Straum holds now. [The guide](https://janbjorge.github.io/straum/)
gives each rule in full.

## Ask

Send `POST /ask` with `Content-Type: application/json` and a JSON body:
`{"query": "...", "parameters": [...]}`. The query is one `SELECT` over
one view, in Straum SQL. Put each value in `parameters`, and write it in
the query as `$1`, `$2` and on. Bound the time of the view with `>=`
and `<`. Put each bound on a bucket edge. Straum has no `now()`, so
calculate each bound before you ask. Write a bound as an RFC 3339 time
with `Z`, or as Unix seconds.
[The query](https://janbjorge.github.io/straum/asks.html#the-query) gives
each rule of an ask.

## Answers and errors

An answer is `{"as_of": "...", "rows": [...]}`, with one object in
`rows` for each group. An error is `{"errors": ["..."]}`, with one line
for each problem. A 503 tells you to ask again later.
[Errors](https://janbjorge.github.io/straum/asks.html#errors) gives each
status.

## Endpoints

- `POST /subscribe`: the body of `POST /ask`. Server-Sent Events then
  push each change of the answer.
- `GET /openapi.json`: the OpenAPI document of each endpoint.
- `GET /views`: the views, and the buckets that this Straum holds.
- `GET /views/{name}`: the rows of a view, as a table.
- `GET /views/{name}/spec`: the `CREATE VIEW` statement of a view.
- `GET /status`: whether this Straum is ready, and its lag.

[Endpoints](https://janbjorge.github.io/straum/asks.html#endpoints) gives
each endpoint.

## Views
"#;

/// `GET /llms.txt`: the text, or 503 while the tables load.
pub(crate) async fn get(app: &App, turns: &Arc<Semaphore>) -> Reply {
    routes::read_off_async(app, turns, Format::Text, as_text).await
}

/// Any request on `/`. A GET whose `Accept` prefers markdown gets the text
/// as markdown; another GET gets 404, as before `/` had a route. Each
/// reply says that it depends on `Accept`, and each reply that is not 404
/// links the text.
pub(crate) async fn root(
    method: &Method,
    accept: Option<&HeaderValue>,
    app: &App,
    turns: &Arc<Semaphore>,
) -> Reply {
    let mut reply = if *method != Method::GET {
        routes::not_allowed("GET, HEAD")
    } else if prefers_markdown(accept) {
        routes::read_off_async(app, turns, Format::Text, as_markdown).await
    } else {
        routes::not_found("/")
    };
    let found = reply.status() != StatusCode::NOT_FOUND;
    let headers = reply.headers_mut();
    headers.insert(VARY, HeaderValue::from_static("Accept"));
    if found {
        headers.insert(LINK, HeaderValue::from_static(TO_THE_TEXT));
    }
    reply
}

fn as_text(app: &App, format: Format) -> Reply {
    written(app, format, routes::TEXT)
}

fn as_markdown(app: &App, format: Format) -> Reply {
    written(app, format, MARKDOWN)
}

fn written(app: &App, format: Format, content_type: &'static str) -> Reply {
    match routes::held(app) {
        Ok(held) => routes::respond(StatusCode::OK, content_type, write(&held).into_bytes()),
        Err(why) => format.errors(StatusCode::SERVICE_UNAVAILABLE, &[why]),
    }
}

/// How to ask, then each view and an example ask of it.
fn write(held: &Held) -> String {
    let mut text = HOW_TO_ASK.to_owned();
    for view in &held.views {
        let _ = write!(
            text,
            "\n### {name}\n\n```text\n{}```\n\n\
             The first key, `{}`, is the time of the view. This ask reads each\n\
             bucket that the view holds:\n\n```json\n{}\n```\n",
            views::view_text(view),
            view.time.name,
            example(view),
            name = view.name,
        );
    }
    text
}

/// An ask of every measure over each bucket that the view holds, as the
/// JSON body of `POST /ask`. It names no key, so its answer is one row,
/// and it reads no width before its horizon.
fn example(view: &HeldView) -> String {
    let mut measures = Vec::with_capacity(view.measures.len());
    for measure in &view.measures {
        measures.push(measure.as_str());
    }
    let select = format!("SELECT {} FROM {}", measures.join(", "), view.name);
    let Some(range) = &view.range else {
        return format!(r#"{{"query": {}, "parameters": []}}"#, quoted(&select));
    };
    let time = &view.time.name;
    let query = format!("{select} WHERE {time} >= $1 AND {time} < $2");
    format!(
        r#"{{"query": {}, "parameters": [{}, {}]}}"#,
        quoted(&query),
        bound(range.start),
        bound(range.end)
    )
}

/// A bound as RFC 3339, or as Unix seconds past the year 9999, which
/// RFC 3339 cannot write.
fn bound(seconds: i64) -> String {
    match rfc3339(seconds) {
        Some(time) => quoted(&time),
        None => seconds.to_string(),
    }
}

/// How specific a media range of `Accept` is. A more specific range
/// gives the weight of a type (RFC 9110, section 12.5.1).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Specificity {
    /// `*/*`.
    Any,
    /// `text/*`, which matches markdown and HTML.
    AnyText,
    Exact,
}

/// The weight that `Accept` gives a media type, from its most specific
/// range, and where that range is in the list.
struct Preference {
    specificity: Specificity,
    weight: f64,
    place: usize,
}

/// Whether `Accept` gives markdown more weight than HTML, or the same
/// weight from a range before the range of HTML. No `Accept`, or one that
/// names neither, keeps `/` as it was.
fn prefers_markdown(accept: Option<&HeaderValue>) -> bool {
    let Some(Ok(accept)) = accept.map(HeaderValue::to_str) else {
        return false;
    };
    let Some(markdown) = preference(accept, "text/markdown") else {
        return false;
    };
    if markdown.weight <= 0.0 {
        return false;
    }
    let Some(html) = preference(accept, "text/html") else {
        return true;
    };
    match markdown.weight.total_cmp(&html.weight) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Equal => markdown.place < html.place,
        std::cmp::Ordering::Less => false,
    }
}

/// What `accept` says of `wanted`; `None` when no range matches it.
fn preference(accept: &str, wanted: &str) -> Option<Preference> {
    let mut found: Option<Preference> = None;
    for (place, range) in accept.split(',').enumerate() {
        let Some(specificity) = specificity(routes::media_type(range), wanted) else {
            continue;
        };
        if let Some(earlier) = &found
            && earlier.specificity >= specificity
        {
            continue;
        }
        found = Some(Preference {
            specificity,
            weight: weight(range),
            place,
        });
    }
    found
}

fn specificity(range: &str, wanted: &str) -> Option<Specificity> {
    if range.eq_ignore_ascii_case(wanted) {
        return Some(Specificity::Exact);
    }
    if range.eq_ignore_ascii_case("text/*") {
        return Some(Specificity::AnyText);
    }
    if range == "*/*" {
        return Some(Specificity::Any);
    }
    None
}

/// The `q` of a media range, 1 when it has none. A `q` that does not read
/// as a number from 0 to 1 refuses the range, as `q=0` does.
fn weight(range: &str) -> f64 {
    match routes::weight(range) {
        Ok(weight) if (0.0..=1.0).contains(&weight) => weight,
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use straum_app::HeldKey;
    use straum_domain::{ColumnType, Identifier, Width};

    use super::*;

    fn identifier(name: &str) -> Identifier {
        Identifier::new(name).unwrap()
    }

    fn view(range: Option<std::ops::Range<i64>>) -> HeldView {
        HeldView {
            name: identifier("logins"),
            widths: vec![Width { seconds: 60 }],
            time: HeldKey {
                name: identifier("at"),
                column_type: ColumnType::Time { zoned: false },
            },
            keys: Vec::new(),
            measures: vec![identifier("logins"), identifier("users")],
            cells: vec![0],
            bound_cells: None,
            range,
            kept: Vec::new(),
        }
    }

    /// A view that holds no bucket gets an ask with no bound, which
    /// reads each bucket it holds.
    #[test]
    fn a_view_with_no_bucket_gets_an_ask_with_no_bound() {
        assert_eq!(
            example(&view(None)),
            r#"{"query": "SELECT logins, users FROM logins", "parameters": []}"#
        );
    }

    #[test]
    fn a_bound_past_the_year_9999_is_in_unix_seconds() {
        assert_eq!(
            example(&view(Some(0..i64::MAX))),
            concat!(
                r#"{"query": "SELECT logins, users FROM logins WHERE at >= $1 AND at < $2", "#,
                r#""parameters": ["1970-01-01T00:00:00Z", 9223372036854775807]}"#
            )
        );
    }
}
