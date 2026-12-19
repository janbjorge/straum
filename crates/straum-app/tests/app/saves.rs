//! The save file of the reload mode (ADR-0027): a start serves a young
//! save, and each swap writes a new one. A start deletes the file in
//! each case. A served store must answer as a fresh load of the
//! database at the saved LSN.

use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use straum_app::{App, Error, Lsn, Memory, Save, SaveError, Saved, Step, Writer};
use straum_domain::{Spec, Store};

use crate::common::{LIMITS, MIB, REPORTED, ask, database, record, spec, trip, zone};
use crate::fake::{Database, Fake, time};

/// The bytes of one piece of an encoded store.
const PIECE: usize = 4_096;

/// What the fake disk holds.
#[derive(Default)]
struct File {
    save: Option<(Save, Vec<Vec<u8>>)>,
    /// A read of the file fails, as of a damaged file.
    damaged: bool,
    /// Each write fails and keeps the old file.
    full: bool,
    /// The pieces that a header read opened, until the store read.
    open: Option<Vec<Vec<u8>>>,
    /// Each delete fails.
    stuck: bool,
    /// The reads of the store.
    reads: usize,
    /// The times that the writer dropped an opened file unread.
    forgets: usize,
}

/// A save file in memory, shared by each writer of a case and the case.
#[derive(Clone, Default)]
struct Disk(Arc<Mutex<File>>);

impl Saved for Disk {
    fn header(&mut self) -> Result<Option<Save>, SaveError> {
        let mut file = self.0.lock().unwrap();
        let Some((save, pieces)) = &file.save else {
            return Ok(None);
        };
        if file.damaged {
            return Err("damaged".into());
        }
        let (save, pieces) = (*save, pieces.clone());
        file.open = Some(pieces);
        Ok(Some(save))
    }

    fn store(&mut self, spec: &Spec) -> Result<Store, SaveError> {
        let mut file = self.0.lock().unwrap();
        file.reads += 1;
        let pieces = file.open.take().ok_or("no file is open")?;
        let pieces = pieces.into_iter().map(Ok::<_, Infallible>);
        Ok(Store::decode(spec.clone(), pieces).map_err(|error| error.to_string())?)
    }

    fn forget(&mut self) {
        let mut file = self.0.lock().unwrap();
        file.forgets += 1;
        file.open = None;
    }

    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError> {
        let mut file = self.0.lock().unwrap();
        if file.full {
            return Err("the disk is full".into());
        }
        let mut pieces = Vec::new();
        store
            .encode(PIECE, |piece| {
                pieces.push(piece.to_vec());
                Ok::<(), Infallible>(())
            })
            .unwrap();
        file.save = Some((*save, pieces));
        file.damaged = false;
        Ok(())
    }

    fn delete(&mut self) -> Result<(), SaveError> {
        let mut file = self.0.lock().unwrap();
        if file.stuck {
            return Err("cannot delete the save file".into());
        }
        file.save = None;
        file.damaged = false;
        Ok(())
    }
}

impl Disk {
    fn save(&self) -> Option<Save> {
        Some(self.0.lock().unwrap().save.as_ref()?.0)
    }
}

/// The asks that each check compares with a fresh load.
fn asks() -> [straum_domain::Ask; 3] {
    [
        ask(
            "trips",
            &["trips", "fare", "fare_max", "riders"],
            &["kind", "zone_id", "borough"],
        ),
        ask("trips", &["trips"], &["bucket", "borough"]),
        ask("logins", &["logins"], &["borough"]),
    ]
}

/// The app answers as a fresh load of the database at `lsn` does.
fn answers_as_loaded(app: &App, database: &Database, lsn: Lsn) {
    let reference = database.store_at(&spec(), lsn);
    for ask in asks() {
        let answered = app.ask(&ask).unwrap();
        assert_eq!(answered.applied, lsn);
        assert_eq!(answered.answer, reference.ask(&ask).unwrap(), "{ask:?}");
    }
}

/// A save file that cannot be deleted stops the start: a serve that
/// fails could repeat at each start.
#[test]
fn a_file_that_cannot_be_deleted_stops_the_start() {
    let database = database();
    let disk = Disk::default();
    saved_once(&database, &disk);
    disk.0.lock().unwrap().stuck = true;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    let error = writer.step().unwrap_err();
    assert!(matches!(error, Error::Save(_)), "{error}");
    assert_eq!(error.to_string(), "cannot delete the save file");
    disk.0.lock().unwrap().stuck = false;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert!(matches!(writer.step(), Ok(Step::Served(_))));
}

