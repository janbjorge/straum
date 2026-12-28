//! The other end of `straum-http`, for the commands that talk to a
//! running Straum: `straum status`, `views`, `ask` and the shell. Each
//! public function builds one `Request`, `fetch` writes it as HTTP/1.1 on
//! a plain socket and reads the reply until Straum closes the connection,
//! and the body comes back as text. The status comes back with whether
//! Straum is ready, from its `straum-ready` header. An ask and a view's
//! rows come back with a `Timing` too: how long the request took at this
//! end, and the reply's `Server-Timing` header, which the shell prints. A
//! plain socket, since Straum's image holds nothing else to ask with.

use std::fmt::{self, Display, Write as _};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::Value;
use straum_domain::{Identifier, is_digits_nonempty};

/// How long a request waits to connect, and then for each part of the
/// reply, when `--timeout` doesn't say.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

/// The header in which Straum says where an answer's time went.
const SERVER_TIMING: &str = "server-timing";

/// The header in which Straum says, on a `/status` reply, whether it is
/// ready: `true` or `false`.
const READY: &str = "straum-ready";

/// Where a running Straum serves HTTP, and how long a request to it
/// waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Server {
    pub(crate) url: String,
    /// How long to wait to connect, and then for each part of the reply.
    pub(crate) timeout: Duration,
}

impl Display for Server {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str(&self.url)
    }
}

/// A request to a running Straum that got no answer.
#[derive(Debug)]
pub(crate) enum ClientError {
    NotAViewName(String),
    Unreachable {
        url: String,
        wanted: Wanted,
        error: io::Error,
    },
    Refused {
        url: String,
        status_line: String,
        body: String,
    },
    NoReply {
        url: String,
    },
    /// Connected, but no part of the reply came within `timeout`.
    Silent {
        url: String,
        wanted: Wanted,
        timeout: Duration,
    },
    /// A chunked reply, which Straum never sends: something stands
    /// between.
    Chunked {
        url: String,
    },
    /// A reply whose body ended before its `content-length`.
    CutShort {
        url: String,
        expected: usize,
        got: usize,
    },
    /// A `/status` reply that does not say whether Straum is ready.
    NoReadiness {
        url: String,
    },
}

impl ClientError {
    /// Straum answered 503: it is loading, too far behind or busy with
    /// other asks, and may answer if asked again later.
    pub(crate) fn is_not_ready(&self) -> bool {
        match self {
            ClientError::Refused { status_line, .. } => status_code(status_line) == Some(503),
            _ => false,
        }
    }
}

impl Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ClientError::NotAViewName(name) => write!(formatter, "{name:?} is not a view's name"),
            ClientError::Unreachable { url, wanted, error } => {
                let wanted = wanted.as_str();
                write!(formatter, "asking {url} for {wanted}: {error}")?;
                formatter.write_str("\ntry: --url URL, or set STRAUM_URL")
            }
            ClientError::Refused {
                url,
                status_line,
                body,
            } => {
                // The body says why: the errors of an ask, or why not ready.
                let answered = format!("{url} answered {status_line:?}\n{body}");
                formatter.write_str(answered.trim_end())
            }
            ClientError::NoReply { url } => write!(formatter, "{url} sent no HTTP reply"),
            ClientError::Silent {
                url,
                wanted,
                timeout,
            } => write!(
                formatter,
                "asking {url} for {}: no reply came within {} s",
                wanted.as_str(),
                timeout.as_secs()
            ),
            ClientError::Chunked { url } => write!(
                formatter,
                "{url} sent a chunked reply, which Straum never sends; give the URL Straum \
                 listens on, not a proxy's"
            ),
            ClientError::CutShort { url, expected, got } => write!(
                formatter,
                "{url} sent {got} of the {expected} bytes its reply said it would"
            ),
            ClientError::NoReadiness { url } => write!(
                formatter,
                "{url} sent a status without a {READY} header of true or false; give the \
                 URL of a Straum of this version"
            ),
        }
    }
}

/// What a request asks a running Straum for, as an error names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wanted {
    Status,
    Views,
    Rows,
    Spec,
    Answer,
}

