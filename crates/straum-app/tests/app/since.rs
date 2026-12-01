//! `App::ask_since`: an ask that no commit since an LSN touched has the
//! answer that it had there, and reads no cell. Any doubt runs the ask in
//! full: a touched bucket of its range, or a commit that the app forgot.

use straum_app::{App, Since, Step};
use straum_domain::{Ask, Start, Window};

use crate::common::{DAY, Harness, ask, insert, int, login, setup, text, trip, zone};

/// Every row of an answer.
const EVERY_ROW: Window = Window {
    start: Start::FromFirst(0),
    count: usize::MAX,
};

/// How many of the last commits the app keeps what each touched.
const TOUCHED_COMMITS: i64 = 1_024;

/// The trips by kind on day `day` of the range.
fn trips_on(day: i64) -> Ask {
    let mut ask = ask("trips", &["trips"], &["kind"]);
    ask.from = Some(day * DAY);
    ask.to = Some((day + 1) * DAY);
    ask
}

/// Whether `ask` since `since` is the same at `applied`.
fn same(app: &App, ask: &Ask, since: straum_app::Lsn, applied: straum_app::Lsn) -> bool {
    match app.ask_since(ask, EVERY_ROW, since).unwrap() {
        Since::Same(at) => {
            assert_eq!(at, applied);
            true
        }
        Since::Whole(answered) => {
            assert_eq!(answered.applied, applied);
            false
        }
    }
}

/// A commit of logins touches no trips, and a commit of a trip touches
/// only its bucket. Since the LSN that the app applied, every ask is the
/// same.
#[test]
fn an_ask_of_what_no_commit_touched_is_the_same() {
    let Harness {
        database,
        mut writer,
    } = setup();
    database
        .borrow_mut()
        .commit(vec![zone(1, "Bronx"), trip(1, 1, 1, 10)]);
    let Step::Started(start) = writer.step().unwrap() else {
        panic!("not started");
    };
    let app = writer.app().clone();
    let logged_in = database.borrow_mut().commit(vec![login(1, 1)]);
    writer.step().unwrap();
    assert!(same(&app, &trips_on(0), start, logged_in));
    assert!(!same(
        &app,
        &ask("logins", &["logins"], &[]),
        start,
        logged_in
    ));
    let next_day = vec![int(DAY), int(1), int(1), int(5), text("bo")];
    let tripped = database
        .borrow_mut()
        .commit(vec![insert("trips", 2, next_day)]);
    writer.step().unwrap();
    assert!(same(&app, &trips_on(0), start, tripped));
    assert!(!same(&app, &trips_on(1), logged_in, tripped));
    assert!(same(&app, &trips_on(1), tripped, tripped));
}

/// A trip touches its bucket in each later ask since an LSN before it,
/// though a commit after it touched none of the trips.
#[test]
fn an_ask_of_a_touched_bucket_runs_in_full() {
    let Harness {
        database,
        mut writer,
    } = setup();
    let Step::Started(start) = writer.step().unwrap() else {
        panic!("not started");
    };
    let app = writer.app().clone();
    let tripped = database.borrow_mut().commit(vec![trip(1, 1, 1, 10)]);
    let logged_in = database.borrow_mut().commit(vec![login(1, 1)]);
    while app.applied() != Some(logged_in) {
        writer.step().unwrap();
    }
    assert!(!same(&app, &trips_on(0), start, logged_in));
    assert!(same(&app, &trips_on(0), tripped, logged_in));
    assert!(same(&app, &trips_on(1), start, logged_in));
}

/// The app keeps what the last 1024 commits touched. An ask since an LSN
/// before them runs in full, as a commit that it forgot can have touched
/// the ask.
#[test]
fn an_ask_since_a_commit_that_the_app_forgot_runs_in_full() {
    let Harness {
        database,
        mut writer,
    } = setup();
    let Step::Started(start) = writer.step().unwrap() else {
        panic!("not started");
    };
    let app = writer.app().clone();
    let tripped = database.borrow_mut().commit(vec![trip(1, 1, 1, 10)]);
    let mut last = tripped;
    for key in 0..TOUCHED_COMMITS {
        last = database.borrow_mut().commit(vec![login(key, 1)]);
    }
    while app.applied() != Some(last) {
        writer.step().unwrap();
    }
    assert!(!same(&app, &trips_on(0), start, last));
    assert!(same(&app, &trips_on(0), tripped, last));
}
