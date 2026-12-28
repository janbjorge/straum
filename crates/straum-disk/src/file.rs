//! The save file (ADR-0026): a magic, a version, a header, the store in
//! save frames and a check. The check covers the header and each frame,
//! and the reader compares the magic and the version with its own. So a
//! change of any byte gives an error. A save frame is a length and at most
//! [`FRAME_MAX`] bytes, so a reader holds one frame at a time.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};

/// The first eight bytes of each file. They never change.
const MAGIC: [u8; 8] = *b"STRAUM\0\0";
/// The version of the layout. A reader reads only its own version.
pub const VERSION: u32 = 3;
/// The most bytes in one save frame: 4 MiB.
pub const FRAME_MAX: usize = 4 * 1024 * 1024;
const HEADER_LENGTH: usize = 100;
/// The byte where the first save frame starts.
pub const FRAMES_AT: u64 = 112;
/// The length that ends the frames. No frame has it.
const NO_FRAME: u32 = 0;

/// What the start check compares with PostgreSQL and with this build. The
/// caller computes each field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    /// The LSN that the saved state is complete up to.
    pub lsn: u64,
    /// The timeline of that LSN.
    pub timeline: u32,
    /// The system identifier of the PostgreSQL cluster.
    pub system_identifier: u64,
    pub spec_hash: [u8; 32],
    pub schema_hash: [u8; 32],
    pub format_fingerprint: u64,
    /// The snapshot time of the store, in Unix seconds.
    pub taken: u64,
}

impl Header {
    /// Each field in order, little-endian.
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(HEADER_LENGTH);
        bytes.extend_from_slice(&self.lsn.to_le_bytes());
        bytes.extend_from_slice(&self.timeline.to_le_bytes());
        bytes.extend_from_slice(&self.system_identifier.to_le_bytes());
        bytes.extend_from_slice(&self.spec_hash);
        bytes.extend_from_slice(&self.schema_hash);
        bytes.extend_from_slice(&self.format_fingerprint.to_le_bytes());
        bytes.extend_from_slice(&self.taken.to_le_bytes());
        bytes
    }

    fn decode(mut bytes: &[u8]) -> io::Result<Header> {
        let rest = &mut bytes;
        Ok(Header {
            lsn: u64::from_le_bytes(array(rest)?),
            timeline: u32::from_le_bytes(array(rest)?),
            system_identifier: u64::from_le_bytes(array(rest)?),
            spec_hash: array(rest)?,
            schema_hash: array(rest)?,
            format_fingerprint: u64::from_le_bytes(array(rest)?),
            taken: u64::from_le_bytes(array(rest)?),
        })
    }
}

/// A 64-bit check of parts of bytes. It finds damage, not an attacker.
struct Check(u64);

impl Check {
    /// Mixes `word` in as splitmix64 mixes its state. Each step is a
    /// bijection, so a change in one word always changes the check.
    fn mix(&mut self, word: u64) {
        let mut mixed = self.0 ^ word;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.0 = mixed ^ (mixed >> 31);
    }

    /// Adds one part: its words, the last one with zeros after it, then its
    /// length.
    fn update(&mut self, part: &[u8]) {
        let (words, rest) = part.as_chunks::<8>();
        for word in words {
            self.mix(u64::from_le_bytes(*word));
        }
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        self.mix(u64::from_le_bytes(last));
        self.mix(part.len() as u64);
    }
}

/// Why a file cannot be used. Only `Corrupt` means damage: for the other
/// two, the file can be correct.
#[derive(Debug)]
pub enum ReadError {
    /// The file has this version, which this build does not read.
    Unsupported(u32),
    /// The file is damaged, in these words.
    Corrupt(&'static str),
    Io(io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Unsupported(found) => write!(
                formatter,
                "unsupported file layout, not damage: the file has version {found}, \
                 and this build reads {VERSION}"
            ),
            ReadError::Corrupt(problem) => write!(formatter, "damaged file: {problem}"),
            ReadError::Io(error) => write!(formatter, "cannot read the file: {error}"),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> ReadError {
        if error.kind() == ErrorKind::UnexpectedEof {
            ReadError::Corrupt("the file ends too early")
        } else {
            ReadError::Io(error)
        }
    }
}

/// Writes a file to any writer, as one stream.
pub struct FileWriter<W: Write> {
    out: W,
    check: Check,
}

impl<W: Write> FileWriter<W> {
    /// Writes the magic, the version and the header.
    pub fn new(mut out: W, header: &Header) -> io::Result<FileWriter<W>> {
        let header = header.encode();
        out.write_all(&MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        out.write_all(&header)?;
        let mut check = Check(0);
        check.update(&header);
        Ok(FileWriter { out, check })
    }

    /// Writes one save frame of 1 to [`FRAME_MAX`] bytes.
    pub fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        let length = match u32::try_from(frame.len()) {
            Ok(length) if length != NO_FRAME && frame.len() <= FRAME_MAX => length,
            _ => return Err(io::Error::from(ErrorKind::InvalidInput)),
        };
        self.out.write_all(&length.to_le_bytes())?;
        self.out.write_all(frame)?;
        self.check.update(frame);
        Ok(())
    }

    /// Ends the frames, writes the check and gives the writer back.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.write_all(&NO_FRAME.to_le_bytes())?;
        self.out.write_all(&self.check.0.to_le_bytes())?;
        Ok(self.out)
    }
}

/// The next save frame of `input`, or `None` after the last one. It
/// allocates at most [`FRAME_MAX`] bytes, also for a damaged length.
pub fn read_frame(input: &mut impl Read) -> Result<Option<Vec<u8>>, ReadError> {
    let length = u32::from_le_bytes(array(input)?);
    if length == NO_FRAME {
        return Ok(None);
    }
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    if length > FRAME_MAX {
        return Err(ReadError::Corrupt("a save frame is too long"));
    }
    let mut frame = vec![0; length];
    input.read_exact(&mut frame)?;
    Ok(Some(frame))
}

/// What the reader found in a file, up to the first problem.
#[derive(Debug, Default)]
pub struct Report {
    pub version: Option<u32>,
    /// With a problem, the check did not prove the header.
    pub header: Option<Header>,
    /// The first problem; `None` if the file is whole.
    pub problem: Option<ReadError>,
}

/// Reads `input` whole and compares its check.
pub fn inspect(mut input: impl Read) -> Report {
    let mut report = Report::default();
    report.problem = read_through(&mut input, &mut report).err();
    report
}

/// The version comes before the check, so a file of another version is
/// unsupported, not damaged.
fn read_through(input: &mut impl Read, report: &mut Report) -> Result<(), ReadError> {
    if array(input)? != MAGIC {
        return Err(ReadError::Corrupt("the magic is not Straum's"));
    }
    let version = u32::from_le_bytes(array(input)?);
    report.version = Some(version);
    if version != VERSION {
        return Err(ReadError::Unsupported(version));
    }
    let header: [u8; HEADER_LENGTH] = array(input)?;
    report.header = Some(Header::decode(&header)?);
    let mut check = Check(0);
    check.update(&header);
    while let Some(frame) = read_frame(input)? {
        check.update(&frame);
    }
    if u64::from_le_bytes(array(input)?) != check.0 {
        return Err(ReadError::Corrupt("the check does not match"));
    }
    if input.take(1).read_to_end(&mut Vec::new())? != 0 {
        return Err(ReadError::Corrupt("bytes follow the end"));
    }
    Ok(())
}

fn array<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}
