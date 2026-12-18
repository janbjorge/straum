//! Writes a file (ADR-0026) to any writer, as one stream. The caller
//! gives the HEADER first, then each section: its tag, whether it is
//! critical and its length, then its frames. The caller chooses where each
//! frame ends, so that a frame can end at a record. The writer computes
//! each CRC while it writes, and writes END last. The same input and file
//! id always give the same bytes.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Seek, SeekFrom, Write};

use crate::crc::{Crc32c, combine_payload};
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
    /// A seekable section was not closed with `end_section_seekable`.
    SeekableSectionOpen {
        tag: u32,
    },
    /// `end_section_seekable` was called on a fixed-length section.
    SectionNotSeekable {
        tag: u32,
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
            WriteError::SeekableSectionOpen { tag } => {
                write!(formatter, "seekable section {tag} is still open")
            }
            WriteError::SectionNotSeekable { tag } => {
                write!(formatter, "section {tag} is not seekable")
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

/// Whether the section has a declared length or patches its head on close.
enum SectionMode {
    Fixed { left: u64 },
    Seekable { head_offset: u64, written: u64 },
}

/// The section that takes frames now.
struct OpenSection {
    entry: EndEntry,
    mode: SectionMode,
    frame: u64,
    seed: Crc32c,
    crc: Crc32c,
}

/// Encodes one 20-byte section head with its CRC.
fn section_head(seed: &Crc32c, tag: u32, flags: u32, length: u64) -> [u8; 20] {
    let mut head = [0; 20];
    head[0..4].copy_from_slice(&tag.to_le_bytes());
    head[4..8].copy_from_slice(&flags.to_le_bytes());
    head[8..16].copy_from_slice(&length.to_le_bytes());
    let mut crc = seed.clone();
    crc.update(&head[0..16]);
    head[16..20].copy_from_slice(&crc.finish().to_le_bytes());
    head
}

/// Validates a caller section tag and returns its flag bits.
fn section_flags(tag: u32, criticality: Criticality) -> Result<u32, WriteError> {
    if tag == END || tag == HEADER {
        return Err(WriteError::ReservedTag(tag));
    }
    let flags = match criticality {
        Criticality::Critical => CRITICAL,
        Criticality::Optional => 0,
    };
    Ok(flags)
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
        writer.open_section(
            HEADER,
            CRITICAL,
            SectionMode::Fixed {
                left: HEADER_LENGTH,
            },
        )?;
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
        let flags = section_flags(tag, criticality)?;
        self.open_section(tag, flags, SectionMode::Fixed { left: length })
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

    fn next_section_index(&self, tag: u32) -> Result<u32, WriteError> {
        if self.tags.contains(&tag) {
            return Err(WriteError::DuplicateTag(tag));
        }
        // The count of END must fit a u32 once this section is in it.
        let count =
            u32::try_from(self.written.len() + 1).map_err(|_| WriteError::TooManySections)?;
        Ok(count - 1)
    }

    /// Closes the open section and starts the next one. A fixed section
    /// writes its head now. A seekable section writes 20 zero bytes in its
    /// place, and `end_section_seekable` patches them.
    fn open_section(&mut self, tag: u32, flags: u32, mode: SectionMode) -> Result<(), WriteError> {
        self.close_section()?;
        let index = self.next_section_index(tag)?;
        let seed = section_seed(&self.file_id, index);
        let length = match mode {
            SectionMode::Fixed { left } => {
                self.out.write_all(&section_head(&seed, tag, flags, left))?;
                left
            }
            SectionMode::Seekable { .. } => {
                self.out.write_all(&[0; 20])?;
                0
            }
        };
        self.open = Some(OpenSection {
            entry: EndEntry {
                tag,
                flags,
                length,
                crc: 0,
            },
            mode,
            frame: 0,
            seed: seed.clone(),
            crc: seed,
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
        if let SectionMode::Fixed { left } = open.mode
            && u64::from(length) > left
        {
            return Err(WriteError::FrameOverrun {
                frame: payload.len(),
                left,
            });
        }
        let mut frame_crc = frame_seed(&open.seed, open.frame);
        frame_crc.update(&length.to_le_bytes());
        let frame_pre = frame_crc.clone();
        frame_crc.update(payload);
        open.crc = combine_payload(&open.crc, &frame_pre, &frame_crc, payload.len());
        match &mut open.mode {
            SectionMode::Fixed { left } => *left -= u64::from(length),
            SectionMode::Seekable { written, .. } => *written += u64::from(length),
        }
        open.frame += 1;
        self.out.write_all(&length.to_le_bytes())?;
        self.out.write_all(payload)?;
        self.out.write_all(&frame_crc.finish().to_le_bytes())?;
        Ok(())
    }

    /// Moves the open section to the list of END, if its frames are whole.
    fn close_section(&mut self) -> Result<(), WriteError> {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        match open.mode {
            SectionMode::Fixed { left } if left > 0 => {
                let error = WriteError::SectionShort {
                    tag: open.entry.tag,
                    left,
                };
                self.open = Some(open);
                return Err(error);
            }
            SectionMode::Seekable { .. } => {
                let error = WriteError::SeekableSectionOpen {
                    tag: open.entry.tag,
                };
                self.open = Some(open);
                return Err(error);
            }
            SectionMode::Fixed { .. } => {}
        }
        let length = open.entry.length;
        self.record(&open, length);
        Ok(())
    }

    /// Adds a closed section to the list of END.
    fn record(&mut self, open: &OpenSection, length: u64) {
        self.tags.insert(open.entry.tag);
        self.written.push(EndEntry {
            length,
            crc: open.crc.finish(),
            ..open.entry
        });
    }

    /// Writes END, flushes, and gives the writer back.
    pub fn finish(mut self) -> Result<W, WriteError> {
        self.close_section()?;
        let mut crc = end_seed(&self.file_id);
        let count = u32::try_from(self.written.len()).map_err(|_| WriteError::TooManySections)?;
        let mut end = Vec::with_capacity(12 + self.written.len() * 20);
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

impl<W: Write + Seek> FileWriter<W> {
    /// Starts a section whose length is not known yet. The caller writes
    /// its frames, then closes it with `end_section_seekable`.
    pub fn begin_section_seekable(
        &mut self,
        tag: u32,
        criticality: Criticality,
    ) -> Result<(), WriteError> {
        let flags = section_flags(tag, criticality)?;
        // `close_section` writes nothing, so the position is the same before it.
        let head_offset = self.out.stream_position()?;
        let mode = SectionMode::Seekable {
            head_offset,
            written: 0,
        };
        self.open_section(tag, flags, mode)
    }

    /// Writes the real head of the open seekable section and moves it to
    /// the list of END.
    pub fn end_section_seekable(&mut self) -> Result<(), WriteError> {
        let Some(open) = self.open.take() else {
            return Err(WriteError::NoSection);
        };
        let SectionMode::Seekable {
            head_offset,
            written,
        } = open.mode
        else {
            let tag = open.entry.tag;
            self.open = Some(open);
            return Err(WriteError::SectionNotSeekable { tag });
        };
        let head = section_head(&open.seed, open.entry.tag, open.entry.flags, written);
        let end_position = self.out.stream_position()?;
        self.out.seek(SeekFrom::Start(head_offset))?;
        self.out.write_all(&head)?;
        self.out.seek(SeekFrom::Start(end_position))?;
        self.record(&open, written);
        Ok(())
    }
}
