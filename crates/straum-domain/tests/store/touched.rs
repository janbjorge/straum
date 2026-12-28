//! What a change touched against the answers. Random commits change
//! trips, dims and horizons, truncate, load and fail. After each commit,
//! each ask that no commit since an earlier one touched must answer as it
//! did then, and each ask with touched spans must answer as it did then
//! outside them. Hand cases hold the rules that no random run reaches
//! often: an open end, a failed change, a commit of many buckets, the
//! edges of a span and the cells that a span reads.

use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;

use crate::common::{Rng, id};
use crate::random::{change_dim, load_dims, random_ask, random_dims, trip};
use crate::retention::{keep, retaining};
use crate::views::{spec, typed};
use crate::{AT, DAY, Dims, END, HOUR, START, WEEK, WIDTH, trips_ask};
use straum_domain::{Answer, Ask, AskError, AskKey, Datum, Store, Touched, Width};

const TOUCHED_SEEDS: u64 = 8;
const COMMITS: u32 = 300;
/// The asks that each seed follows from its first commit to its last.
const FOLLOWED_ASKS: usize = 12;
/// How many commits back each check looks.
const BACK: usize = 8;

/// Seconds in a day, as a time.
const DAY_SECONDS: i64 = 86_400;

/// One commit as the test keeps it: what it touched, and the answer to
/// each ask after it.
struct Kept {
    touched: Vec<Touched>,
    answers: Vec<Result<Answer, Vec<AskError>>>,
}

/// The store, the rows and dims it holds, and the time the next
/// `advance` starts from.
struct Commits {
    rng: Rng,
    store: Store,
    rows: Vec<Vec<Datum>>,
    dims: Dims,
    clock: i64,
}

impl Commits {
    /// One change of a commit.
    fn change(&mut self) {
        let rng = &mut self.rng;
        let store = &mut self.store;
        match rng.below(100) {
            0..=11 if !self.rows.is_empty() => {
                let row = self.rows.swap_remove(rng.below(self.rows.len()));
                store.remove_row("trips", &row).unwrap();
            }
            12..=23 if !self.rows.is_empty() => {
                let index = rng.below(self.rows.len());
                let new = trip(rng);
                store.update_row("trips", &self.rows[index], &new).unwrap();
                self.rows[index] = new;
            }
            24..=35 => change_dim(rng, store, &mut self.dims),
            36..=38 => {
                store.clear("trips");
                self.rows.clear();
            }
            // Rows as a load adds them.
            39..=43 => {
                let mut loaded = Vec::new();
                for _ in 0..=rng.below(3) {
                    let row = trip(rng);
                    loaded.extend_from_slice(&row);
                    self.rows.push(row);
                }
                store.add_rows("trips", &loaded).unwrap();
            }
            // Mostly on by up to two days, now and then back.
            44..=51 => {
                self.clock += rng.int(-DAY_SECONDS, 2 * DAY_SECONDS);
                store.advance(self.clock);
            }
            52..=54 => assert!(store.add_row("trips", &[Datum::Int(START)]).is_err()),
            _ => {
                let row = trip(rng);
                store.add_row("trips", &row).unwrap();
                self.rows.push(row);
            }
        }
    }
}

/// The rows of `then` outside `spans` and the rows of `part`, sorted by
/// row key, as a client merges a part into the rows that it has.
fn merged(then: &Answer, part: &Answer, spans: &[Range<i64>]) -> Answer {
    let time = then.columns.iter().position(|column| column.is_time);
    let mut rows = part.rows.clone();
    for row in &then.rows {
        let Datum::Int(seconds) = row.keys[time.unwrap()] else {
            panic!("a time key is a bucket start");
        };
        if !spans.iter().any(|span| span.contains(&seconds)) {
            rows.push(row.clone());
        }
    }
    rows.sort_by(|left, right| left.keys.cmp(&right.keys));
    Answer {
        columns: part.columns.clone(),
        rows,
    }
}

/// How often the check of each ask since an earlier commit found the
/// same answer, a part, or a run of the whole ask.
#[derive(Default)]
struct Seen {
    same: usize,
    parts: usize,
    whole: usize,
}

