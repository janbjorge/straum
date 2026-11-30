//! `POST /subscribe` (ADR-0022): an ask that stays open. The route reads
//! the ask and runs it as `POST /ask` does, before the reply. A task then
//! runs the ask again after each commit, and sends the rows that changed.
//! The task keeps the row key and a hash of each row that the client has,
//! not the rows.
//!
//! Each event is one Server-Sent Events (SSE) message. Its `id` is the
//! applied LSN of the rows that the client has, and its data is one line
//! of JSON. This patch is from the tests:
//!
//! ```text
//! id: 17/0
//! event: patch
//! data: {"upsert":[{"bucket":"2024-01-01T03:00:00Z","kind":1,"trips":1,"fare":1.00}],"delete":[]}
//! ```
//!
//! - `rows`: the answer of `POST /ask`, and `key`, the names of the row
//!   key columns. It replaces all rows.
//! - `patch`: `{"upsert":[...],"delete":[...]}`: each new or changed row,
//!   and the row key of each row that is gone.
//! - `as_of`: the `as_of` of `POST /ask`, when no commit came after the last
//!   event.
//! - `error`: the error text of `POST /ask`, as a JSON string. The body
//!   ends after it.
//! - `end`: `{}`, when Straum stops or the connection is at its deadline.
//!   The body ends after it.

use std::future::{Future, poll_fn};
use std::hash::{DefaultHasher, Hasher};
use std::mem::{size_of, size_of_val};
use std::panic;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, SystemTime};

use http_body_util::Either;
use hyper::Response;
use hyper::body::{Bytes, Incoming};
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName, HeaderValue};
use straum_app::{Answered, App, Lsn, Status};
use straum_domain::{AnswerRow, Ask, Datum};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::{
    Parsed, Refusal, Reply, Reservation, Unwritten, Writing, answer_error, busy, every_row,
    one_answer_bytes, range_refusal, read_ask, refusal, take_turn,
};
use crate::answer::{self, RowWriter};
use crate::events::{self, Events, Sender};
use crate::json::quoted;
use crate::{Ends, Served, is_true};

/// How long the task waits before it reads the applied LSN again. A bench
/// sets the final value.
const GAP: Duration = Duration::from_millis(250);

/// How often the task sends an `as_of` event.
const AS_OF_EVERY: Duration = Duration::from_secs(15);

/// Subscriptions hold at most one in this many ask turns, and at least
/// one turn. A bench sets the final value.
const TURNS_PART: usize = 2;

/// Subscriptions hold at most one in this many bytes of the answer byte
/// budget. A bench sets the final value.
const BYTES_PART: usize = 2;

/// Tells a proxy such as nginx to send each event when it comes.
const X_ACCEL_BUFFERING: HeaderName = HeaderName::from_static("x-accel-buffering");

/// What all subscriptions together may hold.
#[derive(Clone)]
pub(crate) struct Shares {
    /// A part of the ask turns: a run holds one of these and an ask turn.
    turns: Arc<Semaphore>,
    /// A part of the answer byte budget: each byte held here is held in
    /// the budget too.
    bytes: Arc<Semaphore>,
    /// The most bytes one event may hold: all of `bytes`, at most a `u32`.
    max_bytes: usize,
}

impl Shares {
    /// The shares of `cores` ask turns and of `answer_bytes`.
    pub(crate) fn new(cores: usize, answer_bytes: usize) -> Shares {
        let bytes = answer_bytes / BYTES_PART;
        Shares {
            turns: Arc::new(Semaphore::new((cores / TURNS_PART).max(1))),
            bytes: Arc::new(Semaphore::new(bytes)),
            max_bytes: one_answer_bytes(bytes),
        }
    }
}

/// A turn of the subscriptions' share, and a turn to read the store.
struct Turns {
    _share: OwnedSemaphorePermit,
    _ask: OwnedSemaphorePermit,
}

