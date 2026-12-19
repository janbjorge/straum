//! The port to the save file (ADR-0026, ADR-0027). The binary keeps the
//! file in a directory, and tests keep it in memory. A start reads the
//! file once and deletes it, and the writer writes a new one at an
//! interval, or after each swap of a reload.

use std::error;

use straum_domain::{Spec, Store};

use crate::resume::Save;

/// Why the save file cannot be read, written or deleted.
pub type SaveError = Box<dyn error::Error + Send + Sync>;

/// Where the save file is: a directory in the binary, memory in tests.
pub trait Saved {
    /// The header of the file, as a [`Save`], or `None` when there is
    /// no file. It opens the file, deletes it, and decodes nothing, so
    /// that [`decide`](crate::decide) runs before any store decode. An
    /// error says why a file cannot be used: it is damaged or of
    /// another layout.
    fn header(&mut self) -> Result<Option<Save>, SaveError>;

    /// The store of the file that `header` opened, for `spec`. An error
    /// says why it cannot be used: it is damaged, or of other views
    /// than the spec.
    fn store(&mut self, spec: &Spec) -> Result<Store, SaveError>;

    /// The save and its store for `spec`, or `None` when there is no
    /// file.
    fn read(&mut self, spec: &Spec) -> Result<Option<(Save, Store)>, SaveError> {
        match self.header()? {
            Some(save) => Ok(Some((save, self.store(spec)?))),
            None => Ok(None),
        }
    }

    /// Drops the file that `header` opened, when no `store` read follows.
    fn forget(&mut self) {}

    /// Puts `store` at `save` in place of the file, and returns only
    /// when the new file is durable. A failure keeps the old file.
    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError>;

    /// Deletes the file, if there is one, and returns only when the
    /// deletion is durable.
    fn delete(&mut self) -> Result<(), SaveError>;
}
