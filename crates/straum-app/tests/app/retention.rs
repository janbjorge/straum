//! Retention through the writer: the store is advanced to the snapshot's
//! time before any table loads, and to each commit's time before its
//! changes, so a row older than the horizon never makes an hour cell and
//! asks past it are refused. The fake's clock is set ten days on, so the
//! horizons fall among the rows.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use straum_app::{AnswerError, App, HeldKept, Step, Writer};
use straum_domain::{AnswerRow, Ask, AskError, AskKey, Spec, Start, Store, Value, Width, Window};

use crate::common::{AskEveryRow, DAY, LIMITS, database, insert, int, row};
use crate::fake::{Fake, Write, id};

/// Seconds in an hour.
const HOUR: i64 = 3_600;

/// Trips by kind, hours kept a day, days for good.
const SPEC: &str = "
CREATE VIEW trips AS
SELECT buckets(t.at, keep('1 hour', '1 day'), '1 day') AS bucket,
       t.kind AS kind,
       count(*) AS trips
FROM public.trips AS t
GROUP BY 1, 2;
";

fn spec() -> Spec {
    straum_notation::parse(SPEC).unwrap()
}

/// A trip of kind 1 at `at`, `[at, kind]`.
fn trip_at(key: i64, at: i64) -> Write {
    insert("trips", key, vec![int(at), int(1)])
}

/// Days from a clock's start: the fake's clock runs that far past its
/// LSN's seconds.
fn days(count: u64) -> Duration {
    Duration::from_secs(count * 86_400)
}

/// The trips by the view's time at `seconds`, over `from..to`.
fn by_width(seconds: u32, from: i64, to: i64) -> Ask {
    let key = if seconds == 3_600 {
        AskKey::Key(id("bucket"))
    } else {
        AskKey::WiderBucket {
            name: id("bucket"),
            width: Width { seconds },
        }
    };
    Ask {
        view: id("trips"),
        measures: vec![id("trips")],
        keys: vec![key],
        filter: Vec::new(),
        having: Vec::new(),
        from: Some(from),
        to: Some(to),
        bounded: None,
        bound_zone: straum_domain::BoundZone::Utc,
    }
}

fn by_hour(from: i64, to: i64) -> Ask {
    by_width(3_600, from, to)
}

fn by_day(from: i64, to: i64) -> Ask {
    by_width(86_400, from, to)
}

/// The refusal of an hour ask before `kept_from`.
fn past(kept_from: i64) -> Vec<AskError> {
    vec![AskError::PastRetention {
        width: Width { seconds: 3_600 },
        kept_from,
    }]
}