/// Checks the ask at `index` since each commit that `kept` holds, back
/// from the last one, until a commit can change any of its rows.
fn check_since(store: &Store, kept: &VecDeque<Kept>, index: usize, ask: &Ask, seen: &mut Seen) {
    let now = &kept[kept.len() - 1].answers[index];
    let mut since = Vec::new();
    for back in (0..kept.len() - 1).rev() {
        since.push(kept[back + 1].touched.as_slice());
        let Some(spans) = store.spans(&since, ask) else {
            seen.whole += 1;
            return;
        };
        let then = &kept[back].answers[index];
        let context = format!("{} back, {spans:?}, {ask:?}", kept.len() - 1 - back);
        if spans.is_empty() {
            assert_eq!(now, then, "{context}");
            seen.same += 1;
            continue;
        }
        // A feed has the rows of a whole answer, and runs the whole ask
        // when the part fails.
        let (Ok(then), Ok(part)) = (
            then,
            store.ask_spans_within(ask, &spans, None, &mut |_| true),
        ) else {
            continue;
        };
        let merged = merged(then, &part.answer, &spans);
        assert_eq!(now.as_ref(), Ok(&merged), "{context}");
        seen.parts += 1;
    }
}

/// Every random run of commits, each with its asks. An ask that no commit
/// since an earlier one touched answers as it did then. An ask with
/// touched spans answers with the rows of the part in them, and with the
/// rows of then outside them. Some asks are the same, some have a part and
/// some run in full, so a store that touches all, or nothing, fails.
#[test]
fn an_ask_answers_as_before_outside_the_touched_spans() {
    let mut seen = Seen::default();
    for seed in 0..TOUCHED_SEEDS {
        let mut rng = Rng(seed);
        let retained = if rng.chance(50) {
            vec![keep(WIDTH, DAY), keep(HOUR, WEEK)]
        } else {
            Vec::new()
        };
        let spec = retaining(retained).unwrap();
        let mut store = typed(&spec);
        let dims = random_dims(&mut rng);
        load_dims(&mut store, &dims);
        store.take_touched();
        let mut asks = Vec::new();
        for _ in 0..FOLLOWED_ASKS {
            asks.push(random_ask(&mut rng, &spec));
        }
        let mut commits = Commits {
            rng,
            store,
            rows: Vec::new(),
            dims,
            clock: START,
        };
        let mut kept = VecDeque::new();
        for _ in 0..COMMITS {
            for _ in 0..=commits.rng.below(3) {
                commits.change();
            }
            let store = &mut commits.store;
            let mut answers = Vec::new();
            for ask in &asks {
                answers.push(store.ask(ask));
            }
            kept.push_back(Kept {
                touched: store.take_touched(),
                answers,
            });
            if kept.len() > BACK {
                kept.pop_front();
            }
            for (index, ask) in asks.iter().enumerate() {
                check_since(store, &kept, index, ask, &mut seen);
            }
        }
    }
    let Seen { same, parts, whole } = seen;
    assert!(
        same > 10_000 && parts > 5_000 && whole > 10_000,
        "{same} same, {parts} parts, {whole} whole"
    );
}

/// An open end reads to the buckets held, so a row past the end can move
/// what the ask reads. Here a late row starts the first week held before
/// the end, and the ask then reads hours before their horizon.
#[test]
fn a_row_past_an_open_end_touches_the_ask() {
    let spec = retaining(vec![keep(WIDTH, DAY), keep(HOUR, WEEK)]).unwrap();
    let mut store = typed(&spec);
    // 2024-03-15 05:47:13: hours are kept from 2024-03-08.
    store.advance(START + 60 * DAY_SECONDS + 5 * 3_600 + 47 * 60 + 13);
    let mut row = trip(&mut Rng(1));
    row[AT] = Datum::Int(START + 60 * DAY_SECONDS);
    store.add_row("trips", &row).unwrap();
    // The week from 2024-02-29, Thursday, as the weeks from 1970 start.
    let week = START + 45 * DAY_SECONDS;
    let mut ask = trips_ask(&["trips"], Vec::new());
    ask.from = None;
    ask.to = Some(week + DAY_SECONDS + 3_600);
    let before = store.ask(&ask);
    assert!(before.is_ok());
    store.take_touched();
    row[AT] = Datum::Int(week + 2 * DAY_SECONDS);
    store.add_row("trips", &row).unwrap();
    assert_ne!(store.ask(&ask), before, "a past horizon now");
    let touched = store.take_touched();
    assert_eq!(store.spans(&[&touched], &ask), None);
}

