//! The port to the save file (ADR-0026, ADR-0027). The binary keeps the
//! file in a directory, and tests keep it in memory. A start moves the
//! file aside and reads it once. A reloading writer keeps it again after
//! a serve, and writes a new one after each other swap.

use std::error;
use std::fmt;

use straum_domain::{Spec, Store};

use crate::serve::Save;

/// Why the save file cannot be read, written or kept.
pub type SaveError = Box<dyn error::Error + Send + Sync>;

/// Why [`Saved::header`] gives no header.
#[derive(Debug)]
pub enum HeaderError {
    /// The file cannot be moved aside, or the move cannot be made durable.
    /// A serve that fails could then repeat at each start, so the start
    /// stops. The file stays under the name of the save, if it can.
    Stuck(SaveError),
    /// The file cannot be used: it is damaged or of another layout. The
    /// start loads in full.
    Unusable(SaveError),
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderError::Stuck(error) | HeaderError::Unusable(error) => error.fmt(f),
        }
    }
}

impl error::Error for HeaderError {}

/// Where the save file is: a directory in the binary, memory in tests.
pub trait Saved {
    /// The header of the file, as a [`Save`], or `None` when there is
    /// no file. It moves the file aside, so that a crash in a later
    /// decode leaves no save file, and it returns only when the move is
    /// durable. It decodes nothing, so that [`serve`](crate::serve)
    /// runs before any store decode. The file that was moved aside stays
    /// until [`keep`](Saved::keep), [`forget`](Saved::forget) or a
    /// failed [`store`](Saved::store). A file that cannot be used
    /// gives [`HeaderError::Unusable`] and is gone.
    fn header(&mut self) -> Result<Option<Save>, HeaderError>;

    /// The store of the file that `header` moved aside, for `spec`. An
    /// error says why it cannot be used: it is damaged, or of other
    /// views than the spec. The file is then gone.
    fn store(&mut self, spec: &Spec) -> Result<Store, SaveError>;

    /// Puts back the file that `header` moved aside, after its store
    /// was served, and returns only when that is durable. A failure
    /// leaves no save file, and the next swap writes one.
    fn keep(&mut self) -> Result<(), SaveError>;

    /// Deletes the file that `header` moved aside, when no `store` read
    /// follows or none gave a store that was served.
    fn forget(&mut self) {}

    /// Puts `store` at `save` in place of the file, and returns only
    /// when the new file is durable. A failure keeps the old file.
    fn write(&mut self, save: &Save, store: &Store) -> Result<(), SaveError>;
}
