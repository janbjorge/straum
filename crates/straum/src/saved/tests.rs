use std::fs;
use std::path::PathBuf;

use straum_app::{Lsn, Origin, Save, Saved};
use straum_disk::LockError;
use straum_domain::{ColumnType, Datum, Spec, Store};

use super::{NAME, SaveDirectory};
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
        redo: Lsn(0x1_6B37_1C20),
        origin: Origin {
            system: 7,
            timeline: 3,
            spec_hash: [1; 32],
            format: Store::FORMAT_FINGERPRINT,
            schema: [2; 32],
        },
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

/// A write reads back as the same save and the same store, and
/// `straum inspect` finds the file whole.
#[test]
fn a_written_file_reads_back() {
    let path = directory("round-trip");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    assert!(saved.read(&spec).unwrap().is_none());
    saved.write(&save(), &store(&spec)).unwrap();
    let (read, decoded) = saved.read(&spec).unwrap().unwrap();
    assert_eq!(read, save());
    assert_eq!(bytes(&decoded), bytes(&store(&spec)));
    let file = fs::File::open(path.join(NAME)).unwrap();
    let length = file.metadata().unwrap().len();
    let report = straum_disk::inspect(file, length, KNOWN_TAGS);
    assert!(report.problem.is_none(), "{:?}", report.problem);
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
    let other = saved.read(&self::spec("1 day")).unwrap_err().to_string();
    assert!(
        other.contains("the encoding is of other views than the spec"),
        "{other}"
    );
    let file = path.join(NAME);
    let mut bytes = fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&file, &bytes).unwrap();
    let damaged = saved.read(&spec).unwrap_err().to_string();
    assert!(
        damaged.starts_with(&file.display().to_string()),
        "{damaged}"
    );
    assert!(damaged.contains("damaged file"), "{damaged}");
    fs::write(&file, b"").unwrap();
    assert!(saved.read(&spec).is_err());
    fs::remove_dir_all(path).unwrap();
}

/// A delete removes the file, and a delete with no file does nothing.
#[test]
fn a_delete_removes_the_file() {
    let path = directory("delete");
    let mut saved = SaveDirectory::lock(&path).unwrap();
    let spec = spec("1 hour");
    saved.write(&save(), &store(&spec)).unwrap();
    saved.delete().unwrap();
    assert!(!path.join(NAME).exists());
    saved.delete().unwrap();
    assert!(saved.read(&spec).unwrap().is_none());
    // A directory in the place of the file cannot be deleted as a file.
    fs::create_dir(path.join(NAME)).unwrap();
    let error = saved.delete().unwrap_err().to_string();
    assert!(error.contains("cannot delete the file"), "{error}");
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
