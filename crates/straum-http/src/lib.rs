//! Straum over HTTP, on tokio and hyper. This file holds the server loop:
//! `serve` accepts connections until told to stop, at most
//! `max_connections` open at once and each closed after its deadline, hands
//! each request to `routes.rs`, and on shutdown finishes the requests in
//! flight. The other
//! files each write one kind of reply: `answer.rs` an answer, `views.rs`
//! the views, `status.rs` the status, `llms.rs` how to ask for an agent.
//! `events.rs` holds the body of a
//! reply that does not end at once, and `routes/subscribe.rs` sends the
//! events of a subscription through it. `ask.rs` reads an ask; `json.rs`
//! parses JSON for it and writes the strings and nulls of every reply;
//! `time.rs` writes times as RFC 3339.
//!
//! A request gets 421 when its `Host` is none of the names that `serve`
//! is told, or when Straum listens on loopback, is told no names, and the
//! `Host` names another machine or port (see `host.rs`).
//!
//! A health listener, if `serve` is given one, serves `/livez`, `/readyz`
//! and `/status` alone, with [`MAX_HEALTH_CONNECTIONS`] of its own. Idle
//! connections that fill the main listener then cannot fail a health check.
//!
//! - `POST /ask`: a query and its parameters as JSON (see `ask.rs`), the
//!   query read by the `AskSyntax` that `serve` is given; the answer as JSON
//!   (see `answer.rs`), with the LSN it reflects in `Straum-LSN` and where
//!   the time went in `Server-Timing`. 400 for an ask Straum can't answer
//!   or whose answer has more rows than `serve` is told it may, 503 while a
//!   table it reads isn't ready or while every core answers another ask.
//!   It is 503 too while asks and unread answers hold the bytes this ask
//!   or answer needs, and 400 for an answer larger than all the bytes
//!   they may hold or than a `u32`: the writer stops at the first row
//!   past them.
//!   With `Accept: text/plain` the answer is a table and the errors are
//!   lines, for people (ADR-0011).
//! - `GET /`: the text of `GET /llms.txt` as markdown, to a client whose
//!   `Accept` prefers markdown to HTML; 404 to any other.
//! - `POST /subscribe`: the body of `POST /ask`, and an answer that stays
//!   open (ADR-0022). The first ask runs before the reply, and refuses as
//!   `POST /ask` refuses. Then the reply is `text/event-stream`: the rows,
//!   then a patch of the changed rows after each commit. It ends with an
//!   `end` event when Straum stops or the connection is at its deadline,
//!   or with an `error` event.
//! - `GET /livez`: 200 while the process serves.
//! - `GET /llms.txt`: how to ask this Straum, for an agent: the rules in
//!   short, the endpoints, and each view with an example ask. 503 until
//!   every table is loaded.
//! - `GET /openapi.json`: the OpenAPI document of these routes, the
//!   crate's `openapi.json`; its JSON bodies are the contract.
//! - `GET /readyz`: 200 when every table is loaded and Straum is within its
//!   lag bound, else 503 and why. Asks still answer while Straum lags.
//! - `GET /status`: what Straum has done, in plain text for people; `straum
//!   status` prints it. As JSON to those who accept it.
//! - `GET /views`: every view and how much of it Straum holds, in plain text
//!   for people; `straum views` prints it. 503 until every table is loaded.
//!   With `Accept: application/json` each view's names and range as JSON,
//!   which `straum shell` completes from (see `views.rs`).
//! - `GET /views/NAME`: the rows PostgreSQL would give for the view, as
//!   the table an ask gets: `count` of them, at most `MAX_ROWS`, from row
//!   `start`, a negative one counted back from the end; the `\rows` of
//!   `straum shell`. 400 for a query string it can't read, 404 for a name
//!   no view has.
//! - `GET /views/NAME/spec`: the view's `CREATE VIEW` statement, as the
//!   spec wrote it; the `\d NAME` of `straum shell`. 404 for a name no
//!   view has. It answers while the tables still load.

