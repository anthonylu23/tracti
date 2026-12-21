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
        self.dial_with_roots(end, || {
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
        })
    }

    fn dial_with_roots(
        &self,
        end: Instant,
        roots: impl FnOnce() -> rustls::RootCertStore,
    ) -> io::Result<Box<dyn Stream>> {
        let socket = TcpStream::connect_timeout(
            &self.addr,
            CONNECT_TIMEOUT.min(end.saturating_duration_since(Instant::now())),
        )?;
        socket.set_nodelay(true)?;
        let timed = Deadline(socket, end);
        if !self.tls {
            return Ok(Box::new(timed));
        }
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots())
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
    if *method == Method::POST
        && (path.ends_with("/force-resolve-lost") || path.ends_with("/loss-evidence"))
    {
        Duration::from_secs(40)
    } else if path == routes::PROBE {
        Duration::from_secs(85)
    } else if (*method == Method::PUT && path.starts_with("/v1/jobs/nodes/"))
        || path == routes::PLAN
        || path.contains("/logs?")
        || path.contains("/output?")
        || (*method == Method::GET && path.ends_with("/outputs"))
    {
        Duration::from_secs(145)
    } else {
        Duration::from_secs(20)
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
        let interrupted =
            |_: io::Error| ApiError::unavailable("job server unreachable or reply interrupted");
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
            .map_err(|e| unknown(interrupted(e)))?;
        Self::read_response(socket, method, path, interrupted).map_err(unknown)
    }

    fn read_response(
        mut socket: impl Read,
        method: &Method,
        path: &str,
        interrupted: impl Fn(io::Error) -> ApiError + Copy,
    ) -> ApiResult<(u16, Vec<u8>)> {
        let invalid = || ApiError::internal("invalid job response framing");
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
            // Search only the new bytes plus a possible partial terminator.
            let start = n.saturating_sub(3);
            n += got;
            if let Some(offset) = buf[start..n].windows(4).position(|v| v == b"\r\n\r\n") {
                let head = &buf[..start + offset + 4];
                // httparse also tolerates leading empty lines and bare LF.
                // Require the exact HTTP/1.1 framing produced by tracti.
                if !head.starts_with(b"HTTP/1.1 ")
                    || head.get(12) != Some(&b' ')
                    || !head
                        .split_inclusive(|b| *b == b'\n')
                        .all(|line| line.ends_with(b"\r\n"))
                {
                    return Err(invalid());
                }
                let mut header = httparse::Response::new(&mut fields);
                if header.parse(head).map_err(|_| invalid())?
                    != httparse::Status::Complete(head.len())
                {
                    return Err(invalid());
                }
                break (header, head.len());
            }
        };
        // There are no interim responses, redirects or partial successes
        // in the jobs protocol. Errors have the usual bounded API body.
        let status = header.code.ok_or_else(invalid)?;
        if !matches!(status, 200 | 400..=599) {
            return Err(invalid());
        }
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
        if header.headers.iter().any(|h| {
            [
                "transfer-encoding",
                "content-encoding",
                "trailer",
                "upgrade",
            ]
            .iter()
            .any(|name| h.name.eq_ignore_ascii_case(name))
        }) {
            return Err(invalid());
        }
        let length = value("content-length")?;
        if !length.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let len = length.parse::<usize>().map_err(|_| invalid())?;
        let max = if status == 200 {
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

    fn response(raw: &str) -> ApiResult<(u16, Vec<u8>)> {
        JobsClient::read_response(raw.as_bytes(), &Method::GET, routes::JOBS, |_| {
            ApiError::unavailable("incomplete response")
        })
    }

    #[test]
    fn one_final_json_response_per_connection() {
        let reply = |status: &str| format!("{status}\r\nContent-Length: 2\r\n\r\n[]");
        for status in [200, 400, 403, 404, 500, 503] {
            assert_eq!(
                response(&reply(&format!("HTTP/1.1 {status} Reason"))).unwrap(),
                (status, b"[]".to_vec())
            );
        }
        for line in [
            "HTTP/1.0 200 OK",
            "HTTP/1.1 200",
            "\r\nHTTP/1.1 200 OK",
            "HTTP/1.1 200 OK\nX-Extra: value",
            "HTTP/1.1 100 Continue",
            "HTTP/1.1 101 Switching Protocols",
            "HTTP/1.1 103 Early Hints",
            "HTTP/1.1 204 No Content",
            "HTTP/1.1 206 Partial Content",
            "HTTP/1.1 302 Found",
            "HTTP/1.1 600 Invalid",
        ] {
            assert!(response(&reply(line)).is_err(), "{line:?}");
        }
        let ok = reply("HTTP/1.1 200 OK");
        // A valid header terminator or body can straddle two reads.
        for split in 1..ok.len() {
            let (left, right) = ok.as_bytes().split_at(split);
            let actual =
                JobsClient::read_response(left.chain(right), &Method::GET, routes::JOBS, |_| {
                    ApiError::unavailable("incomplete response")
                });
            assert_eq!(actual.unwrap(), (200, b"[]".to_vec()));
        }
        assert!(response(&format!("HTTP/1.1 100 Continue\r\n\r\n{ok}")).is_err());
        assert!(response(&format!("{ok}{ok}")).is_err());
        assert!(response(&ok[..ok.len() - 1]).is_err());
    }

    #[test]
    fn require_one_decimal_content_length_and_no_codings() {
        let reply = |fields: &str| format!("HTTP/1.1 200 OK\r\n{fields}\r\n\r\n[]");
        assert!(response(&reply("content-length: 002")).is_ok());
        for fields in [
            "X-Other: 2",
            "Content-Length: +2",
            "Content-Length: 2, 2",
            "Content-Length: 2\r\ncontent-length: 2",
            "Content-Length: 2\r\nContent-Length: 3",
            "Content-Length: 18446744073709551616",
            "Transfer-Encoding: chunked",
            "Content-Length: 2\r\nTransfer-Encoding: chunked",
            "Content-Length: 2\r\nTransfer-Encoding: identity",
            "Content-Length: 2\r\nContent-Encoding: gzip",
            "Content-Length: 2\r\nTrailer: Content-Length",
            "Content-Length: 2\r\nUpgrade: other",
        ] {
            assert!(response(&reply(fields)).is_err(), "{fields:?}");
        }
    }

    #[test]
    fn bound_response_header_bytes_and_field_count() {
        let reply = |extra: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n{extra}\r\n[]");
        assert!(response(&reply(&"X: a\r\n".repeat(63))).is_ok());
        assert!(response(&reply(&"X: a\r\n".repeat(64))).is_err());
        let pad = 16384 - (reply("X: \r\n").len() - 2);
        assert!(response(&reply(&format!("X: {}\r\n", "a".repeat(pad)))).is_ok());
        assert!(response(&reply(&format!("X: {}\r\n", "a".repeat(pad + 1)))).is_err());
    }

    #[test]
    fn durable_intent_has_a_short_budget() {
        for path in [
            routes::CANCEL,
            routes::RESOLVE_LOST,
            routes::DRAIN,
            routes::RESUME,
        ] {
            assert_eq!(budget(&Method::POST, path).as_secs(), 20);
        }
        assert_eq!(budget(&Method::DELETE, routes::JOB).as_secs(), 20);
        assert_eq!(budget(&Method::DELETE, routes::NODE).as_secs(), 20);
        assert_eq!(
            budget(&Method::POST, routes::FORCE_RESOLVE_LOST).as_secs(),
            40
        );
        assert_eq!(
            budget(&Method::PUT, "/v1/jobs/nodes/loss-evidence").as_secs(),
            145
        );
        assert_eq!(
            budget(&Method::DELETE, "/v1/jobs/nodes/outputs").as_secs(),
            20
        );
        assert_eq!(limit(&Method::GET, routes::OUTPUT), 128 * 1024);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tls_uses_the_pinned_socket_and_verifies_the_url_name_before_sending() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        use std::{net::TcpListener, sync::Arc};
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("openssl")
            .current_dir(dir.path())
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=queue.invalid",
                "-addext",
                "subjectAltName=DNS:queue.invalid",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-out",
                "cert.pem",
                "-keyout",
                "key.pem",
            ])
            .output()
            .unwrap();
        assert!(status.status.success());
        let cert = CertificateDer::from_pem_file(dir.path().join("cert.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(dir.path().join("key.pem")).unwrap();
        let server = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key)
                .unwrap(),
        );
        for (name, trust, accepted) in [
            ("queue.invalid", true, true),
            ("other.invalid", true, false),
            ("queue.invalid", false, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = Peer {
                authority: format!("{name}:{}", addr.port()),
                host: name.into(),
                addr,
                tls: true,
            };
            let cfg = server.clone();
            let end = Instant::now() + Duration::from_secs(5);
            let reader = std::thread::spawn(move || {
                let socket = listener.accept().unwrap().0;
                let conn = rustls::ServerConnection::new(cfg).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, Deadline(socket, end));
                let mut data = [0; 12];
                if accepted {
                    tls.read_exact(&mut data).unwrap();
                    assert_eq!(&data, b"Bearer dummy");
                } else {
                    assert!(tls.read(&mut data).is_err());
                }
            });
            let mut stream = if trust {
                peer.dial_with_roots(end, || {
                    let mut roots = rustls::RootCertStore::empty();
                    roots.add(cert.clone()).unwrap();
                    roots
                })
            } else {
                peer.dial(end)
            }
            .unwrap();
            assert_eq!(
                stream
                    .write_all(b"Bearer dummy")
                    .and_then(|_| stream.flush())
                    .is_ok(),
                accepted
            );
            drop(stream);
            reader.join().unwrap();
        }
    }
}
