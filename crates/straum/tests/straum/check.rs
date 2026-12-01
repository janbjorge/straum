//! `straum check`: the checks of a start against PostgreSQL, with no
//! slot and no load.

use crate::{SPEC, Scratch, TABLES, output, postgres, set_up, straum};

/// `straum check` fails with exit 1 where a start would, and logs each
/// problem. It passes once the setup is whole. `--wal` reaches the
/// check: the physical WAL needs no publication. A role that may not
/// stream fails it too, which no catalog read shows.
#[test]
fn check_fails_where_a_start_would() {
    let pg = postgres();
    pg.psql(TABLES);
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let publication = set_up(&pg, &spec, Some("CREATE PUBLICATION"));
    let check = |wal: &str| {
        let mut command = straum(&["check", "--wal", wal, &spec]);
        output(command.env("STRAUM_DSN", pg.dsn("straum")))
    };
    let passed = (
        Some(0),
        format!("{spec}: the setup check found no problem\n"),
        String::new(),
    );
    let missing = "straum: publication straum does not exist; run the SQL straum plan prints\n";
    assert_eq!(
        check("logical"),
        (Some(1), String::new(), missing.to_owned())
    );
    assert_eq!(check("physical"), passed);
    pg.psql(&publication[0]);
    assert_eq!(check("logical"), passed);
    pg.psql("ALTER ROLE straum NOREPLICATION");
    let (code, stdout, stderr) = check("logical");
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
    assert!(stderr.contains("WAL sender"), "{stderr}");
}