/// The reload interval of the tests of a reload save: long, so that
/// no round falls due unless a test asks for one.
const RELOAD_EVERY: Duration = Duration::from_secs(60);

/// A memory limit, and a resident size above half of it, so that two
/// stores do not fit.
const LIMIT: u64 = 1000 * MIB;
const RESIDENT: u64 = 501 * MIB;

/// The loads of one round: one for each of the three tables.
const ONE_ROUND: usize = 3;
const TWO_ROUNDS: usize = 2 * ONE_ROUND;

/// A reloading writer over `database` with a round due each `every`,
/// which saves to `disk`.
fn reloading_saved(database: &Rc<RefCell<Database>>, disk: &Disk, every: Duration) -> Writer<Fake> {
    Writer::new(App::new(spec(), LIMITS), Fake::new(database))
        .reloading(every, Some(Box::new(disk.clone())))
}

/// A commit, then a first writer that loads it and saves the store.
/// Gives the position of the save.
fn saved_once(database: &Rc<RefCell<Database>>, disk: &Disk) -> Lsn {
    let lsn = database
        .borrow_mut()
        .commit(vec![zone(1, "Bronx"), trip(1, 1, 1, 10)]);
    let mut writer = reloading_saved(database, disk, RELOAD_EVERY);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(lsn));
    lsn
}

/// A save that `serve` accepts, whose store does not decode: the start
/// says so and loads in full.
#[test]
fn a_reload_save_whose_store_does_not_decode_loads_in_full() {
    let database = database();
    let disk = Disk::default();
    saved_once(&database, &disk);
    disk.0.lock().unwrap().save.as_mut().unwrap().1 = vec![vec![1, 2, 3]];
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY).reporting(record);
    REPORTED.take();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert_eq!(database.borrow().loads.len(), TWO_ROUNDS);
    let reported = REPORTED.take();
    assert!(
        reported[0].starts_with("cannot use the save file: "),
        "{reported:?}"
    );
    assert_eq!(
        reported[1],
        "loads each table in full: no save file reads whole"
    );
}

/// A header that cannot be read, as of a damaged file or of another
/// version, counts as no file: the start says why and loads in full.
#[test]
fn a_header_that_cannot_be_read_loads_in_full() {
    let database = database();
    let disk = Disk::default();
    saved_once(&database, &disk);
    disk.0.lock().unwrap().damaged = true;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY).reporting(record);
    REPORTED.take();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert_eq!(database.borrow().loads.len(), TWO_ROUNDS);
    let reported = REPORTED.take();
    assert_eq!(reported[0], "cannot use the save file: damaged");
    assert_eq!(
        reported[1],
        "loads each table in full: no save file reads whole"
    );
}

/// A header that `serve` refuses never decodes the store, and the writer
/// drops the file that it opened.
#[test]
fn a_refused_header_never_reads_the_store() {
    let database = database();
    let disk = Disk::default();
    saved_once(&database, &disk);
    let forgets = disk.0.lock().unwrap().forgets;
    database.borrow_mut().origin.timeline += 1;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let file = disk.0.lock().unwrap();
    assert_eq!(file.reads, 0);
    assert_eq!(file.forgets, forgets + 1);
}

/// A header that `serve` accepts reads the store once.
#[test]
fn an_accepted_header_reads_the_store_once() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert_eq!(writer.step().unwrap(), Step::Served(lsn));
    assert_eq!(disk.0.lock().unwrap().reads, 1);
}

#[test]
fn a_young_reload_save_serves_before_any_round() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    let save = disk.save().unwrap();
    assert_eq!(save.origin, database.borrow().origin);
    database.borrow_mut().clock = Duration::from_secs(59);
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert_eq!(writer.step().unwrap(), Step::Served(lsn));
    assert_eq!(
        database.borrow().loads.len(),
        ONE_ROUND,
        "only the first writer loads"
    );
    answers_as_loaded(writer.app(), &database.borrow(), lsn);
}

