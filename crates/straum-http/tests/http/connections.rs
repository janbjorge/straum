//! What a client may hold of the server: the connections served at once,
//! how long one stays open, and the bytes of ask bodies and of answers that
//! clients have not read. Each test serves with a small limit and
//! waits on what the socket gives back: a reply, or the connection's end.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use straum_app::Writer;
use straum_http::{HEADER_TIMEOUT, ServeLimits};

use crate::fake::{Fake, LIMITS, fake, int, loaded, trip, writer, writer_with};
use crate::{
    SERVE_LIMITS, STATUS_CODE, call, first_hour, read_reply, send, serve_limited, serve_with_health,
};

/// Fires only if the server stalls: every wait below ends far sooner.
pub(crate) const HANG_GUARD: Duration = Duration::from_secs(20);

/// How many replies the first connection gets while the second waits:
/// a server that served the second would have answered it by then.
const ROUND_TRIPS: usize = 100;

/// One connection served at once.
const ONE_CONNECTION: ServeLimits = ServeLimits {
    max_connections: 1,
    ..SERVE_LIMITS
};

/// `GET /livez`, closing the connection after the reply or not.
fn livez(address: SocketAddr, connection: &str) -> String {
    format!("GET /livez HTTP/1.1\r\nhost: {address}\r\nconnection: {connection}\r\n\r\n")
}

/// Asks `GET /livez` on a connection kept open, and reads the reply by
/// its length: the server does not close it.
fn livez_kept_open(stream: &mut TcpStream, address: SocketAddr) -> u16 {
    stream
        .write_all(livez(address, "keep-alive").as_bytes())
        .unwrap();
    let mut read = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0, "closed mid-reply");
        read.extend_from_slice(&buffer[..count]);
        let text = String::from_utf8_lossy(&read);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = content_length(head);
        if body.len() >= length {
            return head[STATUS_CODE].parse().unwrap();
        }
    }
}

fn content_length(head: &str) -> usize {
    for line in head.lines() {
        if let Some(length) = line.strip_prefix("content-length: ") {
            return length.parse().unwrap();
        }
    }
    panic!("no content-length: {head}");
}

#[test]
fn a_connection_past_the_limit_waits_until_one_closes() {
    let server = serve_limited(writer().app().clone(), ONE_CONNECTION);
    let mut first = TcpStream::connect(server.address).unwrap();
    assert_eq!(livez_kept_open(&mut first, server.address), 200);

    // The second connects, as the backlog holds it, and asks.
    let mut second = TcpStream::connect(server.address).unwrap();
    second
        .write_all(livez(server.address, "close").as_bytes())
        .unwrap();
    // The first asks again and again after the second: it is answered
    // each time, and the second is not.
    for _ in 0..ROUND_TRIPS {
        assert_eq!(livez_kept_open(&mut first, server.address), 200);
    }
    second.set_nonblocking(true).unwrap();
    let mut byte = [0; 1];
    let unanswered = second.read(&mut byte).unwrap_err();
    assert_eq!(unanswered.kind(), ErrorKind::WouldBlock);

    // Once the first closes, the second is served.
    second.set_nonblocking(false).unwrap();
    second.set_read_timeout(Some(HANG_GUARD)).unwrap();
    drop(first);
    assert_eq!(read_reply(&mut second).status, 200);
    server.stop();
}

/// A client that resets its connection while it waits in the backlog
/// fails the accept, with ECONNABORTED on Linux. That failure is the
/// client's, not Straum's: the server passes it by and serves the next.
#[test]
fn a_client_that_resets_in_the_backlog_does_not_stop_the_server() {
    let server = serve_limited(writer().app().clone(), ONE_CONNECTION);
    let mut first = TcpStream::connect(server.address).unwrap();
    assert_eq!(livez_kept_open(&mut first, server.address), 200);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    runtime.block_on(async {
        let second = tokio::net::TcpStream::connect(server.address)
            .await
            .unwrap();
        // Its drop sends a reset, not a close.
        second.set_zero_linger().unwrap();
    });
    drop(first);
    assert_eq!(call(server.address, "GET", "/livez", "").status, 200);
    server.stop();
}

