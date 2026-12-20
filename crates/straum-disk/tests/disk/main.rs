//! The tests of the file container (ADR-0026), through its public API
//! only. `reference.rs` holds a second encoder with a bit-at-a-time CRC,
//! which the tests compare with the crate and use to build broken files.
//! The tests are split by subject: `attack.rs` the attacks after the
//! first tests, `crc.rs` the CRC, `round_trip.rs`
//! write then read, `golden.rs` the frozen bytes of version 2,
//! `sweep.rs` each bit, cut and block of a file, `random.rs` random
//! damage, `cross.rs` parts moved between and inside files,
//! `hostile.rs` each problem the reader names, `unsupported.rs` the
//! files of another layout, `writer.rs` the rules of the writer,
//! `inspect.rs` the report and `save.rs` the durable save.

mod attack;
mod crc;
mod cross;
mod golden;
mod hostile;
mod inspect;
mod random;
mod reference;
mod round_trip;
mod save;
mod sweep;
mod unsupported;
mod writer;

use std::time::Duration;

use reference::RawFile;
use straum_disk::{Corrupt, Criticality, FileId, FileReader, FileWriter, Header, ReadError};

/// splitmix64 from a fixed seed, as in the other crates: a test helper
/// cannot cross crates (ADR-0002).
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^ (bits >> 31)
    }

    /// A number in `0..bound`.
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).expect("a usize fits a u64");
        usize::try_from(self.next() % bound).expect("below a usize")
    }

    pub(crate) fn bytes(&mut self, count: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(count);
        for _ in 0..count {
            bytes.push(self.next().to_le_bytes()[0]);
        }
        bytes
    }
}

/// The file id of most tests.
pub(crate) const ID: FileId = FileId([
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
]);
/// A second file id, for parts moved between files.
pub(crate) const OTHER_ID: FileId = FileId([0xa5; 16]);

/// A header whose fields all differ, so that a field in the wrong place
/// shows.
pub(crate) fn header() -> Header {
    let mut spec_hash = [0; 32];
    for (index, byte) in spec_hash.iter_mut().enumerate() {
        *byte = u8::try_from(index).expect("below 256") + 0x40;
    }
    let mut schema_hash = [0; 32];
    for (index, byte) in schema_hash.iter_mut().enumerate() {
        *byte = u8::try_from(index).expect("below 256") + 0x80;
    }
    Header {
        lsn: 0x0000_0001_6b37_4d48,
        timeline: 3,
        system_identifier: 0x7300_1234_5678_9abc,
        spec_hash,
        schema_hash,
        format_fingerprint: 0x0102_0304_0506_0708,
    }
}

/// A section as a test writes it: each frame as the caller cuts it.
pub(crate) struct Section {
    pub(crate) tag: u32,
    pub(crate) criticality: Criticality,
    pub(crate) frames: Vec<Vec<u8>>,
}

/// `payload` cut in frames of `size` bytes, the last one shorter.
pub(crate) fn cut(payload: &[u8], size: usize) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    for frame in payload.chunks(size) {
        frames.push(frame.to_vec());
    }
    frames
}

/// The bytes of a file that the crate's writer writes.
pub(crate) fn write(file_id: FileId, header: &Header, sections: &[Section]) -> Vec<u8> {
    let mut writer = FileWriter::new(Vec::new(), file_id, header).expect("the header writes");
    for section in sections {
        let length = section.frames.iter().map(Vec::len).sum::<usize>() as u64;
        writer
            .begin_section(section.tag, section.criticality, length)
            .expect("a valid section");
        for frame in &section.frames {
            writer.write_frame(frame).expect("a valid frame");
        }
    }
    writer.finish().expect("END writes")
}

/// A section as the reader gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadSection {
    pub(crate) tag: u32,
    pub(crate) flags: u32,
    pub(crate) frames: Vec<Vec<u8>>,
}

/// A whole file as the reader gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadFile {
    pub(crate) file_id: FileId,
    pub(crate) header: Header,
    pub(crate) sections: Vec<ReadSection>,
}

/// Reads `bytes` whole, each known section and each of its frames.
pub(crate) fn read(bytes: &[u8], known: &[u32]) -> Result<ReadFile, ReadError> {
    let mut reader = FileReader::open(bytes, bytes.len() as u64, known)?;
    let mut sections = Vec::new();
    while let Some(info) = reader.next_section()? {
        let mut frames = Vec::new();
        while let Some(frame) = reader.next_frame()? {
            frames.push(frame.to_vec());
        }
        sections.push(ReadSection {
            tag: info.tag,
            flags: info.flags,
            frames,
        });
    }
    Ok(ReadFile {
        file_id: reader.file_id(),
        header: reader.header().clone(),
        sections,
    })
}

/// The damage that the reader finds in `bytes`; the test fails if it
/// finds none, or another kind of error.
pub(crate) fn corrupt(bytes: &[u8], known: &[u32]) -> Corrupt {
    match read(bytes, known) {
        Err(ReadError::Corrupt(corrupt)) => corrupt,
        other => panic!("expected damage, got {other:?}"),
    }
}

