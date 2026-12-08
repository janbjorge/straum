//! The port to the save file (ADR-0026, ADR-0027). The binary keeps the
//! file in a directory, and tests keep it in memory. A start reads the
//! file once and deletes it, and the writer writes a new one at an
//! interval.

use std::error;

use straum_domain::{Spec, Store};

use crate::resume::Save;

/// Why the save file cannot be read, written or deleted.
pub type SaveError = Box<dyn error::Error + Send + Sync>;

/// Where the save file is: a directory in the binary, memory in tests.
pub trait Saved {
    /// The save and its store for `spec`, or `None` when there is no
    /// file. An error says why a file cannot be used: it is damaged, of
    /// another layout, or of other views than the spec.
    fn read(&mut self, spec: &Spec) -> Result<Option<(Save, Store)>, SaveError>;

    /// Puts `store` at `save` in place of the file, and returns only
    /// when the new file is durable. A failure keeps the old file.
    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError>;

    /// Deletes the file, if there is one, and returns only when the
    /// deletion is durable.
    fn delete(&mut self) -> Result<(), SaveError>;
}
