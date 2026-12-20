//! The route handlers: `handle` takes one request from the server loop in
//! `lib.rs`, refuses it if its `Host` is not one `host.rs` allows, gives
//! 404 on the health listener to a route that is not a health check,
//! picks the handler by method and path, and returns the reply.
//! An ask sent as JSON goes body, then `ask.rs`, then the `AskSyntax`, then
//! the app on a blocking thread, then `answer.rs`. A subscription reads its
//! ask the same way, then `routes/subscribe.rs` keeps it open. The other
//! routes read the app and
//! hand what they read to `status.rs`, `views.rs` or `llms.rs`, or reply with a
//! view's definition as the spec wrote it, or with `openapi.json`.

use std::convert::Infallible;
use std::fmt::{self, Display, Write as _};
use std::panic;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Either, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    ACCEPT, ALLOW, CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderName, HeaderValue,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper::{Method, Request, Response, StatusCode};
use straum_app::{AnswerError, Answered, App, Held, Lsn};
use straum_domain::{Ask, AskError, Cut, Definition, Start, Window};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::events::Events;
use crate::json::quoted;
use crate::negotiate::negotiate;
use crate::{AskSyntax, DescribeAskError, Ends, Served, answer, ask, llms, status, views};

mod subscribe;

pub(crate) use subscribe::Shares;

const LSN: HeaderName = HeaderName::from_static("straum-lsn");

/// Whether Straum is ready, on a `/status` reply: `straum status` reads
/// the status and its readiness from one reply, within one timeout.
const READY: HeaderName = HeaderName::from_static("straum-ready");

/// Where an answer's time went in Straum, so a client can tell it from the
/// network's.
const SERVER_TIMING: HeaderName = HeaderName::from_static("server-timing");

const MAX_ASK_BYTES: usize = 1 << 20;
/// How long an ask's body may take to come whole, from the end of its
/// head: hyper bounds the head alone, and a client that stops mid-body
/// would hold its connection open for ever.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// The rows `GET /views/NAME` writes at most. A view may hold millions,
/// which no one reads.
const MAX_ROWS: usize = 1000;

const ROWS_PREFIX: &str = "/views/";

/// What follows a view's name in `GET /views/NAME/spec`.
const SPEC_SUFFIX: &str = "/spec";

/// The OpenAPI document of these routes, built in so the binary serves
/// the contract it keeps.
const OPENAPI: &str = include_str!("../openapi.json");

const JSON: &str = "application/json";
pub(crate) const TEXT: &str = "text/plain; charset=utf-8";

/// A reply as hyper sends it: a status, headers and the body. The body is
/// whole, or it is events that a task sends until it finishes (ADR-0022).
pub(crate) type Reply = Response<Either<Full<Bytes>, Events>>;

/// How a reply is written: JSON for programs, or plain text for people.
#[derive(Clone, Copy)]
pub(crate) enum Format {
    Json,
    Text,
}

impl Format {
    /// The format that `negotiate` picks from `Accept` among
    /// `application/json` and `text/plain`, else the route's own. At the
    /// same weight from the same range, the route's own wins.
    fn of(accept: Option<&HeaderValue>, default: Format) -> Format {
        let Some(Ok(accept)) = accept.map(HeaderValue::to_str) else {
            return default;
        };
        let formats = match default {
            Format::Json => [Format::Json, Format::Text],
            Format::Text => [Format::Text, Format::Json],
        };
        let offered = formats.map(|format| match format {
            Format::Json => JSON,
            Format::Text => "text/plain",
        });
        negotiate(accept, &offered).map_or(default, |chosen| formats[chosen])
    }

    fn content_type(self) -> &'static str {
        match self {
            Format::Json => JSON,
            Format::Text => TEXT,
        }
    }

    /// The `Server-Timing` name of the time spent writing the body.
    fn phase(self) -> &'static str {
        match self {
            Format::Json => "json",
            Format::Text => "text",
        }
    }

    /// `{"errors": [...]}`, or a line per error.
    // Generic: the body, the query, the range and the app each have their
    // own error type, and a reply prints them all the same way.
    pub(crate) fn errors<E: Display>(self, status: StatusCode, errors: &[E]) -> Reply {
        let lines = lines(errors);
        if let Format::Text = self {
            return text(status, lines.join("\n") + "\n");
        }
        let mut quoted_lines = Vec::with_capacity(lines.len());
        for line in &lines {
            quoted_lines.push(quoted(line));
        }
        let body = format!("{{\"errors\":[{}]}}", quoted_lines.join(","));
        respond(status, JSON, body.into_bytes())
    }
}

