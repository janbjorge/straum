//! A writer of `Writer::reloading`: each round loads every table again
//! into a new store beside the served one, then swaps it in. Asks answer
//! the served store during a round, and a failed round keeps it. Between
//! rounds the writer reads nothing, so the lag grows until the next swap.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use straum_app::{AnswerError, App, Memory, Since, Step, Writer};
use straum_domain::{Start, Value, Window};

use crate::common::{
    Harness, LIMITS, ask, count, count_aside, database, setup, spec, trip, watching, zone,
};
use crate::fake::{Database, Fake};
use crate::random::{Rng, random_ask, random_writes};

/// Every row of an answer.
const EVERY_ROW: Window = Window {
    start: Start::FromFirst(0),
    count: usize::MAX,
};

/// An interval that each test waits out at once.
const SHORT: Duration = Duration::from_millis(10);

/// An interval that no test waits out.
const LONG: Duration = Duration::from_secs(60);

/// A writer over `database` with a round due each `every`.
fn reloading(database: &Rc<RefCell<Database>>, every: Duration) -> Writer<Fake> {
    Writer::new(App::new(spec(), LIMITS), Fake::new(database)).reloading(every)
}

/// As [`reloading`], and each load calls `on_load` with the app and the
/// table in its middle.
// `impl FnMut` and `'static` as in `watching`, which keeps the closure.
fn reloading_watched(
    database: &Rc<RefCell<Database>>,
    every: Duration,
    on_load: impl FnMut(&App, &str) + 'static,
) -> Writer<Fake> {
    watching(App::new(spec(), LIMITS), database, on_load).reloading(every)
}

/// Counts the loads of `trips`: one in each round.
fn rounds() -> Rc<RefCell<usize>> {
    Rc::new(RefCell::new(0))
}

thread_local! {
    /// What the writer under test reported, line by line.
    static REPORTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn record(line: &str) {
    REPORTED.with_borrow_mut(|lines| lines.push(line.to_owned()));
}

#[test]
fn a_round_swaps_in_the_new_rows() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    let first = database
        .borrow_mut()
        .commit(vec![zone(1, "Bronx"), trip(1, 1, 1, 10)]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(first));
    assert_eq!(count(writer.app(), "trips"), Ok(Value::Int(1)));

    let second = database.borrow_mut().commit(vec![trip(2, 1, 1, 5)]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(second));
    assert_eq!(count(writer.app(), "trips"), Ok(Value::Int(2)));
    assert_eq!(writer.app().applied(), Some(second));
    assert_eq!(
        database.borrow().loads.len(),
        6,
        "two rounds of three tables"
    );
}

/// The asks go to another thread: a round that held the lock of the store
/// would fail the test.
#[test]
fn asks_answer_the_old_store_during_a_round() {
    let database = database();
    let rounds = rounds();
    let seen = Rc::clone(&rounds);
    let mut writer = reloading_watched(&database, SHORT, move |app, table| {
        if table != "trips" {
            return;
        }
        *seen.borrow_mut() += 1;
        if *seen.borrow() == 2 {
            assert_eq!(count_aside(app, "trips"), Ok(Value::Int(1)));
            let status = app.status();
            assert!(status.ready, "{status:?}");
        }
    });
    database
        .borrow_mut()
        .commit(vec![zone(1, "Bronx"), trip(1, 1, 1, 10)]);
    writer.step().unwrap();
    database.borrow_mut().commit(vec![trip(2, 1, 1, 5)]);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert_eq!(*rounds.borrow(), 2);
    assert_eq!(count(writer.app(), "trips"), Ok(Value::Int(2)));
}

#[test]
fn without_reloading_the_writer_never_opens_again() {
    let Harness {
        database,
        mut writer,
    } = setup();
    database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert!(matches!(writer.step().unwrap(), Step::Started(_)));
    for key in 1..=3 {
        thread::sleep(SHORT);
        let lsn = database.borrow_mut().commit(vec![trip(key, 1, 1, 10)]);
        assert_eq!(writer.step().unwrap(), Step::Applied(lsn));
    }
    assert_eq!(database.borrow().loads, ["zones", "trips", "logins"]);
}

/// The round fails in the middle of its load, after it shows the load in
/// the status.
#[test]
fn a_failed_round_keeps_the_served_store() {
    let database = database();
    let failing = Rc::new(RefCell::new(false));
    let (fail, shared) = (Rc::clone(&failing), Rc::clone(&database));
    let mut writer = reloading_watched(&database, SHORT, move |_, table| {
        if table == "zones" && *fail.borrow() {
            shared.borrow_mut().drop_connection = true;
        }
    });
    let first = database
        .borrow_mut()
        .commit(vec![zone(1, "Bronx"), trip(1, 1, 1, 10)]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(first));
    database.borrow_mut().commit(vec![trip(2, 1, 1, 5)]);

    *failing.borrow_mut() = true;
    assert_eq!(writer.step().unwrap(), Step::Kept);
    let app = writer.app().clone();
    assert_eq!(count(&app, "trips"), Ok(Value::Int(1)));
    assert_eq!(app.applied(), Some(first));
    let status = app.status();
    assert!(status.ready, "{status:?}");

    *failing.borrow_mut() = false;
    let second = database.borrow().lsn();
    assert_eq!(writer.step().unwrap(), Step::Reloaded(second));
    assert_eq!(count(&app, "trips"), Ok(Value::Int(2)));
}

