//! Random damage of random files: bytes written over, ranges copied over
//! other ranges, ranges swapped, put in and taken out. The reader never
//! panics, and gives an error for each file whose bytes changed.

use straum_disk::{ReadError, Unsupported};

use crate::{ID, Rng, random_header, random_sections, read, write};

/// One random change of `bytes`, and its name for a failure message.
pub(crate) fn damage(random: &mut Rng, bytes: &mut Vec<u8>) -> &'static str {
    let length = bytes.len();
    let span = 1 + random.below(64.min(length / 2));
    let from = random.below(length - span);
    let to = random.below(length - span);
    match random.below(5) {
        0 => {
            for _ in 0..=random.below(8) {
                let at = random.below(length);
                bytes[at] = random.bytes(1)[0];
            }
            "overwrite"
        }
        1 => {
            bytes.copy_within(from..from + span, to);
            "splice"
        }
        2 => {
            let (first, second) = if from < to { (from, to) } else { (to, from) };
            let span = span.min(second - first);
            for offset in 0..span {
                bytes.swap(first + offset, second + offset);
            }
            "reorder"
        }
        3 => {
            let copy = bytes[from..from + span].to_vec();
            bytes.splice(to..to, copy);
            "insert"
        }
        _ => {
            bytes.drain(from..from + span);
            "delete"
        }
    }
}

/// For 2000 seeds, a random file with one random change gives an error,
/// unless the change left each byte as it was. A change in the version
/// gives an unsupported version; each other change gives damage.
#[test]
fn random_damage_never_reads_as_written() {
    for seed in 0..2000 {
        let mut random = Rng(seed);
        let header = random_header(&mut random);
        let sections = random_sections(&mut random);
        let tags: Vec<u32> = sections.iter().map(|section| section.tag).collect();
        let bytes = write(ID, &header, &sections);
        let mut damaged = bytes.clone();
        let kind = damage(&mut random, &mut damaged);
        if damaged == bytes {
            continue;
        }
        match read(&damaged, &tags) {
            Err(ReadError::Corrupt(_) | ReadError::Unsupported(Unsupported::Version { .. })) => {}
            other => panic!("seed {seed}, {kind}: {other:?}"),
        }
    }
}
