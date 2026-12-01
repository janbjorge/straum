//! What a change touched against the answers. Random commits change
//! trips, dims and horizons, truncate, load and fail. After each commit,
//! each ask that no commit since an earlier one touched must answer as it
//! did then. Hand cases hold the rules that no random run reaches often:
//! an open end, a failed change and a commit of many buckets.

use std::collections::{BTreeSet, VecDeque};

use crate::common::{Rng, id};
use crate::random::{change_dim, load_dims, random_ask, random_dims, trip};
use crate::retention::{keep, retaining};
use crate::views::{spec, typed};
use crate::{AT, DAY, Dims, HOUR, START, WEEK, WIDTH, trips_ask};
use straum_domain::{Answer, AskError, Datum, Store, Touched};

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

/// Every random run of commits, each with its asks: an ask that no
/// commit since an earlier one touched answers as it did then. Some asks
/// are untouched and some are touched, so a store that touches all, or
/// nothing, fails.
#[test]
fn an_ask_that_no_commit_touched_answers_as_before() {
    let mut same = 0;
    let mut touched = 0;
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
        for commit in 0..COMMITS {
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
            let now = &kept[kept.len() - 1];
            for (index, ask) in asks.iter().enumerate() {
                // Back from the last commit, until a commit touched the ask.
                for back in (0..kept.len() - 1).rev() {
                    if store.touches(&kept[back + 1].touched, ask) {
                        touched += 1;
                        break;
                    }
                    let then = &kept[back].answers[index];
                    assert_eq!(
                        &now.answers[index], then,
                        "seed {seed}, commit {commit}, {ask:?}"
                    );
                    same += 1;
                }
            }
        }
    }
    assert!(
        same > 10_000 && touched > 10_000,
        "{same} same, {touched} touched"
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
    assert!(store.touches(&touched, &ask));
}

/// A change that fails can leave part of it in the store, so it touches
/// every view. So do the types that a load sets. An ask of no view is
/// touched, so that it runs and the spec refuses it.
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
    assert!(store.touches(&untouched, &nowhere));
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
