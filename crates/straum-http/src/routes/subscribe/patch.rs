//! Subscription state, byte budgets, and SSE event encoding for
//! `POST /subscribe`. A [`State`] keeps the row key and 128-bit hash of
//! each row that a client has. `first` and `patch` write the `rows` and
//! `patch` events while checking `max_bytes` and the byte budget after
//! each row or deleted key.

use std::cmp::Ordering;
use std::hash::{BuildHasher, RandomState};
use std::mem::{size_of, size_of_val};
use std::sync::{Arc, OnceLock};

use hyper::body::Bytes;
use straum_app::{Answered, Lsn};
use straum_domain::{AnswerRow, Ask, Datum};
use tokio::sync::Semaphore;

use crate::answer::{self, RowWriter};
use crate::json::quoted;
use crate::routes::{Reservation, Unwritten};

/// Bytes that a subscription state or an event holds, of the
/// subscriptions' share and of the whole answer byte budget at once.
pub(super) struct Budget {
    share: Reservation,
    all: Reservation,
}

impl Budget {
    pub(super) fn new(share: &Arc<Semaphore>, all: &Arc<Semaphore>, max_bytes: usize) -> Budget {
        Budget {
            share: Reservation::new(share, max_bytes),
            all: Reservation::new(all, max_bytes),
        }
    }

    /// A budget of no bytes, of the same semaphores.
    pub(super) fn empty(&self) -> Budget {
        Budget::new(
            &self.share.answer_bytes,
            &self.all.answer_bytes,
            self.share.max_bytes,
        )
    }

    /// Holds `total` bytes in all; `false` when they are not free.
    pub(super) fn hold(&mut self, total: usize) -> bool {
        self.share.hold(total) && self.all.hold(total)
    }

    /// Gives back all but `total` bytes.
    pub(super) fn trim_to(&mut self, total: usize) {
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

/// What a subscription keeps of one row that a client has.
pub(super) struct Held {
    pub(super) key: Box<[Datum]>,
    /// The hash of the row's JSON, as an event writes it.
    pub(super) hash: [u64; 2],
}

impl Held {
    /// What a subscription keeps of `row`, whose JSON is `json`.
    pub(super) fn new(row: &AnswerRow, json: &str) -> Held {
        Held {
            key: Box::from(row.keys.as_slice()),
            hash: hash_of(json),
        }
    }
}

/// The bytes in memory of the `Held` of a row with `key`. Text counts
/// whole, though it can share its bytes with the store.
pub(super) fn held_bytes(key: &[Datum]) -> usize {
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
pub(super) fn hash_of(json: &str) -> [u64; 2] {
    let [first, second] = LANES.get_or_init(|| [RandomState::new(), RandomState::new()]);
    [first.hash_one(json), second.hash_one(json)]
}

/// The kind of an event. Its name is the `event:` line on the wire.
#[derive(Clone, Copy)]
pub(super) enum Event {
    AsOf,
    End,
    Error,
    Patch,
    Rows,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Self::AsOf => "as_of",
            Self::End => "end",
            Self::Error => "error",
            Self::Patch => "patch",
            Self::Rows => "rows",
        }
    }
}

/// The start of an event, up to its data: its id and its name.
fn head(name: Event, id: Lsn) -> String {
    format!("id: {id}\nevent: {}\ndata: ", name.name())
}

/// An event whose data is one line of JSON.
pub(super) fn event(name: Event, id: Lsn, data: &str) -> Bytes {
    let mut text = head(name, id);
    text.push_str(data);
    text.push_str("\n\n");
    Bytes::from(text)
}

/// Refuses an event of `written` bytes, when they pass `max_bytes` or
/// the bytes that `event` can hold.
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
fn written(out: String, mut bytes: Budget) -> Bytes {
    bytes.trim_to(out.len());
    let written = Written {
        text: out.into_bytes(),
        _bytes: bytes,
    };
    Bytes::from_owner(written)
}

/// The rows that a client has after a `rows` or `patch` event. The
/// clients of a feed at one id share one state.
pub(super) struct State {
    /// The applied LSN of the rows: the id of the event.
    pub(super) id: Lsn,
    /// Sorted by row key, as the rows of an answer are.
    pub(super) rows: Vec<Held>,
    /// The bytes of `rows` in the budget.
    _held: Budget,
}

/// Row keys and hashes that are built, before they take their bytes of
/// the budget.
pub(super) struct BuiltRows {
    pub(super) id: Lsn,
    pub(super) rows: Vec<Held>,
    bytes: usize,
}

impl BuiltRows {
    /// The rows of `answered`, before they hold bytes of the budget.
    pub(super) fn of(answered: &Answered) -> BuiltRows {
        let mut writer = RowWriter::new(&answered.answer.columns);
        let mut json = String::new();
        let mut rows = Vec::with_capacity(answered.answer.rows.len());
        let mut bytes = 0;
        for row in &answered.answer.rows {
            json.clear();
            writer.push_row(&mut json, row);
            let held = Held::new(row, &json);
            bytes += held_bytes(&held.key);
            rows.push(held);
        }
        BuiltRows {
            id: answered.applied,
            rows,
            bytes,
        }
    }