#[test]
fn a_reload_save_as_old_as_the_interval_loads_in_full() {
    let database = database();
    let disk = Disk::default();
    saved_once(&database, &disk);
    database.borrow_mut().clock = RELOAD_EVERY;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    assert_eq!(database.borrow().loads.len(), TWO_ROUNDS, "two loads");
}

#[test]
fn the_lag_after_a_serve_is_the_age_of_the_save() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    let age = Duration::from_secs(30);
    database.borrow_mut().clock = age;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert_eq!(writer.step().unwrap(), Step::Served(lsn));
    let lag = writer.app().status().lag.unwrap();
    assert!(lag >= age, "{lag:?}");
    assert!(lag < age + Duration::from_secs(5), "{lag:?}");
}

/// The save is 9 s old and the interval is 10 s: the round falls due
/// about 1 s after the serve, not at once and not 10 s after it.
#[test]
fn the_first_round_after_a_serve_is_due_one_interval_after_the_snapshot() {
    let every = Duration::from_secs(10);
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    database.borrow_mut().clock = Duration::from_secs(9);
    let mut writer = reloading_saved(&database, &disk, every);
    assert_eq!(writer.step().unwrap(), Step::Served(lsn));
    let asked = Instant::now();
    assert!(matches!(writer.step().unwrap(), Step::Reloaded(_)));
    let waited = asked.elapsed();
    assert!(waited >= Duration::from_millis(500), "{waited:?}");
    assert!(waited < every / 2, "{waited:?}");
}

#[test]
fn each_swap_of_a_reload_saves_with_its_snapshot_time() {
    let database = database();
    let disk = Disk::default();
    let mut writer = reloading_saved(&database, &disk, Duration::ZERO);
    for seconds in [0, 7] {
        let clock = Duration::from_secs(seconds);
        database.borrow_mut().clock = clock;
        let lsn = database
            .borrow_mut()
            .commit(vec![zone(seconds.cast_signed(), "Bronx")]);
        assert_eq!(writer.step().unwrap(), Step::Reloaded(lsn));
        let save = disk.save().unwrap();
        assert_eq!(save.lsn, lsn);
        assert_eq!(save.taken, Some(time(lsn) + clock));
    }
}

#[test]
fn a_failed_reload_save_keeps_serving_and_the_next_swap_saves() {
    let database = database();
    let disk = Disk::default();
    let mut writer = reloading_saved(&database, &disk, Duration::ZERO);
    let first = database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(first));
    disk.0.lock().unwrap().full = true;
    let second = database.borrow_mut().commit(vec![zone(2, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(second));
    assert_eq!(disk.save().unwrap().lsn, first);
    answers_as_loaded(writer.app(), &database.borrow(), second);
    disk.0.lock().unwrap().full = false;
    let third = database.borrow_mut().commit(vec![zone(3, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(third));
    assert_eq!(disk.save().unwrap().lsn, third);
}

#[test]
fn a_second_restart_before_the_next_swap_serves_the_save() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    let save = disk.save();
    for _ in 0..2 {
        let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
        assert_eq!(writer.step().unwrap(), Step::Served(lsn));
        assert_eq!(disk.save(), save, "the serve writes the save again");
    }
}

#[test]
fn an_origin_that_cannot_be_read_fails_a_reload_start() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    database.borrow_mut().drop_connection = true;
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert_eq!(writer.step().unwrap_err().to_string(), "connection dropped");
    assert_eq!(disk.save().unwrap().lsn, lsn, "the file stays");
    let mut writer = reloading_saved(&database, &disk, RELOAD_EVERY);
    assert_eq!(writer.step().unwrap(), Step::Served(lsn));
}

/// A serve is no round that fits, so the memory guard checks the next
/// round.
#[test]
fn the_memory_guard_checks_the_first_round_after_a_serve() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    let mut writer = reloading_saved(&database, &disk, Duration::from_secs(1));
    assert_eq!(writer.step().unwrap(), Step::Served(lsn));
    writer.app().memory_readings().record(Memory {
        resident_bytes: RESIDENT,
        limit_bytes: Some(LIMIT),
    });
    assert_eq!(writer.step().unwrap(), Step::Kept);
    assert_eq!(database.borrow().loads.len(), ONE_ROUND, "no round loaded");
}