impl Wanted {
    fn as_str(self) -> &'static str {
        match self {
            Wanted::Status => "its status",
            Wanted::Views => "its views",
            Wanted::Rows => "its rows",
            Wanted::Spec => "a view's spec",
            Wanted::Answer => "an answer",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Method {
    Get,
    Post,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }
}

/// What a command prints: a table for people, or the JSON Straum
/// answers programs with. It is the form of reply the request accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Text,
    Json,
}

impl Output {
    fn as_str(self) -> &'static str {
        match self {
            Output::Text => "text/plain",
            Output::Json => "application/json",
        }
    }
}

/// One HTTP request to a running Straum, before it is written out.
struct Request {
    wanted: Wanted,
    method: Method,
    path: String,
    accept: Output,
    /// A JSON body, sent with its length.
    body: Option<String>,
}

impl Request {
    /// A `GET` with no body.
    fn get(wanted: Wanted, path: String, accept: Output) -> Request {
        Request {
            wanted,
            method: Method::Get,
            path,
            accept,
            body: None,
        }
    }
}

/// What a running Straum has done, and whether it is ready, from one
/// `GET /status`.
#[derive(Debug)]
pub(crate) struct Status {
    pub(crate) text: String,
    pub(crate) ready: bool,
}

/// What a running Straum has done, as `GET /status` says it, and whether
/// it is ready, as the reply's `straum-ready` header says.
pub(crate) fn status(server: &Server, output: Output) -> Result<Status, ClientError> {
    let request = Request::get(Wanted::Status, "/status".to_owned(), output);
    let reply = fetch_reply(server, &request)?;
    let ready = match header(&reply.head, READY) {
        Some("true") => true,
        Some("false") => false,
        _ => {
            let url = server.url.clone();
            return Err(ClientError::NoReadiness { url });
        }
    };
    Ok(Status {
        text: reply.body,
        ready,
    })
}

/// A reply's body, and how long it took to get.
#[derive(Debug)]
pub(crate) struct Timed {
    pub(crate) text: String,
    pub(crate) timing: Timing,
}

/// How long a request took: all of it as this end measured, from
/// connecting until Straum closed the connection, and the reply's
/// `Server-Timing` header, empty for a reply without one.
#[derive(Debug)]
pub(crate) struct Timing {
    pub(crate) round_trip: Duration,
    pub(crate) in_straum: String,
}

/// `Time: 3.412 ms (in Straum: parse 0.031, answer 2.480, total 2.950)`,
/// the first as psql writes it. `Server-Timing` writes a phase as
/// `parse;dur=0.031`, in milliseconds.
impl Display for Timing {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let milliseconds = self.round_trip.as_secs_f64() * 1e3;
        write!(formatter, "Time: {milliseconds:.3} ms")?;
        if self.in_straum.is_empty() {
            return Ok(());
        }
        let phases = self.in_straum.replace(";dur=", " ");
        write!(formatter, " (in Straum: {phases})")
    }
}

/// The views a running Straum holds, as `GET /views` says them.
pub(crate) fn views(server: &Server, output: Output) -> Result<String, ClientError> {
    let request = Request::get(Wanted::Views, "/views".to_owned(), output);
    fetch(server, &request)
}

/// Which of a view's rows to ask for: from `start`, a negative one
/// counted back from the end, and at most `count`. Straum picks either
/// one not given: the first row, and as many as it shows.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct RowWindow {
    pub(crate) start: Option<i64>,
    pub(crate) count: Option<u64>,
}

/// A view's rows, as `GET /views/NAME` writes them.
pub(crate) fn rows(server: &Server, view: &str, window: RowWindow) -> Result<Timed, ClientError> {
    let mut path = view_path(view)?;
    let mut separator = '?';
    if let Some(start) = window.start {
        let _ = write!(path, "{separator}start={start}");
        separator = '&';
    }
    if let Some(count) = window.count {
        let _ = write!(path, "{separator}count={count}");
    }
    let request = Request::get(Wanted::Rows, path, Output::Text);
    fetch_timed(server, &request)
}

/// A view's `CREATE VIEW` statement, as `GET /views/NAME/spec` writes it.
pub(crate) fn spec(server: &Server, view: &str) -> Result<String, ClientError> {
    let path = format!("{}/spec", view_path(view)?);
    let request = Request::get(Wanted::Spec, path, Output::Text);
    fetch(server, &request)
}

