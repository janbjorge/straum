use std::fs;
use std::time::{Duration, UNIX_EPOCH};

use straum_app::{HeaderError, Lsn, Origin, Save, SaveError, Saved};
use straum_disk::{FileWriter, LockError};
use straum_domain::{ColumnType, Datum, Spec, Store};

use super::{NAME, SERVING, SaveDirectory, header_of};
use crate::testing::Scratch;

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

/// A write reads back as the same save and the same store, and `straum
/// inspect` finds the file whole.
#[test]
fn a_written_file_reads_back() {
    let path = Scratch::new("saved-round-trip");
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
    let report = straum_disk::inspect(file);
    assert!(report.problem.is_none(), "{:?}", report.problem);
}

/// A damaged file, a file of another spec and an empty file each give an
/// error that names the file.
#[test]
fn a_file_that_cannot_be_used_says_why() {
    let path = Scratch::new("saved-unusable");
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
    // Each read moves the file aside: write it again for the damage.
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
    fs::write(&file, b"").unwrap();
    assert!(read_save(&mut saved, &spec).is_err());
}

/// A header read of a file of other views gives the save and moves the
/// file aside. Only the store read fails.
#[test]
fn a_header_read_decodes_no_store() {
    let path = Scratch::new("saved-header");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert_eq!(saved.header().unwrap(), Some(save()));
    assert!(!path.join(NAME).exists());
    assert!(path.join(SERVING).exists());
    let other = saved.store(&self::spec("1 day")).unwrap_err().to_string();
    assert!(other.contains("other views than the spec"), "{other}");
    let error = saved.store(&spec).unwrap_err().to_string();
    assert!(error.contains("no save file is open"), "{error}");
}

/// A keep puts the file that the header moved aside back in its place,
/// and the next start reads it again.
#[test]
fn a_kept_file_is_read_again() {
    let path = Scratch::new("saved-keep");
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
}

/// A stop in a decode leaves the file aside and no save file, so the
/// next start loads in full. The lock deletes the file that is left.
#[test]
fn a_stop_in_a_decode_leaves_no_save_file() {
    let path = Scratch::new("saved-aside");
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
}

/// A write puts a new file in place, so a file aside is of no use and
/// goes.
#[test]
fn a_write_deletes_the_file_aside() {
    let path = Scratch::new("saved-write-aside");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    saved.header().unwrap();
    assert!(path.join(SERVING).exists());
    saved.write(&save(), &store(&spec)).unwrap();
    assert!(path.join(NAME).exists());
    assert!(!path.join(SERVING).exists());
}

/// A file that cannot be moved aside stops the start, and the file
/// stays.
#[test]
fn a_file_that_cannot_be_moved_aside_stays() {
    let path = Scratch::new("saved-stuck");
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
}

/// A move aside that cannot be made durable stops the start, and the
/// file goes back to its name, so a later start can serve it.
#[cfg(unix)]
#[test]
fn a_file_aside_that_cannot_be_synced_goes_back() {
    use std::os::unix::fs::PermissionsExt;
    let path = Scratch::new("saved-sync-fails");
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
}

/// One process at a time holds the save directory.
#[test]
fn a_second_process_cannot_hold_the_directory() {
    let path = Scratch::new("saved-held");
    let held = SaveDirectory::lock(&path).unwrap();
    assert!(matches!(SaveDirectory::lock(&path), Err(LockError::Held)));
    drop(held);
    assert!(SaveDirectory::lock(&path).is_ok());
}

/// A file that is whole but has a snapshot time that the clock cannot
/// hold, or no store, cannot be used.
#[test]
fn a_whole_file_with_wrong_content_cannot_be_used() {
    let path = Scratch::new("saved-content");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    for (taken, said) in [
        (u64::MAX, "the snapshot time is past the end of the clock"),
        (1, "the pieces stop before the store does"),
    ] {
        let mut header = header_of(&save()).unwrap();
        header.taken = taken;
        let file = fs::File::create(path.join(NAME)).unwrap();
        FileWriter::new(file, &header).unwrap().finish().unwrap();
        let error = read_save(&mut saved, &spec("1 hour"))
            .unwrap_err()
            .to_string();
        assert!(error.ends_with(said), "{error}");
        assert!(error.starts_with(&path.join(NAME).display().to_string()));
    }
}

/// A snapshot time before 1970 has no place in the header, so the write
/// fails and keeps the old file.
#[test]
fn a_snapshot_time_before_1970_is_not_saved() {
    let path = Scratch::new("saved-before-1970");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let early = Save {
        taken: UNIX_EPOCH - Duration::from_secs(1),
        ..save()
    };
    let error = saved.write(&early, &store(&spec)).unwrap_err().to_string();
    assert!(
        error.ends_with("the snapshot time is before 1970"),
        "{error}"
    );
    assert_eq!(saved.header().unwrap(), Some(save()));
}

/// A file that is there but cannot be opened is an error, not a missing
/// file: only a missing file starts a full load without a reason.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_opened_is_not_a_missing_file() {
    let path = Scratch::new("saved-unopened");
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
}

/// A write that cannot put the file in place fails and names the file.
/// When the place is free again, the next write succeeds.
#[test]
fn a_write_that_cannot_put_the_file_in_place_fails() {
    let path = Scratch::new("saved-unplaced");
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
}

/// A read moves the file aside, so a start never reads it twice.
#[test]
fn a_read_moves_the_file_aside() {
    let path = Scratch::new("saved-read-aside");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert!(read_save(&mut saved, &spec).unwrap().is_some());
    assert!(!path.join(NAME).exists());
}

/// A read that fails leaves no save file, and the next write deletes the
/// one aside.
#[test]
fn a_read_that_fails_leaves_no_save_file() {
    let path = Scratch::new("saved-read-fails");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    fs::write(path.join(NAME), b"damaged").unwrap();
    let spec = spec("1 hour");
    assert!(read_save(&mut saved, &spec).is_err());
    assert!(!path.join(NAME).exists());
    saved.write(&save(), &store(&spec)).unwrap();
    assert!(!path.join(SERVING).exists());
}

/// Only the owner reads the save directory, the lock file and the save
/// file.
#[cfg(unix)]
#[test]
fn a_new_save_directory_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let path = Scratch::new("saved-private");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    assert_eq!(mode(&path), 0o700);
    assert_eq!(mode(&path.join(straum_disk::LOCK_NAME)), 0o600);
    assert_eq!(mode(&path.join(NAME)), 0o600);
}

/// A directory that is there keeps its mode.
#[cfg(unix)]
#[test]
fn an_existing_save_directory_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    let path = Scratch::new("saved-kept");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let saved = SaveDirectory::lock(&path).unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    drop(saved);
}

/// A file of version 2, as v0.30.0 wrote it, is of another layout. The
/// header read says so, and no save file stays, so there is one full load.
#[test]
fn a_file_of_version_2_cannot_be_used() {
    let path = Scratch::new("saved-version-2");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    let file = path.join(NAME);
    let mut bytes = fs::read(&file).unwrap();
    bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
    fs::write(&file, &bytes).unwrap();
    let error = saved.header().unwrap_err().to_string();
    let said = "unsupported file layout, not damage: the file has version 2, \
                and this build reads 3";
    assert!(error.ends_with(said), "{error}");
    assert!(!file.exists());
}