#![forbid(unsafe_code)]

mod answer;
mod ask;
mod events;
mod host;
mod json;
mod llms;
mod negotiate;
mod routes;
mod status;
#[cfg(test)]
#[path = "../../straum-domain/src/test_rng.rs"]
mod test_rng;
mod time;
mod views;

/// Straum's version: the release's, which CI builds with, else
/// Cargo.toml's, which never names one.
pub const VERSION: &str = match option_env!("STRAUM_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

use std::fmt;
use std::future::{self, Future, poll_fn};
use std::io;
use std::net;
use std::num::NonZero;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;
use std::thread;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use straum_app::App;
use straum_domain::{Ask, AskError, Definition, Literal};

use crate::host::Hosts;
pub use crate::host::is_host;
use crate::routes::Shares;
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// How long a stop waits for the requests in flight: inside the 30 s a
/// Kubernetes pod gets before it is killed.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(10);
/// The name of each thread that serves HTTP: the runtime's workers and the
/// blocking threads that read asks and write answers. A panic on one ends
/// its connection and not Straum, since only the writer writes the store
/// (ADR-0002); the binary's panic hook reads this name.
pub const THREAD_NAME: &str = "straum-http";
/// The open files Straum lives in: the soft limit that a container gets
/// by default. Straum neither reads nor raises it (ADR-0021).
pub const OPEN_FILES: usize = 1024;
/// The open files Straum holds for itself at most. Measured on
/// 2026-11-28 with PostgreSQL 18 and `--health-listen`, the logical
/// stream held 19. With `--save-dir`, the lock file adds one for the
/// life of Straum, and a save or a read of the save file adds two at
/// once: the temp file or the save file, and the directory (counted in
/// the code on 2026-12-18, not measured). Two more cover the root
/// certificate file that a TLS connection reads when it starts, for the
/// writer and the watchdog, which can connect at the same time. The
/// value keeps a margin above the measured 19 and these counts.
pub const OWN_FILES: usize = 27;
/// The connections `straum run` serves at once: each holds a file
/// descriptor, and its answer within `max_answer_bytes`. With the health
/// checks and Straum's own files, they fill [`OPEN_FILES`] and no more.
pub const MAX_CONNECTIONS: usize = OPEN_FILES - MAX_HEALTH_CONNECTIONS - OWN_FILES;
/// How long `straum run` keeps a connection open: far past any answer a
/// client reads, so only a client that stalls is cut.
pub const CONNECTION_DEADLINE: Duration = Duration::from_secs(300);
/// How long `straum run` lets a connection past its deadline finish the
/// request in flight: far past any answer a client reads.
pub const CONNECTION_GRACE: Duration = Duration::from_secs(60);
/// How long a connection may take to send a request head, at its start
/// and after each reply. hyper's own 30 s let idle connections fill
/// [`MAX_CONNECTIONS`] and hold `/livez` past a health check's timeout.
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
/// The bytes of a request head that a connection may hold while it is
/// unfinished. hyper's own 417,792 let a stalled client hold far more
/// than a request needs. hyper accepts 8,192 at least.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
/// The header fields that a request head may have. hyper's own is 100.
pub const MAX_HEADERS: usize = 64;
/// The connections the health listener serves at once: a few probes, and
/// apart from [`MAX_CONNECTIONS`], so a flood of the main listener does
/// not reach them.
pub const MAX_HEALTH_CONNECTIONS: usize = 16;

/// Where `serve` listens: the main listener for every route, and, if
/// given, a health listener for `/livez`, `/readyz` and `/status` alone.
#[derive(Debug)]
pub struct Listeners {
    pub main: net::TcpListener,
    pub health: Option<net::TcpListener>,
}

/// What one client may hold of the server, and for how long.
#[derive(Debug, Clone, Copy)]
pub struct ServeLimits {
    /// The app builds every row of an answer in memory, so one ask over
    /// every key of a large view could take more than the process may hold;
    /// past this it is refused.
    pub max_answer_rows: usize,
    /// The bytes that all ask bodies being read and answers not yet sent
    /// may hold. A client that does not read keeps its answer in memory
    /// until its connection closes. An answer gets 503 when too few are free, and 400 past all.
    pub max_answer_bytes: usize,
    /// The connections served at once. A connection past them waits in
    /// the listen backlog until one closes.
    pub max_connections: usize,
    /// How long a connection may stay open. hyper has no deadline on a
    /// reply's write, so a client that never reads would hold its answer
    /// in memory without end.
    pub connection_deadline: Duration,
    /// How long a connection past its deadline has to finish the request
    /// in flight before it is cut.
    pub connection_grace: Duration,
}

/// One thing wrong with an ask's query, as the `ReadAsk` that read it
/// says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    /// The line of the query it is on, counted from 1, if known.
    pub line: Option<u64>,
    pub message: String,
}

