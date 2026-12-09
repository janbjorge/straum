//! Subscription state, byte budgets, and SSE event encoding for
//! `POST /subscribe`. A [`State`] keeps the row key and 128-bit hash of
//! each row that a client has, and shares its [`HeldRows`] across LSNs
//! when no commit touched the ask. `first`, `patch` and `part_patch`
//! write the `rows` and `patch` events while checking `max_bytes` and
//! the byte budget after each row or deleted key.

use std::cmp::Ordering;
use std::hash::{BuildHasher, RandomState};
use std::iter::Peekable;
use std::mem::{size_of, size_of_val};
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::vec::IntoIter;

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
#[derive(Clone)]
pub(super) struct Held {
    /// Shared, so that the states of a feed copy no key.
    pub(super) key: Arc<[Datum]>,
    /// The hash of the row's JSON, as an event writes it.
    pub(super) hash: [u64; 2],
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

/// The start of an event, up to its data: its id and its name.
fn head(name: &str, id: Lsn) -> String {
    format!("id: {id}\nevent: {name}\ndata: ")
}

/// An event whose data is one line of JSON.
pub(super) fn event(name: &str, id: Lsn, data: &str) -> Bytes {
    let mut text = head(name, id);
    text.push_str(data);
    text.push_str("\n\n");
    Bytes::from(text)
}

/// The opening and closing text of a `patch` event.
const UPSERT_OPEN: &str = "{\"upsert\":[";
const DELETE_OPEN: &str = "],\"delete\":[";
const PATCH_CLOSE: &str = "]}\n\n";

/// Refuses an event of `written` bytes past `max_bytes`, or past the bytes
/// that `event` can hold.
pub(super) fn fits(written: usize, max_bytes: usize, event: &mut Budget) -> Result<(), Unwritten> {
    answer::within(written, max_bytes).map_err(Unwritten::TooBig)?;
    if !event.hold(written) {
        return Err(Unwritten::NoBytes { needs: written });
    }
    Ok(())
}

/// Refuses an open `patch` event whose closed length passes `max_bytes`,
/// or whose written length passes the bytes that `event` can hold.
fn fits_open(written: usize, max_bytes: usize, event: &mut Budget) -> Result<(), Unwritten> {
    answer::within(written + PATCH_CLOSE.len(), max_bytes).map_err(Unwritten::TooBig)?;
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

/// The row keys and hashes that one or more states share, and the bytes
/// that they hold of the budget. States at later LSNs whose rows no
/// commit changed share one `HeldRows`, so the bytes count once.
pub(super) struct HeldRows {
    /// Sorted by row key, as the rows of an answer are.
    rows: Vec<Held>,
    /// The bytes that `rows` holds in memory.
    bytes: usize,
    /// These bytes of the budget, released when the last state drops.
    _held: Budget,
}

/// The rows that a client has after a `rows` or `patch` event. The
/// clients of a feed at one id share one state, and states at later LSNs
/// whose rows no commit changed share their [`HeldRows`].
pub(super) struct State {
    /// The applied LSN of the rows: the id of the event.
    pub(super) id: Lsn,
    /// Sorted by row key, with the bytes they hold of the budget.
    pub(super) rows: Arc<HeldRows>,
}

impl State {
    pub(super) fn rows(&self) -> &[Held] {
        &self.rows.rows
    }

    pub(super) fn bytes(&self) -> usize {
        self.rows.bytes
    }

    /// The same rows at a later applied LSN, sharing their reservation
    /// of the byte budget.
    pub(super) fn at(&self, id: Lsn) -> State {
        State {
            id,
            rows: Arc::clone(&self.rows),
        }
    }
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
            bytes += held_bytes(&row.keys);
            rows.push(Held {
                key: Arc::from(row.keys.as_slice()),
                hash: hash_of(&json),
            });
        }
        BuiltRows {
            id: answered.applied,
            rows,
            bytes,
        }
    }