/// The `timeoutSeconds` of the chart's probes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// With every connection of the main listener held, the main listener
/// answers no more, and the health listener still answers a probe within
/// its timeout.
#[test]
fn a_health_check_answers_while_the_main_listener_is_full() {
    let (server, health) = serve_with_health(writer().app().clone(), ONE_CONNECTION);
    let mut held = TcpStream::connect(server.address).unwrap();
    assert_eq!(livez_kept_open(&mut held, server.address), 200);
    let mut waiting = TcpStream::connect(server.address).unwrap();
    waiting
        .write_all(livez(server.address, "close").as_bytes())
        .unwrap();

    let mut probe = TcpStream::connect(health).unwrap();
    probe.set_read_timeout(Some(PROBE_TIMEOUT)).unwrap();
    probe.write_all(livez(health, "close").as_bytes()).unwrap();
    assert_eq!(read_reply(&mut probe).status, 200);

    waiting.set_nonblocking(true).unwrap();
    let mut byte = [0; 1];
    let unanswered = waiting.read(&mut byte).unwrap_err();
    assert_eq!(unanswered.kind(), ErrorKind::WouldBlock);
    server.stop();
}

#[test]
fn a_stop_does_not_wait_for_a_connection_past_the_limit() {
    let server = serve_limited(writer().app().clone(), ONE_CONNECTION);
    let mut first = TcpStream::connect(server.address).unwrap();
    assert_eq!(livez_kept_open(&mut first, server.address), 200);
    let mut second = TcpStream::connect(server.address).unwrap();
    second
        .write_all(livez(server.address, "close").as_bytes())
        .unwrap();
    second.set_read_timeout(Some(HANG_GUARD)).unwrap();

    let (stopped, stop_done) = mpsc::channel();
    thread::spawn(move || {
        server.stop();
        stopped.send(()).unwrap();
    });
    stop_done.recv_timeout(HANG_GUARD).unwrap();
    // The second was never served, so it gets no reply.
    let mut reply = Vec::new();
    let read = second.read_to_end(&mut reply);
    assert!(read.is_err() || reply.is_empty(), "{read:?}");
}

#[test]
fn a_connection_past_its_deadline_is_closed() {
    let limits = ServeLimits {
        connection_deadline: Duration::from_secs(1),
        connection_grace: Duration::from_secs(1),
        ..SERVE_LIMITS
    };
    let server = serve_limited(writer().app().clone(), limits);
    let mut stalled = TcpStream::connect(server.address).unwrap();
    // A head never finished, so the request outlives the deadline and
    // its grace: the header timeout alone would wait 5 s for the rest.
    stalled.write_all(b"GET /livez HTTP/1.1\r\n").unwrap();
    stalled.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut reply = Vec::new();
    stalled.read_to_end(&mut reply).unwrap();
    assert!(reply.is_empty(), "{}", String::from_utf8_lossy(&reply));
    server.stop();
}

/// Long enough for a test to send a request before it, short enough to
/// wait for.
const SHORT_DEADLINE: Duration = Duration::from_secs(3);

/// How much later the idle connection's deadline comes than the busy one's.
const DEADLINE_GAP: Duration = Duration::from_millis(200);

