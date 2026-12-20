//! The tests of `routes.rs`: the parts of a request that the routes
//! read, and the bytes and rows that an answer may hold.

use super::*;

fn window(start: Start, count: usize) -> Window {
    Window { start, count }
}

fn content_type(value: &'static str) -> HeaderValue {
    HeaderValue::from_static(value)
}

#[test]
fn an_ask_is_json_whatever_its_parameters_or_case() {
    for value in [
        "application/json",
        "application/json; charset=utf-8",
        "Application/JSON",
        " application/json ;charset=UTF-8",
    ] {
        assert!(is_json(Some(&content_type(value))), "{value}");
    }
}

#[test]
fn an_ask_in_any_other_media_type_is_not_json() {
    assert!(!is_json(None));
    for value in [
        "",
        "text/plain",
        "application/x-www-form-urlencoded",
        "multipart/form-data; boundary=x",
        "application/jsonx",
        "application/json-seq",
        "text/plain; application/json",
    ] {
        assert!(!is_json(Some(&content_type(value))), "{value}");
    }
    let not_text = HeaderValue::from_bytes(b"application/json\xff").unwrap();
    assert!(!is_json(Some(&not_text)));
}

#[test]
fn a_query_string_picks_the_rows() {
    let first = Start::FromFirst(0);
    assert_eq!(rows_window(""), Ok(window(first, MAX_ROWS)));
    assert_eq!(rows_window("&"), Ok(window(first, MAX_ROWS)));
    assert_eq!(
        rows_window("start=40"),
        Ok(window(Start::FromFirst(40), MAX_ROWS))
    );
    assert_eq!(
        rows_window("start=-20"),
        Ok(window(Start::FromLast(20), MAX_ROWS))
    );
    assert_eq!(rows_window("start=-0"), Ok(window(first, MAX_ROWS)));
    assert_eq!(
        rows_window("count=5&start=3"),
        Ok(window(Start::FromFirst(3), 5))
    );
    assert_eq!(rows_window("count=0"), Ok(window(first, 0)));
    assert_eq!(rows_window("count=1000"), Ok(window(first, 1000)));
    let far = i64::MIN.unsigned_abs();
    let far = usize::try_from(far).unwrap_or(usize::MAX);
    assert_eq!(
        rows_window("start=-9223372036854775808"),
        Ok(window(Start::FromLast(far), MAX_ROWS))
    );
}

#[test]
fn a_query_string_says_what_is_wrong_with_it() {
    let wrong = [
        (
            "limit=5",
            "GET /views/NAME takes start and count, not \"limit\"",
        ),
        ("start", "start is a row number, not \"\""),
        ("start=x", "start is a row number, not \"x\""),
        ("start=1.5", "start is a row number, not \"1.5\""),
        ("start=1&start=2", "start is given twice"),
        ("count=1001", "count is 0 to 1000, not \"1001\""),
        ("count=-1", "count is 0 to 1000, not \"-1\""),
        ("count=", "count is 0 to 1000, not \"\""),
    ];
    for (query, error) in wrong {
        assert_eq!(rows_window(query), Err(error.to_owned()), "{query}");
    }
}

#[test]
fn an_answer_takes_its_bytes_while_they_are_free() {
    let answer_bytes = Arc::new(Semaphore::new(3));
    let taken = take_bytes(&answer_bytes, 3).unwrap();
    assert_eq!(answer_bytes.available_permits(), 0);
    assert!(take_bytes(&answer_bytes, 1).is_none());
    // The bytes come back with the last of the body.
    let body = Bytes::from_owner(Unread {
        body: b"abc".to_vec(),
        _bytes: Some(taken),
    });
    let copy = body.clone();
    drop(body);
    assert_eq!(answer_bytes.available_permits(), 0);
    assert_eq!(&copy[..], b"abc");
    drop(copy);
    assert_eq!(answer_bytes.available_permits(), 3);
    assert!(take_bytes(&answer_bytes, 0).is_some());
}

