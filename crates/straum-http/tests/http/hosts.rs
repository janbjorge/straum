//! The `Host` a request may name, end to end. On loopback Straum answers
//! only the names of this machine with its port, so a page whose name was
//! rebound to 127.0.0.1 can't read it; on any other address it answers
//! every name, unless told which names to answer.

use std::net::SocketAddr;

use crate::fake::writer;
use crate::{Reply, send, serve};

/// `GET /livez` naming `host`, which `{port}` in it becomes the port.
fn livez(address: SocketAddr, host: &str) -> Reply {
    let host = host.replace("{port}", &address.port().to_string());
    send(
        address,
        &format!("GET /livez HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n"),
    )
}

#[test]
fn on_loopback_a_name_of_this_machine_is_answered() {
    let server = serve(writer().app().clone());
    let reply = livez(server.address, "localhost:{port}");
    assert_eq!((reply.status, reply.body.as_str()), (200, "live\n"));
    server.stop();
}

#[test]
fn on_loopback_any_other_name_is_misdirected() {
    let server = serve(writer().app().clone());
    let reply = livez(server.address, "evil.example:{port}");
    let port = server.address.port();
    let body = format!(
        "Straum on {} answers Host localhost:{port}, 127.0.0.1:{port} or \
         [::1]:{port}, not \"evil.example:{port}\"\n",
        server.address
    );
    assert_eq!((reply.status, reply.body), (421, body));
    server.stop();
}