/// The reply to one request.
pub(crate) async fn handle(
    request: Request<Incoming>,
    served: Arc<Served>,
    ends: Ends,
) -> Result<Reply, Infallible> {
    let Served {
        app,
        definitions,
        hosts,
        max_answer_rows,
        metadata_turns,
        health_only,
        ..
    } = &*served;
    let (parts, body) = request.into_parts();
    // 421, as for a name this server does not serve: the request was not
    // meant for it. 403 would say the client lacks a right it could have.
    let host = parts.headers.get(HOST).map(HeaderValue::as_bytes);
    if let Some(refusal) = hosts.refusal(host) {
        return Ok(text(StatusCode::MISDIRECTED_REQUEST, refusal));
    }
    let path = parts.uri.path();
    if *health_only && !matches!(path, "/livez" | "/readyz" | "/status") {
        return Ok(not_found(path));
    }
    let accept = parts.headers.get(ACCEPT);
    // hyper sends no body in reply to HEAD, so each GET route answers it
    // as it answers GET.
    let method = if parts.method == Method::HEAD {
        &Method::GET
    } else {
        &parts.method
    };
    let sent_as = parts.headers.get(CONTENT_TYPE);
    let reply = match (method, parts.uri.path()) {
        (&Method::POST, "/ask") => {
            let writing = Writing::for_ask(accept, *max_answer_rows);
            post_ask(body, sent_as, &served, writing).await
        }
        (&Method::POST, "/subscribe") => {
            let writing = Writing::for_ask(accept, *max_answer_rows);
            subscribe::post(body, sent_as, &served, writing, ends).await
        }
        (_, "/") => llms::root(method, accept, app, metadata_turns).await,
        (&Method::GET, "/livez") => {
            respond_bytes(StatusCode::OK, TEXT, Bytes::from_static(b"live\n"))
        }
        (&Method::GET, "/llms.txt") => llms::get(app, metadata_turns).await,
        (&Method::GET, "/openapi.json") => {
            respond_bytes(StatusCode::OK, JSON, Bytes::from_static(OPENAPI.as_bytes()))
        }
        (&Method::GET, "/readyz") => get_readyz(app),
        (&Method::GET, "/status") => get_status(app, Format::of(accept, Format::Text)),
        (&Method::GET, "/views") => {
            let format = Format::of(accept, Format::Text);
            read_off_async(app, metadata_turns, format, get_views).await
        }
        (_, "/ask" | "/subscribe") => not_allowed("POST"),
        (_, "/livez" | "/llms.txt" | "/openapi.json" | "/readyz" | "/status" | "/views") => {
            not_allowed("GET, HEAD")
        }
        (&Method::GET, path) if path.starts_with(ROWS_PREFIX) => {
            let named = &path[ROWS_PREFIX.len()..];
            match named.strip_suffix(SPEC_SUFFIX) {
                Some(view) => get_spec(definitions, view),
                None => get_rows(&served, named, parts.uri.query()).await,
            }
        }
        (_, path) if path.starts_with(ROWS_PREFIX) => not_allowed("GET, HEAD"),
        (_, path) => not_found(path),
    };
    Ok(reply)
}

/// A turn to read the store, if one is free. Waiting for one would let
/// asks pile up without end; a client refused one can ask again.
fn take_turn(turns: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    Arc::clone(turns).try_acquire_owned().ok()
}

/// The reply when every turn to read the store is taken.
fn busy(format: Format) -> Reply {
    let error = "busy: every core is answering an ask; ask again shortly";
    format.errors(StatusCode::SERVICE_UNAVAILABLE, &[error])
}

/// The reply when every turn to read the views is taken.
fn busy_reading_views(format: Format) -> Reply {
    let error = "busy: every turn to read the views is taken; read again shortly";
    format.errors(StatusCode::SERVICE_UNAVAILABLE, &[error])
}

/// The most bytes one answer may hold: all of `budget`, but at most the
/// `u32` that one take of permits counts.
pub(crate) fn one_answer_bytes(budget: usize) -> usize {
    budget.min(usize::try_from(u32::MAX).unwrap_or(usize::MAX))
}

/// One of `answer_bytes`' permits for each of `count` bytes, if that many
/// are free. A count past what a semaphore or `u32` holds never fits.
fn take_bytes(answer_bytes: &Arc<Semaphore>, count: usize) -> Option<OwnedSemaphorePermit> {
    if count > Semaphore::MAX_PERMITS {
        return None;
    }
    let count = u32::try_from(count).ok()?;
    Arc::clone(answer_bytes).try_acquire_many_owned(count).ok()
}

/// How many bytes `Reservation::hold` takes at once to reduce semaphore ops.
pub(crate) const RESERVATION_CHUNK: usize = 64 * 1024;

/// The bytes of the budget that one answer holds: the writer takes more in
/// chunks as the body grows, so no answer builds beyond the bytes it holds,
/// and `trim_to` gives back what the finished body does not need.
struct Reservation {
    permit: Option<OwnedSemaphorePermit>,
    answer_bytes: Arc<Semaphore>,
    max_bytes: usize,
}

impl Reservation {
    /// A reservation of no bytes, capped at `max_bytes`.
    fn new(answer_bytes: &Arc<Semaphore>, max_bytes: usize) -> Reservation {
        Reservation {
            permit: None,
            answer_bytes: Arc::clone(answer_bytes),
            max_bytes,
        }
    }

    fn held(&self) -> usize {
        self.permit
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
    }

    fn merge(&mut self, more: OwnedSemaphorePermit) {
        match &mut self.permit {
            Some(permit) => permit.merge(more),
            None => self.permit = Some(more),
        }
    }

