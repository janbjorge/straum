//! Reads a file (ADR-0026) from any reader whose length the caller knows.
//! It checks the magic, then the version, before any CRC, so a file of
//! another version is unsupported, not corrupt. It checks each length from
//! the file against the bytes left before it allocates, and it holds one
//! frame at a time. The caller gets each section whose tag it knows, and
//! each frame of it. The reader skips an unknown optional section after it
//! checks its frames. END must list each section, and no byte may follow
//! it.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, BufReader, Read};

use crate::crc::{Crc32c, combine_payload};
use crate::format::{
    CRITICAL, END, END_ENTRY_LENGTH, FRAME_MAX, FileId, HEADER, HEADER_LENGTH, Header, MAGIC,
    VERSION, end_seed, frame_seed, section_seed, take,
};
use crate::inspect::{EndReport, FrameReport, Report, SectionReport};
use crate::write::EndEntry;

/// Why a file cannot be used. Only `Corrupt` means damage: for the other
/// two, the file can be correct.
#[derive(Debug)]
pub enum ReadError {
    /// The file is of a layout that this build does not read. The caller
    /// loads in full.
    Unsupported(Unsupported),
    /// The file is damaged, or a writer broke the layout.
    Corrupt(Corrupt),
    /// The reader failed, or gave fewer bytes than the length.
    Io(io::Error),
}

/// What makes a file unsupported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    Version {
        found: u32,
    },
    /// A critical section with a tag that the caller does not know.
    CriticalSection {
        index: u32,
        tag: u32,
    },
    /// A flag bit that this version does not define.
    FlagBits {
        index: u32,
        tag: u32,
        flags: u32,
    },
}

/// What is damaged, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corrupt {
    pub problem: Problem,
    /// The byte where the damaged part starts.
    pub offset: u64,
    pub section: Option<u32>,
    pub frame: Option<u64>,
}

/// What is damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The file does not start with `MAGIC`.
    Magic,
    /// A length or a count goes past the end of the file.
    PastEnd,
    /// The CRC of a section head does not match.
    HeadCrc,
    /// The CRC of a frame does not match.
    FrameCrc,
    /// The CRC of END does not match.
    EndCrc,
    /// A frame length is not in 1 to `FRAME_MAX`.
    FrameLength(u32),
    /// A frame is longer than the bytes left in its section.
    FrameOverrun {
        frame: u32,
        left: u64,
    },
    DuplicateTag(u32),
    /// The first section is not HEADER.
    HeaderMissing,
    HeaderNotCritical,
    HeaderLength(u64),
    /// END counts a different number of sections.
    EndCount {
        found: u32,
        sections: u64,
    },
    /// An entry of END does not match its section.
    EndEntry,
    /// Bytes follow END.
    AfterEnd,
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Unsupported(unsupported) => {
                write!(
                    formatter,
                    "unsupported file layout, not damage: {unsupported}"
                )
            }
            ReadError::Corrupt(corrupt) => write!(formatter, "damaged file: {corrupt}"),
            ReadError::Io(error) => write!(formatter, "cannot read the file: {error}"),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> ReadError {
        ReadError::Io(error)
    }
}

impl fmt::Display for Unsupported {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unsupported::Version { found } => {
                write!(
                    formatter,
                    "the file has version {found}, and this build reads {VERSION}"
                )
            }
            Unsupported::CriticalSection { index, tag } => {
                write!(
                    formatter,
                    "section {index} is critical, and its tag {tag} is unknown"
                )
            }
            Unsupported::FlagBits { index, tag, flags } => {
                write!(
                    formatter,
                    "section {index} with tag {tag} has unknown flags {flags:#x}"
                )
            }
        }
    }
}

