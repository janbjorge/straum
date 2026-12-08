//! `straum inspect FILE`: a report on a save file for a person
//! (ADR-0026). `straum_disk::inspect` reads the file and stops at the
//! first problem. `text` writes each part that the reader found as one
//! line, then the problem. `main.rs` opens the file, prints the text and
//! picks the exit code. It only reads the file, so it works on a file
//! that a running Straum holds.

use std::fmt::Write;

use straum_app::Lsn;
use straum_disk::{HEADER, Report, SectionReport};

use crate::saved::STORE;

/// The tags that this build knows, other than HEADER.
pub(crate) const KNOWN_TAGS: &[u32] = &[STORE];

/// The report as lines, with the problem last.
pub(crate) fn text(path: &str, report: &Report) -> String {
    let mut lines = vec![format!(
        "file:               {path}, {} bytes",
        report.length
    )];
    lines.push(format!(
        "version:            {}",
        or_not_read(report.version)
    ));
    let file_id = report.file_id.map(|file_id| hex(&file_id.0));
    lines.push(format!("file id:            {}", or_not_read(file_id)));
    match &report.header {
        Some(header) => {
            lines.push(format!("LSN:                {}", Lsn(header.lsn)));
            lines.push(format!("redo point:         {}", Lsn(header.redo)));
            lines.push(format!("timeline:           {}", header.timeline));
            let system = header.system_identifier;
            lines.push(format!("system identifier:  {system}"));
            lines.push(format!("spec hash:          {}", hex(&header.spec_hash)));
            lines.push(format!("schema hash:        {}", hex(&header.schema_hash)));
            let fingerprint = header.format_fingerprint;
            lines.push(format!("format fingerprint: {fingerprint:016x}"));
        }
        None => lines.push("header:             not read".to_owned()),
    }
    for section in &report.sections {
        lines.push(section_line(section));
        lines.push(format!("  frames:           {}", frames(section)));
    }
    let end = match report.end {
        Some(end) if end.matches => {
            format!("at byte {}, {} sections, matches", end.offset, end.count)
        }
        Some(end) => format!(
            "at byte {}, {} sections, does not match",
            end.offset, end.count
        ),
        None => "not read".to_owned(),
    };
    lines.push(format!("END:                {end}"));
    let problem = match &report.problem {
        Some(problem) => problem.to_string(),
        None => "none, the file is whole".to_owned(),
    };
    lines.push(format!("problem:            {problem}"));
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// `section 1:  tag 7, unknown, optional, flags 0x0, 10 bytes at byte 156`.
fn section_line(section: &SectionReport) -> String {
    let name = if section.tag == HEADER {
        "HEADER".to_owned()
    } else if section.known {
        format!("tag {}", section.tag)
    } else {
        format!("tag {}, unknown", section.tag)
    };
    let criticality = if section.critical {
        "critical"
    } else {
        "optional"
    };
    format!(
        "section {:<11} {name}, {criticality}, flags {:#x}, {} bytes at byte {}",
        format!("{}:", section.index),
        section.flags,
        section.length,
        section.offset
    )
}

/// The frames read and the CRC result of each. The reader stops at the
/// first frame whose CRC does not match, so only the last can fail.
fn frames(section: &SectionReport) -> String {
    let count = section.frames.len();
    for frame in &section.frames {
        if !frame.crc_matches {
            return format!(
                "{count} read, the CRC of frame {} at byte {} does not match",
                frame.index, frame.offset
            );
        }
    }
    if section.crc.is_none() {
        return format!("{count} read, each CRC matches, the section is not whole");
    }
    format!("{count} read, each CRC matches")
}

/// The value, or `not read` where the reader stopped before it.
// Generic: the version is a number, the file id a text.
fn or_not_read<T: ToString>(value: Option<T>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "not read".to_owned(),
    }
}

/// The bytes as lower-case hex, two digits each.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("a String takes any text");
    }
    text
}

#[cfg(test)]
mod tests;