impl fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(formatter, "line {line}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

/// Reads an ask's query with its parameters, or says everything wrong with
/// it. The binary picks the syntax, so HTTP stays apart from how asks are
/// written.
pub type ReadAsk = fn(&str, &[Literal]) -> Result<Ask, Vec<QueryError>>;

/// Says what is wrong with an ask that read but doesn't fit its view, in
/// the words of the syntax it was written in.
pub type DescribeAskError = fn(&AskError) -> String;

/// The language asks are written in, which the binary picks: how to read
/// one, and how to say what is wrong with one.
#[derive(Debug, Clone, Copy)]
pub struct AskSyntax {
    pub read: ReadAsk,
    pub describe: DescribeAskError,
}

/// How many reads of the views are in flight at most: `GET /views`, and the
/// text of `GET /llms.txt` and `GET /`. They take turns of their own, so
/// that they neither wait for the asks nor keep them waiting.
const METADATA_TURNS: usize = 2;

/// What every request is answered from: the app, the syntax its asks are
/// read in, each view's definition, the hosts it answers to, the most
/// rows an ask may get, and the turns to read the store.
struct Served {
    app: App,
    syntax: AskSyntax,
    definitions: Vec<Definition>,
    hosts: Hosts,
    /// See [`ServeLimits`].
    max_answer_rows: usize,
    /// One per core: a request that reads the store holds one until it is
    /// done, so asks without end can't keep the writer from the store's
    /// lock, which a waiting writer would hold every new reader behind.
    turns: Arc<Semaphore>,
    /// `METADATA_TURNS`: the turns of the reads of the views, `GET /views`
    /// and the text of `GET /llms.txt` and `GET /`. Asks do not use them.
    metadata_turns: Arc<Semaphore>,
    /// One per byte of [`ServeLimits::max_answer_bytes`]: an answer takes
    /// one per byte of its body as the writer builds it, and holds them
    /// until hyper sends the last byte, and an ask one per byte of its
    /// body until it is parsed.
    answer_bytes: Arc<Semaphore>,
    /// The most bytes one answer may hold: the permits that `answer_bytes`
    /// starts with, at most a `u32`. A writer stops at the first row past it.
    max_answer_bytes: usize,
    /// On the health listener: every route but `/livez`, `/readyz` and
    /// `/status` gets 404.
    health_only: bool,
    /// The part of `turns` and `answer_bytes` that subscriptions may hold.
    subscriptions: Shares,
}

impl Served {
    /// What the health listener serves from: the same app, turns and
    /// bytes, no views, and `hosts`.
    fn health(&self, hosts: Hosts) -> Served {
        Served {
            app: self.app.clone(),
            syntax: self.syntax,
            definitions: Vec::new(),
            hosts,
            max_answer_rows: self.max_answer_rows,
            turns: Arc::clone(&self.turns),
            metadata_turns: Arc::clone(&self.metadata_turns),
            answer_bytes: Arc::clone(&self.answer_bytes),
            max_answer_bytes: self.max_answer_bytes,
            health_only: true,
            subscriptions: self.subscriptions.clone(),
        }
    }
}

/// Serves `app` on `listeners`, and each view's `definitions`, until
/// `shutdown` completes, then finishes the
/// requests in flight and returns. Runs on a tokio runtime with I/O and
/// time enabled. With `named_hosts`, each `NAME[:PORT]`, a request whose
/// `Host` is none of them gets 421; with none, the address decides. On
/// the health listener its address always decides.
/// `limits` caps each answer's rows, the bytes of asks and unread
/// answers, the connections served at once and how long each stays open.
// `impl Future`: each caller passes an `async` block, whose type has no name.
pub async fn serve(
    listeners: Listeners,
    app: App,
    syntax: AskSyntax,
    definitions: Vec<Definition>,
    named_hosts: Vec<String>,
    limits: ServeLimits,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let Listeners { main, health } = listeners;
    let hosts = Hosts::of(main.local_addr()?, named_hosts);
    let main = to_tokio(main)?;
    // A core count unknown is taken as one: asks queue, but none fails.
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    let max_answer_bytes = limits.max_answer_bytes.min(Semaphore::MAX_PERMITS);
    let served = Served {
        app,
        syntax,
        definitions,
        hosts,
        max_answer_rows: limits.max_answer_rows,
        turns: Arc::new(Semaphore::new(cores)),
        metadata_turns: Arc::new(Semaphore::new(METADATA_TURNS)),
        answer_bytes: Arc::new(Semaphore::new(max_answer_bytes)),
        max_answer_bytes: routes::one_answer_bytes(max_answer_bytes),
        health_only: false,
        subscriptions: Shares::new(cores, max_answer_bytes),
    };
    let (stop, stopping) = watch::channel(false);
    let health_connections = Arc::new(Semaphore::new(MAX_HEALTH_CONNECTIONS));
    let mut health_accepting = None;
    if let Some(health) = health {
        // Probes name the pod's address, not the names told for asks.
        let health_served = served.health(Hosts::of(health.local_addr()?, Vec::new()));
        health_accepting = Some(accept_until(
            to_tokio(health)?,
            Arc::clone(&health_connections),
            Arc::new(health_served),
            limits,
            stopping.clone(),
            future::pending(),
        ));
    }
    let connections = Arc::new(Semaphore::new(limits.max_connections));
    let accepting = accept_until(
        main,
        Arc::clone(&connections),
        Arc::new(served),
        limits,
        stopping,
        shutdown,
    );
    // A failed accept on either listener ends Straum, with no drain.
    match health_accepting {
        Some(health_accepting) => first_of(accepting, health_accepting).await?,
        None => accepting.await?,
    }
    stop.send_replace(true);
    drain([
        (&connections, limits.max_connections),
        (&health_connections, MAX_HEALTH_CONNECTIONS),
    ])
    .await;
    Ok(())
}

/// Waits until each connection of `held`, a semaphore and its permits,
/// has closed, for at most [`DRAIN_DEADLINE`]. Each connection holds a
/// permit until it closes, so all of them free means none is open.
async fn drain(held: [(&Arc<Semaphore>, usize); 2]) {
    let every_connection_closed = async {
        for (permits, count) in held {
            let count = u32::try_from(count).unwrap_or(u32::MAX);
            permits.acquire_many(count).await.ok();
        }
    };
    tokio::time::timeout(DRAIN_DEADLINE, every_connection_closed)
        .await
        .ok();
}

/// Accepts connections on `listener` until `shutdown` completes, each
/// served from `served` while it holds one of `connections`' permits.
/// An accept that fails for one client's connection is passed by. Any
/// other failure is Straum's own, as no free file descriptor, and ends
/// the loop with an error that names the listener.
// `impl Future`: each caller passes an `async` block, whose type has no name.
async fn accept_until(
    listener: TcpListener,
    connections: Arc<Semaphore>,
    served: Arc<Served>,
    limits: ServeLimits,
    stopping: watch::Receiver<bool>,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let mut shutdown = pin!(shutdown);
    let address = listener
        .local_addr()
        .map_or_else(|error| error.to_string(), |address| address.to_string());
    loop {
        // Past the limit nothing is accepted: the listen backlog holds the
        // next connections until one closes.
        let free = Arc::clone(&connections).acquire_owned();
        let Some(Ok(permit)) = before_shutdown(shutdown.as_mut(), free).await else {
            return Ok(());
        };
        let Some(accepted) = before_shutdown(shutdown.as_mut(), listener.accept()).await else {
            return Ok(());
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) if one_client(&error) => continue,
            Err(error) => {
                let message = format!("accepting a connection on {address}: {error}");
                return Err(io::Error::new(error.kind(), message));
            }
        };
        let connection = Connection {
            stream,
            permit,
            deadline: limits.connection_deadline,
            grace: limits.connection_grace,
            stopping: stopping.clone(),
        };
        spawn_connection(connection, &served);
    }
}