/// What the app refuses `ask` for; an answer fails the test.
fn refusal(app: &App, ask: &Ask) -> Vec<AskError> {
    match app.ask(ask) {
        Err(AnswerError::Invalid(errors)) => errors,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn rows(app: &App, ask: &Ask) -> Vec<AnswerRow> {
    app.ask(ask).unwrap().answer.rows
}

/// Cells the store holds at each width: hours, then days.
fn width_cells(app: &App) -> Vec<usize> {
    app.held().unwrap().views[0].cells.clone()
}

fn writer_of(fake: Fake) -> Writer<Fake> {
    Writer::new(App::new(spec(), LIMITS), fake)
}

/// The snapshot is taken ten days on: hours are kept from day nine. The
/// store each load fills already refuses the hours of day two, and the
/// trip there makes no hour cell, though days count it.
#[test]
fn the_store_is_advanced_to_the_snapshot_before_the_load() {
    let database = database();
    database.borrow_mut().commit(vec![
        trip_at(1, 2 * DAY + 600),
        trip_at(2, 9 * DAY + 2 * HOUR),
    ]);
    database.borrow_mut().clock = days(10);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut fake = Fake::new(&database);
    let record = Rc::clone(&seen);
    fake.before_load = Some(Box::new(move |store: &Store| {
        let old = by_hour(2 * DAY, 3 * DAY);
        record.borrow_mut().push(store.ask(&old).err());
    }));
    let mut writer = writer_of(fake);
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    assert_eq!(*seen.borrow(), [Some(past(9 * DAY))]);
    let app = writer.app();
    assert_eq!(refusal(app, &by_hour(2 * DAY, 3 * DAY)), past(9 * DAY));
    assert_eq!(width_cells(app), [1, 2]);
    assert_eq!(
        rows(app, &by_day(0, 10 * DAY)),
        [row(int(2 * DAY), 1), row(int(9 * DAY), 1)]
    );
    assert_eq!(
        rows(app, &by_hour(9 * DAY, 10 * DAY)),
        [row(int(9 * DAY + 2 * HOUR), 1)]
    );
}

/// The snapshot two days on keeps hours from day one; a commit ten days
/// on moves that to day nine before its trips go in, so its trip of day
/// three makes no hour cell. A later commit stamped earlier moves nothing
/// back.
#[test]
fn the_store_is_advanced_to_each_commit_s_time_before_its_changes() {
    let database = database();
    database.borrow_mut().clock = days(2);
    let mut writer = writer_of(Fake::new(&database));
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    let app = writer.app().clone();
    assert_eq!(refusal(&app, &by_hour(0, DAY)), past(DAY));
    assert!(app.ask(&by_hour(DAY, 3 * DAY)).is_ok());
    database.borrow_mut().clock = days(10);
    database.borrow_mut().commit(vec![
        trip_at(1, 3 * DAY + 600),
        trip_at(2, 9 * DAY + 2 * HOUR),
    ]);
    assert!(matches!(writer.step(), Ok(Step::Applied(_))));
    assert_eq!(refusal(&app, &by_hour(3 * DAY, 4 * DAY)), past(9 * DAY));
    assert_eq!(width_cells(&app), [1, 2]);
    assert_eq!(
        rows(&app, &by_day(0, 10 * DAY)),
        [row(int(3 * DAY), 1), row(int(9 * DAY), 1)]
    );
    database.borrow_mut().clock = days(5);
    database
        .borrow_mut()
        .commit(vec![trip_at(3, 8 * DAY + HOUR)]);
    assert!(matches!(writer.step(), Ok(Step::Applied(_))));
    assert_eq!(refusal(&app, &by_hour(8 * DAY, 9 * DAY)), past(9 * DAY));
    assert_eq!(width_cells(&app), [1, 3]);
    assert_eq!(
        rows(&app, &by_day(0, 10 * DAY)),
        [
            row(int(3 * DAY), 1),
            row(int(8 * DAY), 1),
            row(int(9 * DAY), 1)
        ]
    );
}

/// The held view names the hour kept a day and its horizon, and its
/// range runs from the first day held, though the hour there is gone.
#[test]
fn the_held_view_names_each_kept_width_and_its_horizon() {
    let database = database();
    database.borrow_mut().commit(vec![
        trip_at(1, 2 * DAY + 600),
        trip_at(2, 9 * DAY + 2 * HOUR),
    ]);
    database.borrow_mut().clock = days(10);
    let mut writer = writer_of(Fake::new(&database));
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    let view = writer.app().held().unwrap().views.remove(0);
    let kept = HeldKept {
        width: Width { seconds: 3_600 },
        kept_for: Width { seconds: 86_400 },
        kept_from: Some(9 * DAY),
    };
    assert_eq!(view.kept, [kept]);
    assert_eq!(view.range, Some(2 * DAY..9 * DAY + 3 * HOUR));
}

/// A view's rows start at the horizon of its own width once the store is
/// advanced: an open start would read the dropped hours, and is refused.
#[test]
fn the_rows_start_at_the_horizon_of_the_view_s_width() {
    let database = database();
    database.borrow_mut().commit(vec![
        trip_at(1, 2 * DAY + 600),
        trip_at(2, 9 * DAY + 2 * HOUR),
    ]);
    database.borrow_mut().clock = days(10);
    let mut writer = writer_of(Fake::new(&database));
    let all = Window {
        start: Start::FromFirst(0),
        count: usize::MAX,
    };
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    let app = writer.app();
    let hour = AnswerRow {
        keys: vec![int(9 * DAY + 2 * HOUR), int(1)],
        values: vec![Value::Int(1)],
    };
    assert_eq!(
        app.rows("trips", all)
            .unwrap()
            .map(|answered| answered.answer.rows),
        Ok(vec![hour])
    );
    let open = Ask {
        from: None,
        to: None,
        ..by_hour(0, 0)
    };
    assert_eq!(refusal(app, &open), past(9 * DAY));
}

/// The rows ask reads the horizon and answers under one lock, so no commit
/// moves the horizon between the two. Here each commit moves the horizon
/// one day while askers read the rows. After each commit the test waits
/// for an answer, so each commit meets a read. No answer is a refusal.
#[test]
fn the_rows_are_not_refused_while_the_horizon_moves() {
    const COMMITS: u64 = 300;
    let database = database();
    let mut writer = writer_of(Fake::new(&database));
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    let app = writer.app().clone();
    let (done, answers) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let askers: Vec<_> = (0..4)
        .map(|_| {
            let (app, done, answers) = (app.clone(), Arc::clone(&done), Arc::clone(&answers));
            thread::spawn(move || {
                let all = Window {
                    start: Start::FromFirst(0),
                    count: usize::MAX,
                };
                let mut refused = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    if let Err(error) = app.rows("trips", all).unwrap() {
                        refused.push(error);
                    }
                    answers.fetch_add(1, Ordering::Relaxed);
                }
                refused
            })
        })
        .collect();
    for day in 1..=COMMITS {
        database.borrow_mut().clock = days(day);
        database.borrow_mut().commit(vec![trip_at(
            day.cast_signed(),
            (day * 86_400).cast_signed(),
        )]);
        assert!(matches!(writer.step(), Ok(Step::Applied(_))));
        let seen = answers.load(Ordering::Relaxed);
        while answers.load(Ordering::Relaxed) == seen {
            thread::yield_now();
        }
    }
    done.store(true, Ordering::Relaxed);
    let refused: Vec<_> = askers
        .into_iter()
        .flat_map(|asker| asker.join().unwrap())
        .collect();
    assert_eq!(refused.len(), 0, "{:?}", refused.first());
}

/// The lines the writer reported, for the test of the future commit.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn keep_line(line: &str) {
    LINES.lock().unwrap().push(line.to_owned());
}

