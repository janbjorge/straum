//! `straum inspect` on save files that a test writes: a whole file, a
//! damaged one, one of another version, a cut one, a missing one and a
//! directory. Each gives its own exit code and its own text.

use std::fs::{self, File};

use straum_disk::{Criticality, FileId, FileWriter, Header};

use crate::{Scratch, output, straum};

/// The byte where the first save frame of section 1 starts.
const FRAME_0: usize = 152;

/// A whole file: HEADER, then an optional section of tag 7 in three save
/// frames.
fn whole() -> Vec<u8> {
    let header = Header {
        lsn: 0x0000_0001_6B37_4800,
        timeline: 3,
        ..Header::default()
    };
    let mut writer = FileWriter::new(Vec::new(), FileId([0x22; 16]), &header).unwrap();
    writer
        .write_section(7, Criticality::Optional, b"0123456789", 4)
        .unwrap();
    writer.finish().unwrap()
}

/// `straum inspect` on a file that holds `bytes`: its exit code, stdout,
/// stderr and path.
fn inspect(bytes: &[u8]) -> (Option<i32>, String, String, String) {
    let scratch = Scratch::new();
    let path = scratch.path.join("save").to_str().unwrap().to_owned();
    fs::write(&path, bytes).unwrap();
    let (code, stdout, stderr) = output(&mut straum(&["inspect", &path]));
    // The command only reads the file.
    assert_eq!(fs::read(&path).unwrap(), bytes);
    (code, stdout, stderr, path)
}

#[test]
fn a_whole_file_exits_with_0() {
    let (code, stdout, stderr, path) = inspect(&whole());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stderr, "");
    assert!(stdout.starts_with(&format!("file:               {path}, 238 bytes\n")));
    for line in [
        "version:            1",
        "file id:            22222222222222222222222222222222",
        "LSN:                1/6B374800",
        "section 1:          tag 7, unknown, optional, flags 0x0, 10 bytes at byte 132",
        "  frames:           3 read, each CRC matches",
        "END:                at byte 186, 2 sections, matches",
    ] {
        assert!(stdout.contains(&format!("{line}\n")), "{line}\n{stdout}");
    }
    assert!(stdout.ends_with("problem:            none, the file is whole\n"));
}

/// A server holds a lock while it saves. The command takes none, so it
/// reads a file that another process holds a lock on.
#[test]
fn a_locked_file_is_read() {
    let scratch = Scratch::new();
    let path = scratch.path.join("save");
    fs::write(&path, whole()).unwrap();
    let held = File::open(&path).unwrap();
    held.try_lock().unwrap();
    let (code, _, stderr) = output(&mut straum(&["inspect", path.to_str().unwrap()]));
    assert_eq!(code, Some(0), "{stderr}");
}

#[test]
fn a_flipped_bit_exits_with_4_and_names_the_frame() {
    let mut bytes = whole();
    bytes[FRAME_0 + 5] ^= 1;
    let (code, stdout, stderr, path) = inspect(&bytes);
    assert_eq!(code, Some(4), "{stderr}");
    let said = "damaged file: the CRC of the frame does not match at byte 152, section 1, frame 0";
    assert_eq!(stderr, format!("straum: {path}: {said}\n"));
    assert!(
        stdout.ends_with(&format!("problem:            {said}\n")),
        "{stdout}"
    );
    let frames = "  frames:           1 read, the CRC of frame 0 at byte 152 does not match\n";
    assert!(stdout.contains(frames), "{stdout}");
}

#[test]
fn a_cut_file_exits_with_4() {
    let bytes = whole();
    let (code, stdout, stderr, path) = inspect(&bytes[..bytes.len() - 1]);
    assert_eq!(code, Some(4), "{stderr}");
    assert!(
        stderr.starts_with(&format!("straum: {path}: damaged file: ")),
        "{stderr}"
    );
    assert!(stdout.contains("END:                "), "{stdout}");
}

#[test]
fn another_version_exits_with_5_and_says_it_is_not_damage() {
    let mut bytes = whole();
    bytes[8] = 2;
    let (code, stdout, stderr, path) = inspect(&bytes);
    assert_eq!(code, Some(5), "{stderr}");
    let said =
        "unsupported file layout, not damage: the file has version 2, and this build reads 1";
    assert_eq!(stderr, format!("straum: {path}: {said}\n"));
    assert!(stdout.contains("version:            2\n"), "{stdout}");
}

#[test]
fn a_file_that_cannot_be_read_exits_with_1() {
    let scratch = Scratch::new();
    let missing = scratch.path.join("missing").to_str().unwrap().to_owned();
    let (code, stdout, stderr) = output(&mut straum(&["inspect", &missing]));
    assert_eq!(code, Some(1));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        format!("straum: reading {missing}: No such file or directory (os error 2)\n")
    );
    // A directory opens, and the first read fails.
    let directory = scratch.path.to_str().unwrap();
    let (code, stdout, stderr) = output(&mut straum(&["inspect", directory]));
    assert_eq!(code, Some(1), "{stderr}");
    let said = format!("straum: {directory}: cannot read the file: ");
    assert!(stderr.starts_with(&said), "{stderr}");
    let problem = "problem:            cannot read the file: ";
    assert!(stdout.contains(problem), "{stdout}");
}