/// Whether an accept failed for one client's connection, not for Straum.
/// A client that gave up before the accept gives ECONNABORTED, and Linux
/// hands over the network errors that waited on the new connection, which
/// accept(2) lists under "Error handling". std gives EPROTO, ENOPROTOOPT,
/// EHOSTDOWN and ENONET of that list no kind, so the test names their
/// numbers. Each other error ends Straum, else a broken listener, such as
/// EBADF or EINVAL, would make the accept loop spin (ADR-0021).
fn one_client(error: &io::Error) -> bool {
    // EPROTO, ENOPROTOOPT, EHOSTDOWN and ENONET on Linux; macOS has no ENONET.
    #[cfg(target_os = "macos")]
    const UNNAMED: [i32; 3] = [100, 42, 64];
    #[cfg(not(target_os = "macos"))]
    const UNNAMED: [i32; 4] = [71, 92, 112, 64];
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Unsupported
    ) || error
        .raw_os_error()
        .is_some_and(|errno| UNNAMED.contains(&errno))
}

/// `listener` as tokio takes it. Needs the runtime entered.
fn to_tokio(listener: net::TcpListener) -> io::Result<TcpListener> {
    listener.set_nonblocking(true)?;
    TcpListener::from_std(listener)
}

/// What Straum exits with on a signal after the stop began: 0, as a
/// clean stop. No save runs at a stop.
const LATE_SIGNAL_EXIT: i32 = 0;