    /// Takes the bytes of these rows from `budget` and makes a state.
    pub(super) fn hold(self, mut budget: Budget) -> Result<State, Unwritten> {
        if !budget.hold(self.bytes) {
            return Err(Unwritten::NoBytes { needs: self.bytes });
        }
        budget.trim_to(self.bytes);
        Ok(State {
            id: self.id,
            rows: Arc::new(HeldRows {
                rows: self.rows,
                bytes: self.bytes,
                _held: budget,
            }),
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
    // Trim the event reservation before holding state bytes so chunk
    // headroom does not block the state under a tight budget.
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
    let mut out = head("patch", new.id);
    out.push_str(UPSERT_OPEN);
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
    out.push_str(DELETE_OPEN);
    for (index, key) in gone.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        writer.push_key(&mut out, key);
        fits(out.len(), max_bytes, &mut event)?;
    }
    out.push_str(PATCH_CLOSE);
    fits(out.len(), max_bytes, &mut event)?;
    Ok(written(out, event))
}

/// The rows of `base` after a part at `id`: its rows outside `spans`,
/// and `part`, the rows of the part, in the order of the row key.
pub(super) fn spliced(
    base: &State,
    part: Vec<Held>,
    time: usize,
    spans: &[Range<i64>],
    id: Lsn,
) -> BuiltRows {
    if time == 0 && spans_sorted(spans) {
        return spliced_by_time(base, part, spans, id);
    }
    spliced_linear(base, part, time, spans, id)
}

/// Splices `part` into `base` using binary search on the leading time key.
fn spliced_by_time(base: &State, part: Vec<Held>, spans: &[Range<i64>], id: Lsn) -> BuiltRows {
    let base_rows = base.rows();
    let mut rows = Vec::with_capacity(base_rows.len() + part.len());
    let mut bytes = base.bytes();
    let mut part = part.into_iter().peekable();
    let mut cursor = 0;
    for span in spans {
        if span.is_empty() {
            continue;
        }
        let start = Datum::Int(span.start);
        let end = Datum::Int(span.end);
        let first = cursor + base_rows[cursor..].partition_point(|row| row.key[0] < start);
        let after = first + base_rows[first..].partition_point(|row| row.key[0] < end);
        push_kept(&base_rows[cursor..first], &mut part, &mut rows, &mut bytes);
        for dropped in &base_rows[first..after] {
            bytes -= held_bytes(&dropped.key);
        }
        cursor = after;
    }
    push_kept(&base_rows[cursor..], &mut part, &mut rows, &mut bytes);
    for next in part {
        bytes += held_bytes(&next.key);
        rows.push(next);
    }
    BuiltRows { id, rows, bytes }
}

/// Appends `kept` rows in key order, merging any earlier rows from `part`.
fn push_kept(
    kept: &[Held],
    part: &mut Peekable<IntoIter<Held>>,
    rows: &mut Vec<Held>,
    bytes: &mut usize,
) {
    let Some(last) = kept.last() else {
        return;
    };
    if part.peek().is_none_or(|next| last.key < next.key) {
        rows.extend_from_slice(kept);
        return;
    }
    for (index, row) in kept.iter().enumerate() {
        while let Some(next) = part.next_if(|next| next.key < row.key) {
            *bytes += held_bytes(&next.key);
            rows.push(next);
        }
        if part.peek().is_none_or(|next| last.key < next.key) {
            rows.extend_from_slice(&kept[index..]);
            return;
        }
        rows.push(row.clone());
    }
}

/// Linear splice fallback when the time key is not the first sort column.
fn spliced_linear(
    base: &State,
    part: Vec<Held>,
    time: usize,
    spans: &[Range<i64>],
    id: Lsn,
) -> BuiltRows {
    let mut rows = Vec::with_capacity(base.rows().len() + part.len());
    let mut bytes = base.bytes();
    let mut part = part.into_iter().peekable();
    for row in base.rows() {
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
    BuiltRows { id, rows, bytes }
}

/// The shared inputs of a `patch` event built from a part.
// Lifetime: borrows the shared upsert text, part rows and spans of one run.
pub(super) struct PartPatch<'a> {
    pub(super) id: Lsn,
    pub(super) upserts: &'a str,
    pub(super) part_rows: &'a [AnswerRow],
    pub(super) time: usize,
    pub(super) spans: &'a [Range<i64>],
    pub(super) max_bytes: usize,
}

/// The `patch` event from `has`, the rows that a client has, for the
/// part described by `part`. Stops at the first key past `max_bytes` or
/// past the free bytes of `event`.
pub(super) fn part_patch(
    part: &PartPatch<'_>,
    writer: &mut RowWriter,
    has: &[Held],
    mut event: Budget,
) -> Result<Bytes, Unwritten> {
    let mut out = head("patch", part.id);
    let prefix = out.len() + UPSERT_OPEN.len() + part.upserts.len() + DELETE_OPEN.len();
    // Check before reserving or copying `upserts`, so `out` does not grow
    // past the byte limit or budget before deletes start.
    fits_open(prefix, part.max_bytes, &mut event)?;
    out.reserve(UPSERT_OPEN.len() + part.upserts.len() + DELETE_OPEN.len() + PATCH_CLOSE.len());
    out.push_str(UPSERT_OPEN);
    out.push_str(part.upserts);
    out.push_str(DELETE_OPEN);
    push_gone(&mut out, writer, has, part, &mut event)?;
    out.push_str(PATCH_CLOSE);
    fits(out.len(), part.max_bytes, &mut event)?;
    Ok(written(out, event))
}

/// Writes the key of each row of `has` in `part.spans` that
/// `part.part_rows` lacks, with a comma between. Both are sorted by row
/// key. Stops at the first key past `part.max_bytes` or `event`.
fn push_gone(
    out: &mut String,
    writer: &mut RowWriter,
    has: &[Held],
    part: &PartPatch<'_>,
    event: &mut Budget,
) -> Result<(), Unwritten> {
    let mut gone = 0;
    // The first row of the part that this pass has not met.
    let mut next = 0;
    if part.time == 0 && spans_sorted(part.spans) {
        let mut cursor = 0;
        for span in part.spans {
            if span.is_empty() {
                continue;
            }
            let start = Datum::Int(span.start);
            let end = Datum::Int(span.end);
            let first = cursor + has[cursor..].partition_point(|row| row.key[0] < start);
            let after = first + has[first..].partition_point(|row| row.key[0] < end);
            cursor = after;
            for held in &has[first..after] {
                push_gone_row(out, writer, held, part, &mut next, &mut gone, event)?;
            }
        }
        return Ok(());
    }
    for held in has {
        if !in_spans(&held.key, part.time, part.spans) {
            continue;
        }
        push_gone_row(out, writer, held, part, &mut next, &mut gone, event)?;
    }
    Ok(())
}

/// Appends `held`'s key to the delete list if `part.part_rows` lacks it.
fn push_gone_row(
    out: &mut String,
    writer: &mut RowWriter,
    held: &Held,
    part: &PartPatch<'_>,
    next: &mut usize,
    gone: &mut usize,
    event: &mut Budget,
) -> Result<(), Unwritten> {
    let mut present = false;
    while *next < part.part_rows.len() {
        match part.part_rows[*next].keys.as_slice().cmp(&held.key) {
            Ordering::Less => *next += 1,
            Ordering::Equal => {
                present = true;
                *next += 1;
                break;
            }
            Ordering::Greater => break,
        }
    }
    if present {
        return Ok(());
    }
    if *gone > 0 {
        out.push(',');
    }
    writer.push_key(out, &held.key);
    *gone += 1;
    fits_open(out.len(), part.max_bytes, event)
}

/// Whether `spans` has non-decreasing start bounds.
fn spans_sorted(spans: &[Range<i64>]) -> bool {
    let mut previous = None;
    for span in spans {
        if let Some(prev) = previous
            && span.start < prev
        {
            return false;
        }
        previous = Some(span.start);
    }
    true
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