#[test]
fn a_request_in_flight_at_the_deadline_is_answered_whole() {
    let limits = ServeLimits {
        connection_deadline: SHORT_DEADLINE,
        ..SERVE_LIMITS
    };
    let server = serve_limited(loaded().app().clone(), limits);
    let mut busy = TcpStream::connect(server.address).unwrap();
    busy.set_read_timeout(Some(HANG_GUARD)).unwrap();
    // A reply shows that the busy connection's deadline is counting.
    assert_eq!(livez_kept_open(&mut busy, server.address), 200);
    let ask = first_hour();
    let head = format!(
        "POST /ask HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\n\r\n",
        server.address,
        ask.len()
    );
    busy.write_all(head.as_bytes()).unwrap();
    let (sent, rest) = ask.as_bytes().split_at(ask.len() / 2);
    busy.write_all(sent).unwrap();

    // An idle connection opened later closes at its own deadline, so by
    // then the busy one's deadline has passed too. The gap keeps the two
    // deadlines apart, so the busy one is closing before the rest comes.
    thread::sleep(DEADLINE_GAP);
    let mut idle = TcpStream::connect(server.address).unwrap();
    idle.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut nothing = Vec::new();
    idle.read_to_end(&mut nothing).unwrap();
    assert_eq!(nothing, b"");

    // The ask in flight gets its whole reply, then the connection closes.
    busy.write_all(rest).unwrap();
    let reply = read_reply(&mut busy);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.starts_with(r#"{"as_of":"#), "{}", reply.body);
    // hyper says it closes only when the deadline came before the reply.
    assert!(reply.head.contains("connection: close"), "{}", reply.head);
    server.stop();
}

/// Two connections fill the server.
const TWO_CONNECTIONS: ServeLimits = ServeLimits {
    max_connections: 2,
    ..SERVE_LIMITS
};

/// How long after the header timeout a cut may come.
const CUT_MARGIN: Duration = Duration::from_secs(1);

/// Reads until the server closes `stream`, and says when that was.
fn closed_after(stream: &mut TcpStream, opened: Instant) -> Duration {
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    opened.elapsed()
}

/// One connection has sent nothing, and one has had a reply and sent
/// nothing since. Both are cut, and the connection that waits in the
/// backlog is served.
#[test]
fn a_connection_that_sends_no_head_is_cut() {
    let server = serve_limited(writer().app().clone(), TWO_CONNECTIONS);
    let opened = Instant::now();
    let mut silent = TcpStream::connect(server.address).unwrap();
    let mut kept_open = TcpStream::connect(server.address).unwrap();
    assert_eq!(livez_kept_open(&mut kept_open, server.address), 200);
    let mut third = TcpStream::connect(server.address).unwrap();
    third
        .write_all(livez(server.address, "close").as_bytes())
        .unwrap();
    third.set_read_timeout(Some(HANG_GUARD)).unwrap();
    assert_eq!(read_reply(&mut third).status, 200);
    let answered = opened.elapsed();
    let cut = [
        closed_after(&mut silent, opened),
        closed_after(&mut kept_open, opened),
    ];
    let limit = HEADER_TIMEOUT + CUT_MARGIN;
    assert!(
        answered >= HEADER_TIMEOUT && answered < limit,
        "{answered:?}"
    );
    assert!(cut[0] < limit && cut[1] < limit, "{cut:?}");
    server.stop();
}

/// A head past `MAX_HEAD_BYTES` is cut, and one within it is served.
#[test]
fn a_head_past_the_most_head_bytes_is_cut() {
    let server = serve_limited(writer().app().clone(), TWO_CONNECTIONS);
    for (size, served) in [(1024, true), (20 * 1024, false)] {
        let mut stream = TcpStream::connect(server.address).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let head = livez(server.address, "close");
        let head = head.replace(
            "\r\n\r\n",
            &format!("\r\nx-pad: {}\r\n\r\n", "a".repeat(size)),
        );
        // The server may close before it reads all of the head.
        stream.write_all(head.as_bytes()).ok();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).ok();
        assert_eq!(reply.starts_with("HTTP/1.1 200"), served, "{size}: {reply}");
    }
    server.stop();
}

/// How long a slow client waits to send its head: 1 s short of
/// [`HEADER_TIMEOUT`].
const IN_TIME: Duration = Duration::from_secs(4);

/// A connection that sends its head before the header timeout is served.
#[test]
fn a_connection_that_sends_a_head_in_time_is_served() {
    let server = serve_limited(writer().app().clone(), TWO_CONNECTIONS);
    let mut slow = TcpStream::connect(server.address).unwrap();
    slow.set_read_timeout(Some(HANG_GUARD)).unwrap();
    thread::sleep(IN_TIME);
    assert_eq!(livez_kept_open(&mut slow, server.address), 200);
    server.stop();
}

/// Kinds of trip in each hour. Each hour and kind is a row of its own,
/// so a day of them is an answer of some megabytes. That is far past
/// what the two sockets buffer, so a client that does not read it leaves
/// most of it in the server.
const KINDS: i64 = 4_000;

/// Every hour and kind of 2024-01-01.
const EVERY_ROW: &str = r#"{"query": "SELECT bucket, kind, zone_id, trips, fare FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket, kind, zone_id", "parameters": ["2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z"]}"#;

/// A trip for each hour of 2024-01-01 and each of [`KINDS`] kinds, loaded.
pub(crate) fn many_rows() -> Writer<Fake> {
    let mut trips = Vec::new();
    for hour in 0..24 {
        for kind in 0..KINDS {
            trips.push(trip(hour, kind, 1, int(100)));
        }
    }
    let mut writer = writer_with(LIMITS, Fake { trips, ..fake() });
    writer.step().unwrap();
    writer
}