/// Serves `app` on `listeners` on a tokio runtime of its own until SIGTERM,
/// SIGINT or SIGHUP, then finishes the requests in flight, for at most
/// [`DRAIN_DEADLINE`], and returns; a second signal returns at once. A
/// signal after the return ends the process at once with
/// [`LATE_SIGNAL_EXIT`]. The caller stays synchronous, since only
/// this crate runs tokio (ADR-0002). `stopping` runs when the first signal
/// arrives; `named_hosts` and `limits` as for [`serve`].
pub fn serve_until_signal(
    listeners: Listeners,
    app: App,
    syntax: AskSyntax,
    definitions: Vec<Definition>,
    named_hosts: Vec<String>,
    limits: ServeLimits,
    stopping: fn(),
) -> io::Result<()> {
    let runtime = runtime()?;
    // Signals register with the runtime, so they need it entered. Each
    // set hears every signal: the first set stops the server, the
    // second counts two.
    let (mut first, mut again) = {
        let _entered = runtime.enter();
        (stop_signals()?, stop_signals()?)
    };
    let shutdown = async move {
        either_signal(&mut first).await;
        stopping();
    };
    let second = async move {
        either_signal(&mut again).await;
        either_signal(&mut again).await;
    };
    let served = serve(
        listeners,
        app,
        syntax,
        definitions,
        named_hosts,
        limits,
        shutdown,
    );
    let result = runtime.block_on(first_of(served, async {
        second.await;
        Ok(())
    }));
    // The caller stops now, with no save. New streams hear only the
    // signals that come from here on. The runtime stays on a thread of
    // its own, to hear them.
    let last = {
        let _entered = runtime.enter();
        stop_signals()
    };
    match last {
        Ok(mut last) if result.is_ok() => {
            thread::spawn(move || {
                runtime.block_on(either_signal(&mut last));
                std::process::exit(LATE_SIGNAL_EXIT);
            });
        }
        // An answer still running on a blocking thread is not waited for.
        _ => runtime.shutdown_background(),
    }
    result
}