/// `/views/NAME`, for a name that is a view's.
fn view_path(view: &str) -> Result<String, ClientError> {
    // The name goes into the request line as it is.
    if Identifier::new(view).is_none() {
        return Err(ClientError::NotAViewName(view.to_owned()));
    }
    Ok(format!("/views/{view}"))
}

/// Sends an ask and returns its answer, as a table or as JSON.
pub(crate) fn ask(
    server: &Server,
    query: &str,
    parameters: &[String],
    output: Output,
) -> Result<Timed, ClientError> {
    let mut values = Vec::with_capacity(parameters.len());
    for text in parameters {
        values.push(parameter(text));
    }
    let body = format!(
        "{{\"query\":{},\"parameters\":[{}]}}",
        json_string(query),
        values.join(",")
    );
    let request = Request {
        wanted: Wanted::Answer,
        method: Method::Post,
        path: "/ask".to_owned(),
        accept: output,
        body: Some(body),
    };
    fetch_timed(server, &request)
}

/// A parameter as JSON. A command line holds only text, so the text says
/// which type it is: an integer, a decimal such as `20.5`, `true` or
/// `false`, else a string. Quotes make a string of what would read as one
/// of the others.
pub(crate) fn parameter(text: &str) -> String {
    // An integer goes as written, not through an `i64`, so one past it
    // reaches Straum as the exact number it is rather than as text.
    if is_integer(text) || is_decimal(text) || text == "true" || text == "false" {
        return text.to_owned();
    }
    if let Some(unsigned) = text.strip_prefix('+')
        && is_whole(unsigned)
    {
        return unsigned.to_owned();
    }
    json_string(unquoted(text))
}

/// Digits, maybe after a minus, written as JSON writes an integer.
fn is_integer(text: &str) -> bool {
    is_whole(text.strip_prefix('-').unwrap_or(text))
}

/// Digits, maybe after a minus, a point and digits, written as JSON
/// writes a number.
fn is_decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let Some((whole, fraction)) = unsigned.split_once('.') else {
        return false;
    };
    is_whole(whole) && is_digits_nonempty(fraction)
}

/// Digits as JSON writes the whole part of a number: `0` or without a
/// leading zero.
fn is_whole(text: &str) -> bool {
    is_digits_nonempty(text) && (text == "0" || !text.starts_with('0'))
}

/// `text` without the single quotes around it, if it has them.
fn unquoted(text: &str) -> &str {
    let Some(rest) = text.strip_prefix('\'') else {
        return text;
    };
    let Some(inside) = rest.strip_suffix('\'') else {
        return text;
    };
    inside
}

/// `text` as a JSON string, quoted and escaped.
fn json_string(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

/// The `HOST:PORT` of an `http://HOST:PORT` URL, which may end in `/`. A
/// URL with no port, no host or a sign-in part has none.
pub(crate) fn address_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("http://")?;
    let address = rest.trim_end_matches('/');
    // A sign-in part is not for the socket, and a port is needed.
    if address.contains(['/', '@']) {
        return None;
    }
    let (host, port) = address.rsplit_once(':')?;
    (!host.is_empty() && is_digits_nonempty(port)).then_some(address)
}

/// The body of the reply to one request.
fn fetch(server: &Server, request: &Request) -> Result<String, ClientError> {
    Ok(fetch_timed(server, request)?.text)
}

/// The body of the reply to one request, and how long it took.
fn fetch_timed(server: &Server, request: &Request) -> Result<Timed, ClientError> {
    let reply = fetch_reply(server, request)?;
    let timing = Timing {
        round_trip: reply.round_trip,
        in_straum: header(&reply.head, SERVER_TIMING)
            .unwrap_or_default()
            .to_owned(),
    };
    Ok(Timed {
        text: reply.body,
        timing,
    })
}

/// A whole reply with status 200: its head, its body, and how long it
/// took.
struct Reply {
    head: String,
    body: String,
    round_trip: Duration,
}

