//! The scripts of `straum plan --copy`: psql runs both in the container,
//! and Straum takes the copy.

use std::io::Write as _;
use std::process::{Output, Stdio};

use super::references::{SPEC, TABLES};
use super::support::*;

/// What psql in the container gives for `script`.
fn psql(pg: &PostgresContainer, script: &str) -> Output {
    let mut child = pg
        .container
        .exec_command(&["psql", "-U", "postgres", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("docker compose runs");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(script.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// The copy takes the place of the tables, and the trips view then gives the
/// same rows. The reload mode accepts the copy, so each dim has its index. A
/// dim key that repeats in the source stops the load before a fact, and
/// nothing stays.
#[test]
fn psql_copies_the_tables_and_refuses_a_repeated_dim_key() {
    let pg = postgres();
    let mut db = Db::new(&pg, "copied", TABLES);
    let mut rng = Rng::new(7);
    insert_zones(&mut db, &mut rng);
    for id in 0..50 {
        db.run(&rng.trip(id));
    }
    let view = format!("SELECT * FROM ({}) v ORDER BY v::text", body(SPEC, "trips"));
    let source = db.rows(&view);
    let spec = db.spec(SPEC);
    let scripts = crate::copy_scripts(std::slice::from_ref(&spec), "/tmp");

    let exported = psql(&pg, &scripts.export);
    assert!(exported.status.success(), "{exported:?}");
    db.run("DROP SCHEMA $S CASCADE");
    let loaded = psql(&pg, &scripts.load);
    assert!(loaded.status.success(), "{loaded:?}");
    assert_eq!(db.rows(&view), source);
    crate::check(db.dsn.clone(), &spec, "copied", RELOAD).unwrap();

    db.run("DROP INDEX $S.zones_id_idx; INSERT INTO $S.zones VALUES (1, 'Queens', 1.5)");
    let exported = psql(&pg, &scripts.export);
    assert!(exported.status.success(), "{exported:?}");
    db.run("DROP SCHEMA $S CASCADE");
    let refused = psql(&pg, &scripts.load);
    assert_eq!(refused.status.code(), Some(3), "{refused:?}");
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(error.contains("could not create unique index"), "{error}");
    assert!(error.contains("Key (id)=(1) is duplicated."), "{error}");
    let printed = String::from_utf8(refused.stdout).unwrap();
    assert!(!printed.contains("trips"), "{printed}");
    assert_eq!(db.rows("SELECT to_regnamespace('$S')"), [[None]]);
}
