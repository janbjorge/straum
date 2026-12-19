//! The save file against a reference (ADR-0027). Random writes, restarts,
//! removed WAL, a changed schema, damaged files and failed saves. A
//! start must resume exactly when the reference rules allow it, and
//! delete the file in each case. Each step must answer as a fresh load
//! of the database at the same LSN. Each file must hold the store at its
//! LSN, with the redo point that the stream gave.

use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use straum_app::{App, Error, Lsn, Memory, Save, SaveError, Saved, Step, Writer};
use straum_domain::{Spec, Store};

use crate::common::{BOROUGHS, LIMITS, ask, database, spec, trip, zone};
use crate::fake::{Database, Fake, time};
use crate::random::{Rng, random_writes};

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
        let pieces = file.open.take().ok_or("no file is open")?;
        let pieces = pieces.into_iter().map(Ok::<_, Infallible>);
        Ok(Store::decode(spec.clone(), pieces).map_err(|error| error.to_string())?)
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

/// A new writer over the database that saves at each step.
fn saving(database: &std::rc::Rc<std::cell::RefCell<Database>>, disk: &Disk) -> Writer<Fake> {
    let writer = Writer::new(App::new(spec(), LIMITS), Fake::new(database));
    writer.saving(Box::new(disk.clone()), Duration::ZERO)
}

/// What the rules of ADR-0027 do with `disk` now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rules {
    /// No file, or one that `decide` refuses: a full load.
    Load,
    /// A resume that the server refuses, as it removed the WAL from the
    /// redo point: then a full load.
    Removed,
    Resume,
}