/// `POST /ask` of [`EVERY_ROW`], closing the connection after the reply.
pub(crate) fn ask_every_row(address: SocketAddr) -> String {
    format!(
        "POST /ask HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\r\n{EVERY_ROW}",
        EVERY_ROW.len()
    )
}

/// Reads a reply's head and no more of its body than comes with it; its
/// status and its body's length.
pub(crate) fn head_only(stream: &mut TcpStream) -> (u16, usize) {
    let mut read = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0, "closed in the head");
        read.extend_from_slice(&buffer[..count]);
        let text = String::from_utf8_lossy(&read);
        if let Some((head, _)) = text.split_once("\r\n\r\n") {
            return (head[STATUS_CODE].parse().unwrap(), content_length(head));
        }
    }
}

/// The limits with `bytes` for the answers that clients have not read.
pub(crate) fn answer_budget(bytes: usize) -> ServeLimits {
    ServeLimits {
        max_answer_bytes: bytes,
        ..SERVE_LIMITS
    }
}

/// An ask with HAVING keeps the partials of every group, which the answer
/// budget counts: within it the ask answers, past it the ask gets 400.
#[test]
fn a_having_ask_past_the_answer_bytes_is_refused() {
    let writer = many_rows();
    let body = r#"{"query": "SELECT bucket, kind, zone_id, trips, fare FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket, kind, zone_id HAVING trips > $3", "parameters": ["2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z", 1000]}"#;
    let having = |address: SocketAddr| {
        format!(
            "POST /ask HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let server = serve_limited(writer.app().clone(), SERVE_LIMITS);
    assert_eq!(send(server.address, &having(server.address)).status, 200);
    server.stop();
    let server = serve_limited(writer.app().clone(), answer_budget(4 << 20));
    let refused = send(server.address, &having(server.address));
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert!(refused.body.contains("HAVING needs"), "{}", refused.body);
    server.stop();
}

/// A client that does not read its answer holds it in the server. With a
/// budget of one and a half answers, a second ask gets 503 while the
/// first is unread, and 200 once the first is read.
#[test]
fn an_ask_past_the_bytes_of_unread_answers_is_refused() {
    let writer = many_rows();
    // A first server tells about how long the answer is: its `as_of`
    // can change the length by a few bytes.
    let probe = serve_limited(writer.app().clone(), SERVE_LIMITS);
    let reply = send(probe.address, &ask_every_row(probe.address));
    assert_eq!(reply.status, 200, "{}", reply.body);
    let budget = reply.body.len() * 3 / 2;
    probe.stop();

    let server = serve_limited(writer.app().clone(), answer_budget(budget));
    let mut unread = TcpStream::connect(server.address).unwrap();
    unread.set_read_timeout(Some(HANG_GUARD)).unwrap();
    unread
        .write_all(ask_every_row(server.address).as_bytes())
        .unwrap();
    let (status, length) = head_only(&mut unread);
    assert_eq!(status, 200);

    let refused = send(server.address, &ask_every_row(server.address));
    assert_eq!(
        refused.status,
        503,
        "the server holds an unread answer of {length} bytes of a budget of \
         {budget}, and still answered another of {} bytes",
        refused.body.len()
    );
    // Its own answer's length can differ from the first's by a few bytes.
    let error = "busy: unread answers hold the memory that this answer of at least ";
    assert!(
        refused
            .body
            .starts_with(&format!("{{\"errors\":[\"{error}"))
            && refused
                .body
                .ends_with(" bytes needs; ask again shortly, or narrow the ask\"]}"),
        "{}",
        refused.body
    );

    // The server closes the first once it sent all of it, and its bytes
    // are free again.
    let mut rest = Vec::new();
    unread.read_to_end(&mut rest).unwrap();
    let answered = send(server.address, &ask_every_row(server.address));
    assert_eq!(answered.status, 200, "{}", answered.body);
    server.stop();
}

/// An answer larger than all the bytes that unread answers may hold can
/// never be sent, so it gets 400 and not a 503 that a retry cannot clear.
/// The writer stops at the first row past them.
#[test]
fn an_answer_past_the_whole_answer_budget_is_refused_with_400() {
    let writer = many_rows();
    let server = serve_limited(writer.app().clone(), answer_budget(1000));
    let refused = send(server.address, &ask_every_row(server.address));
    assert_eq!(refused.status, 400, "{}", refused.body);
    let error = " bytes, past the 1000 that one answer may hold; \
                 narrow the ask: a shorter range, fewer keys or a filter";
    assert!(
        refused
            .body
            .starts_with("{\"errors\":[\"the answer has at least ")
            && refused.body.ends_with(&format!("{error}\"]}}")),
        "{}",
        refused.body
    );
    server.stop();
}

/// What the stalled body below says it holds: all of the budget.
const BODY_BUDGET: usize = 10_000;

/// A body that has started: its head says it is `declared` bytes long, and
/// `sent` of them have come. hyper sends `100 Continue` once Straum
/// polls the body, so the stream returns after Straum began to read it.
fn stalled_body(address: SocketAddr, declared: usize, sent: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let head = format!(
        "POST /ask HTTP/1.1\r\nhost: {address}\r\ncontent-type: application/json\r\n\
         expect: 100-continue\r\ncontent-length: {declared}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    let continued = b"HTTP/1.1 100 Continue\r\n\r\n";
    let mut read = [0; 25];
    stream.read_exact(&mut read).unwrap();
    assert_eq!(&read, continued);
    stream.write_all(sent).unwrap();
    stream
}

/// The reply to `ask` when too few bytes of the budget are free for it.
fn busy_for_bytes(count: usize) -> String {
    format!(
        "{{\"errors\":[\"busy: asks and unread answers hold the memory that this ask of at \
         least {count} bytes needs; ask again shortly\"]}}"
    )
}

/// An ask's body holds one byte of the budget for each byte that has
/// come. A client that declares the whole budget and sends nothing holds
/// none, however many such clients there are: they cannot lock out the
/// asks that come whole.
#[test]
fn a_body_that_has_not_come_holds_no_bytes() {
    let server = serve_limited(loaded().app().clone(), answer_budget(BODY_BUDGET));
    let stalled: Vec<TcpStream> = (0..8)
        .map(|_| stalled_body(server.address, BODY_BUDGET, b"{"))
        .collect();

    let answered = call(server.address, "POST", "/ask", &first_hour());
    assert_eq!(answered.status, 200, "{}", answered.body);
    drop(stalled);
    server.stop();
}

/// The bytes of a body that has come are held, as an unread answer's are,
/// so a body that stalls leaves them to no other ask, and they are free
/// again once Straum gives up on it.
#[test]
fn a_body_holds_the_bytes_that_have_come_until_it_is_read() {
    let server = serve_limited(loaded().app().clone(), answer_budget(BODY_BUDGET));
    let ask = first_hour();
    let came = BODY_BUDGET - ask.len() + 1;
    let mut stalled = stalled_body(server.address, BODY_BUDGET, &vec![b' '; came]);

    // Straum reads the bytes some time after they are sent.
    let clock = Instant::now();
    let refused = loop {
        let reply = call(server.address, "POST", "/ask", &ask);
        if reply.status != 200 {
            break reply;
        }
        assert!(clock.elapsed() < HANG_GUARD, "the bytes are never held");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        (refused.status, refused.body),
        (503, busy_for_bytes(ask.len()))
    );

    // A body cut short is an error, and its bytes are free again.
    stalled.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_reply(&mut stalled).status, 400);
    let answered = call(server.address, "POST", "/ask", &ask);
    assert_eq!(answered.status, 200, "{}", answered.body);
    server.stop();
}

/// A body that outgrows the free bytes as it comes is refused when it
/// does, not once its declared length is free.
#[test]
fn a_body_that_outgrows_the_free_bytes_is_refused_as_it_comes() {
    let server = serve_limited(loaded().app().clone(), answer_budget(BODY_BUDGET));
    let mut growing = stalled_body(server.address, 2 * BODY_BUDGET, &vec![b' '; BODY_BUDGET]);
    growing.write_all(b" ").unwrap();
    let reply = read_reply(&mut growing);
    // The whole budget is less than the body, so no retry fits it: 400, not 503.
    assert_eq!(
        (reply.status, reply.body),
        (
            400,
            format!(
                "{{\"errors\":[\"this ask needs {} bytes, more than the {BODY_BUDGET} bytes \
                 that one ask may use\"]}}",
                BODY_BUDGET + 1
            )
        )
    );
    server.stop();
}