impl fmt::Display for Corrupt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} at byte {}", self.problem, self.offset)?;
        if let Some(section) = self.section {
            write!(formatter, ", section {section}")?;
        }
        if let Some(frame) = self.frame {
            write!(formatter, ", frame {frame}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Magic => write!(formatter, "the magic is not Straum's"),
            Problem::PastEnd => write!(formatter, "a length goes past the end of the file"),
            Problem::HeadCrc => write!(formatter, "the CRC of the section head does not match"),
            Problem::FrameCrc => write!(formatter, "the CRC of the frame does not match"),
            Problem::EndCrc => write!(formatter, "the CRC of END does not match"),
            Problem::FrameLength(length) => {
                write!(
                    formatter,
                    "the frame length {length} is not in 1 to {FRAME_MAX}"
                )
            }
            Problem::FrameOverrun { frame, left } => {
                write!(
                    formatter,
                    "the frame of {frame} bytes is longer than the {left} bytes left"
                )
            }
            Problem::DuplicateTag(tag) => write!(formatter, "tag {tag} occurs two times"),
            Problem::HeaderMissing => write!(formatter, "the first section is not HEADER"),
            Problem::HeaderNotCritical => write!(formatter, "HEADER is not critical"),
            Problem::HeaderLength(length) => {
                write!(formatter, "HEADER has {length} bytes, not {HEADER_LENGTH}")
            }
            Problem::EndCount { found, sections } => {
                write!(
                    formatter,
                    "END counts {found} sections, and the file has {sections}"
                )
            }
            Problem::EndEntry => write!(formatter, "an entry of END does not match its section"),
            Problem::AfterEnd => write!(formatter, "bytes follow END"),
        }
    }
}

/// A section head as the reader found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionInfo {
    pub index: u32,
    /// The byte where the section head starts.
    pub offset: u64,
    pub tag: u32,
    pub flags: u32,
    pub length: u64,
}

const READ_BUFFER_MIN: usize = 8 * 1024;
const READ_BUFFER_MAX: usize = 256 * 1024;

/// The section whose frames come next.
struct OpenSection {
    index: u32,
    entry: EndEntry,
    left: u64,
    frame: u64,
    seed: Crc32c,
    crc: Crc32c,
}

/// The part of the file that the reader reads now, for a `Corrupt`.
#[derive(Clone, Copy)]
struct Place {
    section: Option<u32>,
    frame: Option<u64>,
}

/// A file as the caller reads it, section by section. Each call checks
/// what it reads. The caller uses the content only after `next_section`
/// gives `None`: then END matched.
pub struct FileReader<R: Read> {
    input: BufReader<R>,
    length: u64,
    offset: u64,
    known: Vec<u32>,
    file_id: FileId,
    header: Header,
    sections: Vec<EndEntry>,
    /// The tag of each section head read, to find a repeated tag.
    tags: HashSet<u32>,
    open: Option<OpenSection>,
    place: Place,
    frame: Vec<u8>,
    frame_len: usize,
    finished: bool,
    /// The first error. Each later call gives it again.
    failed: Option<ReadError>,
    pub(crate) log: Option<Report>,
}

impl<R: Read> FileReader<R> {
    /// Reads the magic, the version, the file id and HEADER. `length` is
    /// the byte length of the file. `known` lists the tags that the caller
    /// reads, other than HEADER.
    pub fn open(input: R, length: u64, known: &[u32]) -> Result<FileReader<R>, ReadError> {
        let mut reader = FileReader::new(input, length, known, None);
        reader.start()?;
        Ok(reader)
    }

    pub(crate) fn new(input: R, length: u64, known: &[u32], log: Option<Report>) -> FileReader<R> {
        let capacity = usize::try_from(length.min(READ_BUFFER_MAX as u64))
            .unwrap_or(READ_BUFFER_MAX)
            .max(READ_BUFFER_MIN);
        FileReader {
            input: BufReader::with_capacity(capacity, input),
            length,
            offset: 0,
            known: known.to_vec(),
            file_id: FileId::default(),
            header: Header::default(),
            sections: Vec::new(),
            tags: HashSet::new(),
            open: None,
            place: Place {
                section: None,
                frame: None,
            },
            frame: Vec::new(),
            frame_len: 0,
            finished: false,
            failed: None,
            log,
        }
    }