    /// Holds `total` bytes in all, taking in chunks of `chunk` bytes up to
    /// `max_bytes` and falling back to the exact bytes needed; a `chunk` of 0
    /// takes the exact bytes. `false` when they are not free or past
    /// `max_bytes`. A reservation never gives back here.
    fn hold(&mut self, total: usize, chunk: usize) -> bool {
        let held = self.held();
        if total <= held {
            return true;
        }
        if total > self.max_bytes {
            return false;
        }
        let need = total - held;
        let chunk = need.max(chunk.min(self.max_bytes - held));
        let taken = take_bytes(&self.answer_bytes, chunk).or_else(|| {
            if chunk > need {
                take_bytes(&self.answer_bytes, need)
            } else {
                None
            }
        });
        let Some(more) = taken else {
            return false;
        };
        self.merge(more);
        true
    }

    /// Gives back all but `total` bytes.
    fn trim_to(&mut self, total: usize) {
        if total == 0 {
            self.permit = None;
            return;
        }
        let Some(permit) = &mut self.permit else {
            return;
        };
        let held = permit.num_permits();
        if held > total {
            drop(permit.split(held - total));
        }
    }
}

/// An answer's body and its bytes of the budget, which go back when hyper
/// drops the last of the body.
struct Unread {
    body: Vec<u8>,
    _bytes: Option<OwnedSemaphorePermit>,
}

impl AsRef<[u8]> for Unread {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}

/// Holds the bytes that parsing `body` builds, on top of the body's own;
/// else the bytes that it needs in all.
fn hold_parse(bytes: &mut Reservation, body: &[u8]) -> Result<(), usize> {
    let total = body.len().saturating_add(ask::parse_bytes(body));
    if bytes.hold(total, 0) {
        Ok(())
    } else {
        Err(total)
    }
}

/// The reply when the asks and answers in flight leave too few bytes for
/// this ask's body.
fn no_ask_bytes(format: Format, count: usize, max_bytes: usize) -> Reply {
    if count > max_bytes {
        // No retry fits it: the whole budget is less than the ask needs.
        let error = format!(
            "this ask needs {count} bytes, more than the {max_bytes} bytes that one ask may use"
        );
        return format.errors(StatusCode::BAD_REQUEST, &[error]);
    }
    let error = format!(
        "busy: asks and unread answers hold the memory that this ask of at least {count} bytes needs; \
         ask again shortly"
    );
    format.errors(StatusCode::SERVICE_UNAVAILABLE, &[error])
}

/// A route that reads the views, `GET /views` or the text of `llms.rs`, on a
/// blocking thread, holding one of `metadata_turns` till it is done. These
/// turns are not those of the asks, so neither starves the other.
pub(crate) async fn read_off_async(
    app: &App,
    metadata_turns: &Arc<Semaphore>,
    format: Format,
    read: fn(&App, Format) -> Reply,
) -> Reply {
    let Some(turn) = take_turn(metadata_turns) else {
        return busy_reading_views(format);
    };
    let app = app.clone();
    // The views are read under the store's lock, which a long ask or a
    // writer can hold: the health routes don't queue behind.
    let read = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        read(&app, format)
    });
    match read.await {
        Ok(reply) => reply,
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    }
}

/// Whether `Content-Type` names JSON, whatever its parameters or case.
/// A page on another site may have a browser send a form or plain text
/// to Straum without asking first, but not JSON, so this keeps such a
/// page from running asks.
fn is_json(content_type: Option<&HeaderValue>) -> bool {
    let Some(Ok(content_type)) = content_type.map(HeaderValue::to_str) else {
        return false;
    };
    media_type(content_type).eq_ignore_ascii_case(JSON)
}

/// A media type or range without its parameters or the spaces around it.
pub(crate) fn media_type(value: &str) -> &str {
    value.split(';').next().unwrap_or_default().trim()
}

/// The `q` of a media range, 1 when it has none. A `q` that does not read
/// as a number from 0 to 1 refuses the range, as `q=0` does.
pub(crate) fn weight(range: &str) -> f64 {
    for parameter in range.split(';').skip(1) {
        if let Some((name, value)) = parameter.split_once('=')
            && name.trim().eq_ignore_ascii_case("q")
        {
            return match value.trim().parse::<f64>() {
                Ok(weight) if weight > 0.0 && weight <= 1.0 => weight,
                _ => 0.0,
            };
        }
    }
    1.0
}

/// Outcome of parsing and answering `POST /ask` on one blocking thread.
enum PostOutcome {
    Answered {
        timed: Timed,
        permit: Option<OwnedSemaphorePermit>,
        parse_time: Duration,
    },
    BadRequest(Vec<String>),
    Unwritten(Unwritten),
}

