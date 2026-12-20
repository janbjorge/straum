//! A durable save in a directory. One process at a time holds the lock of
//! the directory. It writes a temp file with a new random name, and calls
//! `sync_data` after each `SYNC_STEP` bytes, so dirty pages do not grow
//! without a limit. Then it calls `sync_all`, renames the temp file over
//! the old file and syncs the directory. A failure before the rename keeps
//! the old file, and a temp file goes when it drops. After the rename, a
//! failed directory sync leaves the old or the new file, each one whole.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::{error, fmt};

use crate::format::random_bytes;

/// The file whose lock a saver holds, in the directory of the save.
pub const LOCK_NAME: &str = "straum.lock";
/// The written bytes after which a temp file calls `sync_data`: 64 MiB.
pub const SYNC_STEP: u64 = 64 * 1024 * 1024;
const WRITE_BUFFER_BYTES: usize = 256 * 1024;
const TEMP_PREFIX: &str = "straum-save-";
const TEMP_SUFFIX: &str = ".tmp";

/// Why a saver cannot hold the directory.
#[derive(Debug)]
pub enum LockError {
    /// Another saver holds the lock.
    Held,
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Held => write!(formatter, "another process holds {LOCK_NAME}"),
            LockError::Io(error) => write!(formatter, "cannot lock the directory: {error}"),
        }
    }
}

impl error::Error for LockError {}

impl From<io::Error> for LockError {
    fn from(error: io::Error) -> LockError {
        if error.kind() == ErrorKind::WouldBlock {
            LockError::Held
        } else {
            LockError::Io(error)
        }
    }
}

/// A directory that this process holds the lock of, until it drops.
#[derive(Debug)]
pub struct Directory {
    path: PathBuf,
    // The lock lasts as long as the file stays open.
    _lock: File,
}

