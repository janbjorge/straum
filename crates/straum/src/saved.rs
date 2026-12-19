//! The save file in a directory: the adapter of the `Saved` port over
//! `straum-disk` (ADR-0026, ADR-0027). The file holds HEADER and one
//! critical section, the encoding of the store. A save of a reload holds
//! a second critical section before it, the snapshot time. A write
//! streams the store into the temp file in one pass, then writes the
//! section length into the section head. Thus no copy of the store is
//! in memory.

use std::fmt::Display;
use std::fs::{self, DirBuilder, File};
use std::io::ErrorKind;
use std::iter;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use straum_app::{Lsn, Origin, Save, SaveError, Saved};
use straum_disk::{
    Criticality, Directory, FRAME_MAX, FileId, FileReader, FileWriter, Header, LockError,
};
use straum_domain::{Spec, Store};

/// The tag of the section that holds the store.
pub(crate) const STORE: u32 = 2;
/// The tag of the section that holds the snapshot time of a reload
/// save, in Unix seconds. An older build finds a critical tag that it
/// does not know, and loads in full.
pub(crate) const TAKEN: u32 = 3;
/// The bytes of the snapshot time: a little-endian `u64`.
const TAKEN_BYTES: usize = 8;
/// The name of the save file in the save directory.
pub(crate) const NAME: &str = "straum.save";

/// The save directory, which this process holds the lock of.
pub(crate) struct SaveDirectory {
    directory: Directory,
    /// The file that `header` opened and unlinked, until `store` decodes it.
    open: Option<Opened>,
}

/// A file that `header` read up to the store section.
struct Opened {
    reader: FileReader<File>,
    /// The reader read the head of the store section.
    at_store: bool,
}

impl SaveDirectory {
    /// Makes the directory if it is not there, and takes its lock.
    pub(crate) fn lock(path: &Path) -> Result<SaveDirectory, LockError> {
        DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        let directory = Directory::lock(path)?;
        Ok(SaveDirectory {
            directory,
            open: None,
        })
    }

    fn file(&self) -> PathBuf {
        self.directory.path().join(NAME)
    }
}

impl Saved for SaveDirectory {
    fn header(&mut self) -> Result<Option<Save>, SaveError> {
        self.open = None;
        let path = self.file();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(at(&path, error)),
        };
        // Unlink before any decode, so a crash in the decode leaves no file.
        // The open descriptor still reads the data.
        self.delete()?;
        let mut reader = open(file).map_err(|error| at(&path, error))?;
        let mut save = save_of(reader.header());
        let first = reader.next_section().map_err(|error| at(&path, error))?;
        let at_store = first.is_some_and(|info| info.tag == STORE);
        if first.is_some_and(|info| info.tag == TAKEN) {
            save.taken = Some(taken_of(&mut reader).map_err(|error| at(&path, error))?);
        }
        self.open = Some(Opened { reader, at_store });
        Ok(Some(save))
    }

    fn forget(&mut self) {
        self.open = None;
    }

    fn store(&mut self, spec: &Spec) -> Result<Store, SaveError> {
        let opened = self.open.take().ok_or("no save file is open")?;
        store_of(opened, spec).map_err(|error| at(&self.file(), error))
    }

    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError> {
        let path = self.file();
        self.open = None;
        write(&self.directory, save, store).map_err(|error| at(&path, error))
    }

    fn delete(&mut self) -> Result<(), SaveError> {
        let path = self.file();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(at(&path, format!("cannot delete the file: {error}"))),
        }
        // The deletion is durable only once the directory is.
        let synced = File::open(self.directory.path()).and_then(|directory| directory.sync_all());
        synced.map_err(|error| at(&path, format!("cannot sync the directory: {error}")))
    }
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

/// The store in `opened`, once END matched.
fn store_of(opened: Opened, spec: &Spec) -> Result<Store, String> {
    let Opened {
        mut reader,
        at_store,
    } = opened;
    if !at_store {
        let next = reader.next_section().map_err(|error| error.to_string())?;
        if next.is_none_or(|info| info.tag != STORE) {
            return Err("the file holds no store".to_owned());
        }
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
    if let Some(taken) = save.taken {
        let seconds = taken
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "the snapshot time is before 1970".to_owned())?
            .as_secs();
        let bytes = seconds.to_le_bytes();
        writer
            .write_section(TAKEN, Criticality::Critical, &bytes, TAKEN_BYTES)
            .map_err(|error| error.to_string())?;
    }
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

fn save_of(header: &Header) -> Save {
    Save {
        lsn: Lsn(header.lsn),
        redo: Lsn(header.redo),
        origin: Origin {
            system: header.system_identifier,
            timeline: header.timeline,
            spec_hash: header.spec_hash,
            format: header.format_fingerprint,
            schema: header.schema_hash,
        },
        taken: None,
    }
}

fn header_of(save: &Save) -> Header {
    Header {
        lsn: save.lsn.0,
        redo: save.redo.0,
        timeline: save.origin.timeline,
        system_identifier: save.origin.system,
        spec_hash: save.origin.spec_hash,
        schema_hash: save.origin.schema,
        format_fingerprint: save.origin.format,
    }
}

#[cfg(test)]
mod tests;
