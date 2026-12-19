use std::fs;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use straum_app::{HeaderError, Lsn, Origin, Save, SaveError, Saved};
use straum_disk::{Criticality, FileId, FileWriter, LockError};
use straum_domain::{ColumnType, Datum, Spec, Store};

use super::{NAME, SERVING, STORE, SaveDirectory, TAKEN, header_of};
use crate::inspect::KNOWN_TAGS;

/// An empty directory of the test's own.
fn directory(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("straum-saved-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    path
}

fn spec(width: &str) -> Spec {
    straum_notation::parse(&format!(
        "CREATE VIEW trips AS
         SELECT buckets(t.at, '{width}') AS bucket, count(*) AS trips
         FROM public.trips AS t GROUP BY 1;"
    ))
    .unwrap()
}

/// A store of `spec` with three trips.
fn store(spec: &Spec) -> Store {
    let mut store = Store::new(spec.clone());
    store
        .set_types("trips", &[ColumnType::Time { zoned: true }])
        .unwrap();
    for at in [10, 20, 4_000] {
        store.add_row("trips", &[Datum::Int(at)]).unwrap();
    }
    store
}

fn save() -> Save {
    Save {
        lsn: Lsn(0x1_6B37_4D48),
        origin: Origin {
            system: 7,
            timeline: 3,
            spec_hash: [1; 32],
            format: Store::FORMAT_FINGERPRINT,
            schema: [2; 32],
        },
        taken: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    }
}

fn bytes(store: &Store) -> Vec<u8> {
    let mut bytes = Vec::new();
    store
        .encode(1_024, |piece| {
            bytes.extend_from_slice(piece);
            Ok::<(), ()>(())
        })
        .unwrap();
    bytes
}

/// The save and its store for `spec`, or `None` when there is no file.
fn read_save(saved: &mut SaveDirectory, spec: &Spec) -> Result<Option<(Save, Store)>, SaveError> {
    match saved.header()? {
        Some(save) => Ok(Some((save, saved.store(spec)?))),
        None => Ok(None),
    }
}

/// A write reads back as the same save and the same store, records the
/// exact encoded length on the STORE section, and `straum inspect` finds
/// the file whole.
#[test]
fn a_written_file_reads_back() {
    let path = directory("round-trip");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    let expected = bytes(&store(&spec));
    assert!(read_save(&mut saved, &spec).unwrap().is_none());
    saved.write(&save(), &store(&spec)).unwrap();
    let (read, decoded) = read_save(&mut saved, &spec).unwrap().unwrap();
    assert_eq!(read, save());
    assert_eq!(bytes(&decoded), expected);
    // Put the file back to inspect it.
    saved.keep().unwrap();
    let file = fs::File::open(path.join(NAME)).unwrap();
    let length = file.metadata().unwrap().len();
    let report = straum_disk::inspect(file, length, KNOWN_TAGS);
    assert!(report.problem.is_none(), "{:?}", report.problem);
    let store_section = report
        .sections
        .iter()
        .find(|section| section.tag == STORE)
        .expect("a STORE section");
    assert_eq!(store_section.length, expected.len() as u64);
    fs::remove_dir_all(path).unwrap();
}

/// A file without the snapshot time is refused at the header read, so
/// the start loads in full.
#[test]
fn a_file_without_the_snapshot_time_is_refused() {
    let path = directory("no-taken");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    write_by_hand(&path, &spec, &[Section::Store]);
    let error = saved.header().unwrap_err().to_string();
    assert!(
        error.ends_with("the file holds no snapshot time"),
        "{error}"
    );
    fs::remove_dir_all(path).unwrap();
}

/// Each write holds the section of the snapshot time, then the store.
#[test]
fn a_written_save_always_holds_the_snapshot_time() {
    let path = directory("always-taken");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let file = fs::File::open(path.join(NAME)).unwrap();
    let length = file.metadata().unwrap().len();
    let report = straum_disk::inspect(file, length, KNOWN_TAGS);
    let tags: Vec<u32> = report.sections.iter().map(|section| section.tag).collect();
    assert!(tags.ends_with(&[TAKEN, STORE]), "{tags:?}");
    fs::remove_dir_all(path).unwrap();
}

/// A build that knows only the store section refuses a reload save:
/// the section of the snapshot time is critical.
#[test]
fn an_older_build_refuses_a_reload_save() {
    let path = directory("older");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let file = fs::File::open(path.join(NAME)).unwrap();
    let length = file.metadata().unwrap().len();
    let report = straum_disk::inspect(file, length, &[STORE]);
    assert!(report.problem.is_some());
    fs::remove_dir_all(path).unwrap();
}

/// A damaged file, a file of another spec and a file with no store each
/// give an error that names the file.
#[test]
fn a_file_that_cannot_be_used_says_why() {
    let path = directory("unusable");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let other = read_save(&mut saved, &self::spec("1 day"))
        .unwrap_err()
        .to_string();
    assert!(
        other.contains("the encoding is of other views than the spec"),
        "{other}"
    );
    // Each failed read deletes the file: write it again for the damage.
    saved.write(&save(), &store(&spec)).unwrap();
    let file = path.join(NAME);
    let mut bytes = fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&file, &bytes).unwrap();
    let damaged = read_save(&mut saved, &spec).unwrap_err().to_string();
    assert!(
        damaged.starts_with(&file.display().to_string()),
        "{damaged}"
    );
    assert!(damaged.contains("damaged file"), "{damaged}");
    assert!(!path.join(SERVING).exists());
    fs::write(&file, b"").unwrap();
    assert!(read_save(&mut saved, &spec).is_err());
    fs::remove_dir_all(path).unwrap();
}