#[test]
fn a_failed_first_load_fails_the_writer() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    database.borrow_mut().drop_connection = true;
    assert!(writer.step().is_err());
    assert!(!writer.app().status().ready);
    assert_eq!(count(writer.app(), "trips"), Err(AnswerError::NotReady));
}

/// A reloading writer reports a snapshot where a stream writer reports
/// a stream.
#[test]
fn a_reload_reports_a_snapshot() {
    let Harness { database, writer } = setup();
    let lsn = database.borrow().lsn();
    let mut writer = writer.reporting(record);
    assert_eq!(writer.step().unwrap(), Step::Started(lsn));
    let lines = REPORTED.take();
    let stream = format!("opened a stream at {lsn}; ");
    assert!(lines[0].starts_with(&stream), "{lines:?}");

    let database = crate::common::database();
    let lsn = database.borrow().lsn();
    let mut writer = reloading(&database, SHORT).reporting(record);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(lsn));
    let lines = REPORTED.take();
    let snapshot = format!("opened a snapshot at {lsn}; ");
    assert!(lines[0].starts_with(&snapshot), "{lines:?}");
}

#[test]
fn a_failed_round_reports_the_served_store() {
    let database = database();
    let mut writer = reloading(&database, SHORT).reporting(record);
    let Step::Reloaded(lsn) = writer.step().unwrap() else {
        panic!("not reloaded");
    };
    database.borrow_mut().drop_connection = true;
    REPORTED.take();
    assert_eq!(writer.step().unwrap(), Step::Kept);
    let lines = REPORTED.take();
    let failed = format!("the reload failed, and Straum serves the store at {lsn}: ");
    assert!(
        lines.last().is_some_and(|line| line.starts_with(&failed)),
        "{lines:?}"
    );
}

/// A subscriber since the last swap gets a whole answer, though no commit
/// came between the two rounds.
#[test]
fn two_rounds_at_one_position_publish_a_greater_lsn() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    let first = database
        .borrow_mut()
        .commit(vec![zone(1, "Bronx"), trip(1, 1, 1, 10)]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(first));
    let app = writer.app().clone();
    let by_kind = ask("trips", &["trips"], &["kind"]);
    assert!(matches!(
        app.ask_since(&by_kind, EVERY_ROW, first).unwrap(),
        Since::Same(_)
    ));

    let Step::Reloaded(second) = writer.step().unwrap() else {
        panic!("not reloaded");
    };
    assert!(second > first, "{second} after {first}");
    assert_eq!(app.applied(), Some(second));
    assert!(matches!(
        app.ask_since(&by_kind, EVERY_ROW, first).unwrap(),
        Since::Whole(_)
    ));
}

/// The second round takes longer than the interval, so the third round is
/// due before the second ends, and starts at once.
#[test]
fn an_overrun_starts_the_next_round_at_once() {
    let every = Duration::from_secs(1);
    let database = database();
    let seen = rounds();
    let mut writer = reloading_watched(&database, every, move |_, table| {
        if table == "trips" {
            *seen.borrow_mut() += 1;
            if *seen.borrow() == 2 {
                thread::sleep(every * 3 / 2);
            }
        }
    });
    writer.step().unwrap();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let asked = Instant::now();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let waited = asked.elapsed();
    assert!(waited < every / 2, "{waited:?}");
}

/// The round that reloads, the round that fails and the round after it
/// each wait for the interval after the round before it started.
#[test]
fn rounds_wait_the_interval() {
    let every = Duration::from_secs(1);
    let database = database();
    let mut writer = reloading(&database, every);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let asked = Instant::now();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let waited = asked.elapsed();
    assert!(waited >= every / 2, "{waited:?}");

    database.borrow_mut().drop_connection = true;
    let asked = Instant::now();
    assert_eq!(writer.step().unwrap(), Step::Kept);
    let waited = asked.elapsed();
    assert!(waited >= every / 2, "{waited:?}");

    let asked = Instant::now();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let waited = asked.elapsed();
    assert!(waited >= every / 2, "{waited:?}");
}

#[test]
fn a_stop_between_rounds_ends_the_writer() {
    let database = database();
    let mut writer = reloading(&database, LONG);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    writer.stopper().store(true, Ordering::Relaxed);
    let asked = Instant::now();
    assert_eq!(writer.step().unwrap(), Step::Stopped);
    assert!(asked.elapsed() < LONG / 10, "{:?}", asked.elapsed());
    assert_eq!(database.borrow().loads.len(), 3, "no round ran");
}

