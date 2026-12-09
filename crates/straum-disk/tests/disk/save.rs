//! The durable save in a directory: the lock, the temp files, a failure
//! at each byte, and the new file in place of the old one.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use straum_disk::{
    Criticality, Directory, FileId, FileWriter, LOCK_NAME, LockError, SYNC_STEP, TempFile,
};

use crate::writer::Failing;
use crate::{ID, OTHER_ID, Section, cut, header, read, write};

/// An empty directory of its own for each test.
fn directory(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("straum-disk-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("a temp directory");
    path
}

fn sections() -> Vec<Section> {
    let payload: Vec<u8> = (0u8..=250).collect();
    vec![Section {
        tag: 2,
        criticality: Criticality::Critical,
        frames: cut(&payload, 50),
    }]
}

/// Writes a file with `file_id` through `temp`, then publishes it.
fn save(directory: &Directory, file_id: FileId) {
    let temp = directory.create_temp().expect("a temp file");
    let mut writer = FileWriter::new(temp, file_id, &header()).expect("writes");
    for section in sections() {
        let length = section.frames.concat().len() as u64;
        writer
            .begin_section(section.tag, section.criticality, length)
            .expect("begins");
        for frame in &section.frames {
            writer.write_frame(frame).expect("writes");
        }
    }
    let temp = writer.finish().expect("finishes");
    directory.publish(temp, "state").expect("publishes");
}

/// The names in `path`, sorted.
fn names(path: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path).expect("lists") {
        names.push(
            entry
                .expect("an entry")
                .file_name()
                .into_string()
                .expect("UTF-8"),
        );
    }
    names.sort();
    names
}

