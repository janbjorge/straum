//! `straum inspect FILE`: a report on a save file for a person
//! (ADR-0026). `straum_disk::inspect` reads the file whole. `text` writes
//! the version, each field of the header and the problem as one line each.
//! `main.rs` opens the file, prints the text and picks the exit code. It
//! only reads the file, so it works on a file that a running Straum holds.

use std::fmt::Write;

use straum_app::Lsn;
use straum_disk::Report;

/// The report as lines, with the problem last. `length` is that of the
/// file.
pub(crate) fn text(path: &str, length: u64, report: &Report) -> String {
    let version = match report.version {
        Some(version) => version.to_string(),
        None => "not read".to_owned(),
    };
    let mut lines = vec![
        format!("file:               {path}, {length} bytes"),
        format!("version:            {version}"),
    ];
    match &report.header {
        Some(header) => {
            lines.push(format!("LSN:                {}", Lsn(header.lsn)));
            lines.push(format!("timeline:           {}", header.timeline));
            let system = header.system_identifier;
            lines.push(format!("system identifier:  {system}"));
            lines.push(format!("spec hash:          {}", hex(&header.spec_hash)));
            lines.push(format!("schema hash:        {}", hex(&header.schema_hash)));
            let fingerprint = header.format_fingerprint;
            lines.push(format!("format fingerprint: {fingerprint:016x}"));
            let taken = header.taken;
            lines.push(format!("snapshot time:      {taken}, in Unix seconds"));
        }
        None => lines.push("header:             not read".to_owned()),
    }
    let problem = match &report.problem {
        Some(problem) => problem.to_string(),
        None => "none, the file is whole".to_owned(),
    };
    lines.push(format!("problem:            {problem}"));
    let mut text = lines.join("\n");
    text.push('\n');
    text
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