/// A change that fails can leave part of it in the store, so it touches
/// every view. So do the types that a load sets. An ask of no view, or of
/// an empty range, is touched, so that it runs and the spec refuses it.
#[test]
fn a_failed_change_touches_every_view() {
    let mut store = typed(&spec());
    assert_eq!(store.take_touched(), vec![Touched::All]);
    assert_eq!(
        store.take_touched(),
        vec![Touched::Buckets(BTreeSet::new())]
    );
    for table in ["trips", "zones"] {
        assert!(store.add_row(table, &[Datum::Null]).is_err());
        assert_eq!(store.take_touched(), vec![Touched::All], "{table}");
    }
    let mut nowhere = trips_ask(&["trips"], Vec::new());
    nowhere.view = id("nowhere");
    let untouched = store.take_touched();
    assert_eq!(store.spans(&[&untouched], &nowhere), None);
    let mut empty = trips_ask(&["trips"], Vec::new());
    empty.from = empty.to;
    assert_eq!(store.spans(&[&untouched], &empty), None);
}

/// A commit of more than 256 buckets touches the whole view, so what the
/// writer keeps of each commit stays small.
#[test]
fn a_commit_of_many_buckets_touches_the_whole_view() {
    let mut store = typed(&spec());
    store.take_touched();
    let mut row = trip(&mut Rng(1));
    let mut taken = Vec::new();
    for buckets in [256, 257] {
        for bucket in 0..buckets {
            row[AT] = Datum::Int(START + bucket * i64::from(WIDTH));
            store.add_row("trips", &row).unwrap();
        }
        taken.push(store.take_touched());
    }
    let Touched::Buckets(starts) = &taken[0][0] else {
        panic!("256 buckets touch the whole view");
    };
    assert_eq!(starts.len(), 256);
    assert_eq!(taken[1], vec![Touched::All]);
}

/// An update of a trip to the same row changes no answer, so it touches
/// no bucket. An update of a trip that the store does not hold still
/// fails, and an update to another row touches its buckets.
#[test]
fn an_update_to_the_same_row_touches_no_bucket() {
    let mut store = typed(&spec());
    let row = trip(&mut Rng(3));
    store.add_row("trips", &row).unwrap();
    let ask = trips_ask(&["trips"], Vec::new());
    let before = store.ask(&ask);
    let untouched = vec![Touched::Buckets(BTreeSet::new())];
    store.take_touched();
    store.update_row("trips", &row, &row).unwrap();
    assert_eq!(store.take_touched(), untouched);
    assert_eq!(store.ask(&ask), before);
    let mut missing = row.clone();
    missing[AT] = Datum::Int(START + 1_000 * i64::from(WIDTH));
    assert!(store.update_row("trips", &missing, &missing).is_err());
    assert_eq!(store.take_touched(), vec![Touched::All]);
    store.update_row("trips", &row, &trip(&mut Rng(4))).unwrap();
    assert_ne!(store.take_touched(), untouched);
}

/// The trips by the bucket at `width` seconds and by `pay`, over `range`.
fn by_bucket(width: u32, range: Range<i64>) -> Ask {
    let bucket = if width == WIDTH {
        AskKey::Key(id("bucket"))
    } else {
        AskKey::WiderBucket {
            name: id("bucket"),
            width: Width { seconds: width },
        }
    };
    let mut ask = trips_ask(&["trips"], vec![AskKey::Key(id("pay")), bucket]);
    ask.from = Some(range.start);
    ask.to = Some(range.end);
    ask
}

/// What a commit of a trip at each of `times` touched.
fn touched_at(store: &mut Store, times: &[i64]) -> Vec<Touched> {
    store.take_touched();
    let mut row = trip(&mut Rng(1));
    for &time in times {
        row[AT] = Datum::Int(time);
        store.add_row("trips", &row).unwrap();
    }
    store.take_touched()
}

/// The one span from `start` to `end`, as [`Store::spans`] gives it.
fn one_span(start: i64, end: i64) -> Vec<Range<i64>> {
    vec![Range { start, end }]
}

