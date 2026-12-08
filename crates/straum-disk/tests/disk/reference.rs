//! A second encoder of the layout, written apart from the crate, with a
//! CRC that takes one bit at a time. The tests compare it with the crate's
//! writer, and change its fields to build the broken files that the
//! writer refuses to write.

use straum_disk::{EndEntry, FileId, HEADER, Header};

const POLYNOMIAL: u32 = 0x82F6_3B78;

/// CRC-32C one bit at a time, straight from the definition.
pub(crate) fn bitwise_crc(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ POLYNOMIAL
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A frame as the reference writes it. `length` is the stored length,
/// which a test can set apart from the payload.
#[derive(Clone)]
pub(crate) struct RawFrame {
    pub(crate) length: u32,
    pub(crate) payload: Vec<u8>,
    /// A stored CRC in place of the right one.
    pub(crate) crc: Option<u32>,
}

impl RawFrame {
    pub(crate) fn new(payload: &[u8]) -> RawFrame {
        let length = u32::try_from(payload.len()).expect("a test frame is short");
        RawFrame {
            length,
            payload: payload.to_vec(),
            crc: None,
        }
    }
}

/// A section as the reference writes it.
#[derive(Clone)]
pub(crate) struct RawSection {
    pub(crate) tag: u32,
    pub(crate) flags: u32,
    pub(crate) length: u64,
    pub(crate) frames: Vec<RawFrame>,
    /// A stored head CRC in place of the right one.
    pub(crate) head_crc: Option<u32>,
}

/// A file as the reference writes it. Each field is open to a test.
#[derive(Clone)]
pub(crate) struct RawFile {
    pub(crate) magic: [u8; 8],
    pub(crate) version: u32,
    pub(crate) file_id: [u8; 16],
    pub(crate) sections: Vec<RawSection>,
    /// A count of END in place of the right one.
    pub(crate) end_count: Option<u32>,
    /// Entries of END in place of the right ones.
    pub(crate) end_entries: Option<Vec<EndEntry>>,
    pub(crate) end_crc: Option<u32>,
    /// False: no CRC starts with the file id and the indexes.
    pub(crate) seeded: bool,
}

/// The payload of HEADER, each field in order.
pub(crate) fn header_bytes(header: &Header) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&header.lsn.to_le_bytes());
    bytes.extend_from_slice(&header.redo.to_le_bytes());
    bytes.extend_from_slice(&header.timeline.to_le_bytes());
    bytes.extend_from_slice(&header.system_identifier.to_le_bytes());
    bytes.extend_from_slice(&header.spec_hash);
    bytes.extend_from_slice(&header.schema_hash);
    bytes.extend_from_slice(&header.format_fingerprint.to_le_bytes());
    bytes
}

impl RawFile {
    /// A file with HEADER in one frame and no other section.
    pub(crate) fn new(file_id: FileId, header: &Header) -> RawFile {
        let raw = RawFile {
            magic: *b"STRAUM\0\0",
            version: 1,
            file_id: file_id.0,
            sections: Vec::new(),
            end_count: None,
            end_entries: None,
            end_crc: None,
            seeded: true,
        };
        raw.section(HEADER, 1, &[&header_bytes(header)])
    }

    /// Adds a section whose length is the sum of its frames.
    pub(crate) fn section(mut self, tag: u32, flags: u32, frames: &[&[u8]]) -> RawFile {
        let frames: Vec<RawFrame> = frames.iter().map(|frame| RawFrame::new(frame)).collect();
        let length = frames.iter().map(|frame| frame.payload.len() as u64).sum();
        self.sections.push(RawSection {
            tag,
            flags,
            length,
            frames,
            head_crc: None,
        });
        self
    }

    fn seed(&self, section: usize, frame: Option<u64>) -> Vec<u8> {
        let mut seed = Vec::new();
        if self.seeded {
            seed.extend_from_slice(&self.file_id);
            seed.extend_from_slice(&u32::try_from(section).expect("few sections").to_le_bytes());
            if let Some(frame) = frame {
                seed.extend_from_slice(&frame.to_le_bytes());
            }
        }
        seed
    }

    /// The right entry of END for section `index`.
    pub(crate) fn entry(&self, index: usize) -> EndEntry {
        let section = &self.sections[index];
        let mut covered = self.seed(index, None);
        for frame in &section.frames {
            covered.extend_from_slice(&frame.payload);
        }
        let crc = bitwise_crc(&covered);
        EndEntry {
            tag: section.tag,
            flags: section.flags,
            length: section.length,
            crc,
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&self.magic);
        bytes.extend_from_slice(&self.version.to_le_bytes());
        bytes.extend_from_slice(&self.file_id);
        for (index, section) in self.sections.iter().enumerate() {
            self.encode_section(&mut bytes, index, section);
        }
        self.encode_end(&mut bytes);
        bytes
    }

    fn encode_section(&self, bytes: &mut Vec<u8>, index: usize, section: &RawSection) {
        let mut head = Vec::new();
        head.extend_from_slice(&section.tag.to_le_bytes());
        head.extend_from_slice(&section.flags.to_le_bytes());
        head.extend_from_slice(&section.length.to_le_bytes());
        let mut covered = self.seed(index, None);
        covered.extend_from_slice(&head);
        bytes.extend_from_slice(&head);
        let crc = section.head_crc.unwrap_or_else(|| bitwise_crc(&covered));
        bytes.extend_from_slice(&crc.to_le_bytes());
        for (frame_index, frame) in section.frames.iter().enumerate() {
            let mut covered = self.seed(index, Some(frame_index as u64));
            covered.extend_from_slice(&frame.length.to_le_bytes());
            covered.extend_from_slice(&frame.payload);
            bytes.extend_from_slice(&frame.length.to_le_bytes());
            bytes.extend_from_slice(&frame.payload);
            let crc = frame.crc.unwrap_or_else(|| bitwise_crc(&covered));
            bytes.extend_from_slice(&crc.to_le_bytes());
        }
    }

    fn encode_end(&self, bytes: &mut Vec<u8>) {
        let entries = match &self.end_entries {
            Some(entries) => entries.clone(),
            None => (0..self.sections.len())
                .map(|index| self.entry(index))
                .collect(),
        };
        let count = u32::try_from(entries.len()).expect("few sections");
        let mut end = Vec::new();
        end.extend_from_slice(&0u32.to_le_bytes());
        end.extend_from_slice(&self.end_count.unwrap_or(count).to_le_bytes());
        for entry in entries {
            end.extend_from_slice(&entry.tag.to_le_bytes());
            end.extend_from_slice(&entry.flags.to_le_bytes());
            end.extend_from_slice(&entry.length.to_le_bytes());
            end.extend_from_slice(&entry.crc.to_le_bytes());
        }
        let mut covered = Vec::new();
        if self.seeded {
            covered.extend_from_slice(&self.file_id);
        }
        covered.extend_from_slice(&end);
        let crc = self.end_crc.unwrap_or_else(|| bitwise_crc(&covered));
        bytes.extend_from_slice(&end);
        bytes.extend_from_slice(&crc.to_le_bytes());
    }
}