async fn post_ask(
    body: Incoming,
    sent_as: Option<&HeaderValue>,
    served: &Served,
    writing: Writing,
) -> Reply {
    let Received {
        body,
        bytes,
        turn,
        start,
    } = match receive_ask(body, sent_as, served, writing.format).await {
        Ok(received) => received,
        Err(refused) => return refused,
    };
    let syntax = served.syntax;
    let app = served.app.clone();
    let answer_bytes = Arc::clone(&served.answer_bytes);
    let max_bytes = served.max_answer_bytes;
    // Parse, validate range, read the store, and write the answer in one
    // blocking dispatch so `POST /ask` pays one pool hop and shortens `turn`.
    let done = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        run_post_ask(body, bytes, syntax, &app, &answer_bytes, max_bytes, writing)
    })
    .await;
    match done {
        Ok(PostOutcome::Answered {
            timed,
            permit,
            parse_time,
        }) => answered_reply(timed, permit, writing.format, parse_time, start),
        Ok(PostOutcome::BadRequest(errors)) => {
            writing.format.errors(StatusCode::BAD_REQUEST, &errors)
        }
        Ok(PostOutcome::Unwritten(error)) => {
            answer_error(&error, served.syntax.describe, writing.format)
        }
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    }
}

/// Parses and answers one `POST /ask` inside the blocking pool.
fn run_post_ask(
    body: Bytes,
    bytes: Reservation,
    syntax: AskSyntax,
    app: &App,
    answer_bytes: &Arc<Semaphore>,
    max_bytes: usize,
    writing: Writing,
) -> PostOutcome {
    let parsing = Instant::now();
    let parsed = read_body(&body, syntax);
    // Free the ask body and its byte permits before building the answer.
    drop(body);
    drop(bytes);
    let asked = match parsed {
        Ok(asked) => asked,
        Err(errors) => return PostOutcome::BadRequest(errors),
    };
    let range_errors = answer::range_errors(&asked);
    if !range_errors.is_empty() {
        return PostOutcome::BadRequest(lines(&range_errors));
    }
    let parse_time = parsing.elapsed();
    let mut reservation = Reservation::new(answer_bytes, max_bytes);
    let timed = answer_timed(
        app,
        |store, taken| every_row(store, &asked, writing.max_rows, taken, max_bytes),
        writing.format,
        max_bytes,
        &mut reservation,
    );
    match timed {
        Ok(timed) => {
            reservation.trim_to(timed.body.len());
            PostOutcome::Answered {
                timed,
                permit: reservation.permit,
                parse_time,
            }
        }
        Err(error) => PostOutcome::Unwritten(error),
    }
}

/// An ask body collected from the socket, with its byte reservation and a turn.
struct Received {
    body: Bytes,
    bytes: Reservation,
    turn: OwnedSemaphorePermit,
    start: Instant,
}

/// Collects an ask body and acquires a turn to read it; else returns the
/// refusal reply.
#[expect(
    clippy::result_large_err,
    reason = "the error is the reply, made once for a request and not passed on"
)]
async fn receive_ask(
    body: Incoming,
    sent_as: Option<&HeaderValue>,
    served: &Served,
    format: Format,
) -> Result<Received, Reply> {
    if !is_json(sent_as) {
        let error = format!("an ask is JSON, sent with Content-Type: {JSON}");
        return Err(format.errors(StatusCode::UNSUPPORTED_MEDIA_TYPE, &[error]));
    }
    let start = Instant::now();
    // A body sits in memory as an answer does, so it holds its bytes of
    // the same budget till it is read: else slow bodies fill the pod. It
    // holds the bytes that have come, not the length it declared: a
    // client that declares 1 MiB and sends nothing holds nothing.
    let mut bytes = Reservation::new(&served.answer_bytes, served.max_answer_bytes);
    let collected = collect_ask_body(body, &mut bytes);
    let Ok(collected) = tokio::time::timeout(BODY_TIMEOUT, collected).await else {
        let error = format!(
            "the ask's body did not come whole within {} s",
            BODY_TIMEOUT.as_secs()
        );
        return Err(format.errors(StatusCode::REQUEST_TIMEOUT, &[error]));
    };
    let body = match collected {
        Ok(body) => body,
        Err(BodyStopped::TooBig) => {
            let error = format!("an ask is at most {MAX_ASK_BYTES} bytes");
            return Err(format.errors(StatusCode::PAYLOAD_TOO_LARGE, &[error]));
        }
        Err(BodyStopped::NoBytes(count)) => {
            return Err(no_ask_bytes(format, count, bytes.max_bytes));
        }
        Err(BodyStopped::Failed(error)) => {
            let error = format!("reading the ask: {error}");
            return Err(format.errors(StatusCode::BAD_REQUEST, &[error]));
        }
    };
    // The parse of a body of many small values builds far more than its bytes.
    if let Err(count) = hold_parse(&mut bytes, &body) {
        return Err(no_ask_bytes(format, count, bytes.max_bytes));
    }
    let Some(turn) = take_turn(&served.turns) else {
        return Err(busy(format));
    };
    Ok(Received {
        body,
        bytes,
        turn,
        start,
    })
}

/// An ask read from its body, with a turn to answer it.
struct Parsed {
    asked: Ask,
    turn: OwnedSemaphorePermit,
}