fn rules(disk: &Disk, database: &Database) -> Rules {
    let file = disk.0.lock().unwrap();
    match &file.save {
        Some((save, _)) if !file.damaged && save.origin == database.origin => {
            if save.redo < database.removed {
                Rules::Removed
            } else {
                Rules::Resume
            }
        }
        _ => Rules::Load,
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

/// The file holds the store at its LSN, the redo point that the fake
/// stream gives for it, and the origin of the database.
fn file_as_saved(disk: &Disk, database: &Database, applied: Lsn) {
    let Some(save) = disk.save() else {
        return;
    };
    assert!(save.lsn <= applied, "{save:?} after {applied}");
    assert_eq!(save.redo, Lsn(save.lsn.0 - 10));
    let file = disk.0.lock().unwrap();
    let pieces = file.save.iter().flat_map(|(_, pieces)| pieces.clone());
    let store = Store::decode(spec(), pieces.map(Ok::<_, Infallible>)).unwrap();
    let reference = database.store_at(&spec(), save.lsn);
    for ask in asks() {
        assert_eq!(store.ask(&ask).unwrap(), reference.ask(&ask).unwrap());
    }
}

#[derive(Debug, Default)]
struct Seen {
    resumed: usize,
    /// Starts with a file that the rules refuse.
    refused: usize,
    /// Starts that tried a resume and found the WAL removed.
    removed: usize,
    saves: usize,
    failed: usize,
}

/// One step of `writer`, checked against the rules and a fresh load.
/// Returns the LSN it reached, or `None` after a failure.
fn checked_step(
    writer: &mut Writer<Fake>,
    database: &std::rc::Rc<std::cell::RefCell<Database>>,
    disk: &Disk,
    tally: &mut Seen,
) -> Option<Lsn> {
    let rules = rules(disk, &database.borrow());
    let before = disk.save();
    let resumes_before = database.borrow().resumes;
    let lsn = match writer.step() {
        Ok(Step::Resumed(lsn)) => {
            assert_eq!(rules, Rules::Resume);
            assert_eq!(disk.save(), None, "a resume keeps the file");
            // Not ready until the stream reaches where the server stood.
            assert_eq!(lsn, database.borrow().lsn());
            tally.resumed += 1;
            lsn
        }
        Ok(Step::Started(lsn)) => {
            assert_eq!(database.borrow().resumes, resumes_before);
            assert_eq!(disk.save(), None, "a load keeps the file");
            assert_ne!(rules, Rules::Resume);
            if rules == Rules::Removed {
                tally.removed += 1;
            } else if before.is_some() {
                tally.refused += 1;
            }
            lsn
        }
        Ok(Step::Applied(lsn)) => {
            tally.saves += usize::from(disk.save() != before);
            lsn
        }
        Ok(Step::Stopped) => panic!("nothing stops the writer"),
        Ok(Step::Reloaded(_) | Step::Served(_) | Step::Kept) => panic!("nothing reloads"),
        Err(error) => {
            assert!(!matches!(error, Error::Save(_)), "{error}");
            tally.failed += 1;
            return None;
        }
    };
    answers_as_loaded(writer.app(), &database.borrow(), lsn);
    file_as_saved(disk, &database.borrow(), lsn);
    Some(lsn)
}

/// Changes what the next start finds, at random. True for a crash: then
/// a new writer takes the place of the old one.
fn upset(random: &mut Rng, database: &mut Database, disk: &Disk) -> bool {
    if random.chance(4) {
        database.removed = database.lsn();
    }
    if random.chance(3) {
        database.origin.schema[0] ^= 1;
    }
    if random.chance(10) {
        database.no_redo = !database.no_redo;
    }
    if random.chance(3) {
        database.drop_connection = true;
    }
    let mut file = disk.0.lock().unwrap();
    file.damaged |= random.chance(3);
    file.full = random.chance(5);
    random.chance(8)
}

fn case(seed: u64, tally: &mut Seen) {
    let mut random = Rng(seed);
    let database = database();
    let mut zones = Vec::new();
    for key in 1..=6 {
        zones.push(zone(key, BOROUGHS[usize::try_from(key).unwrap() % 3]));
    }
    database.borrow_mut().commit(zones);
    let disk = Disk::default();
    let mut writer = saving(&database, &disk);
    let mut next_key = 0;
    let mut position = None;
    for _ in 0..80 {
        for _ in 0..random.below(3) {
            let transaction = random_writes(&mut random, &database.borrow(), &mut next_key);
            database.borrow_mut().commit(transaction);
        }
        if upset(&mut random, &mut database.borrow_mut(), &disk) {
            // A crash: the file stays for the next writer.
            writer = saving(&database, &disk);
            position = None;
        }
        let latest = database.borrow().lsn();
        let mut steps = 0;
        while position != Some(latest) {
            steps += 1;
            assert!(steps < 100, "seed {seed}: stuck");
            position = checked_step(&mut writer, &database, &disk, tally);
            if position.is_none() {
                writer = saving(&database, &disk);
            }
        }
    }
}

/// A save file that cannot be deleted stops the start: a resume that
/// fails could repeat at each start.
#[test]
fn a_file_that_cannot_be_deleted_stops_the_start() {
    let database = database();
    let disk = Disk::default();
    disk.0.lock().unwrap().stuck = true;
    let mut writer = saving(&database, &disk);
    let error = writer.step().unwrap_err();
    assert!(matches!(error, Error::Save(_)), "{error}");
    assert_eq!(error.to_string(), "cannot delete the save file");
    disk.0.lock().unwrap().stuck = false;
    let mut writer = saving(&database, &disk);
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
}

/// A save waits for a redo point from the stream, and then saves the
/// store at the applied LSN.
#[test]
fn a_save_waits_for_a_redo_point() {
    let database = database();
    database.borrow_mut().no_redo = true;
    let disk = Disk::default();
    let mut writer = saving(&database, &disk);
    let started = database.borrow().lsn();
    assert_eq!(writer.step().unwrap(), Step::Started(started));
    let first = database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Applied(first));
    assert_eq!(disk.save(), None);
    database.borrow_mut().no_redo = false;
    let second = database.borrow_mut().commit(vec![zone(2, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Applied(second));
    // The save comes before the commit that the step applies.
    let save = disk.save().unwrap();
    assert_eq!((save.lsn, save.redo), (first, Lsn(first.0 - 10)));
    assert_eq!(save.origin, database.borrow().origin);
}

/// No save comes before its interval has passed.
#[test]
fn a_save_waits_for_its_interval() {
    let database = database();
    let disk = Disk::default();
    let writer = Writer::new(App::new(spec(), LIMITS), Fake::new(&database));
    let mut writer = writer.saving(Box::new(disk.clone()), Duration::from_secs(3_600));
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    let lsn = database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Applied(lsn));
    assert_eq!(disk.save(), None);
}

/// A writer that saves each hour, and its first step, a full load.
fn saving_each_hour(database: &Rc<RefCell<Database>>, disk: &Disk) -> Writer<Fake> {
    let writer = Writer::new(App::new(spec(), LIMITS), Fake::new(database));
    let mut writer = writer.saving(Box::new(disk.clone()), Duration::from_secs(3_600));
    assert!(matches!(writer.step(), Ok(Step::Started(_))));
    writer
}

/// A clean stop saves the store at the last commit applied, before the
/// interval has passed, and then the writer applies nothing more.
#[test]
fn a_stop_saves_the_latest_applied_state() {
    let database = database();
    let disk = Disk::default();
    let mut writer = saving_each_hour(&database, &disk);
    let lsn = database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Applied(lsn));
    assert_eq!(disk.save(), None);
    // Queued, and not applied: the stop takes no more commits.
    database.borrow_mut().commit(vec![zone(2, "Bronx")]);
    writer.stopper().store(true, Ordering::Relaxed);
    assert_eq!(writer.step().unwrap(), Step::Stopped);
    let save = disk.save().unwrap();
    assert_eq!((save.lsn, save.redo), (lsn, Lsn(lsn.0 - 10)));
    assert_eq!(save.origin, database.borrow().origin);
    file_as_saved(&disk, &database.borrow(), lsn);
    assert_eq!(writer.app().status().applied, Some(lsn));
}

/// A stop on a stream that failed saves nothing: the step fails, and the
/// old file stays.
#[test]
fn a_failed_stream_does_not_save_at_a_stop() {
    let database = database();
    let disk = Disk::default();
    let mut writer = saving_each_hour(&database, &disk);
    let lsn = database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Applied(lsn));
    database.borrow_mut().drop_connection = true;
    writer.stopper().store(true, Ordering::Relaxed);
    assert!(writer.step().is_err());
    assert_eq!(disk.save(), None);
}

