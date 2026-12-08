//! A report on a file for a person, as `straum inspect FILE` shows it.
//! The reader writes down each part as it checks it, and stops at the
//! first problem. So the report shows each part up to the problem, and
//! the problem with its byte offset.

use std::io::Read;

use crate::format::{CRITICAL, FileId, Header};
use crate::read::{FileReader, ReadError, SectionInfo};

/// What the reader found in a file, up to the first problem.
#[derive(Debug, Default)]
pub struct Report {
    /// The byte length of the file.
    pub length: u64,
    pub version: Option<u32>,
    pub file_id: Option<FileId>,
    pub header: Option<Header>,
    pub sections: Vec<SectionReport>,
    pub end: Option<EndReport>,
    /// The first problem; `None` if the file reads whole.
    pub problem: Option<ReadError>,
}

/// One section as the reader found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionReport {
    pub index: u32,
    /// The byte where the section head starts.
    pub offset: u64,
    pub tag: u32,
    pub flags: u32,
    pub critical: bool,
    /// Whether HEADER or the caller knows the tag.
    pub known: bool,
    pub length: u64,
    /// The count of frames read, with the frame whose CRC does not match.
    pub frames: u64,
    /// The last frame read. The reader stops at the first frame whose CRC
    /// does not match, so only this frame can fail.
    pub last_frame: Option<FrameReport>,
    /// The CRC of the payload, once each frame was read.
    pub crc: Option<u32>,
}

impl SectionReport {
    pub(crate) fn new(info: SectionInfo, known: &[u32]) -> SectionReport {
        SectionReport {
            index: info.index,
            offset: info.offset,
            tag: info.tag,
            flags: info.flags,
            critical: info.flags & CRITICAL != 0,
            known: info.index == 0 || known.contains(&info.tag),
            length: info.length,
            frames: 0,
            last_frame: None,
            crc: None,
        }
    }
}

/// One frame as the reader found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameReport {
    pub index: u64,
    /// The byte where the frame length starts.
    pub offset: u64,
    pub length: u32,
    pub crc_matches: bool,
}

/// END as the reader found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndReport {
    /// The byte where END starts.
    pub offset: u64,
    /// The section count that END gives.
    pub count: u32,
    /// Whether the count, each entry and the CRC of END match, with no
    /// byte after END.
    pub matches: bool,
}

/// Reads the file of `length` bytes in `input` whole and reports on each
/// part. `known` lists the tags that the caller knows, other than HEADER.
pub fn inspect<R: Read>(input: R, length: u64, known: &[u32]) -> Report {
    let log = Report {
        length,
        ..Report::default()
    };
    let mut reader = FileReader::new(input, length, known, Some(log));
    let problem = reader.read_through().err();
    let mut report = reader.log.take().unwrap_or_default();
    report.problem = problem;
    report
}