/// The ask that `body` holds, parsed on a blocking thread, with a turn to
/// answer it; else the reply that refuses it. `sent_as` is the
/// `Content-Type` of the body.
#[expect(
    clippy::result_large_err,
    reason = "the error is the reply, made once for a request and not passed on"
)]
async fn read_ask(
    body: Incoming,
    sent_as: Option<&HeaderValue>,
    served: &Served,
    format: Format,
) -> Result<Parsed, Reply> {
    let Received {
        body, bytes, turn, ..
    } = receive_ask(body, sent_as, served, format).await?;
    let syntax = served.syntax;
    // Reading a 1 MiB ask takes time an async thread can't spare: the
    // health routes queue behind it. The turn goes along, so a client
    // that hangs up frees it only once the read is done.
    let read = tokio::task::spawn_blocking(move || {
        let _bytes = bytes;
        (read_body(&body, syntax), turn)
    })
    .await;
    let (asked, turn) = match read {
        Ok((Ok(asked), turn)) => (asked, turn),
        Ok((Err(errors), _)) => return Err(format.errors(StatusCode::BAD_REQUEST, &errors)),
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    };
    Ok(Parsed { asked, turn })
}

/// Why an ask's body was not read whole.
#[derive(Debug)]
enum BodyStopped {
    /// It is past [`MAX_ASK_BYTES`].
    TooBig,
    /// Too few bytes of the budget are free for the at least this many
    /// that it has.
    NoBytes(usize),
    Failed(hyper::Error),
}

/// An ask's body, whole. `bytes` holds one byte of the budget for each
/// byte that has come, so it holds no more than the client sent. A single
/// non-empty frame stays as it came, without a copy.
// Generic: production passes `hyper::body::Incoming` and tests pass framed bodies.
async fn collect_ask_body<Input>(
    mut body: Input,
    bytes: &mut Reservation,
) -> Result<Bytes, BodyStopped>
where
    Input: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Unpin,
{
    let mut single: Option<Bytes> = None;
    let mut multi: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(BodyStopped::Failed)?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        let current = single.as_ref().map_or(multi.len(), Bytes::len);
        let total = current.saturating_add(data.len());
        if total > MAX_ASK_BYTES {
            return Err(BodyStopped::TooBig);
        }
        if !bytes.hold(total, 0) {
            return Err(BodyStopped::NoBytes(total));
        }
        if !multi.is_empty() {
            multi.extend_from_slice(&data);
        } else if let Some(first) = single.take() {
            multi = Vec::with_capacity(total);
            multi.extend_from_slice(&first);
            multi.extend_from_slice(&data);
        } else {
            single = Some(data);
        }
    }
    if let Some(first) = single {
        return Ok(first);
    }
    Ok(Bytes::from(multi))
}

/// The ask a body holds, or every error in it.
fn read_body(body: &Bytes, syntax: AskSyntax) -> Result<Ask, Vec<String>> {
    let sent = match ask::read(body) {
        Ok(sent) => sent,
        Err(errors) => return Err(lines(&errors)),
    };
    match (syntax.read)(&sent.query, &sent.parameters) {
        Ok(asked) => Ok(asked),
        Err(errors) => Err(lines(&errors)),
    }
}

/// Each error as the reply says it.
// Any error a body or a query can have.
fn lines<E: Display>(errors: &[E]) -> Vec<String> {
    let mut lines = Vec::with_capacity(errors.len());
    for error in errors {
        lines.push(error.to_string());
    }
    lines
}

/// The view's `CREATE VIEW` statement. The spec is fixed at start, so it
/// answers while the tables still load.
fn get_spec(definitions: &[Definition], view: &str) -> Reply {
    for definition in definitions {
        if definition.view.as_str() == view {
            return text(StatusCode::OK, format!("{}\n", definition.text));
        }
    }
    no_view(view)
}

fn no_view(view: &str) -> Reply {
    text(
        StatusCode::NOT_FOUND,
        format!("no view {view}; GET /views lists them\n"),
    )
}

/// `get_rows` checks the name before it reads the store.
const HAS_VIEW: &str = "the view is in the spec";

async fn get_rows(served: &Served, view: &str, query: Option<&str>) -> Reply {
    let start = Instant::now();
    // A wrong name or query string is refused before a turn is taken: a
    // retry never clears it, so it must not get 503 busy.
    if !served.app.has_view(view) {
        return no_view(view);
    }
    let window = match rows_window(query.unwrap_or("")) {
        Ok(window) => window,
        Err(error) => return Format::Text.errors(StatusCode::BAD_REQUEST, &[error]),
    };
    let Some(turn) = take_turn(&served.turns) else {
        return busy(Format::Text);
    };
    let named = view.to_owned();
    // One take of the store's lock reads the horizon and answers, so no
    // commit moves the horizon past the start of the ask.
    let read = move |app: &App| Ok(app.rows(&named, window).expect(HAS_VIEW)?);
    reply(served, read, Format::Text, Duration::ZERO, start, turn).await
}

/// The rows `GET /views/NAME` writes, from `start` and `count` in its
/// query string: `start` is the first, a negative one counted back from
/// the end, 0 when not given; `count` is at most `MAX_ROWS`, which it is
/// when not given.
fn rows_window(query: &str) -> Result<Window, String> {
    let mut start = None;
    let mut count = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let slot = match name {
            "start" => &mut start,
            "count" => &mut count,
            _ => {
                return Err(format!(
                    "GET /views/NAME takes start and count, not {name:?}"
                ));
            }
        };
        if slot.replace(value).is_some() {
            return Err(format!("{name} is given twice"));
        }
    }
    Ok(Window {
        start: window_start(start.unwrap_or("0"))?,
        count: window_count(count)?,
    })
}