#[test]
fn a_stop_when_a_round_is_due_runs_no_round() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    thread::sleep(SHORT * 2);
    writer.stopper().store(true, Ordering::Relaxed);
    assert_eq!(writer.step().unwrap(), Step::Stopped);
    assert_eq!(database.borrow().loads.len(), 3, "no round ran");
}

/// The stop comes from another thread while the writer waits.
#[test]
fn the_lag_grows_between_rounds() {
    let database = database();
    let mut writer = reloading(&database, LONG);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let waited = Duration::from_millis(500);
    let lag = writer.app().status().lag.unwrap();
    assert!(lag < waited, "{lag:?}");

    let stopper = writer.stopper();
    thread::spawn(move || {
        thread::sleep(waited);
        stopper.store(true, Ordering::Relaxed);
    });
    let asked = Instant::now();
    assert_eq!(writer.step().unwrap(), Step::Stopped);
    let returned = asked.elapsed();
    assert!(returned < waited + LONG / 10, "{returned:?}");
    let lag = writer.app().status().lag.unwrap();
    assert!(lag >= waited, "{lag:?}");
}

/// Random writes between rounds, and failed rounds. After each round the
/// answers equal a fresh load of the database at the served LSN. An ask
/// since the LSN of the swap before gets a whole answer.
#[test]
fn reload_answers_equal_a_fresh_store() {
    let (mut reloaded, mut kept) = (0, 0);
    for seed in 0..8 {
        let mut random = Rng(seed);
        let database = database();
        let mut writer = reloading(&database, Duration::ZERO);
        let mut next_key = 0;
        let mut served = None;
        for _ in 0..40 {
            for _ in 0..random.below(4) {
                let transaction = random_writes(&mut random, &database.borrow(), &mut next_key);
                database.borrow_mut().commit(transaction);
            }
            // Not before the first load: its failure ends the writer.
            if served.is_some() && random.chance(15) {
                database.borrow_mut().drop_connection = true;
            }
            let before = served;
            match writer.step().unwrap() {
                Step::Reloaded(lsn) => {
                    assert!(before < Some(lsn), "seed {seed}: {lsn} after {before:?}");
                    served = Some(lsn);
                    reloaded += 1;
                }
                Step::Kept => kept += 1,
                other => panic!("seed {seed}: {other:?}"),
            }
            let lsn = served.unwrap();
            let reference = database.borrow().store_at(&spec(), lsn);
            for _ in 0..4 {
                let ask = random_ask(&mut random);
                let answered = writer.app().ask(&ask).unwrap();
                assert_eq!(answered.applied, lsn);
                let answer = reference.ask(&ask).unwrap();
                assert_eq!(answered.answer, answer, "seed {seed}: {ask:?}");
                if let Some(before) = before
                    && before < lsn
                {
                    let Since::Whole(whole) =
                        writer.app().ask_since(&ask, EVERY_ROW, before).unwrap()
                    else {
                        panic!("seed {seed}: a part since {before}");
                    };
                    assert_eq!(whole.answer, answer, "seed {seed}: {ask:?}");
                }
            }
        }
    }
    assert!(kept > 0, "{kept} kept");
    assert!(reloaded > kept, "{reloaded} reloaded, {kept} kept");
}

/// A mebibyte, for readings of memory.
const MIB: u64 = 1 << 20;

/// Records a reading of `resident` mebibytes, with a limit of `limit`.
fn reading(writer: &Writer<Fake>, resident: u64, limit: Option<u64>) {
    writer.app().memory_readings().record(Memory {
        resident_bytes: resident * MIB,
        limit_bytes: limit.map(|limit| limit * MIB),
    });
}

/// The skip loads nothing, and the next check waits for the interval.
#[test]
fn the_memory_guard_skips_a_round_past_half_the_limit() {
    let every = Duration::from_secs(1);
    let database = database();
    let mut writer = reloading(&database, every).reporting(record);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    reading(&writer, 501, Some(1000));
    REPORTED.take();
    assert_eq!(writer.step().unwrap(), Step::Kept);
    assert_eq!(database.borrow().loads.len(), 3, "no round loaded");
    assert_eq!(
        REPORTED.take(),
        [
            "skipped a reload: two stores need about 1002.0 MiB of resident memory, \
             and the memory limit is 1000.0 MiB"
        ]
    );

    let asked = Instant::now();
    assert_eq!(writer.step().unwrap(), Step::Kept);
    let waited = asked.elapsed();
    assert!(waited >= every / 2, "{waited:?}");
    assert_eq!(database.borrow().loads.len(), 3, "no round loaded");
}

/// Two stores of exactly the limit fit.
#[test]
fn below_half_the_limit_the_round_runs() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    reading(&writer, 500, Some(1000));
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert_eq!(database.borrow().loads.len(), 6, "two loads");
}

#[test]
fn without_a_limit_no_round_is_skipped() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    reading(&writer, 1 << 30, None);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
}

#[test]
fn after_a_round_that_fit_no_round_is_checked() {
    let database = database();
    let mut writer = reloading(&database, SHORT);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    reading(&writer, 900, Some(1000));
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert_eq!(database.borrow().loads.len(), 9, "three loads");
}