/// The reply to one request, or why it is no answer.
fn fetch_reply(server: &Server, request: &Request) -> Result<Reply, ClientError> {
    let url = server.url.as_str();
    let address = address_of(url).expect("the command line refuses a URL with no address");
    let sent = Instant::now();
    let reply = match exchange(address, &request_text(address, request), server.timeout) {
        Ok(reply) => reply,
        // What a read or a write that waited its timeout gives.
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(ClientError::Silent {
                url: url.to_owned(),
                wanted: request.wanted,
                timeout: server.timeout,
            });
        }
        Err(error) => {
            return Err(ClientError::Unreachable {
                url: url.to_owned(),
                wanted: request.wanted,
                error,
            });
        }
    };
    read_reply(url, &reply, sent.elapsed())
}

/// A whole reply from `url` and how long it took, or why it is no
/// answer.
fn read_reply(url: &str, reply: &str, round_trip: Duration) -> Result<Reply, ClientError> {
    let Some((head, body)) = reply.split_once("\r\n\r\n") else {
        return Err(ClientError::NoReply {
            url: url.to_owned(),
        });
    };
    if header(head, "transfer-encoding").is_some_and(is_chunked) {
        return Err(ClientError::Chunked {
            url: url.to_owned(),
        });
    }
    // A connection that closed early ends the read as a whole reply
    // would: only the length the head gave tells.
    if let Some(expected) = content_length(head)
        && body.len() < expected
    {
        return Err(ClientError::CutShort {
            url: url.to_owned(),
            expected,
            got: body.len(),
        });
    }
    let status_line = head.lines().next().unwrap_or_default();
    if status_code(status_line) != Some(200) {
        return Err(ClientError::Refused {
            url: url.to_owned(),
            status_line: status_line.to_owned(),
            body: body.to_owned(),
        });
    }
    Ok(Reply {
        head: head.to_owned(),
        body: body.to_owned(),
        round_trip,
    })
}

/// The `content-length` a reply's head gives, if any.
fn content_length(head: &str) -> Option<usize> {
    header(head, "content-length")?.parse().ok()
}

/// The value of the first header `name`, in any case, in a reply's head.
// 'a: the value lies inside `head`.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    for line in head.lines().skip(1) {
        // A header's name is in any case; a proxy may write its own.
        if let Some((written, value)) = line.split_once(':')
            && written.eq_ignore_ascii_case(name)
        {
            return Some(value.trim());
        }
    }
    None
}

/// Whether a `transfer-encoding` ends in chunks.
fn is_chunked(encoding: &str) -> bool {
    encoding.to_ascii_lowercase().contains("chunked")
}

/// The status code of `HTTP/1.x CODE REASON`, HTTP/1.0 or 1.1.
fn status_code(status_line: &str) -> Option<u16> {
    let rest = status_line.strip_prefix("HTTP/1.")?;
    let (_minor, rest) = rest.split_once(' ')?;
    let code = rest.split(' ').next()?;
    code.parse().ok()
}

/// The request as HTTP/1.1 text, sent to `address`.
fn request_text(address: &str, request: &Request) -> String {
    let method = request.method.as_str();
    let path = &request.path;
    let accept = request.accept.as_str();
    let mut text = format!(
        "{method} {path} HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\naccept: {accept}\r\n"
    );
    if let Some(body) = &request.body {
        let length = body.len();
        let _ = write!(
            text,
            "content-type: application/json\r\ncontent-length: {length}\r\n\r\n{body}"
        );
    } else {
        text.push_str("\r\n");
    }
    text
}

/// Sends `request` to `address` and reads the reply until the server
/// closes the connection. `timeout` bounds each wait, not their sum.
fn exchange(address: &str, request: &str, timeout: Duration) -> io::Result<String> {
    let mut stream = connect(address, timeout)?;
    stream.set_write_timeout(Some(timeout))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(request.as_bytes())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

/// A connection to the first address of `address` that takes one.
fn connect(address: &str, timeout: Duration) -> io::Result<TcpStream> {
    let mut failure = io::Error::new(io::ErrorKind::NotFound, "no address");
    for socket_address in address.to_socket_addrs()? {
        match TcpStream::connect_timeout(&socket_address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

#[cfg(test)]
mod tests;
