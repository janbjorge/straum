//! The save file in a directory: the adapter of the `Saved` port over
//! `straum-disk` (ADR-0026, ADR-0027). The file holds HEADER and two
//! critical sections: the snapshot time, then the encoding of the
//! store. A write streams the store into the temp file in one pass,
//! then writes the section length into the section head. Thus no copy
//! of the store is in memory.

use std::fmt::Display;
use std::fs::{self, DirBuilder, File};
use std::io::ErrorKind;
use std::iter;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use straum_app::{HeaderError, Lsn, Origin, Save, SaveError, Saved};
use straum_disk::{
    Criticality, Directory, FRAME_MAX, FileId, FileReader, FileWriter, Header, LockError,
};
use straum_domain::{Spec, Store};

/// The tag of the section that holds the store.
pub(crate) const STORE: u32 = 2;
/// The tag of the section that holds the snapshot time, in Unix seconds.
/// It comes before the store, and a file without it is refused. An older
/// build finds a critical tag that it does not know, and loads in full.
pub(crate) const TAKEN: u32 = 3;
/// The bytes of the snapshot time: a little-endian `u64`.
const TAKEN_BYTES: usize = 8;
/// The name of the save file in the save directory.
pub(crate) const NAME: &str = "straum.save";
/// The name that the save file has while a start decodes it. The next
/// lock deletes a file of this name.
pub(crate) const SERVING: &str = "straum.save.serving";

/// The save directory, which this process holds the lock of.
pub(crate) struct SaveDirectory {
    directory: Directory,
    /// The file that `header` moved aside, until `store` decodes it.
    open: Option<FileReader<File>>,
}

impl SaveDirectory {
    /// Makes the directory if it is not there, and takes its lock. It
    /// deletes a file that an earlier process left aside in a decode.
    pub(crate) fn lock(path: &Path) -> Result<SaveDirectory, LockError> {
        DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        let directory = Directory::lock(path)?;
        match fs::remove_file(directory.path().join(SERVING)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(SaveDirectory {
            directory,
            open: None,
        })
    }

    fn file(&self) -> PathBuf {
        self.directory.path().join(NAME)
    }

    fn serving(&self) -> PathBuf {
        self.directory.path().join(SERVING)
    }

    /// Returns only when the renames and unlinks in the directory are
    /// durable.
    fn sync(&self, path: &Path) -> Result<(), SaveError> {
        let synced = File::open(self.directory.path()).and_then(|directory| directory.sync_all());
        synced.map_err(|error| at(path, format!("cannot sync the directory: {error}")))
    }

    /// Deletes the file that `header` moved aside. A failure leaves it
    /// for the next lock, which deletes it, and no start serves it.
    fn drop_serving(&mut self) {
        self.open = None;
        let _ = fs::remove_file(self.serving());
    }
}

impl Saved for SaveDirectory {
    fn header(&mut self) -> Result<Option<Save>, HeaderError> {
        self.open = None;
        let path = self.file();
        // Move the file aside before any decode, so a crash in the decode
        // leaves no save file. The open descriptor reads the data.
        match fs::rename(&path, self.serving()) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                let error = at(&path, format!("cannot move the file aside: {error}"));
                return Err(HeaderError::Stuck(error));
            }
        }
        if let Err(error) = self.sync(&path) {
            // The next lock deletes the file aside, so put it back.
            let _ = fs::rename(self.serving(), &path);
            return Err(HeaderError::Stuck(error));
        }
        match header_read(&self.serving()) {
            Ok((reader, save)) => {
                self.open = Some(reader);
                Ok(Some(save))
            }
            Err(error) => {
                self.drop_serving();
                Err(HeaderError::Unusable(at(&path, error)))
            }
        }
    }

    fn keep(&mut self) -> Result<(), SaveError> {
        let path = self.file();
        fs::rename(self.serving(), &path)
            .map_err(|error| at(&path, format!("cannot put the file back: {error}")))?;
        self.sync(&path)
    }

    fn forget(&mut self) {
        self.drop_serving();
    }

    fn store(&mut self, spec: &Spec) -> Result<Store, SaveError> {
        let reader = self.open.take().ok_or("no save file is open")?;
        store_of(reader, spec).map_err(|error| {
            self.drop_serving();
            at(&self.file(), error)
        })
    }

    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError> {
        let path = self.file();
        self.open = None;
        write(&self.directory, save, store).map_err(|error| at(&path, error))?;
        self.drop_serving();
        Ok(())
    }
}

