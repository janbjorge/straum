//! `POST /subscribe` end to end: the head of the reply, the `rows` event and
//! a `patch` after a commit, the refusals of the first ask, the 503 past
//! the turns of the subscriptions, `error` events, the `end` event at the
//! deadline and at a stop, the bytes that a subscription holds until its
//! client hangs up, the one feed of equal asks, the empty patch after a
//! commit that touched nothing that the ask reads, and the patch of an ask
//! with no time key, which runs in full. Each test reads the events as the
//! chunks of the body.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::num::NonZero;
use std::thread;
use std::time::{Duration, Instant};

use straum_app::{Change, Step};
use straum_domain::Identifier;
use straum_http::ServeLimits;

use crate::connections::{HANG_GUARD, answer_budget, ask_every_row, head_only, many_rows};
use crate::fake::{
    COMMIT, Fake, HOUR, JAN_1, LIMITS, fake, int, loaded, trip, writer, writer_with,
};
use crate::{
    Headers, SERVE_LIMITS, STATUS_CODE, ask, call, header, request_with, send, serve,
    serve_at_most, serve_limited, started,
};

/// Each trip of 2024-01-01 by its hour and kind.
fn by_hour_and_kind() -> String {
    ask(
        "SELECT bucket, kind, trips, fare FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket, kind",
        r#"["2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z"]"#,
    )
}

/// The time `hours` after 2024-01-01 00:00 UTC, as an ask writes it.
fn after_jan_1(hours: i64) -> String {
    jiff::Timestamp::from_second(JAN_1 + hours * HOUR)
        .unwrap()
        .to_string()
}

/// [`by_hour_and_kind`] up to `hours` hours after the end of 2024-01-01.
/// Each `hours` gives another ask, and all give the same rows.
fn by_hour_and_kind_until(hours: usize) -> String {
    let end = after_jan_1(24 + i64::try_from(hours).unwrap());
    ask(
        "SELECT bucket, kind, trips, fare FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket, kind",
        &format!(r#"["2024-01-01T00:00:00Z", "{end}"]"#),
    )
}

/// The trips of each hour of 2024-01-01: 24 rows over [`many_rows`].
fn by_hour() -> String {
    ask(
        "SELECT bucket, trips FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket",
        r#"["2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z"]"#,
    )
}

/// A subscription as its client reads it.
struct Subscribed {
    status: u16,
    head: String,
    reader: BufReader<TcpStream>,
}

/// Sends `body` to `POST /subscribe` and reads the head of the reply.
fn subscribe(address: SocketAddr, body: &str) -> Subscribed {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let request = format!(
        "POST /subscribe HTTP/1.1\r\nhost: {address}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    Subscribed {
        status: head[STATUS_CODE].parse().unwrap(),
        head,
        reader,
    }
}

impl Subscribed {
    /// The next event, or none when the body ends: each event is one chunk.
    fn next_event(&mut self) -> Option<String> {
        let mut size = String::new();
        self.reader.read_line(&mut size).unwrap();
        let size = usize::from_str_radix(size.trim_end(), 16).unwrap();
        if size == 0 {
            let mut end = String::new();
            self.reader.read_line(&mut end).unwrap();
            assert_eq!(end, "\r\n");
            return None;
        }
        let mut chunk = vec![0; size + "\r\n".len()];
        self.reader.read_exact(&mut chunk).unwrap();
        chunk.truncate(size);
        Some(String::from_utf8(chunk).unwrap())
    }
}

/// The data of `event`, once its id and name are checked.
fn data<'a>(event: &'a str, id: &str, name: &str) -> &'a str {
    let head = format!("id: {id}\nevent: {name}\ndata: ");
    let Some(data) = event.strip_prefix(&head) else {
        panic!("not the {name} event at {id}: {event:?}");
    };
    let Some(data) = data.strip_suffix("\n\n") else {
        panic!("not one event: {event:?}");
    };
    assert!(!data.contains('\n'), "{event:?}");
    data
}