/// Both turns of a run, if both are free. A run that does not get them
/// waits for the next gap.
fn take_turns(shares: &Shares, ask_turns: &Arc<Semaphore>) -> Option<Turns> {
    let share = take_turn(&shares.turns)?;
    let ask = take_turn(ask_turns)?;
    Some(Turns {
        _share: share,
        _ask: ask,
    })
}

/// Bytes that a subscription holds, of the subscriptions' share and of the
/// whole answer byte budget at once.
struct Budget {
    share: Reservation,
    all: Reservation,
}

impl Budget {
    fn new(share: &Arc<Semaphore>, all: &Arc<Semaphore>) -> Budget {
        Budget {
            share: Reservation::new(share),
            all: Reservation::new(all),
        }
    }

    /// A budget of no bytes, of the same semaphores.
    fn empty(&self) -> Budget {
        Budget::new(&self.share.answer_bytes, &self.all.answer_bytes)
    }

    /// Holds `total` bytes in all; `false` when they are not free.
    fn hold(&mut self, total: usize) -> bool {
        self.share.hold(total) && self.all.hold(total)
    }

    fn trim_to(&mut self, total: usize) {
        self.share.trim_to(total);
        self.all.trim_to(total);
    }
}

/// The text of an event and its bytes of the budget, which go back when
/// hyper drops the last of the text, as for an answer.
struct Written {
    text: Vec<u8>,
    _bytes: Budget,
}

impl AsRef<[u8]> for Written {
    fn as_ref(&self) -> &[u8] {
        &self.text
    }
}

/// What a subscription keeps of one row that the client has.
struct Held {
    key: Vec<Datum>,
    /// The hash of the row's JSON, as an event writes it.
    hash: u64,
}

/// The bytes in memory of the `Held` of a row with `key`. Text counts
/// whole, though it can share its bytes with the store.
fn held_bytes(key: &[Datum]) -> usize {
    let mut bytes = size_of::<Held>() + size_of_val(key);
    for datum in key {
        if let Datum::Text(text) = datum {
            bytes += text.len();
        }
    }
    bytes
}

/// A 64-bit `SipHash` of a row's JSON. `DefaultHasher::new` has fixed keys,
/// so one text gives one hash in one process. A new Rust release can
/// change its algorithm, but the hashes never leave the process. The
/// `SipHasher` of `std` names its algorithm, but it is deprecated.
fn hash_of(json: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(json.as_bytes());
    hasher.finish()
}

/// The start of an event, up to its data: its id and its name.
fn head(name: &str, id: Lsn) -> String {
    format!("id: {id}\nevent: {name}\ndata: ")
}

/// An event whose data is one line of JSON.
fn event(name: &str, id: Lsn, data: &str) -> Bytes {
    let mut text = head(name, id);
    text.push_str(data);
    text.push_str("\n\n");
    Bytes::from(text)
}

/// Refuses an event of `written` bytes past `max_bytes`, or past the bytes
/// that `event` can hold.
fn fits(written: usize, max_bytes: usize, event: &mut Budget) -> Result<(), Unwritten> {
    answer::within(written, max_bytes).map_err(Unwritten::TooBig)?;
    if !event.hold(written) {
        return Err(Unwritten::NoBytes { needs: written });
    }
    Ok(())
}

/// The event of one run of the ask, and the rows that the client has once
/// the event is sent.
struct Run {
    event: Bytes,
    id: Lsn,
    rows: Vec<Held>,
    bytes: usize,
}

/// The client hung up, so the body is gone.
#[derive(Debug)]
struct Gone;

/// A subscription between two runs: its ask, and the rows that the client
/// has.
struct Subscription {
    ask: Ask,
    /// The applied LSN of the rows that the client has: the id of the last
    /// `rows` or `patch` event.
    id: Lsn,
    /// Sorted by row key, as the rows of an answer are.
    rows: Vec<Held>,
    /// The bytes that `rows` holds in memory.
    bytes: usize,
    /// The bytes of the budget that `rows` holds, and while a run is in
    /// flight, the rows of the run too.
    held: Budget,
    /// The most bytes one event may hold.
    max_bytes: usize,
}

