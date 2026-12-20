//! Helpers the unit tests of several files share, compiled only for
//! tests. `answering` stands in for a running Straum: it takes one request
//! on a socket and sends a scripted reply, so `client.rs` and `shell.rs`
//! can be tested without a server. `serving` hands its one connection to
//! a function instead, for a server that is slow, silent or sends bytes
//! no Straum would. The request constants are the exact bytes the client
//! sends, with `ADDRESS` where the socket's goes.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};

use crate::client::{Server, TIMEOUT};

/// A path of the test's own in the temporary directory, free at the start.
/// The drop deletes the file or directory there, also when the test fails.
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!("straum-test-{}-{name}", std::process::id()));
        let scratch = Scratch(path);
        scratch.delete();
        scratch
    }

    fn delete(&self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_file(&self.0);
    }
}

impl Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.delete();
    }
}

/// A command line split at its spaces, as the shell would.
pub(crate) fn args(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// A server that sends `reply` to one request, if it is `request`; its URL.
pub(crate) fn answering(request: &str, reply: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}");
    let request = request.replace("ADDRESS", &address.to_string());
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut read = vec![0; request.len()];
        if stream.read_exact(&mut read).is_ok() && read == request.as_bytes() {
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });
    url
}

/// A server on a thread, which hands the one connection it takes to a
/// handler.
pub(crate) struct Serving {
    pub(crate) address: SocketAddr,
    pub(crate) url: String,
    /// Ends when the handler returns.
    pub(crate) thread: JoinHandle<()>,
}

/// A server that hands the one connection it takes to `handler`.
pub(crate) fn serving(handler: fn(TcpStream)) -> Serving {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let thread = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handler(stream);
    });
    Serving {
        address,
        url: format!("http://{address}"),
        thread,
    }
}

/// `straum status`'s request.
pub(crate) const GET_STATUS: &str =
    "GET /status HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\naccept: text/plain\r\n\r\n";

/// `straum views`'s request, and the shell's `\d`.
pub(crate) const GET_VIEWS: &str =
    "GET /views HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\naccept: text/plain\r\n\r\n";

/// The shell's `\rows trips`.
pub(crate) const GET_ROWS: &str =
    "GET /views/trips HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\naccept: text/plain\r\n\r\n";

/// An ask of `SELECT "x"` with the parameters `7 paid true`.
pub(crate) const POST_ASK: &str = "POST /ask HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\n\
    accept: text/plain\r\ncontent-type: application/json\r\ncontent-length: 53\r\n\r\n\
    {\"query\":\"SELECT \\\"x\\\"\",\"parameters\":[7,\"paid\",true]}";

/// The shell's ask of `SELECT "x"` with `7 'Staten Island' true`.
pub(crate) const POST_ASK_SPACED: &str = "POST /ask HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\n\
    accept: text/plain\r\ncontent-type: application/json\r\ncontent-length: 62\r\n\r\n\
    {\"query\":\"SELECT \\\"x\\\"\",\"parameters\":[7,\"Staten Island\",true]}";

/// The same ask as `POST_ASK`, as `straum ask --json` sends it.
pub(crate) const POST_ASK_JSON: &str = "POST /ask HTTP/1.1\r\nhost: ADDRESS\r\nconnection: close\r\n\
    accept: application/json\r\ncontent-type: application/json\r\ncontent-length: 53\r\n\r\n\
    {\"query\":\"SELECT \\\"x\\\"\",\"parameters\":[7,\"paid\",true]}";

/// The running Straum at `url`, waited on as long as when `--timeout`
/// doesn't say.
pub(crate) fn server(url: &str) -> Server {
    Server {
        url: url.to_owned(),
        timeout: TIMEOUT,
    }
}
