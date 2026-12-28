//! The `Host` a request may name. `Hosts::of` reads it from the names
//! Straum was told to answer, else from the address it listens on, and
//! `routes.rs` asks `Hosts::refusal` before any route. When told names, only
//! those pass. On loopback only the names of this machine with Straum's
//! port pass: a page whose name an attacker rebinds to 127.0.0.1 makes
//! the browser send that name, and is refused (DNS rebinding). On any
//! other address every name passes: Straum is meant to be reached by
//! whatever name points at it. A port published on the host's loopback
//! is reached as loopback is, so there the names are told.

use std::net::{IpAddr, SocketAddr};

/// The names of this machine a request on loopback may name.
const LOOPBACK_NAMES: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// The port a `Host` without one means.
const HTTP_PORT: u16 = 80;

/// The names a request may give as its `Host`, each `NAME[:PORT]`. With
/// none here, any name passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hosts(Vec<String>);

impl Hosts {
    /// What a request to `address` may name: `named` when it holds any,
    /// else on loopback the names of this machine with its port.
    pub(crate) fn of(address: SocketAddr, named: Vec<String>) -> Hosts {
        if !named.is_empty() || !is_loopback(address.ip()) {
            return Hosts(named);
        }
        let port = address.port();
        let mut local = Vec::new();
        for name in LOOPBACK_NAMES {
            local.push(format!("{name}:{port}"));
        }
        let listen = address.to_string();
        if !local.contains(&listen) {
            local.push(listen);
        }
        Hosts(local)
    }

    /// What the reply to a request naming `host` says, if it is not
    /// answered. One with no `Host` at all is: a browser always sends one,
    /// so it is no rebound page.
    pub(crate) fn refusal(&self, host: Option<&[u8]>) -> Option<String> {
        let host = host?;
        if self.0.is_empty() || self.answers(host) {
            return None;
        }
        let shown = String::from_utf8_lossy(host);
        let answered = listed(&self.0);
        Some(format!("Straum answers Host {answered}, not {shown:?}\n"))
    }

    fn answers(&self, host: &[u8]) -> bool {
        let Ok(host) = std::str::from_utf8(host) else {
            return false;
        };
        let (name, Some(port)) = name_and_port(host) else {
            return false;
        };
        for allowed in &self.0 {
            let (allowed_name, allowed_port) = name_and_port(allowed);
            if allowed_port == Some(port) && name.eq_ignore_ascii_case(allowed_name) {
                return true;
            }
        }
        false
    }
}

/// Whether `text` is a name `Hosts` can hold: a name, then a port that is
/// a number if it has one.
pub fn is_host(text: &str) -> bool {
    let (name, port) = name_and_port(text);
    // A request can match only the bytes of a `uri-host` and its port
    // (RFC 3986): hyper drops the spaces around a `Host`, and a URL never
    // comes in one.
    let in_host = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~%!$&'()*+;=[]:".contains(&byte);
    !name.is_empty() && port.is_some() && text.bytes().all(in_host)
}

/// `names` as "a, b or c".
fn listed(names: &[String]) -> String {
    let mut answered = String::new();
    for (index, name) in names.iter().enumerate() {
        if index > 0 {
            let is_last = index + 1 == names.len();
            answered.push_str(if is_last { " or " } else { ", " });
        }
        answered.push_str(name);
    }
    answered
}

/// Whether `ip` is loopback, also as an IPv4 address mapped into IPv6.
fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        IpAddr::V4(v4) => v4.is_loopback(),
    }
}

