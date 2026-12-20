//! `App::ask_since`: an ask that no commit since an LSN touched has the
//! answer that it had there, and reads no cell. An ask by the bucket reads
//! only the spans of the touched buckets. Any doubt runs the ask in full:
//! a touched bucket of an ask with no time key or an open end, a dim
//! change, or a commit that the app forgot.

use std::ops::Range;

use straum_app::{App, Since, Step};
use straum_domain::{Ask, Start, Window};

use crate::common::{
    AskEveryRow, DAY, EVERY_ROW, Harness, ask, insert, int, login, merged, setup, text, trip,
    update, zone,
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
    match app
        .ask_since_within(ask, EVERY_ROW, since, &mut |_| true)
        .unwrap()
    {
        Since::Same(at) => {
            assert_eq!(at, applied);
            true
        }
        Since::Part { part, .. } | Since::Whole(part) => {
            assert_eq!(part.applied, applied);
            false
        }
    }
}

/// A trip touches only the bucket of its hour. An ask by the bucket since
/// an LSN before it reads only that span. Its part, merged into the
/// answer at that LSN, is the answer. A window that cuts the part, an
/// open end, and a zone that the view joins, run the ask in full.
#[test]
fn an_ask_by_the_bucket_reads_only_the_touched_spans() {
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
    let by_hour = ask("trips", &["trips"], &["bucket", "kind"]);
    let before = app.ask(&by_hour).unwrap().answer;
    let hour = DAY + 3_600;
    let later = vec![int(hour), int(2), int(1), int(5), text("bo")];
    let tripped = database
        .borrow_mut()
        .commit(vec![insert("trips", 2, later)]);
    writer.step().unwrap();
    let Since::Part { part, spans } =
        (app.ask_since_within(&by_hour, EVERY_ROW, start, &mut |_| true)).unwrap()
    else {
        panic!("a trip touches one bucket");
    };
    let end = hour + 3_600;
    assert_eq!(spans, vec![Range { start: hour, end }]);
    assert_eq!(part.applied, tripped);
    assert_eq!(part.answer.rows.len(), 1);
    let now = app.ask(&by_hour).unwrap().answer;
    assert_eq!(merged(&before, &part.answer, &spans), now);
    // A window that cuts the rows of the part reads the whole ask.
    let none = Window {
        start: Start::FromFirst(0),
        count: 0,
    };
    let cut = app
        .ask_since_within(&by_hour, none, start, &mut |_| true)
        .unwrap();
    assert!(matches!(cut, Since::Whole(_)));
    let mut open = by_hour.clone();
    open.to = None;
    assert!(matches!(
        app.ask_since_within(&open, EVERY_ROW, start, &mut |_| true)
            .unwrap(),
        Since::Whole(_)
    ));
    database
        .borrow_mut()
        .commit(vec![update("zones", 1, vec![int(1), text("Queens")])]);
    writer.step().unwrap();
    assert!(matches!(
        app.ask_since_within(&by_hour, EVERY_ROW, tripped, &mut |_| true)
            .unwrap(),
        Since::Whole(_)
    ));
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