    pub fn file_id(&self) -> FileId {
        self.file_id
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub(crate) fn start(&mut self) -> Result<(), ReadError> {
        let magic: [u8; 8] = self.read_array()?;
        if magic != MAGIC {
            return Err(self.corrupt(Problem::Magic, 0));
        }
        let version = u32::from_le_bytes(self.read_array()?);
        if let Some(log) = self.log.as_mut() {
            log.version = Some(version);
        }
        if version != VERSION {
            return Err(ReadError::Unsupported(Unsupported::Version {
                found: version,
            }));
        }
        self.file_id = FileId(self.read_array()?);
        if let Some(log) = self.log.as_mut() {
            log.file_id = Some(self.file_id);
        }
        self.read_header()
    }

    fn read_header(&mut self) -> Result<(), ReadError> {
        let offset = self.offset;
        let Some(info) = self.read_head()? else {
            return Err(self.corrupt(Problem::HeaderMissing, offset));
        };
        if info.tag != HEADER {
            return Err(self.corrupt(Problem::HeaderMissing, offset));
        }
        check_flags(&info)?;
        if info.flags != CRITICAL {
            return Err(self.corrupt(Problem::HeaderNotCritical, offset));
        }
        if info.length != HEADER_LENGTH {
            return Err(self.corrupt(Problem::HeaderLength(info.length), offset));
        }
        let mut payload = Vec::new();
        while self.step_frame()? {
            payload.extend_from_slice(&self.frame[..self.frame_len]);
        }
        // The length is HEADER_LENGTH, so decode does not fail.
        let header =
            Header::decode(&payload).ok_or(self.corrupt(Problem::HeaderMissing, offset))?;
        if let Some(log) = self.log.as_mut() {
            log.header = Some(header.clone());
        }
        self.header = header;
        Ok(())
    }

    /// The next section whose tag the caller knows, after the frames of
    /// the section before it; `None` once END matched. After an error,
    /// each call gives that error again.
    pub fn next_section(&mut self) -> Result<Option<SectionInfo>, ReadError> {
        self.stopped()?;
        let result = self.step_section();
        self.stop(result)
    }

    /// The next frame of the section; `None` once its frames are whole.
    /// After an error, each call gives that error again.
    pub fn next_frame(&mut self) -> Result<Option<&[u8]>, ReadError> {
        self.stopped()?;
        let result = self.step_frame();
        Ok(self.stop(result)?.then_some(&self.frame[..self.frame_len]))
    }

    /// Gives the first error again, if there was one.
    fn stopped(&self) -> Result<(), ReadError> {
        match &self.failed {
            Some(error) => Err(again(error)),
            None => Ok(()),
        }
    }

    /// Keeps the first error, so that the reader stops there.
    fn stop<T>(&mut self, result: Result<T, ReadError>) -> Result<T, ReadError> {
        if let Err(error) = &result {
            self.failed = Some(again(error));
        }
        result
    }

    fn step_section(&mut self) -> Result<Option<SectionInfo>, ReadError> {
        loop {
            while self.step_frame()? {}
            if self.finished {
                return Ok(None);
            }
            let Some(info) = self.read_head()? else {
                return Ok(None);
            };
            check_flags(&info)?;
            if self.known.contains(&info.tag) {
                return Ok(Some(info));
            }
            if info.flags & CRITICAL != 0 {
                let unsupported = Unsupported::CriticalSection {
                    index: info.index,
                    tag: info.tag,
                };
                return Err(ReadError::Unsupported(unsupported));
            }
        }
    }

    /// Reads the next frame into `frame`; false once the frames of the
    /// section are whole.
    fn step_frame(&mut self) -> Result<bool, ReadError> {
        let Some(open) = self.open.take() else {
            return Ok(false);
        };
        if open.left == 0 {
            let crc = open.crc.finish();
            self.sections.push(EndEntry { crc, ..open.entry });
            if let Some(section) = self.log.as_mut().and_then(|log| log.sections.last_mut()) {
                section.crc = Some(crc);
            }
            return Ok(false);
        }
        let open = self.read_frame(open)?;
        self.open = Some(open);
        Ok(true)
    }

    fn read_frame(&mut self, mut open: OpenSection) -> Result<OpenSection, ReadError> {
        let offset = self.offset;
        self.place = Place {
            section: Some(open.index),
            frame: Some(open.frame),
        };
        let length = u32::from_le_bytes(self.read_array()?);
        if length == 0 || length > FRAME_MAX {
            return Err(self.corrupt(Problem::FrameLength(length), offset));
        }
        if u64::from(length) > open.left {
            let problem = Problem::FrameOverrun {
                frame: length,
                left: open.left,
            };
            return Err(self.corrupt(problem, offset));
        }
        // The bound check comes before the buffer grows.
        self.need(u64::from(length) + 4)?;
        let frame_len = length as usize;
        if frame_len > self.frame.len() {
            self.frame.resize(frame_len, 0);
        }
        self.frame_len = frame_len;
        self.input.read_exact(&mut self.frame[..frame_len])?;
        self.offset += u64::from(length);
        let stored = u32::from_le_bytes(self.read_array()?);
        let mut frame_crc = frame_seed(&open.seed, open.frame);
        frame_crc.update(&length.to_le_bytes());
        let frame_pre = frame_crc.clone();
        frame_crc.update(&self.frame[..frame_len]);
        let matches = frame_crc.finish() == stored;
        if let Some(section) = self.log.as_mut().and_then(|log| log.sections.last_mut()) {
            let frame = FrameReport {
                index: open.frame,
                offset,
                length,
                crc_matches: matches,
            };
            section.frames += 1;
            section.last_frame = Some(frame);
        }
        if !matches {
            return Err(self.corrupt(Problem::FrameCrc, offset));
        }
        open.crc = combine_payload(&open.crc, &frame_pre, &frame_crc, frame_len);
        open.left -= u64::from(length);
        open.frame += 1;
        Ok(open)
    }

    /// Reads a section head, or END and `None`.
    fn read_head(&mut self) -> Result<Option<SectionInfo>, ReadError> {
        let offset = self.offset;
        // More than u32::MAX sections share the last index, and END, whose
        // count is a u32, cannot match them.
        let index = u32::try_from(self.sections.len()).unwrap_or(u32::MAX);
        self.place = Place {
            section: Some(index),
            frame: None,
        };
        let tag_bytes: [u8; 4] = self.read_array()?;
        let tag = u32::from_le_bytes(tag_bytes);
        if tag == END {
            self.place = Place {
                section: None,
                frame: None,
            };
            self.read_end(offset)?;
            return Ok(None);
        }
        let flags_bytes: [u8; 4] = self.read_array()?;
        let length_bytes: [u8; 8] = self.read_array()?;
        let stored = u32::from_le_bytes(self.read_array()?);
        let seed = section_seed(&self.file_id, index);
        let mut head_crc = seed.clone();
        head_crc.update(&tag_bytes);
        head_crc.update(&flags_bytes);
        head_crc.update(&length_bytes);
        let flags = u32::from_le_bytes(flags_bytes);
        let length = u64::from_le_bytes(length_bytes);
        let info = SectionInfo {
            index,
            offset,
            tag,
            flags,
            length,
        };
        if let Some(log) = self.log.as_mut() {
            log.sections.push(SectionReport::new(info, &self.known));
        }
        if head_crc.finish() != stored {
            return Err(self.corrupt(Problem::HeadCrc, offset));
        }
        self.need(length)?;
        if !self.tags.insert(tag) {
            return Err(self.corrupt(Problem::DuplicateTag(tag), offset));
        }
        let entry = EndEntry {
            tag,
            flags,
            length,
            crc: 0,
        };
        self.open = Some(OpenSection {
            index,
            entry,
            left: length,
            frame: 0,
            seed: seed.clone(),
            crc: seed,
        });
        Ok(Some(info))
    }

    fn read_end(&mut self, offset: u64) -> Result<(), ReadError> {
        let count_bytes: [u8; 4] = self.read_array()?;
        let count = u32::from_le_bytes(count_bytes);
        if let Some(log) = self.log.as_mut() {
            log.end = Some(EndReport {
                offset,
                count,
                matches: false,
            });
        }
        let sections = self.sections.len() as u64;
        if u64::from(count) != sections {
            return Err(self.corrupt(
                Problem::EndCount {
                    found: count,
                    sections,
                },
                offset,
            ));
        }
        // The count matches the sections read, so the list is no larger
        // than what the reader holds already.
        self.need(u64::from(count) * END_ENTRY_LENGTH + 4)?;
        let mut crc = end_seed(&self.file_id);
        crc.update(&END.to_le_bytes());
        crc.update(&count_bytes);
        let mut listed = Vec::with_capacity(self.sections.len());
        for _ in 0..count {
            let bytes: [u8; 20] = self.read_array()?;
            crc.update(&bytes);
            // The entry has 20 bytes, so end_entry does not fail.
            let entry = end_entry(&bytes).ok_or(self.corrupt(Problem::EndEntry, offset))?;
            listed.push(entry);
        }
        let stored = u32::from_le_bytes(self.read_array()?);
        if crc.finish() != stored {
            return Err(self.corrupt(Problem::EndCrc, offset));
        }
        if listed != self.sections {
            return Err(self.corrupt(Problem::EndEntry, offset));
        }
        if self.offset != self.length {
            return Err(self.corrupt(Problem::AfterEnd, self.offset));
        }
        if let Some(end) = self.log.as_mut().and_then(|log| log.end.as_mut()) {
            end.matches = true;
        }
        self.finished = true;
        Ok(())
    }

    /// Fails unless `count` bytes are left in the file.
    fn need(&self, count: u64) -> Result<(), ReadError> {
        match self.offset.checked_add(count) {
            Some(end) if end <= self.length => Ok(()),
            _ => Err(self.corrupt(Problem::PastEnd, self.offset)),
        }
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], ReadError> {
        self.need(N as u64)?;
        let mut bytes = [0; N];
        self.input.read_exact(&mut bytes)?;
        self.offset += N as u64;
        Ok(bytes)
    }

    fn corrupt(&self, problem: Problem, offset: u64) -> ReadError {
        let Place { section, frame } = self.place;
        ReadError::Corrupt(Corrupt {
            problem,
            offset,
            section,
            frame,
        })
    }

    /// Reads the whole file, for `inspect`.
    pub(crate) fn read_through(&mut self) -> Result<(), ReadError> {
        self.start()?;
        while self.next_section()?.is_some() {}
        Ok(())
    }
}

/// A copy of `error`. An I/O error keeps its kind and its words.
fn again(error: &ReadError) -> ReadError {
    match error {
        ReadError::Unsupported(unsupported) => ReadError::Unsupported(*unsupported),
        ReadError::Corrupt(corrupt) => ReadError::Corrupt(*corrupt),
        ReadError::Io(error) => ReadError::Io(io::Error::new(error.kind(), error.to_string())),
    }
}

/// An unknown flag bit makes the section unknown and critical.
fn check_flags(info: &SectionInfo) -> Result<(), ReadError> {
    if info.flags & !CRITICAL == 0 {
        return Ok(());
    }
    let unsupported = Unsupported::FlagBits {
        index: info.index,
        tag: info.tag,
        flags: info.flags,
    };
    Err(ReadError::Unsupported(unsupported))
}

/// The entry in `bytes`: tag, flags, length and CRC, little-endian.
fn end_entry(bytes: &[u8]) -> Option<EndEntry> {
    let mut rest = bytes;
    Some(EndEntry {
        tag: u32::from_le_bytes(take(&mut rest)?),
        flags: u32::from_le_bytes(take(&mut rest)?),
        length: u64::from_le_bytes(take(&mut rest)?),
        crc: u32::from_le_bytes(take(&mut rest)?),
    })
}
