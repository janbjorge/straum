//! The route handlers: `handle` takes one request from the server loop in
//! `lib.rs`, refuses it if its `Host` is not one `host.rs` allows, gives
//! 404 on the health listener to a route that is not a health check,
//! picks the handler by method and path, and returns the reply.
//! An ask sent as JSON goes body, then `ask.rs`, then the `AskSyntax`, then
//! the app on a blocking thread, then `answer.rs`; the other routes read the app and
//! hand what they read to `status.rs`, `views.rs` or `llms.rs`, or reply with a
//! view's definition as the spec wrote it, or with `openapi.json`.

use std::convert::Infallible;
use std::fmt::{self, Display};
use std::num::ParseFloatError;
use std::panic;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Either, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{ACCEPT, ALLOW, CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use straum_app::{AnswerError, Answered, App, Held, Lsn};
use straum_domain::{Ask, Cut, Definition, Start, Window};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::events::Events;
use crate::json::quoted;
use crate::{AskSyntax, DescribeAskError, Served, answer, ask, llms, status, views};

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
    /// The first format `Accept` names among its media ranges, whatever
    /// their parameters or case, else the route's own. A range with
    /// `q=0` refuses its format, so it names none.
    fn of(accept: Option<&HeaderValue>, default: Format) -> Format {
        let Some(Ok(accept)) = accept.map(HeaderValue::to_str) else {
            return default;
        };
        for range in accept.split(',') {
            if refused(range) {
                continue;
            }
            let media_type = media_type(range);
            if media_type.eq_ignore_ascii_case(JSON) {
                return Format::Json;
            }
            if media_type.eq_ignore_ascii_case("text/plain") {
                return Format::Text;
            }
        }
        default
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
) -> Result<Reply, Infallible> {
    let Served {
        app,
        definitions,
        hosts,
        max_answer_rows,
        turns,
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
    let reply = match (method, parts.uri.path()) {
        (&Method::POST, "/ask") => {
            let format = Format::of(accept, Format::Json);
            if is_json(parts.headers.get(CONTENT_TYPE)) {
                let writing = Writing {
                    format,
                    max_rows: *max_answer_rows,
                };
                post_ask(body, &served, writing).await
            } else {
                let error = format!("an ask is JSON, sent with Content-Type: {JSON}");
                format.errors(StatusCode::UNSUPPORTED_MEDIA_TYPE, &[error])
            }
        }
        (_, "/") => llms::root(method, accept, app, turns).await,
        (&Method::GET, "/livez") => text(StatusCode::OK, "live\n".into()),
        (&Method::GET, "/llms.txt") => llms::get(app, turns).await,
        (&Method::GET, "/openapi.json") => respond(StatusCode::OK, JSON, OPENAPI.into()),
        (&Method::GET, "/readyz") => get_readyz(app),
        (&Method::GET, "/status") => get_status(app, Format::of(accept, Format::Text)),
        (&Method::GET, "/views") => {
            let format = Format::of(accept, Format::Text);
            read_off_async(app, turns, format, get_views).await
        }
        (_, "/ask") => not_allowed("POST"),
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

/// The bytes of the budget that one answer holds: the writer takes more as
/// the body grows, so no answer builds beyond the bytes it holds, and
/// `trim_to` gives back what the finished body does not need.
struct Reservation {
    permit: OwnedSemaphorePermit,
    answer_bytes: Arc<Semaphore>,
}

impl Reservation {
    /// A reservation of no bytes.
    fn new(answer_bytes: &Arc<Semaphore>) -> Reservation {
        Reservation {
            permit: take_bytes(answer_bytes, 0).expect("no bytes are always free"),
            answer_bytes: Arc::clone(answer_bytes),
        }
    }

    /// Holds `total` bytes in all, taking the ones it lacks; `false` when
    /// they are not free. A reservation never gives back here.
    fn hold(&mut self, total: usize) -> bool {
        let held = self.permit.num_permits();
        if total <= held {
            return true;
        }
        let Some(more) = take_bytes(&self.answer_bytes, total - held) else {
            return false;
        };
        self.permit.merge(more);
        true
    }

    /// Gives back all but `total` bytes.
    fn trim_to(&mut self, total: usize) {
        let held = self.permit.num_permits();
        if held > total {
            drop(self.permit.split(held - total));
        }
    }
}

/// An answer's body and its bytes of the budget, which go back when hyper
/// drops the last of the body.
struct Unread {
    body: Vec<u8>,
    _bytes: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Unread {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}

/// The reply when the asks and answers in flight leave too few bytes for
/// this ask's body.
fn no_ask_bytes(format: Format, count: usize) -> Reply {
    let error = format!(
        "busy: asks and unread answers hold the memory that this ask of at least {count} bytes needs; \
         ask again shortly"
    );
    format.errors(StatusCode::SERVICE_UNAVAILABLE, &[error])
}

/// A route that reads the views, `GET /views` or the text of `llms.rs`, on a
/// blocking thread, holding a turn till it is done.
pub(crate) async fn read_off_async(
    app: &App,
    turns: &Arc<Semaphore>,
    format: Format,
    read: fn(&App, Format) -> Reply,
) -> Reply {
    let Some(turn) = take_turn(turns) else {
        return busy(format);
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

/// Whether a media range has a weight of zero, `q=0` or `q=0.000` say.
fn refused(range: &str) -> bool {
    weight(range) == Ok(0.0)
}

/// The weight of a media range: its `q` as written, 1 when it has none.
pub(crate) fn weight(range: &str) -> Result<f64, ParseFloatError> {
    for parameter in range.split(';').skip(1) {
        if let Some((name, weight)) = parameter.split_once('=')
            && name.trim().eq_ignore_ascii_case("q")
        {
            return weight.trim().parse::<f64>();
        }
    }
    Ok(1.0)
}

async fn post_ask(body: Incoming, served: &Served, writing: Writing) -> Reply {
    let syntax = served.syntax;
    let format = writing.format;
    let start = Instant::now();
    // A body sits in memory as an answer does, so it holds its bytes of
    // the same budget till it is read: else slow bodies fill the pod. It
    // holds the bytes that have come, not the length it declared: a
    // client that declares 1 MiB and sends nothing holds nothing.
    let mut bytes = Reservation::new(&served.answer_bytes);
    let collected = read_ask_body(body, &mut bytes);
    let Ok(collected) = tokio::time::timeout(BODY_TIMEOUT, collected).await else {
        let error = format!(
            "the ask's body did not come whole within {} s",
            BODY_TIMEOUT.as_secs()
        );
        return format.errors(StatusCode::REQUEST_TIMEOUT, &[error]);
    };
    let body = match collected {
        Ok(body) => body,
        Err(BodyStopped::TooBig) => {
            let error = format!("an ask is at most {MAX_ASK_BYTES} bytes");
            return format.errors(StatusCode::PAYLOAD_TOO_LARGE, &[error]);
        }
        Err(BodyStopped::NoBytes(count)) => return no_ask_bytes(format, count),
        Err(BodyStopped::Failed(error)) => {
            let error = format!("reading the ask: {error}");
            return format.errors(StatusCode::BAD_REQUEST, &[error]);
        }
    };
    let Some(turn) = take_turn(&served.turns) else {
        return busy(format);
    };
    let parsing = Instant::now();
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
        Ok((Err(errors), _)) => return format.errors(StatusCode::BAD_REQUEST, &errors),
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    };
    let parse_time = parsing.elapsed();
    answer(served, asked, writing, parse_time, start, turn).await
}

/// Why an ask's body was not read whole.
enum BodyStopped {
    /// It is past [`MAX_ASK_BYTES`].
    TooBig,
    /// Too few bytes of the budget are free for the at least this many
    /// that it has.
    NoBytes(usize),
    Failed(hyper::Error),
}

/// An ask's body, whole. `bytes` holds one byte of the budget for each
/// byte that has come, so it holds no more than the client sent.
async fn read_ask_body(mut body: Incoming, bytes: &mut Reservation) -> Result<Bytes, BodyStopped> {
    let mut read = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(BodyStopped::Failed)?;
        let Some(data) = frame.data_ref() else {
            continue;
        };
        let total = read.len() + data.len();
        if total > MAX_ASK_BYTES {
            return Err(BodyStopped::TooBig);
        }
        if !bytes.hold(total) {
            return Err(BodyStopped::NoBytes(total));
        }
        read.extend_from_slice(data);
    }
    Ok(Bytes::from(read))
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
    let Some(turn) = take_turn(&served.turns) else {
        return busy(Format::Text);
    };
    if !served.app.has_view(view) {
        return no_view(view);
    }
    let window = match rows_window(query.unwrap_or("")) {
        Ok(window) => window,
        Err(error) => return Format::Text.errors(StatusCode::BAD_REQUEST, &[error]),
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

/// The answer to `asked`, of every row, as [`reply`] gives it.
async fn answer(
    served: &Served,
    asked: Ask,
    writing: Writing,
    parse_time: Duration,
    start: Instant,
    turn: OwnedSemaphorePermit,
) -> Reply {
    let Writing { format, max_rows } = writing;
    let range_errors = answer::range_errors(&asked);
    if !range_errors.is_empty() {
        return format.errors(StatusCode::BAD_REQUEST, &range_errors);
    }
    let read = move |app: &App| {
        let answered = app.ask_window(&asked, answer_window(max_rows))?;
        within_answer_rows(answered.cut, max_rows)?;
        Ok(answered)
    };
    reply(served, read, format, parse_time, start, turn).await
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
    let mut reservation = Reservation::new(&served.answer_bytes);
    // A big ask reads every cell of a fact, so it runs off the async
    // threads.
    let answered = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let timed = answer_timed(&app, read, format, max_bytes, &mut reservation);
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
    read: impl FnOnce(&App) -> Result<Answered, Unwritten>,
    format: Format,
    max_bytes: usize,
    reservation: &mut Reservation,
) -> Result<Timed, Unwritten> {
    let answering = Instant::now();
    let answered = read(app)?;
    let written_from = Instant::now();
    let body = match format {
        Format::Json => answer::write(&answered, max_bytes, &mut |bytes| reservation.hold(bytes))?,
        Format::Text => {
            answer::table(&answered, max_bytes, &mut |bytes| reservation.hold(bytes))?.into_bytes()
        }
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
    bytes: OwnedSemaphorePermit,
    format: Format,
    parse_time: Duration,
    start: Instant,
) -> Reply {
    let mut reply = respond(StatusCode::OK, format.content_type(), Vec::new());
    // The permit goes in the Bytes, not the body: hyper 1.12 drops the body
    // once it queues the last frame (proto/h1/dispatch.rs), before it sends it.
    let unread = Unread {
        body: timed.body,
        _bytes: bytes,
    };
    *reply.body_mut() = Either::Left(Full::new(Bytes::from_owner(unread)));
    let lsn = HeaderValue::try_from(timed.applied.to_string()).expect("an LSN is ASCII");
    reply.headers_mut().insert(LSN, lsn);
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
    match error {
        Unwritten::App(AnswerError::Invalid(invalid)) => {
            // An IN list of 100,000 wrong values gives as many errors.
            let kept = invalid.len().min(ask::MAX_ERRORS);
            let mut lines = Vec::with_capacity(kept + 1);
            for ask_error in &invalid[..kept] {
                lines.push(describe(ask_error));
            }
            let more = invalid.len() - kept;
            if more > 0 {
                lines.push(format!("and {more} more errors"));
            }
            format.errors(StatusCode::BAD_REQUEST, &lines)
        }
        Unwritten::App(AnswerError::NotReady) | Unwritten::NoBytes { .. } => {
            format.errors(StatusCode::SERVICE_UNAVAILABLE, &[error])
        }
        Unwritten::TooManyRows { .. } | Unwritten::TooBig(_) => {
            format.errors(StatusCode::BAD_REQUEST, &[error])
        }
    }
}

/// `name;dur=ms, ...`: the spec counts in milliseconds, and asks take
/// microseconds.
fn server_timing(phases: &[Phase]) -> HeaderValue {
    let entries: Vec<String> = phases.iter().map(timing_entry).collect();
    HeaderValue::try_from(entries.join(", ")).expect("names and numbers are ASCII")
}

fn timing_entry(phase: &Phase) -> String {
    const MILLISECONDS_PER_SECOND: f64 = 1e3;
    let took_ms = phase.took.as_secs_f64() * MILLISECONDS_PER_SECOND;
    format!("{};dur={took_ms:.3}", phase.name)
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
        None => text(StatusCode::OK, "ready\n".into()),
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
    let mut reply = Response::new(Either::Left(Full::new(Bytes::from(body))));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    // An answer is right as of its as_of and no later, so nothing between
    // Straum and a client may keep one.
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(start: Start, count: usize) -> Window {
        Window { start, count }
    }

    fn content_type(value: &'static str) -> HeaderValue {
        HeaderValue::from_static(value)
    }

    #[test]
    fn an_ask_is_json_whatever_its_parameters_or_case() {
        for value in [
            "application/json",
            "application/json; charset=utf-8",
            "Application/JSON",
            " application/json ;charset=UTF-8",
        ] {
            assert!(is_json(Some(&content_type(value))), "{value}");
        }
    }

    #[test]
    fn an_ask_in_any_other_media_type_is_not_json() {
        assert!(!is_json(None));
        for value in [
            "",
            "text/plain",
            "application/x-www-form-urlencoded",
            "multipart/form-data; boundary=x",
            "application/jsonx",
            "application/json-seq",
            "text/plain; application/json",
        ] {
            assert!(!is_json(Some(&content_type(value))), "{value}");
        }
        let not_text = HeaderValue::from_bytes(b"application/json\xff").unwrap();
        assert!(!is_json(Some(&not_text)));
    }

    #[test]
    fn a_query_string_picks_the_rows() {
        let first = Start::FromFirst(0);
        assert_eq!(rows_window(""), Ok(window(first, MAX_ROWS)));
        assert_eq!(rows_window("&"), Ok(window(first, MAX_ROWS)));
        assert_eq!(
            rows_window("start=40"),
            Ok(window(Start::FromFirst(40), MAX_ROWS))
        );
        assert_eq!(
            rows_window("start=-20"),
            Ok(window(Start::FromLast(20), MAX_ROWS))
        );
        assert_eq!(rows_window("start=-0"), Ok(window(first, MAX_ROWS)));
        assert_eq!(
            rows_window("count=5&start=3"),
            Ok(window(Start::FromFirst(3), 5))
        );
        assert_eq!(rows_window("count=0"), Ok(window(first, 0)));
        assert_eq!(rows_window("count=1000"), Ok(window(first, 1000)));
        let far = i64::MIN.unsigned_abs();
        let far = usize::try_from(far).unwrap_or(usize::MAX);
        assert_eq!(
            rows_window("start=-9223372036854775808"),
            Ok(window(Start::FromLast(far), MAX_ROWS))
        );
    }

    #[test]
    fn a_query_string_says_what_is_wrong_with_it() {
        let wrong = [
            (
                "limit=5",
                "GET /views/NAME takes start and count, not \"limit\"",
            ),
            ("start", "start is a row number, not \"\""),
            ("start=x", "start is a row number, not \"x\""),
            ("start=1.5", "start is a row number, not \"1.5\""),
            ("start=1&start=2", "start is given twice"),
            ("count=1001", "count is 0 to 1000, not \"1001\""),
            ("count=-1", "count is 0 to 1000, not \"-1\""),
            ("count=", "count is 0 to 1000, not \"\""),
        ];
        for (query, error) in wrong {
            assert_eq!(rows_window(query), Err(error.to_owned()), "{query}");
        }
    }

    #[test]
    fn an_answer_takes_its_bytes_while_they_are_free() {
        let answer_bytes = Arc::new(Semaphore::new(3));
        let taken = take_bytes(&answer_bytes, 3).unwrap();
        assert_eq!(answer_bytes.available_permits(), 0);
        assert!(take_bytes(&answer_bytes, 1).is_none());
        // The bytes come back with the last of the body.
        let body = Bytes::from_owner(Unread {
            body: b"abc".to_vec(),
            _bytes: taken,
        });
        let copy = body.clone();
        drop(body);
        assert_eq!(answer_bytes.available_permits(), 0);
        assert_eq!(&copy[..], b"abc");
        drop(copy);
        assert_eq!(answer_bytes.available_permits(), 3);
        assert!(take_bytes(&answer_bytes, 0).is_some());
    }

    /// A reservation takes the bytes it lacks as its body grows, never
    /// gives back while it builds, and gives back the surplus at the end.
    #[test]
    fn a_reservation_grows_with_its_body_and_is_trimmed_at_the_end() {
        let answer_bytes = Arc::new(Semaphore::new(10));
        let mut reservation = Reservation::new(&answer_bytes);
        assert!(reservation.hold(4));
        assert_eq!(answer_bytes.available_permits(), 6);
        assert!(reservation.hold(3), "a smaller total takes no more");
        assert_eq!(answer_bytes.available_permits(), 6);
        assert!(reservation.hold(10));
        assert_eq!(answer_bytes.available_permits(), 0);
        reservation.trim_to(2);
        assert_eq!(answer_bytes.available_permits(), 8);
        reservation.trim_to(5);
        assert_eq!(answer_bytes.available_permits(), 8, "trim never takes");
        drop(reservation);
        assert_eq!(answer_bytes.available_permits(), 10);
    }

    /// Two answers in the making cannot hold more than the budget: the one
    /// that finds too few bytes free stops, and keeps what it had.
    #[test]
    fn a_reservation_refuses_bytes_that_others_hold() {
        let answer_bytes = Arc::new(Semaphore::new(10));
        let mut first = Reservation::new(&answer_bytes);
        let mut second = Reservation::new(&answer_bytes);
        assert!(first.hold(6));
        assert!(!second.hold(5));
        assert!(second.hold(4));
        assert_eq!(answer_bytes.available_permits(), 0);
        assert!(!first.hold(7));
        assert_eq!(answer_bytes.available_permits(), 0);
        drop(second);
        assert!(first.hold(10));
    }

    /// An answer of many rows, `need` bytes of JSON in all.
    fn wide_answer() -> Answered {
        let mut rows = Vec::new();
        for _ in 0..500 {
            rows.push(straum_domain::AnswerRow {
                keys: vec![straum_domain::Datum::Text(
                    "x".repeat(2_000).as_str().into(),
                )],
                values: Vec::new(),
            });
        }
        Answered {
            answer: straum_domain::Answer {
                columns: vec![straum_domain::AnswerColumn {
                    name: "key".to_owned(),
                    scale: 0,
                    is_time: false,
                }],
                rows,
            },
            cut: Cut::whole(500),
            applied: Lsn(0),
            as_of: std::time::UNIX_EPOCH,
        }
    }

    /// Answers built at once, none sent yet, hold no more than the budget
    /// between them. Before, each built as much as the whole budget, and
    /// took its bytes only when it was done: as many answers as there are
    /// cores could be in memory at once, and the budget saw none of them.
    #[test]
    fn answers_built_at_once_never_hold_more_than_the_budget() {
        const ASKS: usize = 8;
        let answered = Arc::new(wide_answer());
        let need = answer::write(&answered, usize::MAX, &mut |_| true)
            .unwrap()
            .len();
        let budget = need * 5 / 2;
        let answer_bytes = Arc::new(Semaphore::new(budget));
        let start = Arc::new(std::sync::Barrier::new(ASKS));
        let mut builders = Vec::new();
        for _ in 0..ASKS {
            let (answered, answer_bytes, start) = (
                Arc::clone(&answered),
                Arc::clone(&answer_bytes),
                Arc::clone(&start),
            );
            builders.push(std::thread::spawn(move || {
                let mut reservation = Reservation::new(&answer_bytes);
                start.wait();
                let body = answer::write(&answered, budget, &mut |bytes| reservation.hold(bytes));
                // An answer that stops gives its bytes back at once, as
                // the reply does; one that is built keeps them till all
                // are built, as an answer that waits for its client does.
                if body.is_err() {
                    drop(reservation);
                    return (body, None);
                }
                (body, Some(reservation))
            }));
        }
        let built: Vec<_> = builders
            .into_iter()
            .map(|builder| builder.join().unwrap())
            .collect();
        let mut held_bytes = 0;
        let mut refused = 0;
        for (body, _) in &built {
            match body {
                Ok(body) => held_bytes += body.len(),
                Err(answer::Stopped::NoBytes { .. }) => refused += 1,
                Err(other) => panic!("{other:?}"),
            }
        }
        // Which answers stop depends on who takes the bytes first, but
        // never more than the budget fits are built.
        assert!(held_bytes <= budget, "{held_bytes} bytes built of {budget}");
        assert!(refused >= ASKS - 2, "{refused} of {ASKS} answers stopped");
        assert_eq!(answer_bytes.available_permits(), budget - held_bytes);
        drop(built);
        assert_eq!(answer_bytes.available_permits(), budget);
    }

    #[test]
    fn an_answer_past_the_budget_or_a_u32_takes_no_bytes() {
        let answer_bytes = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
        assert!(take_bytes(&Arc::new(Semaphore::new(3)), 4).is_none());
        let past_u32 = usize::try_from(u64::from(u32::MAX) + 1).unwrap();
        assert!(take_bytes(&answer_bytes, past_u32).is_none());
        assert!(take_bytes(&answer_bytes, Semaphore::MAX_PERMITS + 1).is_none());
        assert!(take_bytes(&answer_bytes, usize::MAX).is_none());
        assert_eq!(answer_bytes.available_permits(), Semaphore::MAX_PERMITS);
    }

    /// An answer within the bytes one answer may hold can take them all:
    /// past a `u32` it got 503, which no retry clears.
    #[test]
    fn an_answer_within_one_answers_bytes_can_take_them() {
        let budget = Semaphore::MAX_PERMITS;
        let max_bytes = one_answer_bytes(budget);
        let answer_bytes = Arc::new(Semaphore::new(budget));
        assert!(take_bytes(&answer_bytes, max_bytes).is_some());
        assert_eq!(one_answer_bytes(1000), 1000);
    }

    /// An answer past the bytes one answer may hold gets 400: a retry
    /// cannot make it fit.
    #[test]
    fn an_answer_past_one_answers_bytes_is_refused_with_400() {
        let too_big = answer::TooBig {
            written: 5,
            max_bytes: 4,
        };
        let describe: DescribeAskError = |_| String::new();
        let reply = answer_error(&Unwritten::TooBig(too_big), describe, Format::Json);
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn an_answer_of_at_most_the_most_rows_is_written() {
        let max_rows = 3;
        for total in [0, 1, max_rows] {
            let cut = Cut::of(Some(answer_window(max_rows)), total);
            assert_eq!(within_answer_rows(cut, max_rows), Ok(()), "{total}");
            assert_eq!(cut.count, total);
        }
    }

    #[test]
    fn an_answer_of_more_rows_is_refused_naming_them() {
        let max_rows = 100_000;
        let total = max_rows + 1;
        let refused = within_answer_rows(Cut::of(Some(answer_window(max_rows)), total), max_rows);
        assert_eq!(refused, Err(Unwritten::TooManyRows { total, max_rows }));
        assert_eq!(
            refused.unwrap_err().to_string(),
            "the answer has 100001 rows, past the 100000 an ask may get; \
             narrow the ask: a shorter range, fewer keys or a filter"
        );
    }
}
