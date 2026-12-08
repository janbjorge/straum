//! Writes a file (ADR-0026) to any writer, as one stream. The caller
//! gives the HEADER first, then each section: its tag, whether it is
//! critical and its length, then its frames. The caller chooses where each
//! frame ends, so that a frame can end at a record. The writer computes
//! each CRC while it writes, and writes END last. The same input and file
//! id always give the same bytes.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Write};

use crate::crc::Crc32c;
use crate::format::{
    CRITICAL, END, FRAME_MAX, FileId, HEADER, HEADER_LENGTH, Header, MAGIC, VERSION, end_seed,
    frame_seed, section_seed,
};

/// Whether a reader that does not know the tag of a section can use the
/// file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Criticality {
    /// The reader cannot use the file, and loads in full.
    Critical,
    /// The reader skips the section, after it checks its frames.
    Optional,
}

/// One entry of END: a section as the reader must find it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndEntry {
    pub tag: u32,
    pub flags: u32,
    pub length: u64,
    /// The CRC-32C of the payload, with the file id and the section index
    /// as its seed.
    pub crc: u32,
}

/// What stops a write: an I/O error, or a call that breaks a rule of the
/// layout.
#[derive(Debug)]
pub enum WriteError {
    Io(io::Error),
    /// Tag 0 is END and tag 1 is HEADER, so no other section takes them.
    ReservedTag(u32),
    DuplicateTag(u32),
    /// A frame holds 1 to `FRAME_MAX` bytes.
    FrameLength(usize),
    /// The frame is longer than the bytes left in its section.
    FrameOverrun {
        frame: usize,
        left: u64,
    },
    /// The section still needs this many bytes of frames.
    SectionShort {
        tag: u32,
        left: u64,
    },
    /// A frame came before the first section.
    NoSection,
    /// END counts the sections in a u32.
    TooManySections,
}

impl fmt::Display for WriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Io(error) => write!(formatter, "cannot write the file: {error}"),
            WriteError::ReservedTag(tag) => write!(formatter, "tag {tag} is reserved"),
            WriteError::DuplicateTag(tag) => write!(formatter, "the file already has tag {tag}"),
            WriteError::FrameLength(length) => {
                write!(
                    formatter,
                    "a frame of {length} bytes is not in 1 to {FRAME_MAX}"
                )
            }
            WriteError::FrameOverrun { frame, left } => {
                write!(
                    formatter,
                    "a frame of {frame} bytes is longer than the {left} bytes left"
                )
            }
            WriteError::SectionShort { tag, left } => {
                write!(formatter, "section {tag} needs {left} more bytes of frames")
            }
            WriteError::NoSection => write!(formatter, "a frame has no section"),
            WriteError::TooManySections => write!(formatter, "the file has too many sections"),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<io::Error> for WriteError {
    fn from(error: io::Error) -> WriteError {
        WriteError::Io(error)
    }
}

/// The section that takes frames now.
struct OpenSection {
    index: u32,
    entry: EndEntry,
    left: u64,
    frame: u64,
    crc: Crc32c,
}

/// A file as the caller writes it, section by section.
pub struct FileWriter<W: Write> {
    out: W,
    file_id: FileId,
    written: Vec<EndEntry>,
    /// The tag of each section in `written`, to find a repeated tag.
    tags: HashSet<u32>,
    open: Option<OpenSection>,
}

