//! Direct HTTP/1 requests to a pinned socket. The jobs bearer is written
//! straight to the stream, outside serializers with wire-level logging.
//! The Tracti server emits fixed-length JSON. Reject ambiguous framing.
use super::*;
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

struct Deadline(TcpStream, Instant);
impl Deadline {
    fn left(&self) -> io::Result<Duration> {
        self.1
            .checked_duration_since(Instant::now())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}
impl Read for Deadline {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(self.left()?))?;
        self.0.read(b)
    }
}
impl Write for Deadline {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(self.left()?))?;
        self.0.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

pub(super) struct Peer {
    pub authority: String,
    pub host: String,
    pub addr: SocketAddr,
    pub tls: bool,
}
impl Peer {
    fn dial(&self, end: Instant) -> io::Result<Box<dyn Stream>> {
        let socket = TcpStream::connect_timeout(
            &self.addr,
            CONNECT_TIMEOUT.min(end.saturating_duration_since(Instant::now())),
        )?;
        socket.set_nodelay(true)?;
        let timed = Deadline(socket, end);
        if !self.tls {
            return Ok(Box::new(timed));
        }
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name =
            rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(io::Error::other)?;
        let tls = rustls::ClientConnection::new(std::sync::Arc::new(config), name)
            .map_err(io::Error::other)?;
        Ok(Box::new(rustls::StreamOwned::new(tls, timed)))
    }
}

fn limit(method: &Method, path: &str) -> usize {
    let p = path.split('?').next().unwrap();
    if p.ends_with("/output") || p.ends_with("/logs") {
        128 * 1024
    } else if *method == Method::GET && p == routes::JOBS {
        32 * MAX_FRAME_BYTES
    } else if p == routes::NODES || p == routes::PROBE {
        4 * MAX_FRAME_BYTES
    } else if p == routes::ARTIFACT || *method == Method::DELETE {
        64
    } else if *method == Method::GET && !p.ends_with("/outputs") {
        8 * MAX_FRAME_BYTES
    } else {
        2 * MAX_FRAME_BYTES
    }
}

pub(super) fn budget(method: &Method, path: &str) -> Duration {
    if path.ends_with("/cancel") || path.ends_with("resolve-lost") {
        Duration::from_secs(465)
    } else if *method == Method::DELETE
        || path.starts_with("/v1/jobs/nodes/")
        || path == routes::PROBE
    {
        Duration::from_secs(165)
    } else if path == routes::PLAN
        || path.contains("/logs?")
        || path.contains("/output?")
        || path.ends_with("/outputs")
    {
        Duration::from_secs(150)
    } else {
        DEFAULT_TIMEOUT
    }
}

impl JobsClient {
    pub(super) fn exchange(
        &self,
        method: &Method,
        path: &str,
        body: &[u8],
        end: Instant,
    ) -> ApiResult<(u16, Vec<u8>)> {
        let ambiguous = *method != Method::GET
            && !matches!(path, routes::PREFLIGHT | routes::PLAN | routes::PROBE);
        let interrupted = |_: io::Error| {
            if ambiguous {
                ApiError::unavailable(
                    "reply interrupted, outcome pending or unknown. Check jobs show, list or nodes before retrying",
                )
            } else {
                ApiError::unavailable("job server unreachable or reply interrupted")
            }
        };
        let invalid = || ApiError::internal("invalid job response framing");
        if path.bytes().any(|b| b <= 32 || b >= 127) {
            return Err(ApiError::invalid("invalid job path"));
        }
        let mut socket = self.peer.dial(end).map_err(interrupted)?;
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\nAuthorization: Bearer ",
            self.peer.authority,
            body.len(),
        )
        .into_bytes();
        head.extend_from_slice(self.token.as_bytes());
        head.extend_from_slice(b"\r\n\r\n");
        socket
            .write_all(&head)
            .and_then(|_| socket.write_all(body))
            .and_then(|_| socket.flush())
            .map_err(interrupted)?;
        let mut buf = [0u8; 16384];
        let mut n = 0;
        let mut fields = [httparse::EMPTY_HEADER; 64];
        let (header, used) = loop {
            if n == buf.len() {
                return Err(invalid());
            }
            let got = socket.read(&mut buf[n..]).map_err(interrupted)?;
            if got == 0 {
                return Err(interrupted(io::ErrorKind::UnexpectedEof.into()));
            }
            n += got;
            if buf[..n].windows(4).any(|v| v == b"\r\n\r\n") {
                let mut header = httparse::Response::new(&mut fields);
                let httparse::Status::Complete(used) =
                    header.parse(&buf[..n]).map_err(|_| invalid())?
                else {
                    return Err(invalid());
                };
                break (header, used);
            }
        };
        let status = header.code.ok_or_else(invalid)?;
        let value = |key: &str| -> ApiResult<&str> {
            let mut iter = header
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(key));
            let h = iter.next().ok_or_else(invalid)?;
            if iter.next().is_some() {
                return Err(invalid());
            }
            std::str::from_utf8(h.value).map_err(|_| invalid())
        };
        if header
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
        {
            return Err(invalid());
        }
        let len = value("content-length")?
            .parse::<usize>()
            .map_err(|_| invalid())?;
        let max = if (200..300).contains(&status) {
            if let Some(job) = path.split('/').nth(3).filter(|s| s.parse::<u64>().is_ok()) {
                if value("x-tracti-job")? != job {
                    return Err(invalid());
                }
                let attempt = if path.contains("/logs?") {
                    path.split_once('?')
                        .and_then(|(_, q)| q.split('&').find_map(|s| s.strip_prefix("attempt=")))
                } else {
                    path.split('/').nth(5)
                };
                if let Some(number) = attempt
                    && value("x-tracti-attempt")? != number
                {
                    return Err(invalid());
                }
            }
            limit(method, path)
        } else {
            65536
        };
        if len > max {
            return Err(ApiError::internal("job response too large"));
        }
        if n - used > len {
            return Err(invalid());
        }
        let mut data = vec![0; len];
        data[..n - used].copy_from_slice(&buf[used..n]);
        socket
            .read_exact(&mut data[n - used..])
            .map_err(interrupted)?;
        Ok((status, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mutation_budgets_include_agent_and_authentication() {
        for path in [
            routes::CANCEL,
            routes::RESOLVE_LOST,
            routes::FORCE_RESOLVE_LOST,
        ] {
            assert!(
                budget(&Method::POST, path).as_secs() >= 120 + u64::from(MAX_GRACE_SECONDS) + 13
            );
        }
        assert!(budget(&Method::DELETE, routes::JOB).as_secs() >= 120 + 13);
        assert!(budget(&Method::POST, routes::DRAIN).as_secs() >= 13);
        assert_eq!(limit(&Method::GET, routes::OUTPUT), 128 * 1024);
    }
}