fn window_start(value: &str) -> Result<Start, String> {
    let Ok(row) = value.parse::<i64>() else {
        return Err(format!("start is a row number, not {value:?}"));
    };
    let from = usize::try_from(row.unsigned_abs()).unwrap_or(usize::MAX);
    if row < 0 {
        return Ok(Start::FromLast(from));
    }
    Ok(Start::FromFirst(from))
}

fn window_count(value: Option<&str>) -> Result<usize, String> {
    let Some(value) = value else {
        return Ok(MAX_ROWS);
    };
    match value.parse::<usize>() {
        Ok(count) if count <= MAX_ROWS => Ok(count),
        _ => Err(format!("count is 0 to {MAX_ROWS}, not {value:?}")),
    }
}

/// How an answer is to be written: its format, and every row, or none
/// when there are more than `max_rows`.
#[derive(Clone, Copy)]
struct Writing {
    format: Format,
    max_rows: usize,
}

impl Writing {
    fn for_ask(accept: Option<&HeaderValue>, max_rows: usize) -> Writing {
        Writing {
            format: Format::of(accept, Format::Json),
            max_rows,
        }
    }
}

/// Why an answer was not written.
#[derive(Debug, PartialEq, Eq)]
enum Unwritten {
    App(AnswerError),
    /// The answer has `total` rows, past the `max_rows` an ask may get.
    TooManyRows {
        total: usize,
        max_rows: usize,
    },
    /// The answer passes the bytes one answer may hold.
    TooBig(answer::TooBig),
    /// The answer has a time key that RFC 3339 can't write.
    TimeKey(answer::UnwritableTime),
    /// The answers that clients have not read, and the answers being
    /// built, leave too few bytes for this one: `needs` at least.
    NoBytes {
        needs: usize,
    },
}

impl From<answer::Stopped> for Unwritten {
    fn from(stopped: answer::Stopped) -> Unwritten {
        match stopped {
            answer::Stopped::TooBig(error) => Unwritten::TooBig(error),
            answer::Stopped::NoBytes { needs } => Unwritten::NoBytes { needs },
        }
    }
}

impl From<answer::UnwritableTime> for Unwritten {
    fn from(error: answer::UnwritableTime) -> Unwritten {
        Unwritten::TimeKey(error)
    }
}

impl From<AnswerError> for Unwritten {
    fn from(error: AnswerError) -> Unwritten {
        Unwritten::App(error)
    }
}

impl Display for Unwritten {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unwritten::App(error) => error.fmt(formatter),
            Unwritten::TooManyRows { total, max_rows } => write!(
                formatter,
                "the answer has {total} rows, past the {max_rows} an ask may get; \
                 narrow the ask: a shorter range, fewer keys or a filter"
            ),
            Unwritten::TooBig(error) => error.fmt(formatter),
            Unwritten::TimeKey(error) => error.fmt(formatter),
            Unwritten::NoBytes { needs } => write!(
                formatter,
                "busy: unread answers hold the memory that this answer of at least {needs} \
                 bytes needs; ask again shortly, or narrow the ask"
            ),
        }
    }
}

/// The rows an ask builds: up to the most it may answer, so that a
/// refused one builds no more than an answered one.
fn answer_window(max_rows: usize) -> Window {
    Window {
        start: Start::FromFirst(0),
        count: max_rows,
    }
}

/// Refuses an answer of every row when it has more than the `max_rows` an
/// ask may get.
fn within_answer_rows(cut: Cut, max_rows: usize) -> Result<(), Unwritten> {
    if cut.total > max_rows {
        let total = cut.total;
        return Err(Unwritten::TooManyRows { total, max_rows });
    }
    Ok(())
}

/// The reply that refuses an ask whose range jiff cannot write, if any.
fn range_refusal(asked: &Ask, format: Format) -> Option<Reply> {
    let range_errors = answer::range_errors(asked);
    if range_errors.is_empty() {
        return None;
    }
    Some(format.errors(StatusCode::BAD_REQUEST, &range_errors))
}

/// The answer to `asked` of every row, refused past the `max_rows` an
/// ask may get.
fn every_row(
    app: &App,
    asked: &Ask,
    max_rows: usize,
    taken: &mut Reservation,
    max_bytes: usize,
) -> Result<Answered, Unwritten> {
    let window = answer_window(max_rows);
    // The partials of an ask with HAVING take bytes of the budget as
    // they grow, and keep them till the answer is built.
    let mut hold = |bytes: usize| taken.hold(bytes, RESERVATION_CHUNK);
    let answered = (app.ask_window_within(asked, window, &mut hold))
        .map_err(|error| past_partials(error, max_bytes))?;
    within_answer_rows(answered.cut, max_rows)?;
    answer::writable_times(&answered)?;
    Ok(answered)
}