/// A reservation takes the bytes it lacks as its body grows, never
/// gives back while it builds, and gives back the surplus at the end.
#[test]
fn a_reservation_grows_with_its_body_and_is_trimmed_at_the_end() {
    let answer_bytes = Arc::new(Semaphore::new(10));
    let mut reservation = Reservation::new(&answer_bytes, 10);
    assert!(reservation.hold(4, 0));
    assert_eq!(answer_bytes.available_permits(), 6);
    assert!(reservation.hold(3, 0), "a smaller total takes no more");
    assert_eq!(answer_bytes.available_permits(), 6);
    assert!(reservation.hold(10, 0));
    assert_eq!(answer_bytes.available_permits(), 0);
    reservation.trim_to(2);
    assert_eq!(answer_bytes.available_permits(), 8);
    reservation.trim_to(5);
    assert_eq!(answer_bytes.available_permits(), 8, "trim never takes");
    drop(reservation);
    assert_eq!(answer_bytes.available_permits(), 10);
}

/// Two answers in the making cannot hold more than the budget: the one
/// that finds too few bytes free stops, and keeps what it had.
#[test]
fn a_reservation_refuses_bytes_that_others_hold() {
    let answer_bytes = Arc::new(Semaphore::new(10));
    let mut first = Reservation::new(&answer_bytes, 10);
    let mut second = Reservation::new(&answer_bytes, 10);
    assert!(first.hold(6, 0));
    assert!(!second.hold(5, 0));
    assert!(second.hold(4, 0));
    assert_eq!(answer_bytes.available_permits(), 0);
    assert!(!first.hold(7, 0));
    assert_eq!(answer_bytes.available_permits(), 0);
    drop(second);
    assert!(first.hold(10, 0));
}