/// Random sections: up to six, each with its own tag, a random
/// criticality, up to 2000 bytes and random frame cuts.
pub(crate) fn random_sections(random: &mut Rng) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for _ in 0..random.below(7) {
        let tag = 2 + u32::try_from(random.below(40)).expect("below 40");
        if sections.iter().any(|section| section.tag == tag) {
            continue;
        }
        let criticality = if random.below(2) == 0 {
            Criticality::Critical
        } else {
            Criticality::Optional
        };
        let length = random.below(2000);
        let payload = random.bytes(length);
        let mut frames = Vec::new();
        let mut rest = payload.as_slice();
        while !rest.is_empty() {
            let largest = [1, 3, 64, 700, rest.len()][random.below(5)].min(rest.len());
            let (frame, tail) = rest.split_at(1 + random.below(largest));
            frames.push(frame.to_vec());
            rest = tail;
        }
        sections.push(Section {
            tag,
            criticality,
            frames,
        });
    }
    sections
}

/// A random header.
pub(crate) fn random_header(random: &mut Rng) -> Header {
    Header {
        lsn: random.next(),
        timeline: u32::try_from(random.next() >> 32).expect("32 bits"),
        system_identifier: random.next(),
        spec_hash: random.bytes(32).try_into().expect("32 bytes"),
        schema_hash: random.bytes(32).try_into().expect("32 bytes"),
        format_fingerprint: random.next(),
    }
}

/// The section count of the tests that time many sections.
pub(crate) const MANY: u32 = 20_000;

/// Asserts that `time(count)` grows with the count, not with its square.
/// For `MANY` sections it must be less than 40 times the time for a
/// twentieth of them. Linear code gives about 20, and square code gives
/// about 400. Each round times the two counts one after the other, so
/// that they see the same load from parallel tests. The median of 5
/// rounds cuts noise.
pub(crate) fn assert_linear(time: impl Fn(u32) -> Duration) {
    let mut ratios: Vec<f64> = (0..5)
        .map(|_| {
            let twentieth = time(MANY / 20);
            time(MANY).as_secs_f64() / twentieth.as_secs_f64()
        })
        .collect();
    ratios.sort_by(f64::total_cmp);
    assert!(ratios[2] < 40.0, "the time ratios are {ratios:.1?}");
}

/// The tags that the sample file has and the reader knows.
pub(crate) const SAMPLE_KNOWN: &[u32] = &[5];

/// The sections of the sample: an optional section with a tag that the
/// reader does not know, in six frames of at most 7 bytes, and a critical
/// section with no payload.
pub(crate) fn sample_sections() -> Vec<Section> {
    let payload: Vec<u8> = (0u8..40).map(|byte| byte.wrapping_mul(37) ^ 0x5a).collect();
    vec![
        Section {
            tag: 77,
            criticality: Criticality::Optional,
            frames: cut(&payload, 7),
        },
        Section {
            tag: 5,
            criticality: Criticality::Critical,
            frames: Vec::new(),
        },
    ]
}

/// A change of a file, as a failure message names it: bit `n` flipped,
/// or the file cut to `n` bytes.
#[derive(Debug)]
pub(crate) enum Mutation {
    Bit(usize),
    Cut(usize),
}

impl std::fmt::Display for Mutation {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bit(bit) => write!(out, "bit {bit} flipped"),
            Self::Cut(length) => write!(out, "cut to {length} bytes"),
        }
    }
}

/// Each single bit flip and each cut of `bytes`, from no bytes to one
/// byte short.
pub(crate) fn mutations(bytes: &[u8]) -> impl Iterator<Item = (Mutation, Vec<u8>)> + '_ {
    let flips = (0..bytes.len() * 8).map(|bit| {
        let mut flipped = bytes.to_vec();
        flipped[bit / 8] ^= 1 << (bit % 8);
        (Mutation::Bit(bit), flipped)
    });
    let cuts = (0..bytes.len()).map(|length| (Mutation::Cut(length), bytes[..length].to_vec()));
    flips.chain(cuts)
}

/// The random file of `seed`: the random source after it, the tags of its
/// sections and its bytes.
pub(crate) fn random_file(seed: u64) -> (Rng, Vec<u32>, Vec<u8>) {
    let mut random = Rng(seed);
    let header = random_header(&mut random);
    let sections = random_sections(&mut random);
    let tags = sections.iter().map(|section| section.tag).collect();
    let bytes = write(ID, &header, &sections);
    (random, tags, bytes)
}

impl RawFile {
    /// The reference encoder's file with the same sections as `sections`.
    pub(crate) fn from_sections(file_id: FileId, header: &Header, sections: &[Section]) -> Self {
        let mut raw = Self::new(file_id, header);
        for section in sections {
            let frames: Vec<&[u8]> = section.frames.iter().map(Vec::as_slice).collect();
            let flags = u32::from(section.criticality == Criticality::Critical);
            raw = raw.section(section.tag, flags, &frames);
        }
        raw
    }
}

/// The small file of the sweeps and the golden file `sample-v2.straum`.
pub(crate) fn sample() -> Vec<u8> {
    write(ID, &header(), &sample_sections())
}