/// A header read of a file of other views gives the save and moves the
/// file aside. Only the store read fails, and it deletes the file.
#[test]
fn a_header_read_decodes_no_store() {
    let path = directory("header");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert_eq!(saved.header().unwrap(), Some(save()));
    assert!(!path.join(NAME).exists());
    assert!(path.join(SERVING).exists());
    let other = saved.store(&self::spec("1 day")).unwrap_err().to_string();
    assert!(other.contains("other views than the spec"), "{other}");
    assert!(!path.join(SERVING).exists());
    fs::remove_dir_all(path).unwrap();
}

/// A header that the start does not serve leaves no open file.
#[test]
fn a_forgotten_header_holds_no_open_file() {
    let path = directory("forget");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    saved.header().unwrap();
    saved.forget();
    let error = saved.store(&spec).unwrap_err().to_string();
    assert!(error.contains("no save file is open"), "{error}");
    fs::remove_dir_all(path).unwrap();
}

/// A keep puts the file that the header moved aside back in its place,
/// and the next start reads it again.
#[test]
fn a_kept_file_is_read_again() {
    let path = directory("keep");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let (read, _) = read_save(&mut saved, &spec).unwrap().unwrap();
    assert!(!path.join(NAME).exists());
    assert!(path.join(SERVING).exists());
    saved.keep().unwrap();
    assert!(path.join(NAME).exists());
    assert!(!path.join(SERVING).exists());
    let (again, _) = read_save(&mut saved, &spec).unwrap().unwrap();
    assert_eq!(again, read);
    fs::remove_dir_all(path).unwrap();
}

/// A stop in a decode leaves the file aside and no save file, so the
/// next start loads in full. The lock deletes the file that is left.
#[test]
fn a_stop_in_a_decode_leaves_no_save_file() {
    let path = directory("aside");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert!(saved.header().unwrap().is_some());
    drop(saved);
    assert!(!path.join(NAME).exists());
    assert!(path.join(SERVING).exists());
    let mut saved = SaveDirectory::lock(&path).unwrap();
    assert!(!path.join(SERVING).exists());
    assert!(saved.header().unwrap().is_none());
    fs::remove_dir_all(path).unwrap();
}

/// A forget deletes the file that the header moved aside.
#[test]
fn a_forget_deletes_the_file_aside() {
    let path = directory("forget-aside");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    saved.header().unwrap();
    saved.forget();
    assert!(!path.join(NAME).exists());
    assert!(!path.join(SERVING).exists());
    fs::remove_dir_all(path).unwrap();
}

/// A write puts a new file in place, so a file aside is of no use and
/// goes.
#[test]
fn a_write_deletes_the_file_aside() {
    let path = directory("write-aside");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    saved.header().unwrap();
    assert!(path.join(SERVING).exists());
    saved.write(&save(), &store(&spec)).unwrap();
    assert!(path.join(NAME).exists());
    assert!(!path.join(SERVING).exists());
    fs::remove_dir_all(path).unwrap();
}

