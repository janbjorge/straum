//! Which way a change goes: rows into cells or a projection, or out of
//! them.

/// Whether rows go into the cells or come out of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Add,
    Remove,
}