/// The reader of the file at `path`, at its first critical section, and
/// the save of its header and snapshot time.
fn header_read(path: &Path) -> Result<(FileReader<File>, Save), String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut reader = open(file)?;
    let first = reader.next_section().map_err(|error| error.to_string())?;
    if first.is_none_or(|info| info.tag != TAKEN) {
        return Err("the file holds no snapshot time".to_owned());
    }
    let taken = taken_of(&mut reader)?;
    let save = save_of(reader.header(), taken);
    Ok((reader, save))
}

/// `error`, after the path of the file that it is about.
fn at(path: &Path, error: impl Display) -> SaveError {
    format!("{}: {error}", path.display()).into()
}

/// The most bytes of one piece of the store: one save frame.
fn piece_max() -> usize {
    usize::try_from(FRAME_MAX).unwrap_or(usize::MAX)
}

/// The reader of `file`, with its header read.
fn open(file: File) -> Result<FileReader<File>, String> {
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    FileReader::open(file, length, &[TAKEN, STORE]).map_err(|error| error.to_string())
}

/// The snapshot time in the section that `reader` stands at.
fn taken_of(reader: &mut FileReader<File>) -> Result<SystemTime, String> {
    let mut bytes = Vec::new();
    while let Some(frame) = reader.next_frame().map_err(|error| error.to_string())? {
        bytes.extend_from_slice(frame);
    }
    let seconds: [u8; TAKEN_BYTES] = bytes
        .try_into()
        .map_err(|_| "the snapshot time is not 8 bytes".to_owned())?;
    UNIX_EPOCH
        .checked_add(Duration::from_secs(u64::from_le_bytes(seconds)))
        .ok_or_else(|| "the snapshot time is past the end of the clock".to_owned())
}

/// The store in `reader`, once END matched.
fn store_of(mut reader: FileReader<File>, spec: &Spec) -> Result<Store, String> {
    let next = reader.next_section().map_err(|error| error.to_string())?;
    if next.is_none_or(|info| info.tag != STORE) {
        return Err("the file holds no store".to_owned());
    }
    let pieces = iter::from_fn(|| match reader.next_frame() {
        Ok(Some(frame)) => Some(Ok(frame.to_vec())),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    });
    let store = Store::decode(spec.clone(), pieces).map_err(|error| error.to_string())?;
    // Only after END matched is the content whole.
    match reader.next_section() {
        Ok(None) => Ok(store),
        Ok(Some(_)) => Err("the file holds a second store".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Writes a new file through a temp file, and puts it in place.
fn write(directory: &Directory, save: &Save, store: &Store) -> Result<(), String> {
    let temp = directory.create_temp().map_err(|error| error.to_string())?;
    let file_id = FileId::random().map_err(|error| error.to_string())?;
    let mut writer =
        FileWriter::new(temp, file_id, &header_of(save)).map_err(|error| error.to_string())?;
    let seconds = save
        .taken
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "the snapshot time is before 1970".to_owned())?
        .as_secs();
    let bytes = seconds.to_le_bytes();
    writer
        .write_section(TAKEN, Criticality::Critical, &bytes, TAKEN_BYTES)
        .map_err(|error| error.to_string())?;
    writer
        .begin_section_seekable(STORE, Criticality::Critical)
        .map_err(|error| error.to_string())?;
    let written = store.encode(piece_max(), |piece| writer.write_frame(piece));
    written.map_err(|error| error.to_string())?;
    writer
        .end_section_seekable()
        .map_err(|error| error.to_string())?;
    let temp = writer.finish().map_err(|error| error.to_string())?;
    directory
        .publish(temp, NAME)
        .map_err(|error| format!("cannot put the file in place: {error}"))
}

fn save_of(header: &Header, taken: SystemTime) -> Save {
    Save {
        lsn: Lsn(header.lsn),
        origin: Origin {
            system: header.system_identifier,
            timeline: header.timeline,
            spec_hash: header.spec_hash,
            format: header.format_fingerprint,
            schema: header.schema_hash,
        },
        taken,
    }
}

fn header_of(save: &Save) -> Header {
    Header {
        lsn: save.lsn.0,
        timeline: save.origin.timeline,
        system_identifier: save.origin.system,
        spec_hash: save.origin.spec_hash,
        schema_hash: save.origin.schema,
        format_fingerprint: save.origin.format,
    }
}

#[cfg(test)]
mod tests;
