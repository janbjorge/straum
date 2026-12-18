//! What PostgreSQL can send that Straum doesn't expect: a message out of
//! order, a reply cut short, a result of the wrong shape. Each one is a
//! case of `Unexpected`; `Error::Protocol` carries it, and its words
//! finish the sentence "PostgreSQL sent ...".

use std::fmt;

/// One thing PostgreSQL sent that Straum didn't expect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unexpected {
    Copy(BinaryCopy),
    TupleWidth {
        columns: usize,
        relation_columns: usize,
    },
    StreamEnded,
    SlotWithoutRestartLsn,
    NoWalSegmentSize,
    BadWalSegmentSize,
    NoServerVersion,
    NoWalFlushPosition,
    WalNeverFlushed,
    LayoutShape,
    SlotWithoutConsistentPoint,
    SlotWithoutSnapshot,
    SnapshotShape,
    NoWalPosition,
    NoWalPositionForSlot(String),
    CommitBeforeSnapshot,
    /// A catalog query, named, whose rows don't read as Straum asked.
    CatalogShape(&'static str),
}

/// A binary copy that Straum can't read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BinaryCopy {
    DataAfterEnd,
    ValueCutShort,
    /// A field length below -1, the length of null.
    ValueLength(i32),
    WithoutEnd,
    NotBinary,
    HeaderCutShort,
    RowCutShort,
    RowWidth {
        fields: i16,
        columns: usize,
    },
}

impl fmt::Display for BinaryCopy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BinaryCopy::DataAfterEnd => formatter.write_str("data after the end of a copy"),
            BinaryCopy::ValueCutShort => formatter.write_str("a copy value cut short"),
            BinaryCopy::ValueLength(length) => write!(formatter, "a copy value of length {length}"),
            BinaryCopy::WithoutEnd => formatter.write_str("a copy without its end"),
            BinaryCopy::NotBinary => formatter.write_str("a copy that isn't binary"),
            BinaryCopy::HeaderCutShort => formatter.write_str("a copy header cut short"),
            BinaryCopy::RowCutShort => formatter.write_str("a copy row cut short"),
            BinaryCopy::RowWidth { fields, columns } => {
                write!(formatter, "a copy row of {fields} columns, not {columns}")
            }
        }
    }
}

impl fmt::Display for Unexpected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unexpected::Copy(copy) => fmt::Display::fmt(copy, formatter),
            Unexpected::TupleWidth {
                columns,
                relation_columns,
            } => write!(
                formatter,
                "a tuple of {columns} columns for a relation of {relation_columns}"
            ),
            Unexpected::StreamEnded => formatter.write_str("a message that ended the stream"),
            Unexpected::SlotWithoutRestartLsn => {
                formatter.write_str("a physical slot without a restart LSN")
            }
            Unexpected::NoWalSegmentSize => formatter.write_str("no wal_segment_size"),
            Unexpected::BadWalSegmentSize => formatter
                .write_str("a wal_segment_size that is not a power of two from 1 MiB to 1 GiB"),
            Unexpected::NoServerVersion => formatter.write_str("no server_version_num"),
            Unexpected::NoWalFlushPosition => formatter.write_str("no WAL flush position"),
            Unexpected::WalNeverFlushed => {
                formatter.write_str("PostgreSQL never flushed the WAL up to the redo point")
            }
            Unexpected::LayoutShape => formatter.write_str("a table layout of an unknown shape"),
            Unexpected::SlotWithoutConsistentPoint => {
                formatter.write_str("a slot without a consistent point")
            }
            Unexpected::SlotWithoutSnapshot => formatter.write_str("a slot without its snapshot"),
            Unexpected::SnapshotShape => formatter.write_str("a snapshot of an unknown shape"),
            Unexpected::NoWalPosition => formatter.write_str("no WAL position"),
            Unexpected::NoWalPositionForSlot(slot) => {
                write!(formatter, "no WAL position for slot {slot}")
            }
            Unexpected::CommitBeforeSnapshot => {
                formatter.write_str("a commit before the load's snapshot")
            }
            Unexpected::CatalogShape(query) => {
                write!(formatter, "a catalog {query} result of an unexpected shape")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_says_what_postgresql_sent() {
        let cases = [
            (
                Unexpected::Copy(BinaryCopy::RowWidth {
                    fields: 3,
                    columns: 2,
                }),
                "a copy row of 3 columns, not 2",
            ),
            (
                Unexpected::TupleWidth {
                    columns: 1,
                    relation_columns: 4,
                },
                "a tuple of 1 columns for a relation of 4",
            ),
            (
                Unexpected::NoWalPositionForSlot("straum_1".into()),
                "no WAL position for slot straum_1",
            ),
            (
                Unexpected::CatalogShape("settings"),
                "a catalog settings result of an unexpected shape",
            ),
            (Unexpected::StreamEnded, "a message that ended the stream"),
        ];
        for (unexpected, said) in cases {
            assert_eq!(unexpected.to_string(), said);
        }
    }
}