/// A subscription and the run of its first answer, whose event is `rows`.
/// The client has no rows until that event is sent.
struct Started {
    subscription: Subscription,
    run: Run,
}

impl Subscription {
    fn start(
        ask: Ask,
        answered: &Answered,
        held: Budget,
        max_bytes: usize,
    ) -> Result<Started, Unwritten> {
        let mut subscription = Subscription {
            ask,
            id: answered.applied,
            rows: Vec::new(),
            bytes: 0,
            held,
            max_bytes,
        };
        let run = subscription.rows_event(answered)?;
        Ok(Started { subscription, run })
    }

    /// Runs the ask, and writes what changed as a `patch` event.
    fn run(&mut self, app: &App, max_rows: usize) -> Result<Run, Unwritten> {
        let answered = every_row(app, &self.ask, max_rows)?;
        self.patch(&answered)
    }

    /// The `rows` event: the answer as `POST /ask` writes it, and the
    /// names of the row key columns.
    fn rows_event(&mut self, answered: &Answered) -> Result<Run, Unwritten> {
        let mut event = self.held.empty();
        let mut out = head("rows", answered.applied);
        let mut rows = Vec::with_capacity(answered.answer.rows.len());
        let mut bytes = 0;
        let mut keep = |row: &AnswerRow, json: &str| {
            bytes += held_bytes(&row.keys);
            rows.push(Held {
                key: row.keys.clone(),
                hash: hash_of(json),
            });
        };
        let mut hold = |total: usize| event.hold(total);
        answer::write_open(&mut out, answered, self.max_bytes, &mut hold, &mut keep)?;
        out.push_str(",\"key\":[");
        let key_columns = &answered.answer.columns[..self.ask.keys.len()];
        for (index, column) in key_columns.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&quoted(&column.name));
        }
        out.push_str("]}\n\n");
        fits(out.len(), self.max_bytes, &mut event)?;
        self.ran(answered.applied, out, event, rows, bytes)
    }

    /// The `patch` event from the rows that the client has to the rows of
    /// `answered`: one pass over both, as both are sorted by row key.
    fn patch(&mut self, answered: &Answered) -> Result<Run, Unwritten> {
        let mut event = self.held.empty();
        let mut writer = RowWriter::new(&answered.answer.columns);
        let mut out = head("patch", answered.applied);
        out.push_str("{\"upsert\":[");
        let mut rows = Vec::with_capacity(answered.answer.rows.len());
        let mut bytes = 0;
        let mut gone = Vec::new();
        let mut json = String::new();
        let mut upserts = 0;
        // The first row that the client has and that this pass has not met.
        let mut next = 0;
        for row in &answered.answer.rows {
            while next < self.rows.len() && self.rows[next].key < row.keys {
                gone.push(&self.rows[next].key);
                next += 1;
            }
            json.clear();
            writer.push_row(&mut json, row);
            let hash = hash_of(&json);
            let same_key = next < self.rows.len() && self.rows[next].key == row.keys;
            let changed = !same_key || self.rows[next].hash != hash;
            if same_key {
                next += 1;
            }
            if changed {
                if upserts > 0 {
                    out.push(',');
                }
                out.push_str(&json);
                upserts += 1;
                fits(out.len(), self.max_bytes, &mut event)?;
            }
            bytes += held_bytes(&row.keys);
            rows.push(Held {
                key: row.keys.clone(),
                hash,
            });
        }
        for after in &self.rows[next..] {
            gone.push(&after.key);
        }
        out.push_str("],\"delete\":[");
        for (index, key) in gone.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            writer.push_key(&mut out, key);
        }
        out.push_str("]}\n\n");
        fits(out.len(), self.max_bytes, &mut event)?;
        self.ran(answered.applied, out, event, rows, bytes)
    }

    /// The run whose event is `out`. Its rows hold their bytes beside the
    /// rows that the client has, until the event is sent or skipped.
    fn ran(
        &mut self,
        id: Lsn,
        out: String,
        event: Budget,
        rows: Vec<Held>,
        bytes: usize,
    ) -> Result<Run, Unwritten> {
        let needs = self.bytes + bytes;
        if !self.held.hold(needs) {
            self.held.trim_to(self.bytes);
            return Err(Unwritten::NoBytes { needs });
        }
        let written = Written {
            text: out.into_bytes(),
            _bytes: event,
        };
        Ok(Run {
            event: Bytes::from_owner(written),
            id,
            rows,
            bytes,
        })
    }

    /// Sends the event of `run` if the channel has room. The rows that the
    /// client has change only when the event is sent, so the changes of
    /// an event that is not sent come in the next patch.
    fn deliver(&mut self, run: Run, sender: &Sender) -> Result<(), Gone> {
        let Run {
            event,
            id,
            rows,
            bytes,
        } = run;
        match sender.try_send(event) {
            Ok(()) => {
                self.id = id;
                self.rows = rows;
                self.bytes = bytes;
            }
            Err(TrySendError::Full(())) => {}
            Err(TrySendError::Closed(())) => return Err(Gone),
        }
        self.held.trim_to(self.bytes);
        Ok(())
    }

    /// The `as_of` event, if the rows that the client has show the store at
    /// `applied`: no commit came after the last event.
    fn as_of(&self, applied: Lsn, as_of: SystemTime) -> Option<Bytes> {
        if applied != self.id {
            return None;
        }
        let data = quoted(&answer::as_of_text(as_of));
        Some(event("as_of", self.id, &data))
    }
}

