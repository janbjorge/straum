//! The PostgreSQL major version, and each change between majors that
//! the code reads. Code asks a [`Major`] a question. It does not compare
//! a number.

use std::fmt;

/// `server_version_num` is the major times 10 000, plus the minor.
const VERSION_NUM_PER_MAJOR: u32 = 10_000;

/// A PostgreSQL major version, as 17 for 17.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Major(u32);

impl Major {
    /// The oldest major Straum reads (ADR-0007).
    pub(crate) const OLDEST: Major = Major(17);

    /// The major of a server whose `server_version_num` is `version_num`.
    pub(crate) fn of_version_num(version_num: u32) -> Major {
        Major(version_num / VERSION_NUM_PER_MAJOR)
    }

    /// Whether Straum does not read this major at all.
    pub(crate) fn is_too_old(self) -> bool {
        self < Major::OLDEST
    }

    /// Whether a logical slot turns logical decoding on under
    /// `wal_level = replica`: from 19.
    pub(crate) fn slot_turns_decoding_on(self) -> bool {
        self.0 >= 19
    }

    /// Whether pgoutput publishes a stored generated column: from 18.
    pub(crate) fn publishes_generated(self) -> bool {
        self.0 >= 18
    }
}

impl fmt::Display for Major {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}
