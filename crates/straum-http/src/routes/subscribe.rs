//! `POST /subscribe` (ADR-0022): an ask that stays open. The route reads
//! the ask and runs it as `POST /ask` does, before the reply. Then the
//! subscription joins the feed of its ask: one task for all subscriptions
//! with an equal ask. The task runs the ask again after each commit, and
//! sends the rows that changed to each client. It skips the run when no
//! commit since the oldest rows of a client touched what the ask reads,
//! and reads only the spans of the touched buckets when it can (ADR-0024).
//! It keeps the row key and a hash of each row that a client has, not the
//! rows.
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
use std::hash::{BuildHasher, RandomState};
use std::mem::{self, size_of, size_of_val};
use std::ops::Range;
use std::panic;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::Poll;
use std::time::Duration;

use http_body_util::Either;
use hyper::Response;
use hyper::body::{Bytes, Incoming};
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName, HeaderValue};
use straum_app::{Answered, Lsn, Since, Status};
use straum_domain::{AnswerRow, Ask, Cut, Datum};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

use super::{
    Parsed, Refusal, Reply, Reservation, Unwritten, Writing, answer_error, answer_window, busy,
    every_row, one_answer_bytes, range_refusal, read_ask, refusal, take_turn, within_answer_rows,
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

/// What all subscriptions together may hold, and their feeds.
#[derive(Clone)]
pub(crate) struct Shares {
    /// A part of the ask turns: a run holds one of these and an ask turn.
    turns: Arc<Semaphore>,
    /// A part of the answer byte budget: each byte held here is held in
    /// the budget too.
    bytes: Arc<Semaphore>,
    /// The most bytes one event may hold: all of `bytes`, at most a `u32`.
    max_bytes: usize,
    /// The feed of each ask that a subscription is open on.
    feeds: Feeds,
}

/// The feeds of the subscriptions, one for each ask.
type Feeds = Arc<Mutex<Vec<Arc<Feed>>>>;

impl Shares {
    /// The shares of `cores` ask turns and of `answer_bytes`.
    pub(crate) fn new(cores: usize, answer_bytes: usize) -> Shares {
        let bytes = answer_bytes / BYTES_PART;
        Shares {
            turns: Arc::new(Semaphore::new((cores / TURNS_PART).max(1))),
            bytes: Arc::new(Semaphore::new(bytes)),
            max_bytes: one_answer_bytes(bytes),
            feeds: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Whether a feed runs `ask`. A subscriber that joins it adds no run.
    fn runs(&self, ask: &Ask) -> bool {
        for feed in lock(&self.feeds).iter() {
            if feed.ask == *ask {
                return true;
            }
        }
        false
    }

    /// Adds the client of `sender`, whose first ask gave `state`, to the
    /// feed of `ask`. With no such feed, it starts one, which the caller
    /// runs.
    fn join(&self, ask: Ask, state: State, sender: Sender, deadline: Instant) -> Joined {
        let mut feeds = lock(&self.feeds);
        for feed in feeds.iter() {
            if feed.ask != ask {
                continue;
            }
            let mut joins = lock(&feed.joins);
            // Equal asks at one applied LSN give equal rows, so the
            // client shares the state of the feed and holds no bytes.
            let has = if joins.latest.id == state.id {
                Arc::clone(&joins.latest)
            } else {
                Arc::new(state)
            };
            joins.joined.push(Subscriber {
                sender,
                has,
                deadline,
            });
            return Joined::Feed;
        }
        let has = Arc::new(state);
        let joins = Joins {
            latest: Arc::clone(&has),
            joined: Vec::new(),
        };
        let feed = Arc::new(Feed {
            ask,
            joins: Mutex::new(joins),
        });
        feeds.push(Arc::clone(&feed));
        let listed = Listed {
            feeds: Arc::clone(&self.feeds),
            feed,
        };
        let first = Subscriber {
            sender,
            has,
            deadline,
        };
        Joined::New(listed, first)
    }
}

/// The lock of `mutex`. No code panics while it holds one of these
/// locks, so a poisoned lock still holds a whole value.
// Generic: the list of feeds and the joins of each feed have a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A turn of the subscriptions' share, if the run needs one, and a turn
/// to read the store.
struct Turns {
    _share: Option<OwnedSemaphorePermit>,
    _ask: OwnedSemaphorePermit,
}

/// Both turns of a run, if both are free. A run that does not get them
/// waits for the next gap.
fn take_turns(shares: &Shares, ask_turns: &Arc<Semaphore>) -> Option<Turns> {
    let share = take_turn(&shares.turns)?;
    let ask = take_turn(ask_turns)?;
    Some(Turns {
        _share: Some(share),
        _ask: ask,
    })
}

/// Bytes that a subscription state or an event holds, of the
/// subscriptions' share and of the whole answer byte budget at once.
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

/// What a subscription keeps of one row that a client has.
#[derive(Clone)]
struct Held {
    /// Shared, so that the states of a feed copy no key.
    key: Arc<[Datum]>,
    /// The hash of the row's JSON, as an event writes it.
    hash: [u64; 2],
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

/// The keys of the two lanes of `hash_of`. The process makes them once,
/// so all states of the process are comparable.
static LANES: OnceLock<[RandomState; 2]> = OnceLock::new();

/// A 128-bit hash of a row's JSON: two lanes of 64 bits, each with its own
/// random keys. Nobody can find a collision without the keys. `RandomState`
/// is `SipHash` today, and a new Rust release can change it. The hashes
/// never leave the process, so that change does no harm.
fn hash_of(json: &str) -> [u64; 2] {
    let [first, second] = LANES.get_or_init(|| [RandomState::new(), RandomState::new()]);
    [first.hash_one(json), second.hash_one(json)]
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

/// The event whose text is `out`. Each client receives a clone of the
/// same bytes, which hold their bytes of the budget until the last clone
/// is sent.
fn written(out: String, bytes: Budget) -> Bytes {
    let written = Written {
        text: out.into_bytes(),
        _bytes: bytes,
    };
    Bytes::from_owner(written)
}

/// The rows that a client has after a `rows` or `patch` event. The
/// clients of a feed at one id share one state.
struct State {
    /// The applied LSN of the rows: the id of the event.
    id: Lsn,
    /// Sorted by row key, as the rows of an answer are. A state at a later
    /// LSN whose rows no commit changed shares them.
    rows: Arc<Vec<Held>>,
    /// The bytes that `rows` holds in memory. Each state that shares the
    /// rows holds them, as the old and the new state of a run do.
    bytes: usize,
    /// These bytes of the budget, once `hold` takes them.
    held: Budget,
}

impl State {
    /// Takes the bytes of the rows from the budget.
    fn hold(&mut self) -> Result<(), Unwritten> {
        if !self.held.hold(self.bytes) {
            return Err(Unwritten::NoBytes { needs: self.bytes });
        }
        Ok(())
    }

    /// The state of the rows of `answered`, which holds no bytes of
    /// `budget` yet.
    fn of(answered: &Answered, budget: Budget) -> State {
        let mut writer = RowWriter::new(&answered.answer.columns);
        let mut json = String::new();
        let mut rows = Vec::with_capacity(answered.answer.rows.len());
        let mut bytes = 0;
        for row in &answered.answer.rows {
            json.clear();
            writer.push_row(&mut json, row);
            bytes += held_bytes(&row.keys);
            rows.push(Held {
                key: Arc::from(row.keys.as_slice()),
                hash: hash_of(&json),
            });
        }
        State {
            id: answered.applied,
            rows: Arc::new(rows),
            bytes,
            held: budget,
        }
    }
}

/// A first answer: its ask, its `rows` event, and the state of the
/// client once the event is sent.
struct First {
    ask: Ask,
    state: State,
    event: Bytes,
}

/// The `rows` event of `ask`: the answer as `POST /ask` writes it, and
/// the names of the row key columns. The state holds its bytes of
/// `budget`.
fn first(
    ask: Ask,
    answered: &Answered,
    budget: Budget,
    max_bytes: usize,
) -> Result<First, Unwritten> {
    let mut event = budget.empty();
    let mut out = head("rows", answered.applied);
    let mut rows = Vec::with_capacity(answered.answer.rows.len());
    let mut bytes = 0;
    let mut keep = |row: &AnswerRow, json: &str| {
        bytes += held_bytes(&row.keys);
        rows.push(Held {
            key: Arc::from(row.keys.as_slice()),
            hash: hash_of(json),
        });
    };
    let mut hold = |total: usize| event.hold(total);
    answer::write_open(&mut out, answered, max_bytes, &mut hold, &mut keep)?;
    out.push_str(",\"key\":[");
    let key_columns = &answered.answer.columns[..ask.keys.len()];
    for (index, column) in key_columns.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&quoted(&column.name));
    }
    out.push_str("]}\n\n");
    fits(out.len(), max_bytes, &mut event)?;
    let mut state = State {
        id: answered.applied,
        rows: Arc::new(rows),
        bytes,
        held: budget,
    };
    state.hold()?;
    Ok(First {
        ask,
        state,
        event: written(out, event),
    })
}

/// The `patch` event from `has`, the rows that a client has, to `new`,
/// the state of `answered`: one pass over both, as both are sorted by
/// row key.
fn patch(
    has: &[Held],
    new: &State,
    answered: &Answered,
    max_bytes: usize,
    mut event: Budget,
) -> Result<Bytes, Unwritten> {
    let mut writer = RowWriter::new(&answered.answer.columns);
    let mut out = head("patch", new.id);
    out.push_str("{\"upsert\":[");
    let mut gone = Vec::new();
    let mut upserts = 0;
    // The first row that the client has and that this pass has not met.
    let mut next = 0;
    for (row, held) in answered.answer.rows.iter().zip(new.rows.iter()) {
        while next < has.len() && has[next].key < held.key {
            gone.push(&has[next].key);
            next += 1;
        }
        let same_key = next < has.len() && has[next].key == held.key;
        let changed = !same_key || has[next].hash != held.hash;
        if same_key {
            next += 1;
        }
        if changed {
            if upserts > 0 {
                out.push(',');
            }
            writer.push_row(&mut out, row);
            upserts += 1;
            fits(out.len(), max_bytes, &mut event)?;
        }
    }
    for after in &has[next..] {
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
    fits(out.len(), max_bytes, &mut event)?;
    Ok(written(out, event))
}

/// One task for all subscriptions with an equal ask: the parsed `Ask`,
/// which the query and its parameters give. The events do not depend on
/// `Accept`, which only picks the form of a refusal before the 200.
pub(crate) struct Feed {
    ask: Ask,
    joins: Mutex<Joins>,
}

/// What the route and the task of a feed both change.
struct Joins {
    /// The state of the last run, or of the first ask. A client whose
    /// first ask has its id shares it.
    latest: Arc<State>,
    /// The clients that joined since the task last took them.
    joined: Vec<Subscriber>,
}

/// Where a new client went.
enum Joined {
    /// Into the feed of an equal ask. Its task takes the client at the
    /// next gap.
    Feed,
    /// Into a new feed, which the caller runs with this first client.
    New(Listed, Subscriber),
}

/// A feed in the list of feeds. It leaves the list when its task ends,
/// also by a panic. Then each client that joined after the last take
/// loses its body, which fails.
struct Listed {
    feeds: Feeds,
    feed: Arc<Feed>,
}

impl Listed {
    /// The clients that joined since the last take.
    fn take_joined(&self) -> Vec<Subscriber> {
        mem::take(&mut lock(&self.feed.joins).joined)
    }

    /// Takes the feed out of the list if no client joined. Both occur
    /// under the lock of the list, so no client joins a feed that ended.
    fn leave_unless_joined(&self) -> bool {
        let mut feeds = lock(&self.feeds);
        if !lock(&self.feed.joins).joined.is_empty() {
            return false;
        }
        remove(&mut feeds, &self.feed);
        true
    }

    /// Takes the feed out of the list, and gives the clients that joined
    /// since the last take.
    fn close(&self) -> Vec<Subscriber> {
        let mut feeds = lock(&self.feeds);
        remove(&mut feeds, &self.feed);
        self.take_joined()
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        remove(&mut lock(&self.feeds), &self.feed);
    }
}

fn remove(feeds: &mut Vec<Arc<Feed>>, feed: &Arc<Feed>) {
    feeds.retain(|listed| !Arc::ptr_eq(listed, feed));
}

/// A client of a feed.
struct Subscriber {
    sender: Sender,
    /// The rows that the client has: the state of its last `rows` or
    /// `patch` event.
    has: Arc<State>,
    /// The deadline of the connection.
    deadline: Instant,
}

impl Subscriber {
    /// Sends the last event, `end` or `error`, from a task of its own,
    /// which waits for room in the channel. So a client that does not
    /// read holds up no other client.
    fn finish(self, name: &str, data: &str) {
        let last = event(name, self.has.id, data);
        let sender = self.sender;
        tokio::spawn(async move {
            sender.finish(last).await.ok();
        });
    }
}

/// The patch from one state that clients have, written once for all of
/// them. A patch past the most bytes of one event is the data of an
/// `error` event instead.
struct Sent {
    from: Arc<State>,
    event: Result<Bytes, String>,
}

/// Keeps a patch that is too big as the data of its `error` event. The
/// patches of the other clients can fit, so only its clients leave.
fn alone(event: Result<Bytes, Unwritten>) -> Result<Result<Bytes, String>, Unwritten> {
    match event {
        Err(error @ Unwritten::TooBig(_)) => Ok(Err(quoted(&error.to_string()))),
        event => event.map(Ok),
    }
}

/// Sends the `patch` to `answered` to each client that has room and lacks
/// these rows. Clients with one state receive clones of the same bytes. A
/// client that has not read the last event keeps its rows, and its next
/// patch starts from them. A client whose patch is too big receives
/// `error` and leaves. Gives the new state.
fn send_patches(
    answered: &Answered,
    subscribers: &mut Vec<Subscriber>,
    budget: &Budget,
    max_bytes: usize,
) -> Result<Arc<State>, Unwritten> {
    let new = State::of(answered, budget.empty());
    let mut sent = Vec::new();
    for subscriber in subscribers.iter() {
        if lacks(subscriber, &new, &sent) {
            let event = alone(patch(
                &subscriber.has.rows,
                &new,
                answered,
                max_bytes,
                budget.empty(),
            ))?;
            sent.push(Sent {
                from: Arc::clone(&subscriber.has),
                event,
            });
        }
    }
    send(new, &sent, subscribers)
}

/// Sends the `patch` to `part`, the rows of an answer whose time is in
/// `spans`, as [`send_patches`] does. Commits after the oldest state
/// touched no other row. So each patch upserts each row of the part, one
/// text for all, and deletes each row in the spans that the part lacks.
/// The new state is the rows of the oldest state outside the spans, and
/// the rows of the part.
fn send_part(
    part: &Answered,
    spans: &[Range<i64>],
    subscribers: &mut Vec<Subscriber>,
    budget: &Budget,
    max_bytes: usize,
    max_rows: usize,
) -> Result<Arc<State>, Unwritten> {
    let columns = &part.answer.columns;
    let time = columns.iter().position(|column| column.is_time);
    let time = time.expect("a part is of an ask by the time (Store::spans)");
    let mut writer = RowWriter::new(columns);
    let mut upserts = String::new();
    let mut upserts_bytes = budget.empty();
    let mut rows = Vec::with_capacity(part.answer.rows.len());
    for row in &part.answer.rows {
        if !rows.is_empty() {
            upserts.push(',');
        }
        let start = upserts.len();
        writer.push_row(&mut upserts, row);
        fits(upserts.len(), max_bytes, &mut upserts_bytes)?;
        rows.push(Held {
            key: Arc::from(row.keys.as_slice()),
            hash: hash_of(&upserts[start..]),
        });
    }
    let new = spliced(oldest(subscribers), rows, time, spans, part.applied, budget);
    within_answer_rows(Cut::whole(new.rows.len()), max_rows)?;
    let mut sent = Vec::new();
    for subscriber in subscribers.iter() {
        if lacks(subscriber, &new, &sent) {
            let mut out = head("patch", new.id);
            out.push_str("{\"upsert\":[");
            out.push_str(&upserts);
            out.push_str("],\"delete\":[");
            let part_rows = &part.answer.rows;
            push_gone(
                &mut out,
                &mut writer,
                &subscriber.has.rows,
                part_rows,
                time,
                spans,
            );
            out.push_str("]}\n\n");
            let mut bytes = budget.empty();
            let fit = fits(out.len(), max_bytes, &mut bytes);
            sent.push(Sent {
                from: Arc::clone(&subscriber.has),
                event: alone(fit.map(|()| written(out, bytes)))?,
            });
        }
    }
    send(new, &sent, subscribers)
}

/// The state of `base` after a part at `id`: its rows outside `spans`,
/// and `part`, the rows of the part, in the order of the row key.
fn spliced(
    base: &State,
    part: Vec<Held>,
    time: usize,
    spans: &[Range<i64>],
    id: Lsn,
    budget: &Budget,
) -> State {
    let mut rows = Vec::with_capacity(base.rows.len() + part.len());
    let mut bytes = base.bytes;
    let mut part = part.into_iter().peekable();
    for row in base.rows.iter() {
        if in_spans(&row.key, time, spans) {
            bytes -= held_bytes(&row.key);
            continue;
        }
        while let Some(next) = part.next_if(|next| next.key < row.key) {
            bytes += held_bytes(&next.key);
            rows.push(next);
        }
        rows.push(row.clone());
    }
    for next in part {
        bytes += held_bytes(&next.key);
        rows.push(next);
    }
    State {
        id,
        rows: Arc::new(rows),
        bytes,
        held: budget.empty(),
    }
}

/// Writes the key of each row of `has` in `spans` that `part` lacks,
/// with a comma between. Both are sorted by row key.
fn push_gone(
    out: &mut String,
    writer: &mut RowWriter,
    has: &[Held],
    part: &[AnswerRow],
    time: usize,
    spans: &[Range<i64>],
) {
    let mut gone = 0;
    // The first row of the part that this pass has not met.
    let mut next = 0;
    for held in has {
        if !in_spans(&held.key, time, spans) {
            continue;
        }
        while next < part.len() && *part[next].keys < *held.key {
            next += 1;
        }
        if next < part.len() && *part[next].keys == *held.key {
            continue;
        }
        if gone > 0 {
            out.push(',');
        }
        writer.push_key(out, &held.key);
        gone += 1;
    }
}

/// Whether the time of a row with `key`, at `time` in it, is in one of
/// `spans`.
fn in_spans(key: &[Datum], time: usize, spans: &[Range<i64>]) -> bool {
    for span in spans {
        if let Datum::Int(seconds) = key[time]
            && span.contains(&seconds)
        {
            return true;
        }
    }
    false
}

/// Whether `subscriber` has room, lacks the rows of `new`, and has no
/// patch in `sent` yet.
fn lacks(subscriber: &Subscriber, new: &State, sent: &[Sent]) -> bool {
    subscriber.has.id != new.id
        && subscriber.sender.has_room()
        && sent_from(sent, &subscriber.has).is_none()
}

/// Sends each client the patch in `sent` from its state, and gives the
/// new state. Clients at the id of `new` share it. A client whose patch
/// is too big receives `error` and leaves.
fn send(
    mut new: State,
    sent: &[Sent],
    subscribers: &mut Vec<Subscriber>,
) -> Result<Arc<State>, Unwritten> {
    // A client whose patch is too big leaves before the new rows take
    // their bytes. So it receives the too-big error, and not `busy`.
    for subscriber in mem::take(subscribers) {
        match sent_from(sent, &subscriber.has) {
            Some(Err(data)) => subscriber.finish("error", data),
            _ => subscribers.push(subscriber),
        }
    }
    // The new rows take their bytes after the events, as the rows of an
    // answer do. So an event past the most bytes is refused as too big.
    new.hold()?;
    let new = Arc::new(new);
    for subscriber in subscribers {
        if subscriber.has.id == new.id {
            // Equal asks at one applied LSN give equal rows.
            subscriber.has = Arc::clone(&new);
            continue;
        }
        // A client with no room at the first pass has no patch.
        let Some(Ok(event)) = sent_from(sent, &subscriber.has) else {
            continue;
        };
        // The rows that the client has change only when the event is sent.
        if subscriber.sender.try_send(event.clone()).is_ok() {
            subscriber.has = Arc::clone(&new);
        }
    }
    Ok(new)
}

/// Sends an empty `patch` at `applied` to each client with room, as a run
/// whose rows are the same does. No commit after the oldest rows of a
/// client touched what the ask reads, so the new state shares those rows.
fn send_same(
    applied: Lsn,
    subscribers: &mut [Subscriber],
    budget: &Budget,
) -> Result<Arc<State>, Unwritten> {
    let oldest = oldest(subscribers);
    let mut new = State {
        id: applied,
        rows: Arc::clone(&oldest.rows),
        bytes: oldest.bytes,
        held: budget.empty(),
    };
    new.hold()?;
    let new = Arc::new(new);
    let patch = event("patch", applied, r#"{"upsert":[],"delete":[]}"#);
    for subscriber in subscribers {
        if subscriber.has.id == applied || subscriber.sender.try_send(patch.clone()).is_ok() {
            subscriber.has = Arc::clone(&new);
        }
    }
    Ok(new)
}

/// The state of the client with the oldest rows. A feed that runs has a
/// client.
fn oldest(subscribers: &[Subscriber]) -> &Arc<State> {
    let mut oldest = &subscribers[0].has;
    for subscriber in subscribers {
        if subscriber.has.id < oldest.id {
            oldest = &subscriber.has;
        }
    }
    oldest
}

/// The patch that `sent` holds from `has`, if any.
fn sent_from<'a>(sent: &'a [Sent], has: &Arc<State>) -> Option<&'a Result<Bytes, String>> {
    for each in sent {
        if Arc::ptr_eq(&each.from, has) {
            return Some(&each.event);
        }
    }
    None
}

/// Whether a client with room lacks the rows at `applied`. A client that
/// has not read the last event receives no new one yet: it receives fewer
/// events, each with all the changes.
fn needs_run(subscribers: &[Subscriber], applied: Option<Lsn>) -> bool {
    for subscriber in subscribers {
        if subscriber.sender.has_room() && Some(subscriber.has.id) != applied {
            return true;
        }
    }
    false
}

/// Runs the ask once, and sends the patches. If no commit after the
/// oldest rows of a client touched what the ask reads, it reads no cell
/// and sends an empty patch. If commits touched only some buckets, it
/// reads only their spans.
fn run(
    served: &Served,
    ask: &Ask,
    max_rows: usize,
    subscribers: &mut Vec<Subscriber>,
) -> Result<Arc<State>, Unwritten> {
    let since = oldest(subscribers).id;
    let shares = &served.subscriptions;
    let budget = Budget::new(&shares.bytes, &served.answer_bytes);
    match served.app.ask_since(ask, answer_window(max_rows), since)? {
        Since::Same(applied) => send_same(applied, subscribers, &budget),
        Since::Part { part, spans } => send_part(
            &part,
            &spans,
            subscribers,
            &budget,
            shares.max_bytes,
            max_rows,
        ),
        Since::Whole(answered) => {
            within_answer_rows(answered.cut, max_rows)?;
            send_patches(&answered, subscribers, &budget, shares.max_bytes)
        }
    }
}

/// Sends the `as_of` event to each client whose rows show the store at
/// the applied LSN: no commit came after its last event. A full channel
/// skips it.
fn send_as_of(status: &Status, subscribers: &[Subscriber]) {
    let (Some(applied), Some(as_of)) = (status.applied, status.as_of) else {
        return;
    };
    let data = quoted(&answer::as_of_text(as_of));
    let as_of = event("as_of", applied, &data);
    for subscriber in subscribers {
        if subscriber.has.id == applied {
            subscriber.sender.try_send(as_of.clone()).ok();
        }
    }
}

/// The clients that stay. A client that hung up leaves, and a client at
/// the deadline of its connection receives `end`.
fn prune(subscribers: Vec<Subscriber>, now: Instant) -> Vec<Subscriber> {
    let mut open = Vec::with_capacity(subscribers.len());
    for subscriber in subscribers {
        if subscriber.sender.is_closed() {
            continue;
        }
        if now >= subscriber.deadline {
            subscriber.finish("end", "{}");
            continue;
        }
        open.push(subscriber);
    }
    open
}

/// `POST /subscribe`: the first ask before the reply, which refuses as
/// `POST /ask` refuses; then the events, which the task of a feed sends.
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
    let shares = &served.subscriptions;
    // A client of the ask of a feed adds no run, so it takes no turn of
    // the share.
    let mut share = None;
    if !shares.runs(&asked) {
        let Some(taken) = take_turn(&shares.turns) else {
            return busy(format);
        };
        share = Some(taken);
    }
    let turns = Turns {
        _share: share,
        _ask: turn,
    };
    let budget = Budget::new(&shares.bytes, &served.answer_bytes);
    let max_bytes = shares.max_bytes;
    let app = served.app.clone();
    let started = tokio::task::spawn_blocking(move || -> Result<First, Unwritten> {
        let _turns = turns;
        let answered = every_row(&app, &asked, max_rows)?;
        first(asked, &answered, budget, max_bytes)
    })
    .await;
    let First { ask, state, event } = match started {
        Ok(Ok(first)) => first,
        Ok(Err(error)) => return answer_error(&error, served.syntax.describe, format),
        // A panic is not the ask's error: pass it on, and send no reply.
        Err(error) => panic::resume_unwind(error.into_panic()),
    };
    let (sender, events) = events::channel();
    // A new channel has room for the first event, and its body is here.
    sender.try_send(event).expect("the body is here");
    if let Joined::New(listed, first) = shares.join(ask, state, sender, ends.deadline) {
        tokio::spawn(follow(
            Arc::clone(served),
            listed,
            first,
            ends.stopping,
            max_rows,
        ));
    }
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

/// Runs the ask of a feed after each commit, and sends what changed to
/// each client (steps 1 to 5 of ADR-0022). It ends when no client is
/// left, at an error, and at the stop.
async fn follow(
    served: Arc<Served>,
    listed: Listed,
    first: Subscriber,
    mut stopping: watch::Receiver<bool>,
    max_rows: usize,
) {
    let mut subscribers = vec![first];
    let mut as_of_at = Instant::now() + AS_OF_EVERY;
    loop {
        if let Woke::Stop = wait(&mut stopping).await {
            subscribers.append(&mut listed.close());
            for subscriber in subscribers {
                subscriber.finish("end", "{}");
            }
            return;
        }
        subscribers = prune(subscribers, Instant::now());
        if subscribers.is_empty() && listed.leave_unless_joined() {
            return;
        }
        subscribers.append(&mut listed.take_joined());
        if Instant::now() >= as_of_at {
            as_of_at = Instant::now() + AS_OF_EVERY;
            send_as_of(&served.app.status(), &subscribers);
        }
        if !needs_run(&subscribers, served.app.applied()) {
            continue;
        }
        let Some(turns) = take_turns(&served.subscriptions, &served.turns) else {
            continue;
        };
        let task_served = Arc::clone(&served);
        let feed = Arc::clone(&listed.feed);
        let done = tokio::task::spawn_blocking(move || {
            let _turns = turns;
            let ran = run(&task_served, &feed.ask, max_rows, &mut subscribers);
            (subscribers, ran)
        })
        .await;
        let ran;
        (subscribers, ran) = match done {
            Ok(ran) => ran,
            Err(error) => panic::resume_unwind(error.into_panic()),
        };
        // An error ends each client of the feed. A run that has too few
        // bytes ends them too: it holds the old states and the new state,
        // so each later run could find the bytes full again.
        let error = match ran {
            Ok(latest) => {
                lock(&listed.feed.joins).latest = latest;
                continue;
            }
            Err(error) => error,
        };
        let Refusal { lines, .. } = refusal(&error, served.syntax.describe);
        let data = quoted(&lines.join("\n"));
        subscribers.append(&mut listed.close());
        for subscriber in subscribers {
            subscriber.finish("error", &data);
        }
        return;
    }
}

/// Why the task woke.
enum Woke {
    /// The gap is over.
    Gap,
    /// Straum stops.
    Stop,
}

/// Waits for the gap or the stop.
async fn wait(stopping: &mut watch::Receiver<bool>) -> Woke {
    let mut gap = pin!(tokio::time::sleep(GAP));
    let mut stop = pin!(stopping.wait_for(is_true));
    poll_fn(|context| {
        if stop.as_mut().poll(context).is_ready() {
            return Poll::Ready(Woke::Stop);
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