/// `error`, as the byte limits refuse an answer: partials of more bytes
/// than one answer may hold are 400 as they are; fewer, which the asks
/// and answers in flight hold, a retry may fit, so they are 503 busy.
fn past_partials(error: AnswerError, max_bytes: usize) -> Unwritten {
    if let AnswerError::Invalid(invalid) = &error
        && let [AskError::GroupsPastBytes { needs }] = invalid.as_slice()
        && *needs <= max_bytes
    {
        return Unwritten::NoBytes { needs: *needs };
    }
    Unwritten::App(error)
}

/// The answer that `read` gives, on a blocking thread, holding `turn`
/// till it is written: a client that hangs up stops neither, so the turn
/// is not freed while the store is still being read. The answer holds
/// its bytes of the budget as the writer builds it, and, once written,
/// until hyper sends it.
async fn reply(
    served: &Served,
    read: impl FnOnce(&App) -> Result<Answered, Unwritten> + Send + 'static,
    format: Format,
    parse_time: Duration,
    start: Instant,
    turn: OwnedSemaphorePermit,
) -> Reply {
    let app = served.app.clone();
    let max_bytes = served.max_answer_bytes;
    let mut reservation = Reservation::new(&served.answer_bytes, max_bytes);
    // A big ask reads every cell of a fact, so it runs off the async
    // threads.
    let answered = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let timed = answer_timed(
            &app,
            |app, _| read(app),
            format,
            max_bytes,
            &mut reservation,
        );
        (timed, reservation)
    })
    .await;
    match answered {
        Ok((Ok(timed), mut reservation)) => {
            reservation.trim_to(timed.body.len());
            answered_reply(timed, reservation.permit, format, parse_time, start)
        }
        Ok((Err(error), _)) => answer_error(&error, served.syntax.describe, format),
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    }
}

/// A written answer, and how long the app and the writing took.
struct Timed {
    applied: Lsn,
    body: Vec<u8>,
    answer_time: Duration,
    write_time: Duration,
}

/// The answer that `read` gives, written; it stops past `max_bytes`, and
/// at the first row for which `reservation` cannot hold the body's bytes.
// Generic: the app's read and the asks' reads are closures.
fn answer_timed(
    app: &App,
    read: impl FnOnce(&App, &mut Reservation) -> Result<Answered, Unwritten>,
    format: Format,
    max_bytes: usize,
    reservation: &mut Reservation,
) -> Result<Timed, Unwritten> {
    let answering = Instant::now();
    let answered = read(app, &mut *reservation)?;
    let written_from = Instant::now();
    let body = match format {
        Format::Json => answer::write(&answered, max_bytes, &mut |bytes| {
            reservation.hold(bytes, RESERVATION_CHUNK)
        })?,
        Format::Text => answer::table(&answered, max_bytes, &mut |bytes| {
            reservation.hold(bytes, RESERVATION_CHUNK)
        })?
        .into_bytes(),
    };
    Ok(Timed {
        applied: answered.applied,
        body,
        answer_time: written_from - answering,
        write_time: written_from.elapsed(),
    })
}

/// A part of answering an ask, and how long it took.
struct Phase {
    name: &'static str,
    took: Duration,
}

fn answered_reply(
    timed: Timed,
    bytes: Option<OwnedSemaphorePermit>,
    format: Format,
    parse_time: Duration,
    start: Instant,
) -> Reply {
    // The permit goes in the Bytes, not the body: hyper 1.12 drops the body
    // once it queues the last frame (proto/h1/dispatch.rs), before it sends it.
    let unread = Unread {
        body: timed.body,
        _bytes: bytes,
    };
    let mut reply = respond_bytes(
        StatusCode::OK,
        format.content_type(),
        Bytes::from_owner(unread),
    );
    reply.headers_mut().insert(LSN, lsn_header(timed.applied));
    // total also holds reading the body and the hops to and from the
    // blocking thread, which no phase covers.
    let phases = [
        Phase {
            name: "parse",
            took: parse_time,
        },
        Phase {
            name: "answer",
            took: timed.answer_time,
        },
        Phase {
            name: format.phase(),
            took: timed.write_time,
        },
        Phase {
            name: "total",
            took: start.elapsed(),
        },
    ];
    reply
        .headers_mut()
        .insert(SERVER_TIMING, server_timing(&phases));
    reply
}

fn answer_error(error: &Unwritten, describe: DescribeAskError, format: Format) -> Reply {
    let Refusal { status, lines } = refusal(error, describe);
    format.errors(status, &lines)
}

/// The status and the error lines of a reply to an ask with no answer.
struct Refusal {
    status: StatusCode,
    lines: Vec<String>,
}

fn refusal(error: &Unwritten, describe: DescribeAskError) -> Refusal {
    let status = match error {
        Unwritten::App(AnswerError::Invalid(invalid)) => return invalid_ask(invalid, describe),
        Unwritten::App(AnswerError::NotReady) | Unwritten::NoBytes { .. } => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        Unwritten::TooManyRows { .. } | Unwritten::TooBig(_) | Unwritten::TimeKey(_) => {
            StatusCode::BAD_REQUEST
        }
    };
    Refusal {
        status,
        lines: vec![error.to_string()],
    }
}

