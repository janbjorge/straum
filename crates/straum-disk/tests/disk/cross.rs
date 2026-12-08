//! Correct parts moved: a section or a frame from a file with another
//! file id, at the same offset; two frames or two sections swapped; a
//! section two times. Each part passes a CRC without a seed, so only the
//! seeds of the file id and the indexes find the move.

use std::ops::Range;

use straum_disk::{Criticality, Problem, inspect};

use crate::{ID, OTHER_ID, Section, corrupt, cut, header, read, write};

const KNOWN: &[u32] = &[7, 8];

/// Two sections of the same size, each in three frames of 8 bytes.
fn sections() -> Vec<Section> {
    let payload: Vec<u8> = (0u8..24).collect();
    vec![
        Section {
            tag: 7,
            criticality: Criticality::Critical,
            frames: cut(&payload, 8),
        },
        Section {
            tag: 8,
            criticality: Criticality::Critical,
            frames: cut(&payload, 8),
        },
    ]
}

/// The byte range of each section and of each frame of `bytes`.
fn ranges(bytes: &[u8]) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let report = inspect(bytes, bytes.len() as u64, KNOWN);
    let end = report.end.expect("END").offset;
    let mut sections = Vec::new();
    let mut frames = Vec::new();
    for (index, section) in report.sections.iter().enumerate() {
        let next = report
            .sections
            .get(index + 1)
            .map_or(end, |next| next.offset);
        sections.push(to_usize(section.offset)..to_usize(next));
        // Each frame is its length, its payload and its CRC, after a
        // section head of 20 bytes.
        let mut start = to_usize(section.offset) + 20;
        while start < to_usize(next) {
            let length = u32::from_le_bytes(bytes[start..start + 4].try_into().expect("4 bytes"));
            frames.push(start..start + 8 + length as usize);
            start += 8 + length as usize;
        }
    }
    (sections, frames)
}

fn to_usize(offset: u64) -> usize {
    usize::try_from(offset).expect("a small file")
}

/// Each section of a file with another file id, at the same offset, is
/// damage. The same section of the file itself is no change.
#[test]
fn a_section_from_another_file_is_damage() {
    let file = write(ID, &header(), &sections());
    let other = write(OTHER_ID, &header(), &sections());
    let (sections, _) = ranges(&file);
    assert_eq!(sections.len(), 3);
    for range in sections {
        let mut moved = file.clone();
        moved[range.clone()].copy_from_slice(&file[range.clone()]);
        assert!(read(&moved, KNOWN).is_ok());
        moved[range.clone()].copy_from_slice(&other[range.clone()]);
        assert_eq!(
            corrupt(&moved, KNOWN).offset,
            range.start as u64,
            "{range:?}"
        );
    }
}

/// Each frame of a file with another file id, at the same offset, is
/// damage, with the offset of that frame.
#[test]
fn a_frame_from_another_file_is_damage() {
    let file = write(ID, &header(), &sections());
    let other = write(OTHER_ID, &header(), &sections());
    let (_, frames) = ranges(&file);
    assert_eq!(frames.len(), 7);
    for range in frames {
        let mut moved = file.clone();
        moved[range.clone()].copy_from_slice(&other[range.clone()]);
        let found = corrupt(&moved, KNOWN);
        assert_eq!(
            (found.problem, found.offset),
            (Problem::FrameCrc, range.start as u64)
        );
    }
}

/// Two frames of one section, swapped, are damage: each CRC has the index
/// of its frame.
#[test]
fn swapped_frames_are_damage() {
    let file = write(ID, &header(), &sections());
    let (_, frames) = ranges(&file);
    let (first, second) = (frames[1].clone(), frames[2].clone());
    let mut swapped = file.clone();
    swapped[first.clone()].copy_from_slice(&file[second.clone()]);
    swapped[second].copy_from_slice(&file[first.clone()]);
    let found = corrupt(&swapped, KNOWN);
    assert_eq!(
        (found.problem, found.offset),
        (Problem::FrameCrc, first.start as u64)
    );
}

/// Two sections of the same size, swapped, are damage: each CRC has the
/// index of its section.
#[test]
fn swapped_sections_are_damage() {
    let file = write(ID, &header(), &sections());
    let (sections, _) = ranges(&file);
    let (first, second) = (sections[1].clone(), sections[2].clone());
    assert_eq!(first.len(), second.len());
    let mut swapped = file.clone();
    swapped[first.clone()].copy_from_slice(&file[second.clone()]);
    swapped[second].copy_from_slice(&file[first.clone()]);
    let found = corrupt(&swapped, KNOWN);
    assert_eq!(
        (found.problem, found.offset),
        (Problem::HeadCrc, first.start as u64)
    );
}

/// A section written two times in a row is damage.
#[test]
fn a_section_two_times_is_damage() {
    let file = write(ID, &header(), &sections());
    let (sections, _) = ranges(&file);
    let section = sections[1].clone();
    let mut doubled = file.clone();
    doubled.splice(section.end..section.end, file[section.clone()].to_vec());
    let found = corrupt(&doubled, KNOWN);
    assert_eq!(
        (found.problem, found.offset),
        (Problem::HeadCrc, section.end as u64)
    );
}
