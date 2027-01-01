//! Requests to a URL, and what an http wait needs to know of each answer.

use anyhow::{Context, Result, bail};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{StatusCode, Url, redirect};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::net::IpAddr;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use crate::os::home_path;
use crate::units::{Statuses, duration_text};

/// A request, and what to read of its answer. The machine that sends it reads the files it names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HttpQuery {
    pub url: String,
    /// Each a header, or `@` and the path of a file with one per line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<String>,
    /// The body of a POST, or `@` and the path of a file holding it. Without it the request is a GET.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// The statuses waited for. Redirects are followed unless one of them is a redirect.
    #[serde(default)]
    pub statuses: Statuses,
    /// Whether to read the body of an answer with one of those statuses, which `pattern` needs.
    #[serde(default)]
    pub body: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

/// What came of a request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Got(Reply),
    /// Nothing answered, as when the server is not up yet.
    Nothing(String),
    /// The request cannot be made, or its answer cannot be read.
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub status: u16,
    /// The digest of the body, or with a pattern of the first match in it. Unset when the body was
    /// not read or nothing in it matched.
    pub digest: Option<String>,
    /// The start of the first match.
    pub found: Option<String>,
}

impl Reply {
    /// The status as people read it, as in `503 Service Unavailable`.
    pub fn status_text(&self) -> String {
        let reason = StatusCode::from_u16(self.status)
            .ok()
            .and_then(|status| status.canonical_reason());
        match reason {
            Some(reason) => format!("{} {reason}", self.status),
            None => self.status.to_string(),
        }
    }
}

/// The largest body a check reads.
const LARGEST: usize = 64 << 20;

/// How many characters of a match are kept.
const SHOWN: usize = 200;

/// Send a request, which with its answer may take `limit` in all.
pub fn ask(query: &HttpQuery, limit: Duration) -> Answer {
    let (tell, told) = channel();
    let query = query.clone();
    // reqwest's own limit covers each read of the body rather than all of them.
    std::thread::spawn(move || {
        let answer = send(&query, limit).unwrap_or_else(|e| Answer::Failed(format!("{e:#}")));
        let _ = tell.send(answer);
    });
    told.recv_timeout(limit).unwrap_or_else(|e| match e {
        RecvTimeoutError::Timeout => Answer::Nothing(too_slow(limit)),
        RecvTimeoutError::Disconnected => Answer::Failed("The request crashed".into()),
    })
}

fn too_slow(limit: Duration) -> String {
    format!("no answer within {}", duration_text(limit))
}

fn send(query: &HttpQuery, limit: Duration) -> Result<Answer> {
    let start = Instant::now();
    let pattern = query.pattern.as_deref().map(|pattern| {
        Regex::new(pattern).with_context(|| format!("{pattern} is not a regular expression"))
    });
    let pattern = pattern.transpose()?;
    init_tls();
    let client = Client::builder()
        .user_agent(concat!("wait-arriba/", env!("CARGO_PKG_VERSION")))
        .timeout(limit)
        .redirect(match query.statuses.holds_redirects() {
            true => redirect::Policy::none(),
            false => redirect::Policy::default(),
        })
        .build()
        .context("Failed to set up HTTP")?;
    let request = match &query.data {
        Some(data) => client
            .post(&query.url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(match data.strip_prefix('@') {
                Some(path) => std::fs::read(home_path(path))
                    .with_context(|| format!("Failed to read {path}"))?,
                None => data.clone().into_bytes(),
            }),
        None => client.get(&query.url),
    };
    let mut response = match request.headers(headers(&query.headers)?).send() {
        Ok(response) => response,
        Err(e) if e.is_builder() => return Err(e.without_url().into()),
        Err(e) if e.is_timeout() => return Ok(Answer::Nothing(too_slow(limit))),
        Err(e) => return Ok(Answer::Nothing(no_answer(&e))),
    };
    let mut reply = Reply {
        status: response.status().as_u16(),
        ..Reply::default()
    };
    if !query.body || !query.statuses.holds(reply.status) {
        return Ok(Answer::Got(reply));
    }
    let mut body = Vec::new();
    let mut chunk = [0; 16 << 10];
    loop {
        match response.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) => return Ok(Answer::Nothing(no_answer(&e))),
        }
        if body.len() > LARGEST {
            bail!(
                "The answer from {} is over 64 MiB, too large to read",
                query.url
            );
        }
        if start.elapsed() > limit {
            return Ok(Answer::Nothing(too_slow(limit)));
        }
    }
    match pattern {
        None => reply.digest = Some(sha256(&body)),
        Some(pattern) => {
            let text = String::from_utf8_lossy(&body);
            if let Some(found) = text.lines().find_map(|line| pattern.find(line)) {
                reply.digest = Some(sha256(found.as_str().as_bytes()));
                reply.found = Some(shown(found.as_str()));
            }
        }
    }
    Ok(Answer::Got(reply))
}

