// =============================================================================
// HYDRA-UMC-ORCHESTRATOR - src/host_guard.rs
// Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
// GPL-3.0-or-later - see LICENSE
// =============================================================================
//! Refuse a request that reached an open service on loopback under somebody else's name.
//!
//! A service that listens on loopback with no token trusts that only this machine calls it. A browser on this machine breaks that: any web page
//! can point its own domain at 127.0.0.1 (DNS rebinding) and then read and post to the service as if it were part of that site. The browser
//! still says which name it asked for, in the `Host` header, and where the page came from, in `Origin`. So, while no credential is configured
//! and the service listens on loopback, a request is served only when those headers name this machine (`localhost`, a loopback address, or a
//! name listed in the environment variable `<PACKAGE>_ALLOWED_HOSTS`, comma separated); anything else gets `421`. A service with a token, or
//! one that listens on another address, is not affected.

use std::net::IpAddr;

use tiny_http::{Header, ListenAddr, Request, Response};

/// The environment variable that lists other names to accept: `HYDRA_UMC_..._ALLOWED_HOSTS`.
pub fn allowed_hosts_variable() -> String {
    format!(
        "{}_ALLOWED_HOSTS",
        env!("CARGO_PKG_NAME")
            .to_ascii_uppercase()
            .replace('-', "_")
    )
}

/// The name in a `Host` header or in the authority of an origin: without the port and the brackets, in lower case ("" when unreadable).
fn host_name(authority: &str) -> String {
    let text = authority.trim();
    if text.contains(['@', '/', '\\', '?', '#', ' ', '\t']) {
        return String::new();
    }
    let (name, port) = if let Some(rest) = text.strip_prefix('[') {
        match rest.split_once(']') {
            Some((name, "")) => (name, ""),
            Some((name, tail)) => match tail.strip_prefix(':') {
                Some(port) => (name, port),
                None => return String::new(),
            },
            None => return String::new(),
        }
    } else {
        match text.split_once(':') {
            Some((name, port)) => (name, port),
            None => (text, ""),
        }
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return String::new();
    }
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn is_loopback_name(name: &str) -> bool {
    name == "localhost"
        || name
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// The header ("Host" or "Origin") that names something other than this machine, or None when both are fine. A request without them is not
/// a browser's and passes. `allowed` is the comma separated list of other names to accept.
pub fn foreign_header<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    allowed: &str,
) -> Option<&'static str> {
    let allowed: Vec<String> = allowed
        .split(',')
        .map(host_name)
        .filter(|name| !name.is_empty())
        .collect();
    let ours =
        |name: String| !name.is_empty() && (is_loopback_name(&name) || allowed.contains(&name));
    for (field, value) in headers {
        if field.eq_ignore_ascii_case("host") && !ours(host_name(value)) {
            return Some("Host");
        }
        if field.eq_ignore_ascii_case("origin") {
            let authority = value
                .trim()
                .split_once("://")
                .map_or("", |(_, rest)| rest.split('/').next().unwrap_or(""));
            if !ours(host_name(authority)) {
                return Some("Origin");
            }
        }
    }
    None
}

/// Gives the request back when it may be served; otherwise answers it `421` and gives nothing. `has_credential` says whether the service asks
/// callers for something a web page does not have.
pub fn screen(request: Request, listener: &ListenAddr, has_credential: bool) -> Option<Request> {
    let open_on_loopback = !has_credential
        && listener
            .clone()
            .to_ip()
            .is_some_and(|address| address.ip().is_loopback());
    if !open_on_loopback {
        return Some(request);
    }
    let variable = allowed_hosts_variable();
    let allowed = std::env::var(&variable).unwrap_or_default();
    let found = foreign_header(
        request
            .headers()
            .iter()
            .map(|h| (h.field.as_str().as_str(), h.value.as_str())),
        &allowed,
    );
    let Some(header) = found else {
        return Some(request);
    };
    let mut response = Response::from_string(format!(
        "{{\"error\": \"the {header} header does not name this machine (see {variable})\"}}"
    ))
    .with_status_code(421);
    if let Ok(content_type) = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
        response = response.with_header(content_type);
    }
    let _ = request.respond(response);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    fn host(value: &str) -> Option<&'static str> {
        foreign_header([("Host", value)], "")
    }

    #[test]
    fn this_machine_passes_under_all_its_names() {
        for value in [
            "localhost",
            "LocalHost:8080",
            "localhost.:80",
            "127.0.0.1",
            "127.8.9.10:1",
            "[::1]",
            "[::1]:9000",
        ] {
            assert_eq!(host(value), None, "{value}");
        }
        assert_eq!(foreign_header([], ""), None);
        assert_eq!(
            foreign_header([("Origin", "http://localhost:3000")], ""),
            None
        );
    }

    #[test]
    fn another_name_and_an_unreadable_one_are_foreign() {
        for value in [
            "",
            "evil.example",
            "evil.example:80",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "10.0.0.5",
            "::1",
            "[::1]x",
            "localhost:port",
            "user@localhost",
        ] {
            assert_eq!(host(value), Some("Host"), "{value}");
        }
        for value in ["null", "http://evil.example", "localhost", "file://"] {
            assert_eq!(
                foreign_header([("Host", "localhost"), ("origin", value)], ""),
                Some("Origin"),
                "{value}"
            );
        }
    }

    #[test]
    fn a_listed_name_is_accepted() {
        let allowed = " cell.local , other:1";
        assert_eq!(foreign_header([("Host", "Cell.Local:80")], allowed), None);
        assert_eq!(foreign_header([("Host", "other")], allowed), None);
        assert_eq!(foreign_header([("Host", "third")], allowed), Some("Host"));
    }

    fn ask(host: &str, has_credential: bool) -> (bool, String) {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("a free port");
        let address = server.server_addr().to_ip().expect("an ip listener");
        let mut stream = TcpStream::connect(address).expect("connect");
        write!(
            stream,
            "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .expect("send");
        let request = server.recv().expect("a request");
        let served = match screen(request, &server.server_addr(), has_credential) {
            Some(request) => {
                let _ = request.respond(Response::from_string("served"));
                true
            }
            None => false,
        };
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        (served, answer)
    }

    #[test]
    fn an_open_service_answers_421_to_a_foreign_name_over_http() {
        let (served, answer) = ask("evil.example", false);
        assert!(!served);
        assert!(answer.starts_with("HTTP/1.1 421"), "{answer}");
        assert!(ask("localhost", false).0);
    }

    #[test]
    fn a_service_with_a_credential_is_not_affected() {
        assert!(ask("evil.example", true).0);
    }
}
