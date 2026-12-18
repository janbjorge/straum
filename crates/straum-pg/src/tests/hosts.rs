//! A DSN may list several hosts, a host name may have several addresses,
//! and `load_balance_hosts=random` shuffles the hosts: libpq picks a server
//! for each connection. The first connection of a start picks the server,
//! and each later connection of that start reaches that server at the
//! same address. The next start picks again. A start that reads the
//! origin picks the server with that connection. A proxy in front of each
//! server counts the connections that it takes.

use std::io::{self, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use straum_app::Source;
use straum_domain::Spec;

use super::references::*;
use super::support::*;
use super::tls::SocketDirectory;
use crate::Dsn;
use crate::source::{self, Replication, parse_lsn};
use crate::wire::{Connection, ConnectionKind};

/// The SQLSTATE of a server that takes no connections now, as one that
/// starts up or shuts down. libpq then tries the next host.
const CANNOT_CONNECT_NOW: &str = "57P03";

/// The schema and the publication of each test, on each server.
const NAME: &str = "hosts";

/// The connections of a logical start: the slot's, the load's, the
/// watchdog's and the one that reads the WAL.
const LOGICAL_CONNECTIONS: usize = 4;

/// The connections of a physical start: the first, which reads the
/// catalog and loads, the slot's, the layouts', the watchdog's and the
/// one that reads the WAL.
const PHYSICAL_CONNECTIONS: usize = 5;

/// How many times the test of `load_balance_hosts=random` reads the WAL
/// on a new connection.
const ROUNDS: usize = 20;

/// A start over the hosts A and B, in that order. A refuses the first
/// connection, as a server that starts up does, so the start reaches B.
/// Then A takes connections, but no later connection of the start
/// reaches it. `straum check` and a start that waits too long for its
/// slot stay on B too.
#[test]
fn a_logical_start_keeps_its_connections_on_the_server_it_reached() {
    let (first_server, second_server) = (postgres(), postgres());
    let mut dbs = [
        Db::new(&first_server, NAME, TABLES),
        Db::new(&second_server, NAME, TABLES),
    ];
    a_check_stays(&first_server, &second_server, &dbs[0].spec(SPEC));
    a_wait_for_the_slot_stays(&first_server, &second_server, &mut dbs);
    stays_then_picks_again(
        &first_server,
        &second_server,
        &mut dbs,
        Replication::Logical,
    );
}

/// As [`a_logical_start_keeps_its_connections_on_the_server_it_reached`],
/// for the physical stream, whose first connection reads the catalog.
#[test]
fn a_physical_start_keeps_its_connections_on_the_server_it_reached() {
    let first_server = postgres_at_replica(&tag());
    let second_server = postgres_at_replica(&tag());
    let mut dbs = [
        Db::new(&first_server, NAME, TABLES),
        Db::new(&second_server, NAME, TABLES),
    ];
    stays_then_picks_again(&first_server, &second_server, &mut dbs, PHYSICAL);
}

/// A start over A, which refuses its first connection, then B. Each
/// connection of the start reaches B. Once B takes no connections, a new
/// connection of the start fails, naming B. The next start reaches A.
fn stays_then_picks_again(
    first_server: &PostgresContainer,
    second_server: &PostgresContainer,
    dbs: &mut [Db; 2],
    replication: Replication,
) {
    let connections = match replication {
        Replication::Logical => LOGICAL_CONNECTIONS,
        Replication::Physical { .. } => PHYSICAL_CONNECTIONS,
        Replication::Reload { .. } => unreachable!("no case here reloads"),
    };
    let spec = dbs[0].spec(SPEC);
    let first = Proxy::new(first_server.container.port, 1);
    let second = Proxy::new(second_server.container.port, 0);
    let mut source = source_over(listed(&first, &second, ""), NAME, replication);
    source.open(&spec).unwrap();
    load_all(&mut source, &spec).unwrap();
    source.wal().unwrap();
    let wait = Wait::new("each connection of the start");
    while first.taken() + second.taken() < 1 + connections {
        wait.poll();
    }
    assert_eq!(first.taken(), 1, "a connection of the start reached A");
    wait_for_slots(dbs, [0, 1]);

    second.refuse_all();
    end_idle_sessions(&mut dbs[1]);
    let error = source.wal().unwrap_err().to_string();
    let named = format!(
        "connection to server at \"127.0.0.1\", port {} failed",
        second.port
    );
    assert!(error.starts_with(&named), "{error}");
    assert_eq!(
        first.taken(),
        1,
        "the reading of the WAL reached A: {error}"
    );

    source.open(&spec).unwrap();
    source.wal().unwrap();
    let wait = Wait::new("each connection of the next start");
    while first.taken() < 1 + connections {
        wait.poll();
    }
    wait_for_slots(dbs, [1, 0]);
}

/// `straum check` reads the catalog on one connection, then shows on a
/// replication connection that the role may stream, on the same server.
fn a_check_stays(first_server: &PostgresContainer, second_server: &PostgresContainer, spec: &Spec) {
    let first = Proxy::new(first_server.container.port, 1);
    let second = Proxy::new(second_server.container.port, 0);
    source::check(
        listed(&first, &second, ""),
        spec,
        NAME,
        Replication::Logical,
    )
    .unwrap();
    assert_eq!([first.taken(), second.taken()], [1, 2]);
}

/// A start that waits too long for its slot asks the server of the slot
/// which transactions held it back.
fn a_wait_for_the_slot_stays(
    first_server: &PostgresContainer,
    second_server: &PostgresContainer,
    dbs: &mut [Db; 2],
) {
    let first = Proxy::new(first_server.container.port, 1);
    let second = Proxy::new(second_server.container.port, 0);
    let mut holder = dbs[1].another_connection();
    holder.run("CREATE TABLE $S.held (id int)");
    holder.run("BEGIN; INSERT INTO $S.held VALUES (1)");
    let xid = holder.rows("SELECT pg_current_xact_id()::text")[0][0]
        .clone()
        .unwrap();
    let mut source = source_over(listed(&first, &second, ""), NAME, Replication::Logical);
    source.settings.consistent_wait = Duration::from_secs(1);
    let error = source.open(&dbs[1].spec(SPEC)).unwrap_err().to_string();
    assert!(error.contains(&format!(": xid {xid};")), "{error}");
    assert_eq!(first.taken(), 1, "{error}");
    holder.run("COMMIT");
}

/// The origin over the hosts A and B, in that order. A refuses the first
/// connection, so the origin comes from B. The open after it reaches B
/// too, though A takes connections by then. Thus the stream and the
/// origin come from one server. An open with no origin before it picks
/// the server again, and reaches A. A resume after the origin reaches B
/// too.
#[test]
fn a_start_streams_from_the_server_of_its_origin() {
    let (first_server, second_server) = (postgres(), postgres());
    let mut dbs = [
        Db::new(&first_server, NAME, TABLES),
        Db::new(&second_server, NAME, TABLES),
    ];
    let spec = dbs[0].spec(SPEC);
    let first = Proxy::new(first_server.container.port, 1);
    let second = Proxy::new(second_server.container.port, 0);
    let mut source = source_over(listed(&first, &second, ""), NAME, Replication::Logical);
    let origin = source.origin(&spec).unwrap();
    let systems = dbs.each_mut().map(|db| {
        let rows = db.rows("SELECT system_identifier::text FROM pg_control_system()");
        rows[0][0].clone()
    });
    assert_ne!(
        systems[0], systems[1],
        "the servers have one system identifier"
    );
    assert_eq!(Some(origin.system.to_string()), systems[1]);
    source.open(&spec).unwrap();
    assert_eq!(
        first.taken(),
        1,
        "the stream reached A, the origin came from B"
    );
    wait_for_slots(&mut dbs, [0, 1]);
    source.open(&spec).unwrap();
    wait_for_slots(&mut dbs, [1, 0]);
    drop(source);
    wait_for_slots(&mut dbs, [0, 0]);

    let first = Proxy::new(first_server.container.port, 1);
    let second = Proxy::new(second_server.container.port, 0);
    let mut source = source_over(listed(&first, &second, ""), NAME, PHYSICAL);
    source.origin(&spec).unwrap();
    dbs[1].run("CHECKPOINT");
    let rows = dbs[1].rows("SELECT redo_lsn FROM pg_control_checkpoint()");
    let redo = parse_lsn(rows[0][0].as_deref().unwrap()).unwrap();
    source.resume(&spec, redo, redo).unwrap();
    assert_eq!(
        first.taken(),
        1,
        "the resume reached A, the origin came from B"
    );
    wait_for_slots(&mut dbs, [0, 1]);
}

/// With `load_balance_hosts=random`, libpq shuffles the hosts for each
/// connection. Each connection of a start still reaches the server of its
/// first, as the proxies count, and that server holds the slot.
#[test]
fn a_start_over_hosts_in_random_order_keeps_one_server() {
    let (first_server, second_server) = (postgres(), postgres());
    let mut dbs = [
        Db::new(&first_server, NAME, TABLES),
        Db::new(&second_server, NAME, TABLES),
    ];
    let spec = dbs[0].spec(SPEC);
    let proxies = [
        Proxy::new(first_server.container.port, 0),
        Proxy::new(second_server.container.port, 0),
    ];
    let dsn = listed(&proxies[0], &proxies[1], "load_balance_hosts=random");
    let mut source = source_over(dsn, NAME, Replication::Logical);
    source.open(&spec).unwrap();
    for _ in 0..ROUNDS {
        source.wal().unwrap();
        for db in &mut dbs {
            end_idle_sessions(db);
        }
    }
    // Without the keys, each connection after the first reaches the other
    // server with a chance of 1 in 2. The load's and the ROUNDS readings
    // of the WAL then all reach the server of the first with a chance of
    // 2^-21, about 1 in 2 million. The watchdog's lower that chance more.
    let taken = [proxies[0].taken(), proxies[1].taken()];
    assert!(taken[0] + taken[1] >= 2 + ROUNDS, "{taken:?}");
    let held = slots(&mut dbs);
    let one_server = (taken[0] == 0 && held == [0, 1]) || (taken[1] == 0 && held == [1, 0]);
    assert!(one_server, "taken {taken:?}, slots {held:?}");
}

/// A host name may have several addresses, as localhost has `::1` and
/// `127.0.0.1`, and libpq tries each in turn. A connection kept on the
/// server of another reaches the address that the other reached, though
/// the first address takes connections by then.
#[test]
fn a_host_name_with_two_addresses_stays_on_the_address_it_reached() {
    let mut addresses = Vec::new();
    for address in ("localhost", 0).to_socket_addrs().unwrap() {
        addresses.push(address.ip());
    }
    let [first, second] = addresses[..] else {
        panic!("localhost has the addresses {addresses:?}; this test needs two");
    };
    let reached = TcpListener::bind((second, 0)).unwrap();
    let port = reached.local_addr().unwrap().port();
    let served = thread::spawn(move || {
        for _ in 0..2 {
            serve(&reached, &signed_in(), now(set_done()), Vec::new());
        }
    });
    let text = fake_dsn_text("localhost", &port.to_string());
    let dsn = Dsn::parse(&format!("{text} connect_timeout=2")).unwrap();
    let connection = Connection::connect(&dsn, ConnectionKind::Sql).unwrap();
    let kept = connection.same_server(&dsn);
    drop(connection);
    let other = TcpListener::bind((first, port)).unwrap();
    other.set_nonblocking(true).unwrap();
    drop(Connection::connect(&kept, ConnectionKind::Sql).unwrap());
    served.join().unwrap();
    assert!(
        nobody_came(other.accept()),
        "the connection reached {first}"
    );
    // The server has gone: libpq's error names the address kept.
    let error = Connection::connect(&kept, ConnectionKind::Sql)
        .err()
        .unwrap()
        .to_string();
    let named = format!("connection to server at \"{second}\", port {port} failed: ");
    assert!(error.starts_with(&named), "{error}");
}

/// A Unix socket has no address. A connection kept on the server of
/// another reaches the directory that the other reached. The first
/// directory of the list takes connections by then.
#[test]
fn a_unix_socket_stays_in_the_directory_it_reached() {
    let directories = [
        SocketDirectory::new("first"),
        SocketDirectory::new("second"),
    ];
    // One port for both: the directory alone tells the servers apart.
    let port = "5999";
    let socket = format!(".s.PGSQL.{port}");
    let reached = UnixListener::bind(directories[1].0.join(&socket)).unwrap();
    let served = thread::spawn(move || {
        for _ in 0..2 {
            answered(&mut reached.accept().unwrap().0, Vec::new());
        }
    });
    let hosts = format!(
        "{},{}",
        directories[0].0.display(),
        directories[1].0.display()
    );
    let dsn = Dsn::parse(&format!(
        "{} connect_timeout=2",
        fake_dsn_text(&hosts, port)
    ))
    .unwrap();
    let connection = Connection::connect(&dsn, ConnectionKind::Sql).unwrap();
    let kept = connection.same_server(&dsn);
    drop(connection);
    let other = UnixListener::bind(directories[0].0.join(&socket)).unwrap();
    other.set_nonblocking(true).unwrap();
    let again = Connection::connect(&kept, ConnectionKind::Sql).unwrap();
    let place = format!("{}/{socket}", directories[1].0.display());
    assert_eq!(again.place(), place);
    drop(again);
    served.join().unwrap();
    assert!(
        nobody_came(other.accept()),
        "the connection reached the first directory"
    );
}

/// A connection kept on the server of another keeps the host's name
/// beside the address. verify-full checks the certificate against that
/// name, not the address: the test's certificate names 127.0.0.1, not
/// localhost.
#[test]
fn a_kept_server_is_checked_against_its_name() {
    let pg = postgres_tls();
    // verify-ca checks no name, so it reaches the server as localhost.
    let by_name = Connection::connect(
        &verified(&pg, "localhost", "verify-ca"),
        ConnectionKind::Sql,
    );
    let kept = by_name
        .unwrap()
        .same_server(&verified(&pg, "localhost", "verify-full"));
    let error = Connection::connect(&kept, ConnectionKind::Sql)
        .err()
        .expect("verify-full took a certificate that does not name localhost")
        .to_string();
    assert!(
        error.contains("does not match host name \"localhost\""),
        "{error}"
    );
    let by_address = Connection::connect(&pg.dsn, ConnectionKind::Sql).unwrap();
    let mut again =
        Connection::connect(&by_address.same_server(&pg.dsn), ConnectionKind::Sql).unwrap();
    let rows = again
        .rows("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
        .unwrap();
    assert_eq!(rows, [[Some("t".to_owned())]]);
}

/// The DSN of the TLS server `pg` at `host`, with `sslmode` and the
/// test's CA.
fn verified(pg: &PostgresContainer, host: &str, sslmode: &str) -> Dsn {
    pg.dsn.with(&[("host", host), ("sslmode", sslmode)])
}

/// Whether an accept that does not wait found no client.
// `T`: what a TCP listener and a Unix one each accept.
fn nobody_came<T>(accepted: io::Result<T>) -> bool {
    matches!(accepted, Err(error) if error.kind() == io::ErrorKind::WouldBlock)
}

/// A DSN of the servers behind `first` and `second`, in that order, with
/// `keys` after it.
fn listed(first: &Proxy, second: &Proxy, keys: &str) -> Dsn {
    let ports = format!("{},{}", first.port, second.port);
    Dsn::parse(&format!(
        "host=127.0.0.1,127.0.0.1 port={ports} user=postgres password={PASSWORD} \
         dbname=postgres sslmode=disable {keys}"
    ))
    .unwrap()
}

/// The replication slots on each server.
fn slots(dbs: &mut [Db; 2]) -> [usize; 2] {
    let mut counts = [0; 2];
    for (index, db) in dbs.iter_mut().enumerate() {
        let rows = db.rows("SELECT count(*) FROM pg_replication_slots");
        counts[index] = rows[0][0].as_deref().unwrap().parse().unwrap();
    }
    counts
}

/// Waits until the servers hold `expected` replication slots: PostgreSQL
/// drops a temporary slot once its session has ended.
fn wait_for_slots(dbs: &mut [Db; 2], expected: [usize; 2]) {
    let wait = Wait::new(&format!("the slots {expected:?}"));
    while slots(dbs) != expected {
        wait.poll();
    }
}

/// Ends each idle session of Straum's on the server of `db`, but the
/// session of `db`, and waits until each has ended.
fn end_idle_sessions(db: &mut Db) {
    db.run(
        "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity
          WHERE application_name = 'straum' AND backend_type = 'client backend'
            AND state = 'idle' AND pid <> pg_backend_pid()",
    );
}

/// A TCP proxy on 127.0.0.1 to the port of a server. It counts each
/// client that it takes. It refuses as many clients as `refusals` holds,
/// as a server that takes no connections now does, and passes the rest
/// on.
struct Proxy {
    port: u16,
    taken: Arc<AtomicUsize>,
    refusals: Arc<AtomicUsize>,
}

impl Proxy {
    /// A proxy to `target` that refuses its first `refusals` clients.
    fn new(target: u16, refusals: usize) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = Proxy {
            port,
            taken: Arc::new(AtomicUsize::new(0)),
            refusals: Arc::new(AtomicUsize::new(refusals)),
        };
        let taken = Arc::clone(&proxy.taken);
        let refusals = Arc::clone(&proxy.refusals);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else {
                    continue;
                };
                taken.fetch_add(1, Ordering::SeqCst);
                let refuse = refusals
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok();
                thread::spawn(move || {
                    if refuse {
                        refused(client);
                    } else {
                        passed_on(client, target);
                    }
                });
            }
        });
        proxy
    }

    /// How many clients the proxy has taken.
    fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    /// Refuses each client from now on.
    fn refuse_all(&self) {
        self.refusals.store(usize::MAX, Ordering::SeqCst);
    }
}

/// Reads the startup of `client` and answers that the server takes no
/// connections now.
fn refused(mut client: TcpStream) {
    if read_frame(&mut client, &mut Vec::new(), Frame::Startup) {
        let refusal = error_response(
            CANNOT_CONNECT_NOW,
            "the database system is not accepting connections",
        );
        let _ = client.write_all(&refusal);
    }
}

/// Passes `client` on to the server on `target`, both ways, until either
/// side ends.
fn passed_on(client: TcpStream, target: u16) {
    let Ok(server) = TcpStream::connect(("127.0.0.1", target)) else {
        return;
    };
    let (Ok(client_copy), Ok(server_copy)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    thread::spawn(move || copied(client, server_copy));
    copied(server, client_copy);
}

/// Copies what `from` sends to `to` until either ends, then shuts both.
fn copied(mut from: TcpStream, mut to: TcpStream) {
    let _ = io::copy(&mut from, &mut to);
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