/// A body of many small values holds the bytes of its parse as well, and
/// is refused when the budget has too few.
#[test]
fn a_body_holds_the_bytes_of_its_parse() {
    let zeros = vec!["0"; 1000].join(",");
    let body = format!(r#"{{"query": "SELECT", "parameters": [{zeros}]}}"#);
    let needs = body.len() + ask::parse_bytes(body.as_bytes());
    let enough = Arc::new(Semaphore::new(needs));
    let mut bytes = Reservation::new(&enough, needs);
    assert_eq!(hold_parse(&mut bytes, body.as_bytes()), Ok(()));
    assert_eq!(bytes.held(), needs);
    let small = Arc::new(Semaphore::new(body.len()));
    let mut bytes = Reservation::new(&small, needs);
    assert_eq!(hold_parse(&mut bytes, body.as_bytes()), Err(needs));
}

/// An ask that needs more bytes than the whole budget gets 400, since
/// a retry never fits it; an ask that needs fewer gets 503 busy.
#[test]
fn an_ask_past_the_whole_budget_is_refused_with_400() {
    let past = no_ask_bytes(Format::Json, 5, 4);
    assert_eq!(past.status(), StatusCode::BAD_REQUEST);
    let busy = no_ask_bytes(Format::Json, 4, 4);
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Two asks with HAVING at once hold their partials of one budget: the
/// second is refused what the first holds, and that is 503 busy, while
/// partials past one answer's bytes are 400.
#[test]
fn two_having_asks_cannot_hold_more_than_the_budget() {
    let answer_bytes = Arc::new(Semaphore::new(1_000_000));
    let mut first = Reservation::new(&answer_bytes, 1_000_000);
    let mut second = Reservation::new(&answer_bytes, 1_000_000);
    assert!(first.hold(600_000, RESERVATION_CHUNK));
    assert!(!second.hold(600_000, RESERVATION_CHUNK));
    assert!(second.hold(400_000, RESERVATION_CHUNK));
    assert_eq!(answer_bytes.available_permits(), 0);
    let refused = |needs| AnswerError::Invalid(vec![AskError::GroupsPastBytes { needs }]);
    assert!(matches!(
        past_partials(refused(600_000), 1_000_000),
        Unwritten::NoBytes { needs: 600_000 }
    ));
    assert!(matches!(
        past_partials(refused(1_000_001), 1_000_000),
        Unwritten::App(_)
    ));
}

/// An answer of many rows, `need` bytes of JSON in all.
fn wide_answer() -> Answered {
    let mut rows = Vec::new();
    for _ in 0..500 {
        rows.push(straum_domain::AnswerRow {
            keys: vec![straum_domain::Datum::Text(
                "x".repeat(2_000).as_str().into(),
            )],
            values: Vec::new(),
        });
    }
    Answered {
        answer: straum_domain::Answer {
            columns: vec![straum_domain::AnswerColumn {
                name: "key".to_owned(),
                scale: 0,
                is_time: false,
            }],
            rows,
        },
        cut: Cut::whole(500),
        applied: Lsn(0),
        as_of: std::time::UNIX_EPOCH,
    }
}

/// Answers built at once, none sent yet, hold no more than the budget
/// between them. Before, each built as much as the whole budget, and
/// took its bytes only when it was done: as many answers as there are
/// cores could be in memory at once, and the budget saw none of them.
#[test]
fn answers_built_at_once_never_hold_more_than_the_budget() {
    const ASKS: usize = 8;
    let answered = Arc::new(wide_answer());
    let need = answer::write(&answered, usize::MAX, &mut |_| true)
        .unwrap()
        .len();
    let budget = need * 5 / 2;
    let answer_bytes = Arc::new(Semaphore::new(budget));
    let start = Arc::new(std::sync::Barrier::new(ASKS));
    let mut builders = Vec::new();
    for _ in 0..ASKS {
        let (answered, answer_bytes, start) = (
            Arc::clone(&answered),
            Arc::clone(&answer_bytes),
            Arc::clone(&start),
        );
        builders.push(std::thread::spawn(move || {
            let mut reservation = Reservation::new(&answer_bytes, budget);
            start.wait();
            let body = answer::write(&answered, budget, &mut |bytes| {
                reservation.hold(bytes, RESERVATION_CHUNK)
            });
            // An answer that stops gives its bytes back at once, as
            // the reply does; one that is built trims its chunk headroom
            // and keeps its bytes till all are built.
            if let Ok(written) = &body {
                reservation.trim_to(written.len());
                (body, Some(reservation))
            } else {
                drop(reservation);
                (body, None)
            }
        }));
    }
    let built: Vec<_> = builders
        .into_iter()
        .map(|builder| builder.join().unwrap())
        .collect();
    let mut held_bytes = 0;
    let mut refused = 0;
    for (body, _) in &built {
        match body {
            Ok(body) => held_bytes += body.len(),
            Err(answer::Stopped::NoBytes { .. }) => refused += 1,
            Err(other) => panic!("{other:?}"),
        }
    }
    // Which answers stop depends on who takes the bytes first, but
    // never more than the budget fits are built.
    assert!(held_bytes <= budget, "{held_bytes} bytes built of {budget}");
    assert!(refused >= ASKS - 2, "{refused} of {ASKS} answers stopped");
    assert_eq!(answer_bytes.available_permits(), budget - held_bytes);
    drop(built);
    assert_eq!(answer_bytes.available_permits(), budget);
}

#[test]
fn an_answer_past_the_budget_or_a_u32_takes_no_bytes() {
    let answer_bytes = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
    assert!(take_bytes(&Arc::new(Semaphore::new(3)), 4).is_none());
    let past_u32 = usize::try_from(u64::from(u32::MAX) + 1).unwrap();
    assert!(take_bytes(&answer_bytes, past_u32).is_none());
    assert!(take_bytes(&answer_bytes, Semaphore::MAX_PERMITS + 1).is_none());
    assert!(take_bytes(&answer_bytes, usize::MAX).is_none());
    assert_eq!(answer_bytes.available_permits(), Semaphore::MAX_PERMITS);
}

/// An answer within the bytes one answer may hold can take them all:
/// past a `u32` it got 503, which no retry clears.
#[test]
fn an_answer_within_one_answers_bytes_can_take_them() {
    let budget = Semaphore::MAX_PERMITS;
    let max_bytes = one_answer_bytes(budget);
    let answer_bytes = Arc::new(Semaphore::new(budget));
    assert!(take_bytes(&answer_bytes, max_bytes).is_some());
    assert_eq!(one_answer_bytes(1000), 1000);
}

/// An answer past the bytes one answer may hold gets 400: a retry
/// cannot make it fit.
#[test]
fn an_answer_past_one_answers_bytes_is_refused_with_400() {
    let too_big = answer::TooBig {
        written: 5,
        max_bytes: 4,
    };
    let describe: DescribeAskError = |_| String::new();
    let reply = answer_error(&Unwritten::TooBig(too_big), describe, Format::Json);
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn an_answer_of_at_most_the_most_rows_is_written() {
    let max_rows = 3;
    for total in [0, 1, max_rows] {
        let cut = Cut::of(Some(answer_window(max_rows)), total);
        assert_eq!(within_answer_rows(cut, max_rows), Ok(()), "{total}");
        assert_eq!(cut.count, total);
    }
}

#[test]
fn an_answer_of_more_rows_is_refused_naming_them() {
    let max_rows = 100_000;
    let total = max_rows + 1;
    let refused = within_answer_rows(Cut::of(Some(answer_window(max_rows)), total), max_rows);
    assert_eq!(refused, Err(Unwritten::TooManyRows { total, max_rows }));
    assert_eq!(
        refused.unwrap_err().to_string(),
        "the answer has 100001 rows, past the 100000 an ask may get; \
         narrow the ask: a shorter range, fewer keys or a filter"
    );
}

#[test]
fn accept_picks_the_format_with_the_highest_weight() {
    let cases = [
        ("text/plain;q=0.1, application/json;q=0.9", JSON, JSON),
        ("application/json;q=0.5, text/plain", TEXT, TEXT),
        ("text/plain;q=0.8, application/json;q=0.8", TEXT, TEXT),
        ("application/json;q=0.8, text/plain;q=0.8", JSON, JSON),
        ("text/plain;q=nan, application/json", JSON, JSON),
        ("text/plain;q=2, application/json", JSON, JSON),
        ("text/plain;q=-1, application/json", JSON, JSON),
        ("text/plain;q=bad, application/json", JSON, JSON),
        ("text/plain;q=2", JSON, TEXT),
        ("application/json;q=nan", JSON, TEXT),
        ("text/plain;q=0, text/plain;q=0.5", TEXT, TEXT),
    ];
    for (accept, json_default, text_default) in cases {
        let value = HeaderValue::from_static(accept);
        assert_eq!(
            Format::of(Some(&value), Format::Json).content_type(),
            json_default,
            "default json: {accept}"
        );
        assert_eq!(
            Format::of(Some(&value), Format::Text).content_type(),
            text_default,
            "default text: {accept}"
        );
    }
}

#[test]
fn reservation_hold_batches_chunks_caps_at_max_and_falls_back_on_tight_budget() {
    let max_bytes = 2 * RESERVATION_CHUNK + 17;
    let total_permits = max_bytes + 1_000;
    let answer_bytes = Arc::new(Semaphore::new(total_permits));
    let mut reservation = Reservation::new(&answer_bytes, max_bytes);
    assert_eq!(answer_bytes.available_permits(), total_permits);
    reservation.trim_to(10);
    assert_eq!(answer_bytes.available_permits(), total_permits);

    assert!(reservation.hold(1, RESERVATION_CHUNK));
    assert_eq!(
        answer_bytes.available_permits(),
        total_permits - RESERVATION_CHUNK
    );
    assert!(reservation.hold(RESERVATION_CHUNK, RESERVATION_CHUNK));
    assert_eq!(
        answer_bytes.available_permits(),
        total_permits - RESERVATION_CHUNK
    );
    assert!(reservation.hold(RESERVATION_CHUNK + 1, RESERVATION_CHUNK));
    assert_eq!(
        answer_bytes.available_permits(),
        total_permits - 2 * RESERVATION_CHUNK
    );
    assert!(reservation.hold(max_bytes, RESERVATION_CHUNK));
    assert_eq!(answer_bytes.available_permits(), 1_000);
    assert!(!reservation.hold(max_bytes + 1, RESERVATION_CHUNK));
    assert_eq!(answer_bytes.available_permits(), 1_000);

    reservation.trim_to(100);
    assert_eq!(answer_bytes.available_permits(), total_permits - 100);
    reservation.trim_to(0);
    assert_eq!(answer_bytes.available_permits(), total_permits);

    let tight = Arc::new(Semaphore::new(1_000));
    let mut exact = Reservation::new(&tight, 200_000);
    assert!(exact.hold(600, RESERVATION_CHUNK));
    assert_eq!(tight.available_permits(), 400);
    assert!(exact.hold(1_000, RESERVATION_CHUNK));
    assert_eq!(tight.available_permits(), 0);
    assert!(!exact.hold(1_001, RESERVATION_CHUNK));
    exact.trim_to(250);
    assert_eq!(tight.available_permits(), 750);
}

struct FramedBody {
    frames: std::collections::VecDeque<hyper::body::Frame<Bytes>>,
}

impl FramedBody {
    fn from_chunks(chunks: impl IntoIterator<Item = Bytes>) -> FramedBody {
        let mut frames = std::collections::VecDeque::new();
        for chunk in chunks {
            frames.push_back(hyper::body::Frame::data(chunk));
        }
        FramedBody { frames }
    }
}

impl hyper::body::Body for FramedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Ready(self.frames.pop_front().map(Ok))
    }
}

#[test]
fn collect_ask_body_avoids_copy_for_single_frame_and_joins_multiple_frames() {
    let runtime = crate::runtime().unwrap();
    let sem = Arc::new(Semaphore::new(MAX_ASK_BYTES));

    let mut empty_res = Reservation::new(&sem, MAX_ASK_BYTES);
    let empty = runtime
        .block_on(collect_ask_body(
            FramedBody::from_chunks([Bytes::new()]),
            &mut empty_res,
        ))
        .unwrap();
    assert_eq!(empty.len(), 0);
    assert_eq!(sem.available_permits(), MAX_ASK_BYTES);

    let original = Bytes::from(b"{\"query\":\"SELECT 1\"}".to_vec());
    let original_ptr = original.as_ptr();
    let mut single_res = Reservation::new(&sem, MAX_ASK_BYTES);
    let single = runtime
        .block_on(collect_ask_body(
            FramedBody::from_chunks([Bytes::new(), original, Bytes::new()]),
            &mut single_res,
        ))
        .unwrap();
    assert_eq!(single.as_ptr(), original_ptr);
    assert_eq!(sem.available_permits(), MAX_ASK_BYTES - single.len());
    drop(single_res);

    let mut multi_res = Reservation::new(&sem, MAX_ASK_BYTES);
    let joined = runtime
        .block_on(collect_ask_body(
            FramedBody::from_chunks([
                Bytes::from_static(b"{\"query\":"),
                Bytes::from_static(b"\"SELECT"),
                Bytes::from_static(b" 1\"}"),
            ]),
            &mut multi_res,
        ))
        .unwrap();
    assert_eq!(&joined[..], br#"{"query":"SELECT 1"}"#);
    assert_eq!(sem.available_permits(), MAX_ASK_BYTES - joined.len());
    drop(multi_res);

    let mut big_res = Reservation::new(&sem, MAX_ASK_BYTES);
    let big = FramedBody::from_chunks([
        Bytes::from(vec![b'a'; MAX_ASK_BYTES]),
        Bytes::from_static(b"b"),
    ]);
    assert!(matches!(
        runtime.block_on(collect_ask_body(big, &mut big_res)),
        Err(BodyStopped::TooBig)
    ));

    let tiny = Arc::new(Semaphore::new(4));
    let mut tiny_res = Reservation::new(&tiny, 4);
    let tight = FramedBody::from_chunks([Bytes::from_static(b"abc"), Bytes::from_static(b"de")]);
    assert!(matches!(
        runtime.block_on(collect_ask_body(tight, &mut tiny_res)),
        Err(BodyStopped::NoBytes(5))
    ));
}

#[test]
fn stack_headers_format_lsn_and_server_timing() {
    for value in [0u64, 1, 0x1234_5678_9abc_def0, u64::MAX] {
        let lsn = Lsn(value);
        assert_eq!(lsn_header(lsn).to_str().unwrap(), lsn.to_string());
    }
    let phases = [
        Phase {
            name: "parse",
            took: Duration::from_micros(125),
        },
        Phase {
            name: "answer",
            took: Duration::from_millis(2),
        },
        Phase {
            name: "json",
            took: Duration::from_micros(500),
        },
        Phase {
            name: "total",
            took: Duration::from_millis(3),
        },
    ];
    assert_eq!(
        server_timing(&phases).to_str().unwrap(),
        "parse;dur=0.125, answer;dur=2.000, json;dur=0.500, total;dur=3.000"
    );
    let mut small = StackBuf::<4>::new();
    assert!(write!(small, "abcd").is_ok());
    assert_eq!(small.as_bytes(), b"abcd");
    assert!(write!(small, "e").is_err());
}

/// An answer with a time key that RFC 3339 can't write gets 400: a retry
/// cannot change the key.
#[test]
fn an_answer_with_an_unwritable_time_key_is_refused_with_400() {
    let key = answer::UnwritableTime {
        seconds: 253_402_300_800,
    };
    let describe: DescribeAskError = |_| String::new();
    let reply = answer_error(&Unwritten::from(key), describe, Format::Json);
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
}
