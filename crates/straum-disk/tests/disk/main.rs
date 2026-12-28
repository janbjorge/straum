//! The tests of the save file (ADR-0026), through the public API only:
//! `file.rs` the bytes and each kind of damage, `save.rs` the durable
//! save.

mod file;
mod save;

use straum_disk::{FileWriter, Header, ReadError, inspect, read_frame};

/// A header whose fields all differ, so that a field in the wrong place
/// shows.
pub(crate) fn header() -> Header {
    Header {
        lsn: 0x0000_0001_6b37_4d48,
        timeline: 3,
        system_identifier: 0x7300_1234_5678_9abc,
        spec_hash: std::array::from_fn(|index| 0x40 + u8::try_from(index).unwrap()),
        schema_hash: std::array::from_fn(|index| 0x80 + u8::try_from(index).unwrap()),
        format_fingerprint: 0x0102_0304_0506_0708,
        taken: 1_700_000_000,
    }
}

/// The bytes of a file with `frames`.
pub(crate) fn write(header: &Header, frames: &[&[u8]]) -> Vec<u8> {
    let mut writer = FileWriter::new(Vec::new(), header).unwrap();
    for frame in frames {
        writer.write_frame(frame).unwrap();
    }
    writer.finish().unwrap()
}

/// The header and the frames of `bytes`, once the check matched.
pub(crate) fn read(bytes: &[u8]) -> Result<(Header, Vec<Vec<u8>>), ReadError> {
    let report = inspect(bytes);
    if let Some(problem) = report.problem {
        return Err(problem);
    }
    let start = usize::try_from(straum_disk::FRAMES_AT).unwrap();
    let mut rest = &bytes[start..];
    let mut frames = Vec::new();
    while let Some(frame) = read_frame(&mut rest)? {
        frames.push(frame);
    }
    Ok((report.header.unwrap(), frames))
}