/// `POST /subscribe`: the first ask before the reply, which refuses as
/// `POST /ask` refuses; then the events, which a task sends.
pub(super) async fn post(
    body: Incoming,
    sent_as: Option<&HeaderValue>,
    served: &Arc<Served>,
    writing: Writing,
    ends: Ends,
) -> Reply {
    let Writing { format, max_rows } = writing;
    let Parsed { asked, turn, .. } = match read_ask(body, sent_as, served, format).await {
        Ok(parsed) => parsed,
        Err(refused) => return refused,
    };
    // As in `POST /ask`, a range that jiff cannot write gets 400 before a
    // full share gets 503. The spec check is part of the ask, which needs
    // a turn of the share, so it cannot come first (ADR-0022).
    if let Some(refused) = range_refusal(&asked, format) {
        return refused;
    }
    let Some(share) = take_turn(&served.subscriptions.turns) else {
        return busy(format);
    };
    let turns = Turns {
        _share: share,
        _ask: turn,
    };
    let shares = &served.subscriptions;
    let held = Budget::new(&shares.bytes, &served.answer_bytes);
    let max_bytes = shares.max_bytes;
    let app = served.app.clone();
    let started = tokio::task::spawn_blocking(move || {
        let _turns = turns;
        let answered = every_row(&app, &asked, max_rows)?;
        Subscription::start(asked, &answered, held, max_bytes)
    })
    .await;
    let Started {
        mut subscription,
        run,
    } = match started {
        Ok(Ok(started)) => started,
        Ok(Err(error)) => return answer_error(&error, served.syntax.describe, format),
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    };
    let (sender, events) = events::channel();
    // A new channel has room for the first event, and its body is here.
    subscription
        .deliver(run, &sender)
        .expect("the body is here");
    tokio::spawn(follow(
        Arc::clone(served),
        subscription,
        sender,
        ends,
        max_rows,
    ));
    streaming(events)
}

/// The 200 reply, whose body is the events.
fn streaming(events: Events) -> Reply {
    let mut reply = Response::new(Either::Right(events));
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    // An event is right as of its id and no later, as an answer is.
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // A proxy that buffers the reply holds back each event.
    headers.insert(X_ACCEL_BUFFERING, HeaderValue::from_static("no"));
    reply
}