/// A file that cannot be moved aside stops the start, and the file
/// stays.
#[test]
fn a_file_that_cannot_be_moved_aside_stays() {
    let path = directory("stuck");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    // A directory with a file in the place of the new name.
    fs::create_dir(path.join(SERVING)).unwrap();
    fs::write(path.join(SERVING).join("held"), b"").unwrap();
    let error = saved.header().unwrap_err();
    assert!(matches!(error, HeaderError::Stuck(_)), "{error}");
    assert!(
        error.to_string().contains("cannot move the file aside"),
        "{error}"
    );
    assert!(path.join(NAME).exists());
    fs::remove_dir_all(path).unwrap();
}

/// A move aside that cannot be made durable stops the start, and the
/// file goes back to its name, so a later start can serve it.
#[cfg(unix)]
#[test]
fn a_file_aside_that_cannot_be_synced_goes_back() {
    use std::os::unix::fs::PermissionsExt;
    let path = directory("sync-fails");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    // The directory can change but not open for a read, so a sync fails.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o300)).unwrap();
    let error = saved.header();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let error = error.unwrap_err();
    assert!(matches!(error, HeaderError::Stuck(_)), "{error}");
    assert!(
        error.to_string().contains("cannot sync the directory"),
        "{error}"
    );
    assert!(path.join(NAME).exists());
    assert!(!path.join(SERVING).exists());
    fs::remove_dir_all(path).unwrap();
}

/// One process at a time holds the save directory.
#[test]
fn a_second_process_cannot_hold_the_directory() {
    let path = directory("held");
    let held = SaveDirectory::lock(&path).unwrap();
    assert!(matches!(SaveDirectory::lock(&path), Err(LockError::Held)));
    drop(held);
    assert!(SaveDirectory::lock(&path).is_ok());
    fs::remove_dir_all(path).unwrap();
}

/// A section of a save file that a test writes by hand.
enum Section {
    Store,
    /// A section with a tag that Straum does not know.
    Other(Criticality),
    /// The section of the snapshot time, with these bytes.
    Taken(Vec<u8>),
}

/// The section of the snapshot time of [`save`].
fn taken() -> Section {
    Section::Taken(1_700_000_000u64.to_le_bytes().to_vec())
}

/// Writes the save file in `path` with `sections`, in that order.
fn write_by_hand(path: &std::path::Path, spec: &Spec, sections: &[Section]) {
    let file = fs::File::create(path.join(NAME)).unwrap();
    let mut writer = FileWriter::new(file, FileId([5; 16]), &header_of(&save())).unwrap();
    for section in sections {
        match section {
            Section::Store => {
                let payload = bytes(&store(spec));
                writer
                    .write_section(STORE, Criticality::Critical, &payload, 1_024)
                    .unwrap();
            }
            Section::Other(criticality) => {
                writer
                    .write_section(9, *criticality, b"other", 1_024)
                    .unwrap();
            }
            Section::Taken(bytes) => {
                writer
                    .write_section(TAKEN, Criticality::Critical, bytes, 1_024)
                    .unwrap();
            }
        }
    }
    writer.finish().unwrap();
}

/// A section of another tag that is optional is skipped. A critical one,
/// before or after the store, makes the file unusable, and a file without
/// a store is unusable too.
#[test]
fn a_section_of_another_tag_is_skipped_only_if_optional() {
    let path = directory("tags");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    let optional = Section::Other(Criticality::Optional);
    write_by_hand(&path, &spec, &[optional, taken(), Section::Store]);
    let (read, decoded) = read_save(&mut saved, &spec).unwrap().unwrap();
    assert_eq!(read, save());
    assert_eq!(bytes(&decoded), bytes(&store(&spec)));
    let unknown = "is critical, and its tag 9 is unknown";
    let cases = [
        (
            vec![
                Section::Other(Criticality::Critical),
                taken(),
                Section::Store,
            ],
            unknown,
        ),
        (
            vec![
                taken(),
                Section::Store,
                Section::Other(Criticality::Critical),
            ],
            unknown,
        ),
        (vec![], "the file holds no snapshot time"),
        (
            vec![Section::Other(Criticality::Optional)],
            "the file holds no snapshot time",
        ),
        (
            vec![Section::Taken(vec![1; 4]), Section::Store],
            "the snapshot time is not 8 bytes",
        ),
        (
            vec![Section::Taken(vec![0xff; 8]), Section::Store],
            "the snapshot time is past the end of the clock",
        ),
        (vec![Section::Taken(vec![1; 8])], "the file holds no store"),
    ];
    for (sections, said) in cases {
        write_by_hand(&path, &spec, &sections);
        let error = read_save(&mut saved, &spec).unwrap_err().to_string();
        assert!(error.ends_with(said), "{error}");
        assert!(error.starts_with(&path.join(NAME).display().to_string()));
    }
    fs::remove_dir_all(path).unwrap();
}

