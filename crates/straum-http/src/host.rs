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

/// A loopback listen address with its precomputed `Host` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoopbackHost {
    address: SocketAddr,
    listen_name: String,
}

/// One configured `Host` entry parsed into its name and port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowedHost {
    name: String,
    port: u16,
}

/// Configured `Host` entries: original strings for refusals and parsed
/// `(name, port)` pairs for fast matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedHosts {
    raw: Vec<String>,
    parsed: Vec<AllowedHost>,
}

/// Which `Host` a request may name, from the names told or where Straum
/// listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Hosts {
    /// Listening on another address than loopback: any name.
    Any,
    /// Listening on loopback at this address: the names of this machine
    /// with its port.
    Loopback(LoopbackHost),
    /// Told which: these names, each `NAME[:PORT]` as a `Host` writes it.
    Named(NamedHosts),
}

impl Hosts {
    /// What a request to `address` may name: `named` when it holds any.
    pub(crate) fn of(address: SocketAddr, named: Vec<String>) -> Hosts {
        if !named.is_empty() {
            let mut parsed = Vec::with_capacity(named.len());
            for entry in &named {
                let (name, port) = name_and_port(entry);
                if let Some(port) = port {
                    parsed.push(AllowedHost {
                        name: name.to_owned(),
                        port,
                    });
                }
            }
            Hosts::Named(NamedHosts { raw: named, parsed })
        } else if is_loopback(address.ip()) {
            Hosts::Loopback(LoopbackHost {
                address,
                listen_name: listen_name(address),
            })
        } else {
            Hosts::Any
        }
    }

    /// What the reply to a request naming `host` says, if it is not
    /// answered.
    pub(crate) fn refusal(&self, host: Option<&[u8]>) -> Option<String> {
        match self {
            Hosts::Any => None,
            Hosts::Loopback(loopback) => {
                if allows(loopback, host) {
                    return None;
                }
                let shown = String::from_utf8_lossy(host.unwrap_or_default());
                let answered = answered_names(loopback);
                Some(format!(
                    "Straum on {} answers Host {answered}, not {shown:?}\n",
                    loopback.address
                ))
            }
            Hosts::Named(named) => {
                if allows_named(&named.parsed, host) {
                    return None;
                }
                let shown = String::from_utf8_lossy(host.unwrap_or_default());
                let answered = listed(&named.raw);
                Some(format!("Straum answers Host {answered}, not {shown:?}\n"))
            }
        }
    }
}

/// Whether `text` is a name `Hosts::Named` can hold: a name, then a
/// port that is a number if it has one.
pub fn is_host(text: &str) -> bool {
    let (name, port) = name_and_port(text);
    // A request can match only the bytes of a `uri-host` and its port
    // (RFC 3986): hyper drops the spaces around a `Host`, and a URL never
    // comes in one.
    let in_host = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~%!$&'()*+;=[]:".contains(&byte);
    !name.is_empty() && port.is_some() && text.bytes().all(in_host)
}

/// Whether a request naming `host` is one of `parsed`, the port of each
/// 80 when it writes none. One with no `Host` is, as on loopback.
fn allows_named(parsed: &[AllowedHost], host: Option<&[u8]>) -> bool {
    let Some(host) = host else {
        return true;
    };
    let Ok(host) = std::str::from_utf8(host) else {
        return false;
    };
    let (name, Some(port)) = name_and_port(host) else {
        return false;
    };
    for allowed in parsed {
        if port == allowed.port && name.eq_ignore_ascii_case(&allowed.name) {
            return true;
        }
    }
    false
}

