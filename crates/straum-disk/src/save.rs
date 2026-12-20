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
        self.publish_with(&mut Disk, temp, name)
    }

    /// `publish` with its file calls in `steps`, so a test sees their order.
    fn publish_with(
        &self,
        steps: &mut dyn Steps,
        mut temp: TempFile,
        name: &str,
    ) -> io::Result<()> {
        if name == LOCK_NAME || is_temp(name.as_ref()) {
            let message = format!("{name} is a name of the saver");
            return Err(io::Error::new(ErrorKind::InvalidInput, message));
        }
        steps.write(&mut temp.file)?;
        steps.sync_file(temp.file.get_ref())?;
        // Open the directory before the rename, so that only the sync can
        // fail after the new file is in place.
        let directory = File::open(&self.path)?;
        steps.rename(&temp.path, &self.path.join(name))?;
        temp.published = true;
        steps.sync_directory(&directory)
    }
}

/// The file calls of `Directory::publish`, in the order that it makes them.
trait Steps {
    fn write(&mut self, file: &mut BufWriter<File>) -> io::Result<()>;
    fn sync_file(&mut self, file: &File) -> io::Result<()>;
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn sync_directory(&mut self, directory: &File) -> io::Result<()>;
}

/// The calls on the disk.
struct Disk;

impl Steps for Disk {
    fn write(&mut self, file: &mut BufWriter<File>) -> io::Result<()> {
        file.flush()
    }

    fn sync_file(&mut self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn sync_directory(&mut self, directory: &File) -> io::Result<()> {
        directory.sync_all()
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
    use super::{Directory, Disk, Steps};
    use std::fs::{self, File};
    use std::io::{self, BufWriter, Write};
    use std::path::Path;

    /// The real calls, with the name of each one noted before it runs.
    /// The call named in `fail` fails.
    struct Noting {
        seen: Vec<&'static str>,
        fail: Option<&'static str>,
    }

    impl Noting {
        fn note(&mut self, name: &'static str) -> io::Result<()> {
            self.seen.push(name);
            match self.fail {
                Some(failing) if failing == name => Err(io::Error::other(name)),
                _ => Ok(()),
            }
        }
    }

    impl Steps for Noting {
        fn write(&mut self, file: &mut BufWriter<File>) -> io::Result<()> {
            self.note("write")?;
            Disk.write(file)
        }

        fn sync_file(&mut self, file: &File) -> io::Result<()> {
            self.note("sync_file")?;
            Disk.sync_file(file)
        }

        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            self.note("rename")?;
            Disk.rename(from, to)
        }

        fn sync_directory(&mut self, directory: &File) -> io::Result<()> {
            self.note("sync_directory")?;
            Disk.sync_directory(directory)
        }
    }

    /// Publishes a small file with `fail` failing, and tells the calls in
    /// order, the result, and the text of the file `state` after.
    fn publish(
        name: &str,
        fail: Option<&'static str>,
    ) -> (Vec<&'static str>, bool, Option<String>) {
        let path = std::env::temp_dir().join(format!("straum-disk-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a temp directory");
        let directory = Directory::lock(&path).expect("locks");
        let mut temp = directory.create_temp().expect("a temp file");
        temp.write_all(b"new").expect("writes");
        let mut steps = Noting { seen: vec![], fail };
        let result = directory.publish_with(&mut steps, temp, "state");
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
        assert_eq!(seen, ["write", "sync_file", "rename", "sync_directory"]);
        assert!(ok);
        assert_eq!(text.as_deref(), Some("new"));
    }

    /// A call that fails stops the calls after it. A failure before the
    /// rename leaves no new file.
    #[test]
    fn a_failed_call_stops_the_calls_after_it() {
        let calls = ["write", "sync_file", "rename", "sync_directory"];
        for (index, failing) in calls.into_iter().enumerate() {
            let (seen, ok, text) = publish(&format!("steps-fail-{failing}"), Some(failing));
            assert_eq!(seen, calls[..=index], "failing {failing}");
            assert!(!ok);
            // After the rename, the new file is in place.
            assert_eq!(
                text.is_some(),
                failing == "sync_directory",
                "failing {failing}"
            );
        }
    }
}
