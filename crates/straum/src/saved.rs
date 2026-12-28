//! The save file in a directory: the adapter of the `Saved` port over
//! `straum-disk` (ADR-0026, ADR-0027). The header holds the origin and
//! the snapshot time, and the save frames hold the encoding of the store.
//! A write streams the store into the temp file, so no copy of it is in
//! memory.

use std::fmt::Display;
use std::fs::{self, DirBuilder, File};
use std::io::{ErrorKind, Seek, SeekFrom};
use std::iter;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use straum_app::{HeaderError, Lsn, Origin, Save, SaveError, Saved};
use straum_disk::{
    Directory, FRAME_MAX, FRAMES_AT, FileWriter, Header, LockError, inspect, read_frame,
};
use straum_domain::{Spec, Store};

/// The name of the save file in the save directory.
pub(crate) const NAME: &str = "straum.save";
/// The name that the save file has while a start decodes it. The next
/// save or lock deletes a file of this name.
pub(crate) const SERVING: &str = "straum.save.serving";

/// The save directory, which this process holds the lock of.
pub(crate) struct SaveDirectory {
    directory: Directory,
    /// The file that `header` moved aside, until `store` decodes it.
    open: Option<File>,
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
        let (file, save) =
            checked(&self.serving()).map_err(|error| HeaderError::Unusable(at(&path, error)))?;
        self.open = Some(file);
        Ok(Some(save))
    }

    fn keep(&mut self) -> Result<(), SaveError> {
        let path = self.file();
        fs::rename(self.serving(), &path)
            .map_err(|error| at(&path, format!("cannot put the file back: {error}")))?;
        self.sync(&path)
    }

    fn store(&mut self, spec: &Spec) -> Result<Store, SaveError> {
        let file = self.open.take().ok_or("no save file is open")?;
        store_of(file, spec).map_err(|error| at(&self.file(), error))
    }

    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError> {
        // A file that is still aside is of no use, and its space can be
        // what this write needs.
        self.open = None;
        let _ = fs::remove_file(self.serving());
        write(&self.directory, save, store).map_err(|error| at(&self.file(), error))
    }
}

/// The file at `path`, once its check matched, and the save of its header.
fn checked(path: &Path) -> Result<(File, Save), String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let report = inspect(&file);
    if let Some(problem) = report.problem {
        return Err(problem.to_string());
    }
    let header = report.header.ok_or("the file has no header")?;
    Ok((file, save_of(&header)?))
}

/// `error`, after the path of the file that it is about.
fn at(path: &Path, error: impl Display) -> SaveError {
    format!("{}: {error}", path.display()).into()
}

/// The store in the save frames of `file`.
fn store_of(mut file: File, spec: &Spec) -> Result<Store, String> {
    file.seek(SeekFrom::Start(FRAMES_AT))
        .map_err(|error| error.to_string())?;
    let frames = iter::from_fn(|| read_frame(&mut file).transpose());
    Store::decode(spec.clone(), frames).map_err(|error| error.to_string())
}

/// Writes a new file through a temp file, and puts it in place.
fn write(directory: &Directory, save: &Save, store: &Store) -> Result<(), String> {
    let header = header_of(save)?;
    let temp = directory.create_temp().map_err(|error| error.to_string())?;
    let mut writer = FileWriter::new(temp, &header).map_err(|error| error.to_string())?;
    store
        .encode(FRAME_MAX, |piece| writer.write_frame(piece))
        .map_err(|error| error.to_string())?;
    let temp = writer.finish().map_err(|error| error.to_string())?;
    directory
        .publish(temp, NAME)
        .map_err(|error| format!("cannot put the file in place: {error}"))
}

fn save_of(header: &Header) -> Result<Save, String> {
    let taken = UNIX_EPOCH
        .checked_add(Duration::from_secs(header.taken))
        .ok_or("the snapshot time is past the end of the clock")?;
    Ok(Save {
        lsn: Lsn(header.lsn),
        origin: Origin {
            system: header.system_identifier,
            timeline: header.timeline,
            spec_hash: header.spec_hash,
            format: header.format_fingerprint,
            schema: header.schema_hash,
        },
        taken,
    })
}

fn header_of(save: &Save) -> Result<Header, String> {
    let taken = (save.taken)
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "the snapshot time is before 1970")?;
    Ok(Header {
        lsn: save.lsn.0,
        timeline: save.origin.timeline,
        system_identifier: save.origin.system,
        spec_hash: save.origin.spec_hash,
        schema_hash: save.origin.schema,
        format_fingerprint: save.origin.format,
        taken: taken.as_secs(),
    })
}

#[cfg(test)]
mod tests;