#[test]
fn a_subscription_sends_the_rows_then_a_patch_after_a_commit() {
    let mut writer = loaded();
    let server = serve(writer.app().clone());
    let mut subscribed = subscribe(server.address, &by_hour_and_kind());
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    let head = subscribed.head.to_lowercase();
    for (name, value) in [
        ("content-type", "text/event-stream"),
        ("cache-control", "no-store"),
        ("x-accel-buffering", "no"),
        ("x-content-type-options", "nosniff"),
    ] {
        assert_eq!(header(&head, name).as_deref(), Some(value), "{head}");
    }
    let rows = subscribed.next_event().unwrap();
    println!("{rows}");
    let rows = data(&rows, "16/B374D848", "rows");
    let answer = call(server.address, "POST", "/ask", &by_hour_and_kind()).body;
    let (_, answered_rows) = answer.split_once(r#","rows":"#).unwrap();
    let (_, rows) = rows.split_once(r#","rows":"#).unwrap();
    assert_eq!(
        rows,
        format!(
            r#"{},"key":["bucket","kind"]}}"#,
            answered_rows.strip_suffix("}\n").unwrap()
        )
    );

    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let patch = subscribed.next_event().unwrap();
    println!("{patch}");
    assert_eq!(
        data(&patch, "17/0", "patch"),
        concat!(
            r#"{"upsert":[{"bucket":"2024-01-01T03:00:00Z","kind":1,"trips":1,"fare":1.00}],"#,
            r#""delete":[]}"#
        )
    );
    server.stop();
}

/// The commit adds a trip on 2024-01-01, so a subscription to the trips
/// of 2024-01-02 runs no ask: its patch has no rows and the new id.
#[test]
fn a_commit_outside_the_range_of_a_subscription_sends_an_empty_patch() {
    let mut writer = loaded();
    let server = serve(writer.app().clone());
    let next_day = ask(
        "SELECT bucket, trips FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket",
        r#"["2024-01-02T00:00:00Z", "2024-01-03T00:00:00Z"]"#,
    );
    let mut subscribed = subscribe(server.address, &next_day);
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    let rows = subscribed.next_event().unwrap();
    assert!(data(&rows, "16/B374D848", "rows").contains(r#""rows":[]"#));
    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let patch = subscribed.next_event().unwrap();
    assert_eq!(
        data(&patch, "17/0", "patch"),
        r#"{"upsert":[],"delete":[]}"#
    );
    server.stop();
}

/// An ask with no time key adds up all its range, so a commit in it runs
/// the whole ask. The patch holds the one row that changed.
#[test]
fn a_commit_in_the_range_of_an_ask_with_no_time_key_runs_it_in_full() {
    let mut writer = loaded();
    let server = serve(writer.app().clone());
    let by_kind = ask(
        "SELECT kind, trips FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY kind",
        r#"["2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z"]"#,
    );
    let mut subscribed = subscribe(server.address, &by_kind);
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let patch = subscribed.next_event().unwrap();
    let answer = call(server.address, "POST", "/ask", &by_kind).body;
    let kind_1 = r#"{"kind":1,"#;
    let row = &answer[answer.find(kind_1).unwrap()..];
    let row = &row[..=row.find('}').unwrap()];
    assert_eq!(
        data(&patch, "17/0", "patch"),
        format!(r#"{{"upsert":[{row}],"delete":[]}}"#)
    );
    server.stop();
}

/// The first ask runs before the reply, so it refuses with the status and
/// the text that `POST /ask` gives.
#[test]
fn a_subscription_refuses_as_an_ask_refuses() {
    let loading = serve(writer().app().clone());
    let not_ready = call(loading.address, "POST", "/subscribe", &by_hour_and_kind());
    let asked = call(loading.address, "POST", "/ask", &by_hour_and_kind());
    assert_eq!((not_ready.status, &not_ready.body), (503, &asked.body));
    loading.stop();

    let server = serve(loaded().app().clone());
    let not_json = Headers {
        accept: None,
        content_type: Some("text/plain"),
    };
    let wrong = [
        (Some(&not_json), by_hour_and_kind(), 415),
        (None, "{".to_owned(), 400),
        (None, ask("SELECT nope FROM trips", "[]"), 400),
        (
            None,
            ask(
                "SELECT trips FROM trips WHERE bucket >= $1",
                "[-9223372036854775808]",
            ),
            400,
        ),
    ];
    let json = Headers {
        accept: None,
        content_type: Some("application/json"),
    };
    for (headers, body, status) in wrong {
        let headers = headers.unwrap_or(&json);
        let refused = request_with(server.address, "POST", "/subscribe", headers, &body);
        let asked = request_with(server.address, "POST", "/ask", headers, &body);
        assert_eq!(refused.status, status, "{body}: {}", refused.body);
        assert_eq!(
            (refused.status, refused.body),
            (asked.status, asked.body),
            "{body}"
        );
    }
    server.stop();
}

/// How long the writer holds the store's lock in the test below.
const HELD: Duration = Duration::from_secs(3);

/// How long the server gets to start the work that a test sent.
const SETTLE: Duration = Duration::from_millis(200);

/// While the writer holds the store's lock, each first ask waits for it
/// and holds a turn of the subscriptions. One more subscription gets 503
/// busy. An ask that `POST /ask` refuses before it reads the store gets
/// the same refusal from `POST /subscribe`, and not 503.
#[test]
fn a_subscription_past_the_turns_of_the_subscriptions_is_busy() {
    let fake = Fake {
        hold: HELD,
        ..fake()
    };
    let (mut writer, server) = started(writer_with(LIMITS, fake));
    let applying = thread::spawn(move || writer.step().unwrap());
    thread::sleep(SETTLE);
    let address = server.address;
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    let mut waiting = Vec::new();
    for _ in 0..(cores / 2).max(1) {
        waiting.push(thread::spawn(move || {
            subscribe(address, &by_hour_and_kind()).status
        }));
    }
    thread::sleep(SETTLE);
    let refused = call(address, "POST", "/subscribe", &by_hour_and_kind());
    let busy = r#"{"errors":["busy: every core is answering an ask; ask again shortly"]}"#;
    assert_eq!((refused.status, refused.body.as_str()), (503, busy));
    let past_jiff = ask(
        "SELECT trips FROM trips WHERE bucket >= $1",
        "[-9223372036854775808]",
    );
    let refused = call(address, "POST", "/subscribe", &past_jiff);
    let asked = call(address, "POST", "/ask", &past_jiff);
    assert_eq!(
        (refused.status, refused.body),
        (asked.status, asked.body),
        "{cores} cores"
    );
    for subscription in waiting {
        assert_eq!(subscription.join().unwrap(), 200);
    }
    applying.join().unwrap();
    server.stop();
}

/// How long the feed in the test below takes to start its run: two
/// gaps, and a margin.
const RUN_STARTS: Duration = Duration::from_millis(700);

/// A subscription to the ask of a feed adds no run, so it takes no turn
/// of the subscriptions. While the run of the feed and first asks hold
/// all of these turns, it gets 200, and a subscription to another ask
/// gets 503 busy.
#[test]
fn a_subscription_to_the_ask_of_a_feed_needs_no_turn_of_the_subscriptions() {
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    // With one core, the run of the feed also holds the one ask turn.
    if cores < 2 {
        return;
    }
    let fake = Fake {
        hold: HELD,
        ..fake()
    };
    let (mut writer, server) = started(writer_with(LIMITS, fake));
    let address = server.address;
    let mut feed = subscribe(address, &by_hour_and_kind());
    data(&feed.next_event().unwrap(), "16/B374D848", "rows");
    let applying = thread::spawn(move || writer.step().unwrap());
    // The feed sees the commit at its next gap. Its run then waits for
    // the lock that the writer holds, with a turn of the subscriptions.
    thread::sleep(RUN_STARTS);
    let mut waiting = Vec::new();
    for hours in 1..cores / 2 {
        waiting.push(thread::spawn(move || {
            subscribe(address, &by_hour_and_kind_until(hours)).status
        }));
    }
    thread::sleep(SETTLE);
    let refused = call(address, "POST", "/subscribe", &by_hour());
    let busy = r#"{"errors":["busy: every core is answering an ask; ask again shortly"]}"#;
    assert_eq!((refused.status, refused.body.as_str()), (503, busy));
    let joined = subscribe(address, &by_hour_and_kind());
    assert_eq!(joined.status, 200, "{}", joined.head);
    for subscription in waiting {
        assert_eq!(subscription.join().unwrap(), 200);
    }
    applying.join().unwrap();
    server.stop();
}

/// An ask that fails after the first, here past the most rows an ask may
/// get, ends the body with an `error` event.
#[test]
fn an_error_after_the_first_ask_ends_the_subscription() {
    let mut writer = loaded();
    let server = serve_at_most(writer.app().clone(), 4);
    let mut subscribed = subscribe(server.address, &by_hour_and_kind());
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let error = subscribed.next_event().unwrap();
    println!("{error}");
    assert_eq!(
        data(&error, "16/B374D848", "error"),
        "\"the answer has 5 rows, past the 4 an ask may get; \
         narrow the ask: a shorter range, fewer keys or a filter\""
    );
    assert_eq!(subscribed.next_event(), None);
    server.stop();
}

/// The trips of 03:00 on 2024-01-01 by kind: no row before the commit,
/// and one row after it.
fn third_hour_by_kind() -> String {
    ask(
        "SELECT bucket, kind, trips, fare FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket, kind",
        r#"["2024-01-01T03:00:00Z", "2024-01-01T04:00:00Z"]"#,
    )
}

/// A later event past the most bytes of one event ends the subscription
/// with an `error` event: a retry cannot make it fit.
#[test]
fn a_later_event_past_the_most_bytes_of_one_event_ends_the_subscription() {
    // Five kinds in the commit: a patch of five rows is large enough
    // that the budget, which an ask body holds bytes of, can hold both.
    let kinds = 1..=5;
    let mut source = fake();
    source.commits[0].changes = (kinds.clone())
        .map(|kind| Change::Insert {
            table: Identifier::new("trips").unwrap(),
            row: trip(3, kind, 1, int(100)),
        })
        .collect();
    let mut writer = writer_with(LIMITS, source);
    writer.step().unwrap();
    let rows = (kinds.map(|kind| {
        format!(r#"{{"bucket":"2024-01-01T03:00:00Z","kind":{kind},"trips":1,"fare":1.00}}"#)
    }))
    .collect::<Vec<_>>()
    .join(",");
    let patch = format!("id: 17/0\nevent: patch\ndata: {{\"upsert\":[{rows}],\"delete\":[]}}\n\n");
    // One event may hold half of the budget: the `rows` event with no
    // row and its `as_of`, but not the patch.
    let max_bytes = patch.len() - 1;
    let server = serve_limited(writer.app().clone(), answer_budget(2 * max_bytes));
    let mut subscribed = subscribe(server.address, &third_hour_by_kind());
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let error = subscribed.next_event().unwrap();
    println!("{error}");
    assert_eq!(
        data(&error, "16/B374D848", "error"),
        format!(
            "\"the answer has at least {} bytes, past the {max_bytes} that one answer may hold; \
             narrow the ask: a shorter range, fewer keys or a filter\"",
            patch.len()
        )
    );
    assert_eq!(subscribed.next_event(), None);
    server.stop();
}

/// A deadline that a test can wait for.
const SHORT_DEADLINE: Duration = Duration::from_secs(1);

#[test]
fn a_subscription_ends_at_the_deadline_of_its_connection() {
    let limits = ServeLimits {
        connection_deadline: SHORT_DEADLINE,
        connection_grace: SHORT_DEADLINE,
        ..SERVE_LIMITS
    };
    let server = serve_limited(loaded().app().clone(), limits);
    let opened = Instant::now();
    let mut subscribed = subscribe(server.address, &by_hour_and_kind());
    data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
    // A subscription to an equal ask joins the feed, and ends at the
    // deadline of its own connection.
    thread::sleep(SHORT_DEADLINE / 2);
    let later_opened = Instant::now();
    let mut later = subscribe(server.address, &by_hour_and_kind());
    data(&later.next_event().unwrap(), "16/B374D848", "rows");
    let end = subscribed.next_event().unwrap();
    println!("{end}");
    assert_eq!(data(&end, "16/B374D848", "end"), "{}");
    assert!(opened.elapsed() >= SHORT_DEADLINE, "{:?}", opened.elapsed());
    assert_eq!(subscribed.next_event(), None);
    // The connection closes after the reply.
    let mut rest = Vec::new();
    subscribed.reader.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    let end = later.next_event().unwrap();
    assert_eq!(data(&end, "16/B374D848", "end"), "{}");
    let elapsed = later_opened.elapsed();
    assert!(elapsed >= SHORT_DEADLINE, "{elapsed:?}");
    assert_eq!(later.next_event(), None);
    server.stop();
}

/// How soon after a stop a subscription ends: far less than the drain
/// deadline.
const STOP_WITHIN: Duration = Duration::from_secs(2);

#[test]
fn a_subscription_ends_soon_after_a_stop() {
    let server = serve(loaded().app().clone());
    let mut open = Vec::new();
    // Two clients of one feed, and one of another feed.
    for body in [by_hour_and_kind(), by_hour_and_kind(), by_hour()] {
        let mut subscribed = subscribe(server.address, &body);
        data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
        open.push(subscribed);
    }
    let stopped = Instant::now();
    let stopping = thread::spawn(move || server.stop());
    for subscribed in &mut open {
        let end = subscribed.next_event().unwrap();
        assert_eq!(data(&end, "16/B374D848", "end"), "{}");
        assert!(stopped.elapsed() < STOP_WITHIN, "{:?}", stopped.elapsed());
        assert_eq!(subscribed.next_event(), None);
    }
    stopping.join().unwrap();
    assert!(stopped.elapsed() < STOP_WITHIN, "{:?}", stopped.elapsed());
}

/// Bytes past one answer of every row that the budget has. They hold the
/// body of an ask with the bytes that its parse builds, and the change
/// of an `as_of`, but not the rows of
/// [`by_hour`] and their event.
const MARGIN: usize = 1_000;

/// The length of an answer of every row of [`many_rows`].
fn every_row_length(writer: &straum_app::Writer<crate::fake::Fake>) -> usize {
    let probe = serve_limited(writer.app().clone(), SERVE_LIMITS);
    let reply = send(probe.address, &ask_every_row(probe.address));
    assert_eq!(reply.status, 200, "{}", reply.body);
    probe.stop();
    reply.body.len()
}

/// A subscription needs bytes of the budget that unread answers hold, so
/// it gets 503 with the text of `POST /ask` until they are free.
#[test]
fn a_subscription_past_the_free_bytes_is_refused() {
    let writer = many_rows();
    let budget = every_row_length(&writer) + MARGIN;
    let server = serve_limited(writer.app().clone(), answer_budget(budget));
    let mut unread = TcpStream::connect(server.address).unwrap();
    unread.set_read_timeout(Some(HANG_GUARD)).unwrap();
    unread
        .write_all(ask_every_row(server.address).as_bytes())
        .unwrap();
    assert_eq!(head_only(&mut unread).0, 200);

    let refused = call(server.address, "POST", "/subscribe", &by_hour());
    assert_eq!(refused.status, 503, "{}", refused.body);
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

    let mut rest = Vec::new();
    unread.read_to_end(&mut rest).unwrap();
    let subscribed = subscribe(server.address, &by_hour());
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    server.stop();
}

/// How soon after a hang-up the bytes of a subscription are free: before
/// its next event could find that the client is gone.
const FREE_WITHIN: Duration = Duration::from_secs(5);

/// A subscription holds the bytes of its rows in the budget, so an answer
/// that fits the budget alone gets 503 beside it. Once the client hangs
/// up, the bytes are free again.
#[test]
fn a_hang_up_frees_the_bytes_of_a_subscription() {
    let writer = many_rows();
    let budget = every_row_length(&writer) + MARGIN;
    let server = serve_limited(writer.app().clone(), answer_budget(budget));
    let answered = send(server.address, &ask_every_row(server.address));
    assert_eq!(answered.status, 200, "{}", answered.body);

    let mut subscribed = subscribe(server.address, &by_hour());
    assert_eq!(subscribed.status, 200, "{}", subscribed.head);
    subscribed.next_event().unwrap();
    let refused = send(server.address, &ask_every_row(server.address));
    assert_eq!(refused.status, 503, "{}", refused.body);

    drop(subscribed);
    let clock = Instant::now();
    loop {
        let reply = send(server.address, &ask_every_row(server.address));
        if reply.status == 200 {
            break;
        }
        assert!(clock.elapsed() < FREE_WITHIN, "the bytes are not free");
        thread::sleep(Duration::from_millis(10));
    }
    server.stop();
}

/// The trips up to the end of the first hour of 2024-01-01, from `hours`
/// hours before that day: one row, which the commit does not change. Each
/// `hours` gives another ask, and all give the same row.
fn first_hour_by_bucket_from(hours: usize) -> String {
    let start = after_jan_1(-i64::try_from(hours).unwrap());
    ask(
        "SELECT bucket, trips FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket",
        &format!(r#"["{start}", "2024-01-01T01:00:00Z"]"#),
    )
}

/// More subscriptions than a test opens before Straum refuses one.
const MAX_OPEN: usize = 100;

/// Opens subscriptions to the asks that `body` gives for 0, 1, 2 and so
/// on, and reads each `rows` event, until Straum refuses one with 503.
fn subscribe_until_busy(
    address: SocketAddr,
    body: fn(usize) -> String,
    open: &mut Vec<Subscribed>,
) {
    for number in 0..MAX_OPEN {
        let mut subscribed = subscribe(address, &body(number));
        if subscribed.status == 503 {
            return;
        }
        assert_eq!(subscribed.status, 200, "{}", subscribed.head);
        data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
        open.push(subscribed);
    }
    panic!("Straum did not refuse {MAX_OPEN} subscriptions");
}

/// The bytes that answers may hold in the test below: subscriptions hold
/// half of them, which fits some subscriptions of [`by_hour_and_kind`].
const SHARE_FILLED: usize = 4_000;

/// A run holds the subscription state twice for a moment: the rows that
/// the client has and the new rows. Subscriptions to different asks fill
/// their bytes until Straum refuses one. Then a run past the free bytes
/// ends its subscription with an `error` event with the busy text, and
/// each other subscription receives its `patch`. No subscription stays
/// silent.
#[test]
fn a_run_past_the_free_bytes_ends_its_subscription() {
    let mut writer = loaded();
    let server = serve_limited(writer.app().clone(), answer_budget(SHARE_FILLED));
    let mut open = Vec::new();
    subscribe_until_busy(server.address, by_hour_and_kind_until, &mut open);
    assert!(!open.is_empty(), "no subscription fits");
    // Small subscriptions fill the bytes that the large ones leave free.
    subscribe_until_busy(server.address, first_hour_by_bucket_from, &mut open);
    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let mut ended = 0;
    for subscribed in &mut open {
        let event = subscribed.next_event().unwrap();
        if !event.contains("\nevent: error\n") {
            data(&event, "17/0", "patch");
            continue;
        }
        let error = data(&event, "16/B374D848", "error");
        let busy = "\"busy: unread answers hold the memory that this answer of at least ";
        assert!(
            error.starts_with(busy)
                && error.ends_with(" bytes needs; ask again shortly, or narrow the ask\""),
            "{error}"
        );
        assert_eq!(subscribed.next_event(), None);
        ended += 1;
    }
    assert!(ended > 0, "each run of {} fit", open.len());
    server.stop();
}

/// Subscriptions to different asks each hold their own subscription
/// state: they fill the bytes of the subscriptions. Subscriptions to equal
/// asks share one feed and its state, so more of them than that fit. After
/// a commit, each receives the patch of the one run.
#[test]
fn subscriptions_to_equal_asks_share_one_feed() {
    let mut writer = loaded();
    let different = serve_limited(writer.app().clone(), answer_budget(SHARE_FILLED));
    let mut open = Vec::new();
    subscribe_until_busy(different.address, by_hour_and_kind_until, &mut open);
    let fit = open.len();
    // A client holds a state of its own beside the state of the feed
    // while its first ask runs.
    assert!(fit >= 2, "{fit} subscriptions fit");
    drop(open);
    different.stop();

    let server = serve_limited(writer.app().clone(), answer_budget(SHARE_FILLED));
    let mut equal = Vec::new();
    for _ in 0..3 * fit {
        let mut subscribed = subscribe(server.address, &by_hour_and_kind());
        assert_eq!(subscribed.status, 200, "{}", subscribed.head);
        data(&subscribed.next_event().unwrap(), "16/B374D848", "rows");
        equal.push(subscribed);
    }
    assert_eq!(writer.step().unwrap(), Step::Applied(COMMIT));
    let mut patches = Vec::new();
    for subscribed in &mut equal {
        let patch = subscribed.next_event().unwrap();
        data(&patch, "17/0", "patch");
        patches.push(patch);
    }
    patches.dedup();
    assert_eq!(patches.len(), 1, "{patches:?}");
    server.stop();
}