/// The runtime that `serve_until_signal` runs on, its threads named
/// [`THREAD_NAME`].
fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name(THREAD_NAME)
        .build()
}

/// What `first` gives, or what `second` gives if it completes first.
// Generic: `serve` races two accept loops, and the signal loop races
// `serve` against a second signal; each is an `async` block.
async fn first_of<T>(first: impl Future<Output = T>, second: impl Future<Output = T>) -> T {
    let mut first = pin!(first);
    let mut second = pin!(second);
    poll_fn(|context| {
        if let Poll::Ready(result) = first.as_mut().poll(context) {
            return Poll::Ready(result);
        }
        second.as_mut().poll(context)
    })
    .await
}

/// What `wanted` gives, or `None` when `shutdown` completes first.
// Generic: the accept loop waits this way on a permit and on a connection.
async fn before_shutdown<T>(
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
    wanted: impl Future<Output = T>,
) -> Option<T> {
    let mut wanted = pin!(wanted);
    poll_fn(|context| match shutdown.as_mut().poll(context) {
        Poll::Ready(()) => Poll::Ready(None),
        Poll::Pending => wanted.as_mut().poll(context).map(Some),
    })
    .await
}

/// The signals that stop Straum. SIGHUP acts as SIGTERM, so a closed
/// terminal stops Straum as a clean stop does. Needs the runtime entered.
fn stop_signals() -> io::Result<[Signal; 3]> {
    Ok([
        signal(SignalKind::terminate())?,
        signal(SignalKind::interrupt())?,
        signal(SignalKind::hangup())?,
    ])
}