/// The refusal of an ask that does not fit its view: a line per error.
fn invalid_ask(invalid: &[AskError], describe: DescribeAskError) -> Refusal {
    // An IN list of 100,000 wrong values gives as many errors.
    let kept = invalid.len().min(ask::MAX_ERRORS);
    let mut lines = Vec::with_capacity(kept + 1);
    for ask_error in &invalid[..kept] {
        lines.push(describe(ask_error));
    }
    let more = invalid.len() - kept;
    if more > 0 {
        lines.push(ask::BodyError::More(more).to_string());
    }
    Refusal {
        status: StatusCode::BAD_REQUEST,
        lines,
    }
}

/// Fixed-capacity ASCII buffer on the stack for formatting header values.
struct StackBuf<const CAP: usize> {
    bytes: [u8; CAP],
    len: usize,
}

impl<const CAP: usize> StackBuf<CAP> {
    fn new() -> StackBuf<CAP> {
        StackBuf {
            bytes: [0; CAP],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl<const CAP: usize> fmt::Write for StackBuf<CAP> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let raw = text.as_bytes();
        let end = self.len.checked_add(raw.len()).ok_or(fmt::Error)?;
        if end > CAP {
            return Err(fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(raw);
        self.len = end;
        Ok(())
    }
}

/// Formats `applied` into a stack buffer for the `Straum-LSN` header.
fn lsn_header(applied: Lsn) -> HeaderValue {
    let mut buf = StackBuf::<32>::new();
    write!(buf, "{applied}").expect("an LSN fits in 32 bytes");
    HeaderValue::from_bytes(buf.as_bytes()).expect("an LSN is ASCII")
}

/// `name;dur=ms, ...`: the spec counts in milliseconds, and asks take
/// microseconds.
fn server_timing(phases: &[Phase]) -> HeaderValue {
    const MILLISECONDS_PER_SECOND: f64 = 1e3;
    let mut buf = StackBuf::<192>::new();
    for (index, phase) in phases.iter().enumerate() {
        if index > 0 {
            write!(buf, ", ").expect("timing fits in 192 bytes");
        }
        let took_ms = phase.took.as_secs_f64() * MILLISECONDS_PER_SECOND;
        write!(buf, "{};dur={took_ms:.3}", phase.name).expect("timing fits in 192 bytes");
    }
    HeaderValue::from_bytes(buf.as_bytes()).expect("names and numbers are ASCII")
}

fn get_status(app: &App, format: Format) -> Reply {
    let status = app.status();
    let mut reply = match format {
        Format::Text => text(StatusCode::OK, status::write(&status)),
        Format::Json => respond(StatusCode::OK, JSON, status::json(&status)),
    };
    let ready = if status.ready { "true" } else { "false" };
    reply
        .headers_mut()
        .insert(READY, HeaderValue::from_static(ready));
    reply
}

fn get_readyz(app: &App) -> Reply {
    match status::why_not(&app.status()) {
        None => respond_bytes(StatusCode::OK, TEXT, Bytes::from_static(b"ready\n")),
        Some(why) => Format::Text.errors(StatusCode::SERVICE_UNAVAILABLE, &[not_ready(&why)]),
    }
}

/// Why `GET /readyz` and the routes that read the views refuse, as they say
/// it.
fn not_ready(why: &str) -> String {
    format!("not ready: {why}")
}

fn get_views(app: &App, format: Format) -> Reply {
    let held = match held(app) {
        Ok(held) => held,
        Err(why) => return format.errors(StatusCode::SERVICE_UNAVAILABLE, &[why]),
    };
    match format {
        Format::Text => text(StatusCode::OK, views::write(&held)),
        Format::Json => respond(StatusCode::OK, JSON, views::json(&held)),
    }
}

/// What the app holds, or why not until every table is loaded.
pub(crate) fn held(app: &App) -> Result<Held, String> {
    let Some(held) = app.held() else {
        // A load can finish between the two reads, so there may be no
        // reason left by the time the status is read.
        let why = match status::why_not(&app.status()) {
            Some(why) => why,
            None => "loading".to_owned(),
        };
        return Err(not_ready(&why));
    };
    Ok(held)
}

pub(crate) fn not_found(path: &str) -> Reply {
    text(StatusCode::NOT_FOUND, format!("no {path} here\n"))
}

pub(crate) fn not_allowed(allow: &'static str) -> Reply {
    let mut reply = text(StatusCode::METHOD_NOT_ALLOWED, format!("use {allow}\n"));
    reply
        .headers_mut()
        .insert(ALLOW, HeaderValue::from_static(allow));
    reply
}

fn text(status: StatusCode, body: String) -> Reply {
    respond(status, TEXT, body.into_bytes())
}

pub(crate) fn respond(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Reply {
    respond_bytes(status, content_type, Bytes::from(body))
}

fn respond_bytes(status: StatusCode, content_type: &'static str, body: Bytes) -> Reply {
    let mut reply = Response::new(Either::Left(Full::new(body)));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    // An answer is right as of its as_of and no later, so nothing between
    // Straum and a client may keep one.
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // A reply that echoes a path or a Host is text, never a page.
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    reply
}

#[cfg(test)]
mod tests;