/// A `Host` split into its name and port: 80 when it names none, `None`
/// when the port is no number. The port follows the last `:` outside an
/// IPv6 address's brackets.
fn name_and_port(host: &str) -> (&str, Option<u16>) {
    match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => (name, port.parse().ok()),
        _ => (host, Some(HTTP_PORT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback(address: &str) -> Hosts {
        Hosts::of(address.parse().unwrap(), Vec::new())
    }

    /// Hosts that answer any name.
    fn any() -> Hosts {
        Hosts(Vec::new())
    }

    fn named(address: &str, names: &[&str]) -> Hosts {
        let mut owned = Vec::new();
        for name in names {
            owned.push((*name).to_owned());
        }
        Hosts::of(address.parse().unwrap(), owned)
    }

    /// Whether `hosts` answers a request naming `host`.
    fn answers(hosts: &Hosts, host: Option<&[u8]>) -> bool {
        hosts.refusal(host).is_none()
    }

    #[test]
    fn named_hosts_answer_only_those_names_with_their_port() {
        for address in ["0.0.0.0:8080", "127.0.0.1:8080"] {
            let hosts = named(address, &["localhost:8080", "straum"]);
            for host in ["localhost:8080", "LocalHost:8080", "straum", "straum:80"] {
                assert!(answers(&hosts, Some(host.as_bytes())), "{host}");
            }
            assert!(answers(&hosts, None));
            for host in [
                "evil.example:8080",
                "127.0.0.1:8080",
                "localhost",
                "localhost:8081",
                "straum:8080",
                "localhost:x",
                "",
            ] {
                assert!(!answers(&hosts, Some(host.as_bytes())), "{host}");
            }
            assert!(!answers(&hosts, Some(b"localhost:\xff")));
        }
    }

    #[test]
    fn a_named_refusal_names_what_is_answered() {
        let hosts = named("0.0.0.0:8080", &["localhost:8080", "127.0.0.1:8080"]);
        assert_eq!(
            hosts.refusal(Some(b"evil.example:8080")).unwrap(),
            "Straum answers Host localhost:8080 or 127.0.0.1:8080, not \"evil.example:8080\"\n"
        );
    }

    #[test]
    fn is_host_takes_a_name_and_a_number_port() {
        for text in ["localhost:8080", "straum", "[::1]:8080", "[::1]"] {
            assert!(is_host(text), "{text}");
        }
        for text in ["", ":8080", "localhost:", "localhost:x", "localhost:70000"] {
            assert!(!is_host(text), "{text}");
        }
        // A client never sends these, so a request can never match them.
        for text in [" localhost:8080", "localhost:8080 ", "http://straum:8080"] {
            assert!(!is_host(text), "{text:?}");
        }
    }

    #[test]
    fn only_loopback_checks_the_host() {
        assert_eq!(loopback("0.0.0.0:8080"), any());
        assert_eq!(loopback("10.0.0.7:8080"), any());
        assert_eq!(loopback("[::]:8080"), any());
        assert_eq!(loopback("[::ffff:10.0.0.7]:8080"), any());
        assert!(answers(&any(), Some(b"evil.example")));
        for address in ["127.0.0.1:8080", "[::1]:8080", "[::ffff:127.0.0.1]:8080"] {
            assert!(!answers(&loopback(address), Some(b"evil.example")));
        }
    }

    #[test]
    fn loopback_answers_the_names_of_this_machine_with_its_port() {
        let hosts = loopback("127.0.0.5:8080");
        for host in [
            "localhost:8080",
            "LOCALHOST:8080",
            "127.0.0.1:8080",
            "[::1]:8080",
            "127.0.0.5:8080",
        ] {
            assert!(answers(&hosts, Some(host.as_bytes())), "{host}");
        }
        assert!(answers(&hosts, None));
        let on_80 = loopback("[::1]:80");
        assert!(answers(&on_80, Some(b"localhost")));
        assert!(answers(&on_80, Some(b"[::1]")));
    }

    #[test]
    fn loopback_refuses_any_other_name_or_port() {
        let hosts = loopback("127.0.0.1:8080");
        for host in [
            "evil.example:8080",
            "localhost.evil.example:8080",
            "127.0.0.2:8080",
            "localhost:8081",
            "localhost:",
            "localhost:x",
            "localhost",
            "[::1]",
            "::1",
            "",
        ] {
            assert!(!answers(&hosts, Some(host.as_bytes())), "{host}");
        }
        assert!(!answers(&hosts, Some(b"localhost:\xff")));
    }

    #[test]
    fn a_refusal_names_what_is_answered() {
        let hosts = loopback("127.0.0.1:8080");
        assert_eq!(
            hosts.refusal(Some(b"evil.example")).unwrap(),
            "Straum answers Host localhost:8080, 127.0.0.1:8080 or \
             [::1]:8080, not \"evil.example\"\n"
        );
        assert_eq!(hosts.refusal(Some(b"localhost:8080")), None);
        assert_eq!(any().refusal(Some(b"evil.example")), None);
    }

    #[test]
    fn a_refusal_names_the_listen_address_once() {
        let hosts = loopback("127.0.0.5:8080");
        assert_eq!(
            hosts.refusal(Some(b"evil.example:8080")).unwrap(),
            "Straum answers Host localhost:8080, 127.0.0.1:8080, \
             [::1]:8080 or 127.0.0.5:8080, not \"evil.example:8080\"\n"
        );
        assert!(answers(&hosts, Some(b"127.0.0.5:8080")));
        assert_eq!(
            loopback("[::1]:8080")
                .refusal(Some(b"evil.example:8080"))
                .unwrap(),
            "Straum answers Host localhost:8080, 127.0.0.1:8080 or \
             [::1]:8080, not \"evil.example:8080\"\n"
        );
    }
}