/// A span is the whole bucket of the ask's rows around each touched
/// bucket: from its start, which it holds, to the next start, which it
/// does not. Spans meet into one, and stop at the ends of the range.
#[test]
fn a_span_is_the_row_bucket_around_a_touched_bucket() {
    let mut store = typed(&spec());
    let hour = i64::from(HOUR);
    let day = i64::from(DAY);
    // The last quarter of hour 3 of the day after START.
    let touched = touched_at(&mut store, &[START + day + 4 * hour - 1]);
    let by_day = by_bucket(DAY, START..START + 7 * day);
    let spans = store.spans(&[&touched], &by_day);
    assert_eq!(spans, Some(one_span(START + day, START + 2 * day)));
    let by_hour = by_bucket(HOUR, START..START + 7 * day);
    let spans = store.spans(&[&touched], &by_hour);
    let three = START + day + 3 * hour;
    assert_eq!(spans, Some(one_span(three, three + hour)));
    let next = touched_at(&mut store, &[three + hour]);
    let spans = store.spans(&[&touched, &next], &by_hour);
    assert_eq!(spans, Some(one_span(three, three + 2 * hour)));
    let ends = by_bucket(WIDTH, three..three + hour);
    let spans = store.spans(&[&touched, &next], &ends);
    let quarter = i64::from(WIDTH);
    assert_eq!(spans, Some(one_span(three + hour - quarter, three + hour)));
    let mut before = by_hour.clone();
    before.to = Some(three);
    assert_eq!(store.spans(&[&touched, &next], &before), Some(Vec::new()));
}

/// A touched bucket of an ask with no time key, or more than 16 spans,
/// runs the whole ask. 16 spans run each span.
#[test]
fn an_ask_with_no_time_key_or_many_spans_runs_in_full() {
    let mut store = typed(&spec());
    let day = i64::from(DAY);
    let mut times = Vec::new();
    for at in 0..17 {
        times.push(START + 2 * day * at);
    }
    let sixteen = touched_at(&mut store, &times[..16]);
    let seventeen = touched_at(&mut store, &times);
    let by_day = by_bucket(DAY, START..START + 40 * day);
    assert_eq!(store.spans(&[&sixteen], &by_day).unwrap().len(), 16);
    assert_eq!(store.spans(&[&seventeen], &by_day), None);
    let mut no_time = by_day.clone();
    no_time.keys.pop();
    assert_eq!(store.spans(&[&sixteen], &no_time), None);
}

/// A bucket outside the range of the ask makes no span and counts toward
/// no limit: 20 touched days before the range, in one commit or in two,
/// leave the one span of the day in it, or none. 17 days in it run the ask
/// in full, as they do when commits give them in turn.
#[test]
fn buckets_outside_the_range_are_not_spans() {
    let mut store = typed(&spec());
    let day = i64::from(DAY);
    let before: Vec<i64> = (0..20).map(|at| START + 2 * day * at).collect();
    let inside = START + 100 * day + 1;
    let by_day = by_bucket(DAY, START + 90 * day..START + 130 * day);
    let mut times = before.clone();
    times.push(inside);
    let touched = touched_at(&mut store, &times);
    let span = one_span(START + 100 * day, START + 101 * day);
    assert_eq!(store.spans(&[&touched], &by_day), Some(span));
    let first = touched_at(&mut store, &before[..10]);
    let second = touched_at(&mut store, &before[10..]);
    assert_eq!(store.spans(&[&first, &second], &by_day), Some(Vec::new()));
    let days: Vec<i64> = (0..17).map(|at| START + 90 * day + 2 * day * at).collect();
    let low = touched_at(&mut store, &days[..9]);
    let high = touched_at(&mut store, &days[9..]);
    assert_eq!(store.spans(&[&low, &high], &by_day), None);
    assert_eq!(store.spans(&[&low], &by_day).unwrap().len(), 9);
}

/// After one new trip, the part reads the cells of one bucket of the
/// ask's rows, and not the cells of the range.
#[test]
fn one_insert_reads_the_cells_of_one_bucket() {
    let mut store = typed(&spec());
    let mut rng = Rng(7);
    for _ in 0..2_000 {
        store.add_row("trips", &trip(&mut rng)).unwrap();
    }
    let by_day = by_bucket(DAY, START..END);
    let day = START + 10 * i64::from(DAY);
    let touched = touched_at(&mut store, &[day + 1]);
    let spans = store.spans(&[&touched], &by_day).unwrap();
    let mut cells = 0;
    for span in &spans {
        cells += store.cells_read(&by_bucket(DAY, span.clone())).unwrap();
    }
    let one_day = store.cells_read(&by_bucket(DAY, day..day + i64::from(DAY)));
    assert_eq!(Ok(cells), one_day);
    assert!(cells * 50 < store.cells_read(&by_day).unwrap());
}