#[test]
fn a_start_resumes_only_as_the_rules_allow_and_saves_the_store() {
    let mut seen = Seen::default();
    for seed in 0..24 {
        case(seed, &mut seen);
    }
    assert!(seen.resumed > 20, "{seen:?}");
    assert!(seen.refused > 20, "{seen:?}");
    assert!(seen.removed > 5, "{seen:?}");
    assert!(seen.saves > 100, "{seen:?}");
    assert!(seen.failed > 5, "{seen:?}");
}

/// The reload interval of the tests of a reload save: long, so that
/// no round falls due unless a test asks for one.
const RELOAD_EVERY: Duration = Duration::from_secs(60);

/// A mebibyte, for readings of memory.
const MIB: u64 = 1 << 20;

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
    let writer = Writer::new(App::new(spec(), LIMITS), Fake::new(database)).reloading(every);
    writer.saving(Box::new(disk.clone()), Duration::from_secs(3_600))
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

/// The position and the snapshot time of a save.
#[derive(Debug, PartialEq, Eq)]
struct SavedAt {
    lsn: Lsn,
    taken: Option<std::time::SystemTime>,
}

/// The position and the snapshot time of the save on `disk`.
fn saved_at(disk: &Disk) -> SavedAt {
    let save = disk.save().unwrap();
    SavedAt {
        lsn: save.lsn,
        taken: save.taken,
    }
}

thread_local! {
    /// What the writer under test reported, line by line.
    static REPORTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn record(line: &str) {
    REPORTED.with_borrow_mut(|lines| lines.push(line.to_owned()));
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

#[test]
fn a_young_reload_save_serves_before_any_round() {
    let database = database();
    let disk = Disk::default();
    let lsn = saved_once(&database, &disk);
    let save = disk.save().unwrap();
    assert_eq!((save.redo, save.origin), (Lsn(0), database.borrow().origin));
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
        assert_eq!(
            saved_at(&disk),
            SavedAt {
                lsn,
                taken: Some(time(lsn) + clock)
            }
        );
        assert_eq!(disk.save().unwrap().redo, Lsn(0));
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
    assert_eq!(saved_at(&disk).lsn, first);
    answers_as_loaded(writer.app(), &database.borrow(), second);
    disk.0.lock().unwrap().full = false;
    let third = database.borrow_mut().commit(vec![zone(3, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(third));
    assert_eq!(saved_at(&disk).lsn, third);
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
    assert_eq!(saved_at(&disk).lsn, lsn, "the file stays");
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

/// The stop comes in the middle of the load of a round. The round
/// swaps in its store and saves nothing, and the next step stops.
#[test]
fn a_stop_during_a_round_saves_nothing_and_stops() {
    let database = database();
    let disk = Disk::default();
    let stopper: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::default();
    let armed = Rc::clone(&stopper);
    let mut fake = Fake::new(&database);
    fake.on_load = Some(Box::new(move |_table| {
        if let Some(stop) = &*armed.borrow() {
            stop.store(true, Ordering::Relaxed);
        }
    }));
    let writer = Writer::new(App::new(spec(), LIMITS), fake).reloading(Duration::ZERO);
    let mut writer = writer.saving(Box::new(disk.clone()), Duration::from_secs(3_600));
    let first = database.borrow_mut().commit(vec![zone(1, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(first));
    *stopper.borrow_mut() = Some(writer.stopper());
    let second = database.borrow_mut().commit(vec![zone(2, "Bronx")]);
    assert_eq!(writer.step().unwrap(), Step::Reloaded(second));
    assert_eq!(saved_at(&disk).lsn, first);
    assert_eq!(writer.step().unwrap(), Step::Stopped);
    assert_eq!(saved_at(&disk).lsn, first);
}