impl<W: Write> FileWriter<W> {
    /// Writes the magic, the version, the file id and the HEADER section.
    pub fn new(mut out: W, file_id: FileId, header: &Header) -> Result<FileWriter<W>, WriteError> {
        out.write_all(&MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        out.write_all(&file_id.0)?;
        let mut writer = FileWriter {
            out,
            file_id,
            written: Vec::new(),
            tags: HashSet::new(),
            open: None,
        };
        writer.open_section(HEADER, CRITICAL, HEADER_LENGTH)?;
        writer.write_frame(&header.encode())?;
        Ok(writer)
    }

    /// Starts a section of `length` payload bytes. The frames that follow
    /// must hold exactly `length` bytes.
    pub fn begin_section(
        &mut self,
        tag: u32,
        criticality: Criticality,
        length: u64,
    ) -> Result<(), WriteError> {
        if tag == END || tag == HEADER {
            return Err(WriteError::ReservedTag(tag));
        }
        let flags = match criticality {
            Criticality::Critical => CRITICAL,
            Criticality::Optional => 0,
        };
        self.open_section(tag, flags, length)
    }

    /// Writes a section whole, in frames of `frame_size` bytes; the last
    /// frame can be shorter.
    pub fn write_section(
        &mut self,
        tag: u32,
        criticality: Criticality,
        payload: &[u8],
        frame_size: usize,
    ) -> Result<(), WriteError> {
        if frame_size == 0 {
            return Err(WriteError::FrameLength(0));
        }
        self.begin_section(tag, criticality, payload.len() as u64)?;
        for frame in payload.chunks(frame_size) {
            self.write_frame(frame)?;
        }
        Ok(())
    }

    fn open_section(&mut self, tag: u32, flags: u32, length: u64) -> Result<(), WriteError> {
        self.close_section()?;
        if self.tags.contains(&tag) {
            return Err(WriteError::DuplicateTag(tag));
        }
        // The count of END must fit a u32 once this section is in it.
        let count =
            u32::try_from(self.written.len() + 1).map_err(|_| WriteError::TooManySections)?;
        let index = count - 1;
        let mut crc = section_seed(&self.file_id, index);
        for bytes in [
            &tag.to_le_bytes()[..],
            &flags.to_le_bytes(),
            &length.to_le_bytes(),
        ] {
            crc.update(bytes);
            self.out.write_all(bytes)?;
        }
        self.out.write_all(&crc.finish().to_le_bytes())?;
        let entry = EndEntry {
            tag,
            flags,
            length,
            crc: 0,
        };
        let crc = section_seed(&self.file_id, index);
        self.open = Some(OpenSection {
            index,
            entry,
            left: length,
            frame: 0,
            crc,
        });
        Ok(())
    }

    /// Writes one frame of the open section.
    pub fn write_frame(&mut self, payload: &[u8]) -> Result<(), WriteError> {
        let Some(open) = self.open.as_mut() else {
            return Err(WriteError::NoSection);
        };
        // A payload of 4 GiB or more is too long in any case.
        let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        if length == 0 || length > FRAME_MAX {
            return Err(WriteError::FrameLength(payload.len()));
        }
        if u64::from(length) > open.left {
            return Err(WriteError::FrameOverrun {
                frame: payload.len(),
                left: open.left,
            });
        }
        let mut crc = frame_seed(&self.file_id, open.index, open.frame);
        crc.update(&length.to_le_bytes());
        crc.update(payload);
        open.crc.update(payload);
        open.left -= u64::from(length);
        open.frame += 1;
        self.out.write_all(&length.to_le_bytes())?;
        self.out.write_all(payload)?;
        self.out.write_all(&crc.finish().to_le_bytes())?;
        Ok(())
    }

    /// Moves the open section to the list of END, if its frames are whole.
    fn close_section(&mut self) -> Result<(), WriteError> {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        if open.left > 0 {
            let error = WriteError::SectionShort {
                tag: open.entry.tag,
                left: open.left,
            };
            self.open = Some(open);
            return Err(error);
        }
        self.tags.insert(open.entry.tag);
        self.written.push(EndEntry {
            crc: open.crc.finish(),
            ..open.entry
        });
        Ok(())
    }

    /// Writes END, flushes, and gives the writer back.
    pub fn finish(mut self) -> Result<W, WriteError> {
        self.close_section()?;
        let mut crc = end_seed(&self.file_id);
        let count = u32::try_from(self.written.len()).map_err(|_| WriteError::TooManySections)?;
        let mut end = Vec::new();
        end.extend_from_slice(&END.to_le_bytes());
        end.extend_from_slice(&count.to_le_bytes());
        for entry in &self.written {
            end.extend_from_slice(&entry.tag.to_le_bytes());
            end.extend_from_slice(&entry.flags.to_le_bytes());
            end.extend_from_slice(&entry.length.to_le_bytes());
            end.extend_from_slice(&entry.crc.to_le_bytes());
        }
        crc.update(&end);
        end.extend_from_slice(&crc.finish().to_le_bytes());
        self.out.write_all(&end)?;
        self.out.flush()?;
        Ok(self.out)
    }
}