/// The start of a match, ending in `…` when that is not all of it.
fn shown(found: &str) -> String {
    match found.char_indices().nth(SHOWN) {
        Some((end, _)) => format!("{}…", &found[..end]),
        None => found.to_string(),
    }
}

/// Why nothing answered, from the innermost cause, as in `no answer (Connection refused)`.
fn no_answer(error: &(dyn std::error::Error + 'static)) -> String {
    let mut cause = error;
    while let Some(inner) = cause.source() {
        cause = inner;
    }
    let text = cause.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    format!("no answer ({text})")
}

fn sha256(bytes: &[u8]) -> String {
    let digest = digest(&SHA256, bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn headers(given: &[String]) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for text in given {
        let Some(path) = text.strip_prefix('@') else {
            let (name, value) = header(text).with_context(|| not_a_header(text))?;
            map.append(name, value);
            continue;
        };
        let lines = std::fs::read_to_string(home_path(path))
            .with_context(|| format!("Failed to read {path}"))?;
        for (at, line) in lines.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            // The line may hold a token, so the error only says where it is.
            let (name, value) = header(line)
                .with_context(|| not_a_header(&format!("Line {} of {path}", at + 1)))?;
            map.append(name, value);
        }
    }
    Ok(map)
}

fn not_a_header(what: &str) -> String {
    format!("{what} is not a header, as in 'Accept: text/plain'")
}

fn header(text: &str) -> Option<(HeaderName, HeaderValue)> {
    let (name, value) = text.split_once(':')?;
    Some((name.trim().parse().ok()?, value.trim().parse().ok()?))
}

/// A header or `@FILE` as given on the command line, once checked.
pub fn parse_header(text: &str) -> Result<String, String> {
    match text.starts_with('@') || header(text).is_some() {
        true => Ok(text.to_string()),
        false => Err(not_a_header(text)),
    }
}

/// A URL, where `http://` may be left out.
pub fn parse_url(text: &str) -> Result<String, String> {
    let url = match text.split_once("://") {
        Some((scheme, _)) if scheme.chars().all(|c| c.is_ascii_alphanumeric()) => text.to_string(),
        _ => format!("http://{text}"),
    };
    let parsed = Url::parse(&url).map_err(|e| format!("{text} is not a URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(url),
        other => Err(format!("{other} is not http or https")),
    }
}

/// Whether a URL names the machine asking for it.
pub fn is_local(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

/// Install the TLS provider that reqwest clients need, self_update's included, once per process.
/// Ring builds static musl binaries without cmake, and nothing here needs post-quantum key exchange.
#[allow(deprecated)]
pub fn init_tls() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::statuses;
    use std::io::Write;
    use std::net::TcpListener;

    const LIMIT: Duration = Duration::from_secs(10);

    fn query(url: &str, pattern: Option<&str>) -> HttpQuery {
        HttpQuery {
            url: url.into(),
            statuses: statuses("2xx").unwrap(),
            body: pattern.is_some(),
            pattern: pattern.map(str::to_string),
            ..HttpQuery::default()
        }
    }

    fn got(answer: Answer) -> Reply {
        match answer {
            Answer::Got(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn failed(answer: Answer) -> String {
        match answer {
            Answer::Failed(text) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_pattern_is_matched_line_by_line() {
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/feed.yml")
            .with_body("name: app\r\nversion: 1.1.1\r\n")
            .create();
        let url = format!("{}/feed.yml", server.url());
        let reply = got(ask(&query(&url, Some(r"^version: [\d.]+$")), LIMIT));
        assert_eq!(reply.status_text(), "200 OK");
        assert_eq!(reply.found.as_deref(), Some("version: 1.1.1"));
        // Only the match counts towards the digest.
        assert_eq!(reply.digest, Some(sha256(b"version: 1.1.1")));
        let other = got(ask(&query(&url, Some("^1.1.1")), LIMIT));
        assert_eq!((other.digest, other.found), (None, None));
        let across = got(ask(&query(&url, Some(r"app\s+version")), LIMIT));
        assert_eq!(across.found, None);
        assert!(failed(ask(&query(&url, Some("(")), LIMIT)).contains("not a regular expression"));
    }

    #[test]
    fn a_long_match_is_shown_as_cut() {
        assert_eq!(shown(&"é".repeat(SHOWN)), "é".repeat(SHOWN));
        assert_eq!(shown(&"é".repeat(SHOWN + 1)), "é".repeat(SHOWN) + "…");
    }

    #[test]
    fn requests_carry_their_headers_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.txt");
        std::fs::write(&auth, "Authorization: Bearer abc\n\nX-Two: 2\n").unwrap();
        let sent = dir.path().join("body.json");
        std::fs::write(&sent, "{\"a\": 1}\n").unwrap();
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/eval")
            .match_header("authorization", "Bearer abc")
            .match_header("x-two", "2")
            .match_header("content-type", "application/json")
            .match_header(
                "user-agent",
                concat!("wait-arriba/", env!("CARGO_PKG_VERSION")),
            )
            .match_body("{\"a\": 1}\n")
            .create();
        let mut asked = query(&format!("{}/eval", server.url()), None);
        asked.headers = vec![
            format!("@{}", auth.display()),
            "Content-Type: application/json".into(),
        ];
        asked.data = Some(format!("@{}", sent.display()));
        assert_eq!(got(ask(&asked, LIMIT)).status, 200);
        mock.assert();

        std::fs::write(&auth, "X-Ok: 1\nsecret\n").unwrap();
        let text = failed(ask(&asked, LIMIT));
        assert!(text.starts_with("Line 2 of "), "{text}");
        assert!(!text.contains("secret"), "{text}");
        asked.headers = vec!["@/no/such/file".into()];
        assert!(failed(ask(&asked, LIMIT)).contains("Failed to read /no/such/file"));
    }

    #[test]
    fn redirects_are_followed_unless_waited_for() {
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/old")
            .with_status(301)
            .with_header("location", "/new")
            .create();
        server.mock("GET", "/new").with_status(204).create();
        let mut asked = query(&format!("{}/old", server.url()), None);
        assert_eq!(got(ask(&asked, LIMIT)).status, 204);
        asked.statuses = statuses("301").unwrap();
        assert_eq!(got(ask(&asked, LIMIT)).status, 301);
    }

    #[test]
    fn a_closed_port_gives_no_answer() {
        let answer = ask(&query("http://127.0.0.1:1", None), LIMIT);
        let Answer::Nothing(text) = answer else {
            panic!("{answer:?}");
        };
        assert!(text.starts_with("no answer ("), "{text}");
        assert!(!text.contains("os error"), "{text}");
    }

    #[test]
    fn a_body_that_trickles_in_does_not_outlast_the_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                std::thread::spawn(move || {
                    // An answer ahead of its request is an error to the client.
                    let _ = stream.read(&mut [0; 1024]);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                    while stream.write_all(b".").is_ok() {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
            }
        });
        let limit = Duration::from_millis(600);
        let start = Instant::now();
        let answer = ask(&query(&url, Some("done")), limit);
        assert_eq!(answer, Answer::Nothing("no answer within 600ms".into()));
        assert!(start.elapsed() < Duration::from_secs(3));
        // The status alone needs no body, and neither does one that is not waited for.
        assert_eq!(got(ask(&query(&url, None), LIMIT)).status, 200);
        let mut other = query(&url, Some("done"));
        other.statuses = statuses("404").unwrap();
        assert_eq!(got(ask(&other, LIMIT)).status, 200);
    }

    #[test]
    fn urls_and_headers_are_checked_as_they_are_parsed() {
        assert_eq!(
            parse_url("localhost:8799").unwrap(),
            "http://localhost:8799"
        );
        assert_eq!(
            parse_url("box:80/x?next=https://a.b").unwrap(),
            "http://box:80/x?next=https://a.b"
        );
        assert_eq!(parse_url("https://a.b/c?d").unwrap(), "https://a.b/c?d");
        for bad in ["ftp://a.b", "http://", "http://a b", ""] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
        assert!(parse_header("Accept: text/plain").is_ok());
        assert!(parse_header("@auth.txt").is_ok());
        assert!(parse_header("Accept").is_err());
        assert!(parse_header("Bad name: x").is_err());
    }

    #[test]
    fn local_urls_are_told_from_others() {
        for url in [
            "http://localhost:8799",
            "http://app.localhost",
            "http://127.0.0.1/x",
            "http://[::1]:80",
            "http://0.0.0.0:3000",
        ] {
            assert!(is_local(url), "{url}");
        }
        for url in [
            "https://example.com",
            "http://192.168.1.2",
            "http://localhost.com",
        ] {
            assert!(!is_local(url), "{url}");
        }
    }
}
