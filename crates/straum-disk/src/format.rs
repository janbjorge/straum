//! The fixed parts of a file (ADR-0026): the magic, the version, the tags
//! and flags of the container, the file id, the HEADER section and the
//! seed of each CRC. The writer and the reader both take them from here.

use std::fs::File;
use std::io::{self, Read};

use crate::crc::Crc32c;

/// The first eight bytes of each file. They never change.
pub const MAGIC: [u8; 8] = *b"STRAUM\0\0";
/// The version of the layout. A reader reads only its own version.
pub const VERSION: u32 = 1;
/// The tag of END. No section has it.
pub const END: u32 = 0;
/// The tag of the HEADER section, the first section of each file.
pub const HEADER: u32 = 1;
/// Flag bit 0: a reader that does not know the tag cannot use the file.
pub const CRITICAL: u32 = 1;
/// The most payload bytes in one frame: 4 MiB. Pitfall 1 of the research
/// asks for less than 256 MiB under one CRC-32C.
pub const FRAME_MAX: u32 = 4 * 1024 * 1024;
/// The bytes of the HEADER payload.
pub const HEADER_LENGTH: u64 = 100;
/// The bytes of one entry of END: tag, flags, length and section CRC.
pub(crate) const END_ENTRY_LENGTH: u64 = 20;

/// The random value that makes each save different. Each CRC of the file
/// starts with it, so a section from another file fails its CRC.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileId(pub [u8; 16]);

impl FileId {
    /// A new file id from `/dev/urandom`.
    pub fn random() -> io::Result<FileId> {
        Ok(FileId(random_bytes()?))
    }
}

/// `N` bytes from `/dev/urandom`.
pub(crate) fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The payload of the HEADER section: what the start check compares with
/// PostgreSQL and with this build. The container does not compute any of
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    /// The LSN that the saved state is complete up to.
    pub lsn: u64,
    /// A checkpoint redo point that a resume streams from. The reader
    /// does not compare it with `lsn`: the start check does.
    pub redo: u64,
    /// The timeline of that LSN.
    pub timeline: u32,
    /// The system identifier of the PostgreSQL cluster.
    pub system_identifier: u64,
    /// The hash of the spec, as the caller computes it.
    pub spec_hash: [u8; 32],
    /// The hash of each spec table, column and type, as the caller
    /// computes it.
    pub schema_hash: [u8; 32],
    /// The fingerprint of the store encoding, as the caller computes it.
    pub format_fingerprint: u64,
}

impl Header {
    /// The payload: each field in order, little-endian.
    pub(crate) fn encode(&self) -> [u8; 100] {
        let mut bytes = [0; 100];
        bytes[0..8].copy_from_slice(&self.lsn.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.redo.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.timeline.to_le_bytes());
        bytes[20..28].copy_from_slice(&self.system_identifier.to_le_bytes());
        bytes[28..60].copy_from_slice(&self.spec_hash);
        bytes[60..92].copy_from_slice(&self.schema_hash);
        bytes[92..100].copy_from_slice(&self.format_fingerprint.to_le_bytes());
        bytes
    }

    /// The header in `bytes`, or `None` if they are not exactly 100.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Header> {
        let mut rest = bytes;
        let header = Header {
            lsn: u64::from_le_bytes(take(&mut rest)?),
            redo: u64::from_le_bytes(take(&mut rest)?),
            timeline: u32::from_le_bytes(take(&mut rest)?),
            system_identifier: u64::from_le_bytes(take(&mut rest)?),
            spec_hash: take(&mut rest)?,
            schema_hash: take(&mut rest)?,
            format_fingerprint: u64::from_le_bytes(take(&mut rest)?),
        };
        rest.is_empty().then_some(header)
    }
}

/// Splits `N` bytes off the front of `rest`; `None` if fewer are left.
pub(crate) fn take<const N: usize>(rest: &mut &[u8]) -> Option<[u8; N]> {
    let (head, tail) = rest.split_first_chunk::<N>()?;
    *rest = tail;
    Some(*head)
}

/// The CRC of a section head and of a section payload start with the file
/// id and the section index.
pub(crate) fn section_seed(file_id: &FileId, section: u32) -> Crc32c {
    let mut crc = Crc32c::new();
    crc.update(&file_id.0);
    crc.update(&section.to_le_bytes());
    crc
}

/// The CRC of a frame starts with the section seed and the frame index.
fn frame_seed(seed: &Crc32c, frame: u64) -> Crc32c {
    let mut crc = seed.clone();
    crc.update(&frame.to_le_bytes());
    crc
}

/// The CRC of one frame, as two states for `combine_payload`: the first
/// has the frame seed and the length, the second has the payload too.
pub(crate) fn frame_crc(
    seed: &Crc32c,
    frame: u64,
    length: u32,
    payload: &[u8],
) -> (Crc32c, Crc32c) {
    let mut pre = frame_seed(seed, frame);
    pre.update(&length.to_le_bytes());
    let mut post = pre.clone();
    post.update(payload);
    (pre, post)
}

/// One 20-byte section head: the tag, the flags and the length, then
/// their CRC with the section seed.
pub(crate) fn section_head(seed: &Crc32c, tag: u32, flags: u32, length: u64) -> [u8; 20] {
    let mut head = [0; 20];
    head[0..4].copy_from_slice(&tag.to_le_bytes());
    head[4..8].copy_from_slice(&flags.to_le_bytes());
    head[8..16].copy_from_slice(&length.to_le_bytes());
    let mut crc = seed.clone();
    crc.update(&head[0..16]);
    head[16..20].copy_from_slice(&crc.finish().to_le_bytes());
    head
}

/// The CRC of END starts with the file id.
pub(crate) fn end_seed(file_id: &FileId) -> Crc32c {
    let mut crc = Crc32c::new();
    crc.update(&file_id.0);
    crc
}