async fn either_signal(signals: &mut [Signal]) {
    poll_fn(|context| {
        // Poll all, so each wakes this task when its signal comes.
        let mut heard = false;
        for signal in signals.iter_mut() {
            heard |= signal.poll_recv(context).is_ready();
        }
        if heard {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// An accepted connection, the permit it holds while it is open, when it
/// stops taking requests and how long it then has, and whether the server
/// stops.
struct Connection {
    stream: TcpStream,
    permit: OwnedSemaphorePermit,
    deadline: Duration,
    grace: Duration,
    stopping: watch::Receiver<bool>,
}

/// When a connection stops taking requests: when the server stops, and at
/// its deadline. A subscription on it ends then too (ADR-0022).
#[derive(Clone)]
struct Ends {
    stopping: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
}

/// Why a connection stopped serving.
enum Ended {
    /// The client closed it, or hyper did.
    Closed,
    /// Its deadline came, or the server stops: it finishes what is in
    /// flight and takes no more.
    Closing,
}

fn spawn_connection(connection: Connection, served: &Arc<Served>) {
    let Connection {
        stream,
        permit,
        deadline,
        grace,
        mut stopping,
    } = connection;
    // Nagle would hold an answer's second write until the client acks
    // the first, which a client that delays acks makes 40 ms.
    stream.set_nodelay(true).ok();
    let served = Arc::clone(served);
    let deadline = tokio::time::Instant::now() + deadline;
    let ends = Ends {
        stopping: stopping.clone(),
        deadline,
    };
    // hyper takes the handler as a closure; each request gets its own
    // handle on what is served, and on when the connection ends.
    let service =
        service_fn(move |request| routes::handle(request, Arc::clone(&served), ends.clone()));
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(MAX_HEAD_BYTES)
        .max_headers(MAX_HEADERS)
        .serve_connection(TokioIo::new(stream), service);
    // A client that hangs up mid-request is its own problem. A client
    // that never reads its reply is cut at the deadline and its grace,
    // which drops the connection and frees its permit.
    tokio::spawn(async move {
        let _permit = permit;
        let mut connection = pin!(connection);
        let mut deadline = pin!(tokio::time::sleep_until(deadline));
        let mut stop = pin!(stopping.wait_for(is_true));
        let ended = poll_fn(|context| {
            if connection.as_mut().poll(context).is_ready() {
                return Poll::Ready(Ended::Closed);
            }
            let late = deadline.as_mut().poll(context).is_ready();
            if late || stop.as_mut().poll(context).is_ready() {
                return Poll::Ready(Ended::Closing);
            }
            Poll::Pending
        })
        .await;
        let Ended::Closing = ended else {
            return;
        };
        connection.as_mut().graceful_shutdown();
        tokio::time::timeout(grace, connection).await.ok();
    });
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "watch::Receiver::wait_for hands the value by reference"
)]
fn is_true(value: &bool) -> bool {
    *value
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The panic hook of the binary tells these threads from the writer's
    /// by their name.
    #[test]
    fn every_thread_of_the_runtime_is_named_for_http() {
        fn name() -> Option<String> {
            thread::current().name().map(str::to_owned)
        }
        let runtime = runtime().unwrap();
        let worker = runtime.block_on(async { tokio::spawn(async { name() }).await });
        let blocking = runtime.block_on(async { tokio::task::spawn_blocking(name).await });
        assert_eq!(worker.unwrap().as_deref(), Some(THREAD_NAME));
        assert_eq!(blocking.unwrap().as_deref(), Some(THREAD_NAME));
    }

    #[test]
    fn a_query_error_names_its_line_when_known() {
        let at_line = QueryError {
            line: Some(2),
            message: "nope".to_owned(),
        };
        assert_eq!(at_line.to_string(), "line 2: nope");
        let anywhere = QueryError {
            line: None,
            message: "nope at column 3".to_owned(),
        };
        assert_eq!(anywhere.to_string(), "nope at column 3");
    }

    /// The errors of one client's connection pass; a failure of Straum,
    /// such as no free file descriptor, does not.
    #[test]
    fn only_the_errors_of_one_client_pass() {
        use io::ErrorKind::*;
        for kind in [
            ConnectionAborted,
            ConnectionReset,
            NetworkDown,
            NetworkUnreachable,
            HostUnreachable,
            PermissionDenied,
            Unsupported,
        ] {
            assert!(one_client(&io::Error::from(kind)), "{kind:?}");
        }
        // EPROTO, ENOPROTOOPT, EHOSTDOWN and ENONET have no kind in std.
        // macOS has no ENONET.
        #[cfg(target_os = "linux")]
        let unnamed = [71, 92, 112, 64];
        #[cfg(target_os = "macos")]
        let unnamed = [100, 42, 64];
        for errno in unnamed {
            let error = io::Error::from_raw_os_error(errno);
            assert!(one_client(&error), "{error}");
        }
        // The resource errors, EBADF and EINVAL end Straum.
        #[cfg(target_os = "linux")]
        let resource = [23, 24, 12, 105, 9, 22];
        #[cfg(target_os = "macos")]
        let resource = [23, 24, 12, 55, 9, 22];
        for errno in resource {
            let error = io::Error::from_raw_os_error(errno);
            assert!(!one_client(&error), "{error}");
        }
        for kind in [OutOfMemory, Other, TimedOut] {
            assert!(!one_client(&io::Error::from(kind)), "{kind:?}");
        }
    }
}