/// The names Straum on loopback at `loopback` answers, each with its
/// port, listed as "a, b or c": those of `LOOPBACK_NAMES`, then the
/// address it listens on when that is none of them.
fn answered_names(loopback: &LoopbackHost) -> String {
    let port = loopback.address.port();
    let mut names = Vec::new();
    for name in LOOPBACK_NAMES {
        names.push(format!("{name}:{port}"));
    }
    let listen = format!("{}:{port}", loopback.listen_name);
    if !names.contains(&listen) {
        names.push(listen);
    }
    listed(&names)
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

/// Whether Straum on loopback at `loopback` answers a request naming
/// `host`. One with no `Host` at all is: a browser always sends one, so
/// it is no rebound page.
fn allows(loopback: &LoopbackHost, host: Option<&[u8]>) -> bool {
    let Some(host) = host else {
        return true;
    };
    let Ok(host) = std::str::from_utf8(host) else {
        return false;
    };
    let (name, port) = name_and_port(host);
    if port != Some(loopback.address.port()) {
        return false;
    }
    if name.eq_ignore_ascii_case(&loopback.listen_name) {
        return true;
    }
    for allowed in LOOPBACK_NAMES {
        if name.eq_ignore_ascii_case(allowed) {
            return true;
        }
    }
    false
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

/// The address Straum listens on as a `Host` names it, without the port:
/// an IPv6 one in brackets.
fn listen_name(address: SocketAddr) -> String {
    match address {
        SocketAddr::V4(v4) => v4.ip().to_string(),
        SocketAddr::V6(v6) => format!("[{}]", v6.ip()),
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
        assert_eq!(
            Hosts::of("0.0.0.0:8080".parse().unwrap(), Vec::new()),
            Hosts::Any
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
        assert_eq!(loopback("0.0.0.0:8080"), Hosts::Any);
        assert_eq!(loopback("10.0.0.7:8080"), Hosts::Any);
        assert_eq!(loopback("[::]:8080"), Hosts::Any);
        assert!(answers(&Hosts::Any, Some(b"evil.example")));
        assert!(matches!(loopback("127.0.0.1:8080"), Hosts::Loopback(_)));
        assert!(matches!(loopback("[::1]:8080"), Hosts::Loopback(_)));
    }

    #[test]
    fn an_ipv4_mapped_loopback_checks_the_host() {
        assert!(matches!(
            loopback("[::ffff:127.0.0.1]:8080"),
            Hosts::Loopback(_)
        ));
        assert_eq!(loopback("[::ffff:10.0.0.7]:8080"), Hosts::Any);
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
            "Straum on 127.0.0.1:8080 answers Host localhost:8080, 127.0.0.1:8080 or \
             [::1]:8080, not \"evil.example\"\n"
        );
        assert_eq!(hosts.refusal(Some(b"localhost:8080")), None);
        assert_eq!(Hosts::Any.refusal(Some(b"evil.example")), None);
    }

    #[test]
    fn a_refusal_names_the_listen_address_once() {
        let hosts = loopback("127.0.0.5:8080");
        assert_eq!(
            hosts.refusal(Some(b"evil.example:8080")).unwrap(),
            "Straum on 127.0.0.5:8080 answers Host localhost:8080, 127.0.0.1:8080, \
             [::1]:8080 or 127.0.0.5:8080, not \"evil.example:8080\"\n"
        );
        assert!(answers(&hosts, Some(b"127.0.0.5:8080")));
        assert_eq!(
            loopback("[::1]:8080")
                .refusal(Some(b"evil.example:8080"))
                .unwrap(),
            "Straum on [::1]:8080 answers Host localhost:8080, 127.0.0.1:8080 or \
             [::1]:8080, not \"evil.example:8080\"\n"
        );
    }

    #[test]
    fn precomputed_hosts_handle_ipv6_default_ports_and_invalid_entries() {
        let hosts = named(
            "0.0.0.0:8080",
            &["[::1]:8080", "api.example", "bad:port", "mixed.Case:8443"],
        );
        for allowed in [
            "[::1]:8080",
            "API.EXAMPLE",
            "api.example:80",
            "MIXED.case:8443",
        ] {
            assert!(answers(&hosts, Some(allowed.as_bytes())), "{allowed}");
        }
        for refused in ["[::1]:80", "api.example:8080", "bad:port", "mixed.Case"] {
            assert!(!answers(&hosts, Some(refused.as_bytes())), "{refused}");
        }
        let invalid_utf8 = hosts.refusal(Some(b"bad\xff:8080")).unwrap();
        assert!(invalid_utf8.contains("api.example"), "{invalid_utf8}");
        let v6_loopback = loopback("[::1]:9000");
        assert!(answers(&v6_loopback, Some(b"[::1]:9000")));
        assert!(!answers(&v6_loopback, Some(b"[::1]:80")));
    }
}
