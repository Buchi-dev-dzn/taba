//! Ready checks for `run --wait`: tcp, http:PATH and log:REGEX.

use crate::state::Service;
use regex::Regex;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum ReadySpec {
    /// Internal short-run check: discover a listener without an assigned port.
    /// Recorded for restart, but not accepted by the `--ready` parser.
    Port,
    Tcp,
    Http(String),
    Log(Regex),
}

impl ReadySpec {
    pub fn name(&self) -> &'static str {
        match self {
            ReadySpec::Port => "port",
            ReadySpec::Tcp => "tcp",
            ReadySpec::Http(_) => "http",
            ReadySpec::Log(_) => "log",
        }
    }

    /// The recorded check (`--ready` syntax, or the internal `port` check).
    pub fn request(&self) -> String {
        match self {
            ReadySpec::Port => "port".into(),
            ReadySpec::Tcp => "tcp".into(),
            ReadySpec::Http(path) => format!("http:{path}"),
            ReadySpec::Log(re) => format!("log:{}", re.as_str()),
        }
    }

    pub fn needs_port(&self) -> bool {
        matches!(self, ReadySpec::Tcp | ReadySpec::Http(_))
    }
}

/// clap value parser for `--ready`: `tcp`, `http:PATH` or `log:REGEX`.
pub fn parse_ready_spec(s: &str) -> std::result::Result<ReadySpec, String> {
    if s == "tcp" {
        return Ok(ReadySpec::Tcp);
    }
    if let Some(path) = s.strip_prefix("http:") {
        if !path.starts_with('/') || path.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!(
                "{path:?} is not an HTTP path (it must start with '/', without spaces)"
            ));
        }
        return Ok(ReadySpec::Http(path.to_string()));
    }
    if let Some(re) = s.strip_prefix("log:") {
        return regex::RegexBuilder::new(re)
            .multi_line(true)
            .build()
            .map(ReadySpec::Log)
            .map_err(|e| format!("invalid regex: {e}"));
    }
    Err("expected tcp, http:PATH or log:REGEX".into())
}

pub enum Outcome {
    Ready { ms: u64 },
    Exited,
    TimedOut { ms: u64 },
}

/// Waits until `check` passes for `svc`, the process exits, or `timeout`
/// passes. `log_offset` is where this instance's output starts in the log.
pub fn wait(
    root: &Path,
    svc: &Service,
    check: &ReadySpec,
    timeout: Duration,
    log_offset: u64,
) -> Outcome {
    let start = Instant::now();
    let deadline = start + timeout;
    loop {
        if !svc.is_running() {
            return Outcome::Exited;
        }
        let ok = match check {
            ReadySpec::Port => !discover_ports(svc).is_empty(),
            ReadySpec::Tcp => svc.port.is_some_and(tcp_ready),
            ReadySpec::Http(path) => svc.port.is_some_and(|p| http_ready(p, path)),
            ReadySpec::Log(re) => log_matches(root, svc, re, log_offset),
        };
        let ms = start.elapsed().as_millis() as u64;
        if ok {
            return Outcome::Ready { ms };
        }
        if Instant::now() >= deadline {
            return Outcome::TimedOut { ms };
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The TCP ports `svc`'s processes (its process group, or its job on
/// Windows) listen on, ascending. Uses the same socket listing as
/// `ps --all`.
pub fn discover_ports(svc: &Service) -> Vec<u16> {
    let mut ports: Vec<u16> = crate::proc::all_listeners()
        .into_iter()
        .filter(|s| crate::proc::in_group(s.pid, svc.pid, svc.pgid, svc.start_time))
        .map(|s| s.port)
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Waits until `svc`'s processes listen on at least one TCP port, the
/// process exits, or `timeout` passes. `Ready` sets `svc.discovered_ports`;
/// `TimedOut` leaves them empty.
pub fn wait_for_port(svc: &mut Service, timeout: Duration) -> Outcome {
    let start = Instant::now();
    let deadline = start + timeout;
    loop {
        if !svc.is_running() {
            return Outcome::Exited;
        }
        let ports = discover_ports(svc);
        let ms = start.elapsed().as_millis() as u64;
        if !ports.is_empty() {
            svc.discovered_ports = ports;
            return Outcome::Ready { ms };
        }
        if Instant::now() >= deadline {
            return Outcome::TimedOut { ms };
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn loopbacks(port: u16) -> [SocketAddr; 2] {
    [
        ([127, 0, 0, 1], port).into(),
        (std::net::Ipv6Addr::LOCALHOST, port).into(),
    ]
}

fn tcp_ready(port: u16) -> bool {
    loopbacks(port)
        .iter()
        .any(|a| TcpStream::connect_timeout(a, Duration::from_millis(200)).is_ok())
}

/// Any HTTP response with a status below 500 counts as ready.
fn http_ready(port: u16, path: &str) -> bool {
    for addr in loopbacks(port) {
        let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) else {
            continue;
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let req =
            format!("GET {path} HTTP/1.0\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
        if s.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut buf = [0u8; 64];
        let mut got = Vec::new();
        while got.len() < 16 {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
        let head = String::from_utf8_lossy(&got);
        let status = head
            .strip_prefix("HTTP/")
            .and_then(|r| r.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok());
        if matches!(status, Some(c) if c < 500) {
            return true;
        }
    }
    false
}

fn log_matches(root: &Path, svc: &Service, re: &Regex, offset: u64) -> bool {
    use crate::rotate::{Chunk, LogReader};
    let Ok(mut log) = LogReader::open(root, &svc.log_path) else {
        return false;
    };
    let Ok(window) = log.snapshot(root) else {
        return false;
    };
    // New instances are protected by their startup operation lock. For an
    // existing service the offset is zero, and a raced snapshot is retried
    // by the next readiness poll rather than mixing two generations.
    log.pos = offset.min(window.end);
    let mut buf = Vec::new();
    let mut block = Vec::new();
    while log.pos < window.end {
        if !matches!(log.read(root, Some(window), &mut block), Ok(Chunk::Read)) || block.is_empty()
        {
            return false;
        }
        buf.extend_from_slice(&block);
    }
    // CRLF line ends (Windows programs) are matched like LF, so that `$`
    // works at the end of a line.
    re.is_match(&String::from_utf8_lossy(&buf).replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ready_specs() {
        assert!(matches!(parse_ready_spec("tcp"), Ok(ReadySpec::Tcp)));
        assert!(
            matches!(parse_ready_spec("http:/health"), Ok(ReadySpec::Http(p)) if p == "/health")
        );
        assert!(matches!(
            parse_ready_spec("log:listening on \\d+"),
            Ok(ReadySpec::Log(_))
        ));
        assert!(parse_ready_spec("http:health").is_err());
        assert!(parse_ready_spec("log:(").is_err());
        assert!(parse_ready_spec("udp").is_err());
        assert!(
            parse_ready_spec("port").is_err(),
            "discovery stays internal"
        );
    }
}