/// Where the horizon of the hours is, or `None` before the first advance.
fn hour_horizon(app: &App) -> Option<i64> {
    app.held().unwrap().views[0].kept[0].kept_from
}

/// A commit stamped far past the clock of Straum must not move the
/// horizon: it never moves back, so one such commit would drop every
/// bucket kept for a time until a restart. A later commit of a normal
/// time moves it on, and the writer says that it ignored the time.
#[test]
fn a_commit_far_in_the_future_does_not_move_the_horizon() {
    let database = database();
    database.borrow_mut().clock = days(10);
    let mut writer = writer_of(Fake::new(&database)).reporting(keep_line);
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    let app = writer.app().clone();
    assert_eq!(hour_horizon(&app), Some(9 * DAY));
    database.borrow_mut().clock = days(11);
    database
        .borrow_mut()
        .commit(vec![trip_at(1, 10 * DAY + HOUR)]);
    assert!(matches!(writer.step(), Ok(Step::Applied(_))));
    assert_eq!(hour_horizon(&app), Some(10 * DAY));
    // About 274 years on.
    database.borrow_mut().clock = days(100_000);
    database
        .borrow_mut()
        .commit(vec![trip_at(2, 10 * DAY + 2 * HOUR)]);
    assert!(matches!(writer.step(), Ok(Step::Applied(_))));
    assert_eq!(hour_horizon(&app), Some(10 * DAY));
    assert!(app.ask(&by_hour(10 * DAY, 11 * DAY)).is_ok());
    assert_eq!(
        rows(&app, &by_hour(10 * DAY, 11 * DAY)),
        [
            row(int(10 * DAY + HOUR), 1),
            row(int(10 * DAY + 2 * HOUR), 1)
        ]
    );
    let said = LINES
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.contains("ahead of the clock"))
        .count();
    assert_eq!(said, 1);
    database.borrow_mut().clock = days(12);
    database
        .borrow_mut()
        .commit(vec![trip_at(3, 11 * DAY + HOUR)]);
    assert!(matches!(writer.step(), Ok(Step::Applied(_))));
    assert_eq!(hour_horizon(&app), Some(11 * DAY));
}

/// A snapshot taken far past the clock of Straum must not move the
/// horizon either. Else a server clock more than a day ahead drops the
/// hours of the last days at each start. A snapshot of a normal time
/// moves it.
#[test]
fn a_snapshot_far_in_the_future_does_not_move_the_horizon() {
    // About 274 years on, then ten days on.
    for (clock, horizon) in [(days(100_000), None), (days(10), Some(9 * DAY))] {
        let database = database();
        database
            .borrow_mut()
            .commit(vec![trip_at(1, 2 * DAY + 600)]);
        database.borrow_mut().clock = clock;
        let mut writer = writer_of(Fake::new(&database));
        assert!(matches!(writer.step(), Ok(Step::Started(_))));
        let app = writer.app();
        assert_eq!(hour_horizon(app), horizon);
        let hours = app.ask(&by_hour(2 * DAY, 3 * DAY));
        assert_eq!(hours.is_ok(), horizon.is_none(), "{hours:?}");
    }
}