/// A saved file reads back whole, and holds the bytes of the writer.
/// Only the lock file and the save stay in the directory.
#[test]
fn a_saved_file_reads_back() {
    let path = directory("reads-back");
    let directory = Directory::lock(&path).expect("locks");
    assert_eq!(directory.path(), path);
    save(&directory, ID);
    let bytes = fs::read(path.join("state")).expect("the save");
    assert_eq!(bytes, write(ID, &header(), &sections()));
    assert_eq!(read(&bytes, &[2]).expect("reads").file_id, ID);
    assert_eq!(
        names(&path),
        vec!["state".to_string(), LOCK_NAME.to_string()]
    );
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A file written through `TempFile` with seekable sections matches the
/// fixed-length writer byte for byte and reads back whole.
#[test]
fn a_seekable_saved_file_matches_and_reads_back() {
    let path = directory("seekable");
    let directory = Directory::lock(&path).expect("locks");
    let temp = directory.create_temp().expect("a temp file");
    let mut writer = FileWriter::new(temp, ID, &header()).expect("writes");
    for section in sections() {
        writer
            .begin_section_seekable(section.tag, section.criticality)
            .expect("begins");
        for frame in &section.frames {
            writer.write_frame(frame).expect("writes");
        }
        writer.end_section_seekable().expect("ends");
    }
    let temp = writer.finish().expect("finishes");
    directory.publish(temp, "state").expect("publishes");
    let bytes = fs::read(path.join("state")).expect("the save");
    assert_eq!(bytes, write(ID, &header(), &sections()));
    assert_eq!(read(&bytes, &[2]).expect("reads").file_id, ID);
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A second saver cannot take the lock while the first holds it. Once
/// the first drops, the second can.
#[test]
fn a_second_saver_cannot_take_the_lock() {
    let path = directory("second-saver");
    let first = Directory::lock(&path).expect("locks");
    let second = Directory::lock(&path);
    assert!(matches!(second, Err(LockError::Held)), "{second:?}");
    drop(first);
    Directory::lock(&path).expect("free again");
    fs::remove_dir_all(&path).expect("cleans up");
}

/// Only the lock holder deletes the temp files of an earlier saver. Other
/// files stay.
#[test]
fn only_the_lock_holder_deletes_stale_temp_files() {
    let path = directory("stale");
    let holder = Directory::lock(&path).expect("locks");
    for name in [
        "straum-save-00ff.tmp",
        "straum-save-00ff",
        "other.tmp",
        "state",
    ] {
        fs::write(path.join(name), b"old").expect("writes");
    }
    assert!(Directory::lock(&path).is_err());
    assert!(
        path.join("straum-save-00ff.tmp").exists(),
        "a saver without the lock deleted it"
    );
    drop(holder);
    let _holder = Directory::lock(&path).expect("locks");
    let expected = ["other.tmp", "state", "straum-save-00ff", LOCK_NAME];
    let mut expected: Vec<String> = expected.iter().map(ToString::to_string).collect();
    expected.sort();
    assert_eq!(names(&path), expected);
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A save that fails at any byte leaves the old save as it was and
/// readable, and leaves no temp file. A save after the failures works.
#[test]
fn a_failure_at_each_byte_keeps_the_old_save() {
    let path = directory("each-byte");
    let directory = Directory::lock(&path).expect("locks");
    save(&directory, ID);
    let old = fs::read(path.join("state")).expect("the save");
    for budget in 0..old.len() {
        let temp = directory.create_temp().expect("a temp file");
        let failing = Failing {
            written: temp,
            budget,
        };
        let result = FileWriter::new(failing, OTHER_ID, &header()).and_then(|mut writer| {
            writer.write_section(
                2,
                Criticality::Critical,
                &(0u8..=250).collect::<Vec<u8>>(),
                50,
            )?;
            writer.finish()
        });
        assert!(result.is_err(), "budget {budget}");
        drop(result);
        assert_eq!(
            fs::read(path.join("state")).expect("the old save"),
            old,
            "budget {budget}"
        );
        assert_eq!(names(&path).len(), 2, "budget {budget}: a temp file stayed");
    }
    assert!(read(&old, &[2]).is_ok());
    save(&directory, OTHER_ID);
    let new = fs::read(path.join("state")).expect("the new save");
    assert_eq!(read(&new, &[2]).expect("reads").file_id, OTHER_ID);
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A rename that fails, here onto a directory, leaves the old save and
/// deletes the temp file.
#[test]
fn a_failed_rename_keeps_the_old_save() {
    let path = directory("rename");
    let directory = Directory::lock(&path).expect("locks");
    save(&directory, ID);
    fs::create_dir(path.join("blocked")).expect("a directory");
    fs::write(path.join("blocked").join("inside"), b"x").expect("writes");
    let mut temp = directory.create_temp().expect("a temp file");
    temp.write_all(b"new").expect("writes");
    let temp_path = temp.path().to_path_buf();
    assert!(directory.publish(temp, "blocked").is_err());
    assert!(!temp_path.exists(), "the temp file stayed");
    assert!(read(&fs::read(path.join("state")).expect("the save"), &[2]).is_ok());
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A temp file that drops before it is published goes away.
#[test]
fn a_dropped_temp_file_goes_away() {
    let path = directory("dropped");
    let directory = Directory::lock(&path).expect("locks");
    let temp: TempFile = directory.create_temp().expect("a temp file");
    let temp_path = temp.path().to_path_buf();
    assert!(temp_path.exists());
    drop(temp);
    assert!(!temp_path.exists());
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A save larger than `SYNC_STEP` calls `sync_data` on the way and reads
/// back whole.
#[test]
fn a_large_save_syncs_on_the_way() {
    let path = directory("large");
    let directory = Directory::lock(&path).expect("locks");
    let mut temp = directory.create_temp().expect("a temp file");
    let block = vec![0x5a; 1 << 20];
    let blocks = SYNC_STEP / (1 << 20) + 1;
    for _ in 0..blocks {
        temp.write_all(&block).expect("writes");
    }
    temp.flush().expect("flushes");
    directory.publish(temp, "large").expect("publishes");
    let length = fs::metadata(path.join("large")).expect("the file").len();
    assert_eq!(length, blocks * (1 << 20));
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A directory that does not exist gives an I/O error, with its own
/// words; a held lock has other words.
#[test]
fn a_missing_directory_is_an_io_error() {
    let path = directory("missing").join("not-there");
    let result = Directory::lock(&path);
    let Err(error) = result else {
        panic!("locked a missing directory")
    };
    assert!(matches!(error, LockError::Io(_)));
    assert!(
        error.to_string().starts_with("cannot lock the directory: "),
        "{error}"
    );
    assert_eq!(
        LockError::Held.to_string(),
        "another process holds straum.lock"
    );
}

/// Each new file id differs.
#[test]
fn a_random_file_id_is_new_each_time() {
    let first = FileId::random().expect("random bytes");
    let second = FileId::random().expect("random bytes");
    assert_ne!(first, second);
}

/// Sets the mode bits of `path`.
fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("sets the mode");
}

/// A publish that cannot open the directory to sync it fails before the
/// rename. The old save stays, and the temp file goes.
#[test]
fn a_directory_that_cannot_open_keeps_the_old_save() {
    let path = directory("no-open");
    let directory = Directory::lock(&path).expect("locks");
    save(&directory, ID);
    let old = fs::read(path.join("state")).expect("the save");
    let mut temp = directory.create_temp().expect("a temp file");
    temp.write_all(b"new").expect("writes");
    // Write and search, but no read: the rename can work, the open cannot.
    set_mode(&path, 0o300);
    let result = directory.publish(temp, "state");
    set_mode(&path, 0o700);
    assert!(result.is_err(), "published into a directory it cannot open");
    assert_eq!(fs::read(path.join("state")).expect("the save"), old);
    assert_eq!(
        names(&path),
        vec!["state".to_string(), LOCK_NAME.to_string()]
    );
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A directory that the saver cannot write gives no lock and no temp
/// file, as an I/O error. A directory that it can write gives both.
#[test]
fn a_read_only_directory_is_an_io_error() {
    let path = directory("read-only");
    set_mode(&path, 0o500);
    let result = Directory::lock(&path);
    assert!(matches!(result, Err(LockError::Io(_))), "{result:?}");
    set_mode(&path, 0o700);
    let directory = Directory::lock(&path).expect("locks");
    set_mode(&path, 0o500);
    let temp = directory.create_temp();
    set_mode(&path, 0o700);
    assert!(temp.is_err(), "a temp file in a read-only directory");
    directory.create_temp().expect("a temp file");
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A directory that the saver cannot list gives no lock, because it
/// cannot find the stale temp files. The failed lock does not stay held.
#[test]
fn a_directory_that_cannot_list_gives_no_lock() {
    let path = directory("no-list");
    set_mode(&path, 0o300);
    let result = Directory::lock(&path);
    set_mode(&path, 0o700);
    assert!(matches!(result, Err(LockError::Io(_))), "{result:?}");
    Directory::lock(&path).expect("the failed lock was released");
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A stale temp name that is a directory stops the lock with an I/O
/// error, and the directory stays. Without it, the lock works.
#[test]
fn a_stale_temp_directory_stops_the_lock() {
    let path = directory("temp-dir");
    let stale = path.join("straum-save-0000000000000001.tmp");
    fs::create_dir(&stale).expect("a directory");
    let result = Directory::lock(&path);
    assert!(matches!(result, Err(LockError::Io(_))), "{result:?}");
    assert!(stale.is_dir());
    fs::remove_dir(&stale).expect("removes");
    Directory::lock(&path).expect("locks");
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A temp file that another process deletes under the writer cannot be
/// published, and the old save stays.
#[test]
fn a_temp_file_deleted_under_the_writer_keeps_the_old_save() {
    let path = directory("deleted-temp");
    let directory = Directory::lock(&path).expect("locks");
    save(&directory, ID);
    let old = fs::read(path.join("state")).expect("the save");
    let mut temp = directory.create_temp().expect("a temp file");
    fs::remove_file(temp.path()).expect("deletes");
    temp.write_all(&[7; 100]).expect("writes to the open file");
    assert!(directory.publish(temp, "state").is_err());
    assert_eq!(fs::read(path.join("state")).expect("the save"), old);
    assert_eq!(
        names(&path),
        vec!["state".to_string(), LOCK_NAME.to_string()]
    );
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A publish under the name of the lock file or of a temp file is
/// refused: the first breaks the lock, and the next lock holder deletes
/// the second. Another name works.
#[test]
fn a_publish_refuses_the_names_of_the_saver() {
    let path = directory("own-names");
    let directory = Directory::lock(&path).expect("locks");
    for name in [LOCK_NAME, "straum-save-0000000000000001.tmp"] {
        let temp = directory.create_temp().expect("a temp file");
        let result = directory.publish(temp, name);
        assert!(result.is_err(), "published as {name}");
    }
    assert!(matches!(Directory::lock(&path), Err(LockError::Held)));
    assert_eq!(names(&path), vec![LOCK_NAME.to_string()]);
    let temp = directory.create_temp().expect("a temp file");
    directory.publish(temp, "state").expect("publishes");
    fs::remove_dir_all(&path).expect("cleans up");
}

/// Of eight threads that lock one directory at the same time, exactly
/// one holds the lock. The others get `Held`.
#[test]
fn of_many_threads_one_holds_the_lock() {
    let path = directory("threads");
    let barrier = Barrier::new(8);
    let held = thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    let result = Directory::lock(&path);
                    // Each thread holds its result until all tried.
                    barrier.wait();
                    match result {
                        Ok(_) => true,
                        Err(LockError::Held) => false,
                        Err(error) => panic!("{error}"),
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("joins"))
            .filter(|held| *held)
            .count()
    });
    assert_eq!(held, 1);
    fs::remove_dir_all(&path).expect("cleans up");
}

/// The child process of the test below reads the directory from the
/// environment variable `STRAUM_DISK_LOCK_CHILD`.
const CHILD: &str = "STRAUM_DISK_LOCK_CHILD";

/// Another process cannot take a lock that this process holds. Once it
/// drops, the other process can. The test runs itself as the child.
#[test]
fn another_process_cannot_take_a_held_lock() {
    if let Some(path) = std::env::var_os(CHILD) {
        let code = match Directory::lock(Path::new(&path)) {
            Err(LockError::Held) => 3,
            Ok(_) => 4,
            Err(_) => 5,
        };
        std::process::exit(code);
    }
    let path = directory("process");
    let child = || {
        Command::new(std::env::current_exe().expect("the test binary"))
            .args(["--exact", "save::another_process_cannot_take_a_held_lock"])
            .env(CHILD, &path)
            .output()
            .expect("runs the child")
            .status
            .code()
    };
    let holder = Directory::lock(&path).expect("locks");
    assert_eq!(child(), Some(3), "the child took a held lock");
    drop(holder);
    assert_eq!(child(), Some(4), "the child did not take a free lock");
    fs::remove_dir_all(&path).expect("cleans up");
}

/// A reader that reads the save while the saver publishes it again and
/// again always gets the old or the new file whole, never a mix.
#[test]
fn a_reader_during_publish_gets_one_file_whole() {
    let path = directory("swap");
    let directory = Directory::lock(&path).expect("locks");
    save(&directory, ID);
    let done = AtomicBool::new(false);
    let reads = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let mut reads = 0;
            while !done.load(Ordering::Relaxed) {
                let bytes = fs::read(path.join("state")).expect("the save is there");
                let file_id = read(&bytes, &[2]).expect("a whole file").file_id;
                assert!(file_id == ID || file_id == OTHER_ID);
                reads += 1;
            }
            reads
        });
        for round in 0..200 {
            save(&directory, if round % 2 == 0 { OTHER_ID } else { ID });
        }
        done.store(true, Ordering::Relaxed);
        reader.join().expect("the reader")
    });
    assert!(reads > 0);
    fs::remove_dir_all(&path).expect("cleans up");
}