    /// Takes the bytes of these rows from `budget` and makes a state.
    pub(super) fn hold(self, mut budget: Budget) -> Result<State, Unwritten> {
        // Rows past the most bytes of one event never fit: no retry helps.
        answer::within(self.bytes, budget.share.max_bytes).map_err(Unwritten::TooBig)?;
        if !budget.hold(self.bytes) {
            return Err(Unwritten::NoBytes { needs: self.bytes });
        }
        budget.trim_to(self.bytes);
        Ok(State {
            id: self.id,
            rows: self.rows,
            _held: budget,
        })
    }
}

/// A first answer: its ask, its `rows` event, and the state of the
/// client once the event is sent.
pub(super) struct First {
    pub(super) ask: Ask,
    pub(super) state: State,
    pub(super) event: Bytes,
}

/// The `rows` event of `ask`: the answer as `POST /ask` writes it, and
/// the names of the row key columns. The state holds its bytes of
/// `budget`.
pub(super) fn first(
    ask: Ask,
    answered: &Answered,
    budget: Budget,
    max_bytes: usize,
) -> Result<First, Unwritten> {
    let mut event = budget.empty();
    let mut out = head(Event::Rows, answered.applied);
    let mut rows = Vec::with_capacity(answered.answer.rows.len());
    let mut bytes = 0;
    let mut keep = |row: &AnswerRow, json: &str| {
        let held = Held::new(row, json);
        bytes += held_bytes(&held.key);
        rows.push(held);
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
    // The event and the state, and then the old and the new state of a
    // run, hold their bytes at one time. Past `max_bytes`, no retry fits.
    answer::within(out.len().max(bytes) + bytes, max_bytes).map_err(Unwritten::TooBig)?;
    let event = written(out, event);
    let built = BuiltRows {
        id: answered.applied,
        rows,
        bytes,
    };
    let state = built.hold(budget)?;
    Ok(First { ask, state, event })
}

/// The `patch` event from `has`, the rows that a client has, to `new`,
/// the rows of `answered`: one pass over both, as both are sorted by
/// row key.
pub(super) fn patch(
    has: &[Held],
    new: &BuiltRows,
    answered: &Answered,
    max_bytes: usize,
    mut event: Budget,
) -> Result<Bytes, Unwritten> {
    let mut writer = RowWriter::new(&answered.answer.columns);
    let mut out = head(Event::Patch, new.id);
    out.push_str("{\"upsert\":[");
    let mut gone = Vec::new();
    let mut upserts = 0;
    // The first row that the client has and that this pass has not met.
    let mut next = 0;
    for (row, held) in answered.answer.rows.iter().zip(new.rows.iter()) {
        let mut same_key = false;
        while next < has.len() {
            match has[next].key.cmp(&held.key) {
                Ordering::Less => {
                    gone.push(&has[next].key);
                    next += 1;
                }
                Ordering::Equal => {
                    same_key = true;
                    break;
                }
                Ordering::Greater => break,
            }
        }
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
        fits(out.len(), max_bytes, &mut event)?;
    }
    out.push_str("]}\n\n");
    fits(out.len(), max_bytes, &mut event)?;
    Ok(written(out, event))
}