/// A file that is there but cannot be opened is an error, not a missing
/// file: only a missing file starts a full load without a reason.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_opened_is_not_a_missing_file() {
    let path = directory("unopened");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    assert!(read_save(&mut saved, &spec).unwrap().is_none());
    // A link to itself cannot be opened.
    std::os::unix::fs::symlink(NAME, path.join(NAME)).unwrap();
    let error = read_save(&mut saved, &spec).unwrap_err().to_string();
    assert!(
        error.starts_with(&path.join(NAME).display().to_string()),
        "{error}"
    );
    fs::remove_dir_all(path).unwrap();
}

/// A write that cannot put the file in place fails and names the file.
/// When the place is free again, the next write succeeds.
#[test]
fn a_write_that_cannot_put_the_file_in_place_fails() {
    let path = directory("unplaced");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    // A directory in the place of the file cannot be replaced by a file.
    fs::create_dir(path.join(NAME)).unwrap();
    fs::write(path.join(NAME).join("keep"), b"").unwrap();
    let error = saved.write(&save(), &store(&spec)).unwrap_err().to_string();
    assert!(error.contains("cannot put the file in place"), "{error}");
    assert!(
        error.starts_with(&path.join(NAME).display().to_string()),
        "{error}"
    );
    fs::remove_dir_all(path.join(NAME)).unwrap();
    saved.write(&save(), &store(&spec)).unwrap();
    assert_eq!(read_save(&mut saved, &spec).unwrap().unwrap().0, save());
    fs::remove_dir_all(path).unwrap();
}

/// A read moves the file aside, so a start never reads it twice.
#[test]
fn a_read_moves_the_file_aside() {
    let path = directory("read-aside");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert!(read_save(&mut saved, &spec).unwrap().is_some());
    assert!(!path.join(NAME).exists());
    fs::remove_dir_all(path).unwrap();
}

/// A read that fails leaves no file, aside or not, so a crash in the
/// decode does not repeat at each start.
#[test]
fn a_read_that_fails_leaves_no_file() {
    let path = directory("read-fails");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    fs::write(path.join(NAME), b"damaged").unwrap();
    assert!(read_save(&mut saved, &spec("1 hour")).is_err());
    assert!(!path.join(SERVING).exists());
    assert!(!path.join(NAME).exists());
    fs::remove_dir_all(path).unwrap();
}

/// Only the owner reads the save directory, the lock file and the save
/// file.
#[cfg(unix)]
#[test]
fn a_new_save_directory_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let path = directory("private");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert_eq!(mode(&path), 0o700);
    assert_eq!(mode(&path.join(straum_disk::LOCK_NAME)), 0o600);
    assert_eq!(mode(&path.join(NAME)), 0o600);
    fs::remove_dir_all(path).unwrap();
}

/// A directory that is there keeps its mode.
#[cfg(unix)]
#[test]
fn an_existing_save_directory_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    let path = directory("kept");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let saved = SaveDirectory::lock(&path).unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    drop(saved);
    fs::remove_dir_all(path).unwrap();
}

/// A file of version 1, which had a redo point in HEADER, is of another
/// layout. The header read says so and deletes the file, so the start
/// loads in full.
#[test]
fn a_file_of_version_1_cannot_be_used() {
    let path = directory("version-1");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let file = path.join(NAME);
    let mut bytes = fs::read(&file).unwrap();
    bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
    fs::write(&file, &bytes).unwrap();
    let error = saved.header().unwrap_err().to_string();
    let said = "unsupported file layout, not damage: the file has version 1, \
                and this build reads 2";
    assert!(error.ends_with(said), "{error}");
    assert!(!file.exists());
    fs::remove_dir_all(path).unwrap();
}