/// Runs the ask after each commit and sends what changed (steps 1 to 5 of
/// ADR-0022), until the client hangs up, an error, the stop or the
/// deadline.
async fn follow(
    served: Arc<Served>,
    mut subscription: Subscription,
    sender: Sender,
    mut ends: Ends,
    max_rows: usize,
) {
    let mut as_of_at = Instant::now() + AS_OF_EVERY;
    loop {
        match wait(&mut ends, &sender).await {
            Woke::Gap => {}
            Woke::Gone => return,
            Woke::End => {
                sender
                    .finish(event("end", subscription.id, "{}"))
                    .await
                    .ok();
                return;
            }
        }
        // A client that has not read the last event receives no new one
        // yet: it receives fewer events, each with all the changes.
        if !sender.has_room() {
            continue;
        }
        if Instant::now() >= as_of_at {
            as_of_at = Instant::now() + AS_OF_EVERY;
            if send_as_of(&served.app.status(), &subscription, &sender).is_err() {
                return;
            }
        }
        if served.app.applied() == Some(subscription.id) {
            continue;
        }
        let Some(turns) = take_turns(&served.subscriptions, &served.turns) else {
            continue;
        };
        let app = served.app.clone();
        let ran = tokio::task::spawn_blocking(move || {
            let _turns = turns;
            let run = subscription.run(&app, max_rows);
            (subscription, run)
        })
        .await;
        let run;
        (subscription, run) = match ran {
            Ok(ran) => ran,
            Err(error) => panic::resume_unwind(error.into_panic()),
        };
        // A run that has too few bytes ends the subscription too. A run
        // holds the state of the old rows and of the new rows, so each
        // later run could find the bytes full again, with no event sent.
        let error = match run {
            Ok(run) => {
                if subscription.deliver(run, &sender).is_err() {
                    return;
                }
                continue;
            }
            Err(error) => error,
        };
        let Refusal { lines, .. } = refusal(&error, served.syntax.describe);
        let data = quoted(&lines.join("\n"));
        sender
            .finish(event("error", subscription.id, &data))
            .await
            .ok();
        return;
    }
}

/// Sends the `as_of` event, if no commit came after the last event.
fn send_as_of(status: &Status, subscription: &Subscription, sender: &Sender) -> Result<(), Gone> {
    let (Some(applied), Some(as_of)) = (status.applied, status.as_of) else {
        return Ok(());
    };
    let Some(event) = subscription.as_of(applied, as_of) else {
        return Ok(());
    };
    match sender.try_send(event) {
        Err(TrySendError::Closed(())) => Err(Gone),
        Ok(()) | Err(TrySendError::Full(())) => Ok(()),
    }
}

/// Why the task woke.
enum Woke {
    /// The gap is over.
    Gap,
    /// Straum stops, or the connection is at its deadline.
    End,
    /// The client hung up, so hyper dropped the body.
    Gone,
}

/// Waits for the gap, the stop, the deadline, or the hang-up of the client.
async fn wait(ends: &mut Ends, sender: &Sender) -> Woke {
    let mut gap = pin!(tokio::time::sleep(GAP));
    let mut deadline = pin!(tokio::time::sleep_until(ends.deadline));
    let mut stop = pin!(ends.stopping.wait_for(is_true));
    let mut gone = pin!(sender.closed());
    poll_fn(|context| {
        if gone.as_mut().poll(context).is_ready() {
            return Poll::Ready(Woke::Gone);
        }
        let late = deadline.as_mut().poll(context).is_ready();
        if late || stop.as_mut().poll(context).is_ready() {
            return Poll::Ready(Woke::End);
        }
        if gap.as_mut().poll(context).is_ready() {
            return Poll::Ready(Woke::Gap);
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests;