impl Directory {
    /// Takes the lock of `path` without a wait, then deletes the temp files
    /// that an earlier saver left.
    pub fn lock(path: &Path) -> Result<Directory, LockError> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .write(true)
            .open(path.join(LOCK_NAME))?;
        if let Err(error) = lock.try_lock() {
            return Err(LockError::from(io::Error::from(error)));
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if is_temp(&entry.file_name()) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(Directory {
            path: path.to_path_buf(),
            _lock: lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A new temp file with a random name in the directory.
    pub fn create_temp(&self) -> io::Result<TempFile> {
        let random = u64::from_le_bytes(random_bytes()?);
        let path = self
            .path
            .join(format!("{TEMP_PREFIX}{random:016x}{TEMP_SUFFIX}"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(TempFile {
            file: BufWriter::with_capacity(WRITE_BUFFER_BYTES, file),
            path,
            unsynced: 0,
            published: false,
        })
    }

    /// Makes `temp` durable as `name`, in place of the old file. The
    /// name of the lock file or of a temp file is an error: the first
    /// breaks the lock, and the next lock holder deletes the second.
    pub fn publish(&self, temp: TempFile, name: &str) -> io::Result<()> {
        self.publish_with(&mut disk, temp, name)
    }

    /// `publish` with its file calls made by `call`, so a test sees their order.
    fn publish_with(
        &self,
        call: &mut dyn FnMut(Step<'_>) -> io::Result<()>,
        mut temp: TempFile,
        name: &str,
    ) -> io::Result<()> {
        if name == LOCK_NAME || is_temp(name.as_ref()) {
            let message = format!("{name} is a name of the saver");
            return Err(io::Error::new(ErrorKind::InvalidInput, message));
        }
        call(Step::Write(&mut temp.file))?;
        call(Step::SyncFile(temp.file.get_ref()))?;
        // Open the directory before the rename, so that only the sync can
        // fail after the new file is in place.
        let directory = File::open(&self.path)?;
        call(Step::Rename(&temp.path, &self.path.join(name)))?;
        temp.published = true;
        call(Step::SyncDirectory(&directory))
    }
}

/// A file call of `Directory::publish`, in the order that it makes them.
enum Step<'a> {
    Write(&'a mut BufWriter<File>),
    SyncFile(&'a File),
    Rename(&'a Path, &'a Path),
    SyncDirectory(&'a File),
}

/// The calls on the disk.
fn disk(step: Step<'_>) -> io::Result<()> {
    match step {
        Step::Write(file) => file.flush(),
        Step::SyncFile(file) | Step::SyncDirectory(file) => file.sync_all(),
        Step::Rename(from, to) => fs::rename(from, to),
    }
}

fn is_temp(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.starts_with(TEMP_PREFIX.as_bytes()) && bytes.ends_with(TEMP_SUFFIX.as_bytes())
}

/// A save as it is written. It goes away when it drops, unless
/// `Directory::publish` renamed it.
#[derive(Debug)]
pub struct TempFile {
    file: BufWriter<File>,
    path: PathBuf,
    unsynced: u64,
    published: bool,
}

impl TempFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Write for TempFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.unsynced += written as u64;
        if self.unsynced >= SYNC_STEP {
            self.file.flush()?;
            self.file.get_ref().sync_data()?;
            self.unsynced = 0;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for TempFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        self.file.stream_position()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.published {
            // A temp file that stays is deleted by the next lock holder.
            let _ = fs::remove_file(&self.path);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::{Directory, Step, disk};
    use std::fs;
    use std::io::{self, Write};

    const ALL: [StepKind; 4] = [
        StepKind::Write,
        StepKind::SyncFile,
        StepKind::Rename,
        StepKind::SyncDirectory,
    ];

    /// The kind of a `Step`, to name a call in a test.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum StepKind {
        Write,
        SyncFile,
        Rename,
        SyncDirectory,
    }

    impl From<&Step<'_>> for StepKind {
        fn from(step: &Step<'_>) -> Self {
            match step {
                Step::Write(_) => Self::Write,
                Step::SyncFile(_) => Self::SyncFile,
                Step::Rename(..) => Self::Rename,
                Step::SyncDirectory(_) => Self::SyncDirectory,
            }
        }
    }

    /// The real calls, with the kind of each one noted before it runs.
    /// The call of the kind in `fail` fails.
    struct Noting {
        seen: Vec<StepKind>,
        fail: Option<StepKind>,
    }

    impl Noting {
        fn call(&mut self, step: Step<'_>) -> io::Result<()> {
            let kind = StepKind::from(&step);
            self.seen.push(kind);
            if self.fail == Some(kind) {
                return Err(io::Error::other(format!("{kind:?}")));
            }
            disk(step)
        }

        /// Stops the test if the call in `fail` never ran, so that a
        /// failure that names no call cannot pass with no effect.
        fn assert_failure_ran(&self) {
            if let Some(kind) = self.fail {
                assert!(self.seen.contains(&kind), "{kind:?} never ran");
            }
        }
    }

    /// Publishes a small file with `fail` failing, and tells the calls in
    /// order, the result, and the text of the file `state` after.
    fn publish(name: &str, fail: Option<StepKind>) -> (Vec<StepKind>, bool, Option<String>) {
        let path = std::env::temp_dir().join(format!("straum-disk-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a temp directory");
        let directory = Directory::lock(&path).expect("locks");
        let mut temp = directory.create_temp().expect("a temp file");
        temp.write_all(b"new").expect("writes");
        let mut steps = Noting { seen: vec![], fail };
        let result = directory.publish_with(&mut |step| steps.call(step), temp, "state");
        steps.assert_failure_ran();
        let text = fs::read_to_string(path.join("state")).ok();
        drop(directory);
        let _ = fs::remove_dir_all(&path);
        (steps.seen, result.is_ok(), text)
    }

    /// A publish writes, syncs the file, renames, then syncs the
    /// directory. Another order, or a missing call, loses data on a crash.
    #[test]
    fn a_publish_makes_its_calls_in_the_order_that_keeps_the_save() {
        let (seen, ok, text) = publish("steps-order", None);
        assert_eq!(seen, ALL);
        assert!(ok);
        assert_eq!(text.as_deref(), Some("new"));
    }

    /// A call that fails stops the calls after it. A failure before the
    /// rename leaves no new file.
    #[test]
    fn a_failed_call_stops_the_calls_after_it() {
        for (index, failing) in ALL.into_iter().enumerate() {
            let (seen, ok, text) = publish(&format!("steps-fail-{failing:?}"), Some(failing));
            assert_eq!(seen, ALL[..=index], "failing {failing:?}");
            assert!(!ok);
            // After the rename, the new file is in place.
            assert_eq!(
                text.is_some(),
                failing == StepKind::SyncDirectory,
                "failing {failing:?}"
            );
        }
    }

    /// A failure that names a call that never ran is a test error.
    #[test]
    #[should_panic(expected = "Rename never ran")]
    fn a_failure_that_names_a_call_that_never_ran_stops_the_test() {
        let steps = Noting {
            seen: vec![StepKind::Write],
            fail: Some(StepKind::Rename),
        };
        steps.assert_failure_ran();
    }
}
