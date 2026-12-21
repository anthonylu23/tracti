use super::*;
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    time::Duration,
};

fn leaf(key: &rcgen::KeyPair, name: &str, expired: bool) -> CertificateDer<'static> {
    let mut p = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
    if expired {
        p.not_after = rcgen::date_time_ymd(2001, 1, 1);
    }
    p.self_signed(key).unwrap().der().clone()
}

fn server(cert: CertificateDer<'static>, key: &rcgen::KeyPair) -> Arc<ServerConfig> {
    // Permit a deliberately mismatched signing key in the negative case.
    use rustls::sign::{CertifiedKey, SingleCertAndKey};
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let signer = provider
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(key.serialize_der()).into())
        .unwrap();
    let resolver = SingleCertAndKey::from(CertifiedKey::new(vec![cert], signer));
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver)),
    )
}

fn open(listener: &TcpListener, cert: &CertificateDer<'_>) -> JobsClient {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let url = format!("https://{}", listener.local_addr().unwrap());
    let line = format!("tj1.{}.{:x}", "a".repeat(64), Sha256::digest(cert));
    crate::jobs_config::save_remote(&config, &url, line.as_bytes()).unwrap();
    JobsClient::new(&url, &config).unwrap()
}

pub(super) fn fixture(listener: &TcpListener) -> (JobsClient, Arc<ServerConfig>) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = leaf(&key, JOBS_TLS_NAME, false);
    (open(listener, &cert), server(cert, &key))
}

pub(super) fn accept(
    listener: &TcpListener,
    config: &Arc<ServerConfig>,
) -> StreamOwned<ServerConnection, TcpStream> {
    let sock = listener.accept().unwrap().0;
    sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), sock)
}

#[test]
fn every_dial_requires_the_exact_leaf_validity_name_and_signing_key() {
    let key = rcgen::KeyPair::generate().unwrap();
    let other = rcgen::KeyPair::generate().unwrap();
    let cert = leaf(&key, JOBS_TLS_NAME, false);
    let expired = leaf(&key, JOBS_TLS_NAME, true);
    let wrong = leaf(&key, "example.invalid", false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = open(&listener, &cert);
    let success = server(cert.clone(), &key);
    let cases = [
        (&client, success.clone(), true),
        (&client, success, true),
        (
            &client,
            server(leaf(&key, JOBS_TLS_NAME, false), &key),
            false,
        ),
        (
            &client,
            server(leaf(&other, JOBS_TLS_NAME, false), &other),
            false,
        ),
        (&client, server(cert.clone(), &other), false),
        (&open(&listener, &wrong), server(wrong, &key), false),
        (&open(&listener, &expired), server(expired, &key), false),
    ];
    for (client, config, ok) in cases {
        std::thread::scope(|s| {
            let run = s.spawn(|| client.nodes());
            let mut tls = accept(&listener, &config);
            let mut bytes = [0; 2048];
            let read = tls.read(&mut bytes);
            if ok {
                let n = read.unwrap();
                assert!(bytes[..n].starts_with(b"GET /v1/jobs/nodes "));
                assert_eq!(tls.conn.handshake_kind(), Some(rustls::HandshakeKind::Full));
                assert_eq!(
                    tls.conn.protocol_version(),
                    Some(rustls::ProtocolVersion::TLSv1_3)
                );
                tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                    .unwrap();
                assert!(run.join().unwrap().unwrap().is_empty());
            } else {
                assert!(matches!(read, Err(_) | Ok(0)));
                drop(tls);
                let err = run.join().unwrap().unwrap_err();
                assert_eq!(err.kind, ApiErrorKind::Forbidden);
                assert!(err.message.contains("tracti jobs remote add"));
                assert!(
                    !err.message
                        .contains(&format!("{:x}", Sha256::digest(&cert)))
                );
            }
        });
    }
}

#[test]
fn replacing_the_leaf_during_an_open_request_never_authorizes_the_next_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (client, first) = fixture(&listener);
    let (_, replacement) = fixture(&listener);
    std::thread::scope(|s| {
        let pending = s.spawn(|| client.nodes());
        let mut held = accept(&listener, &first);
        let mut bytes = [0; 2048];
        let len = held.read(&mut bytes).unwrap();
        assert!(bytes[..len].starts_with(b"GET /v1/jobs/nodes "));

        let next = s.spawn(|| client.nodes());
        let mut changed = accept(&listener, &replacement);
        assert!(matches!(changed.read(&mut bytes), Err(_) | Ok(0)));
        drop(changed);
        assert_eq!(
            next.join().unwrap().unwrap_err().kind,
            ApiErrorKind::Forbidden
        );
        held.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
            .unwrap();
        assert!(pending.join().unwrap().unwrap().is_empty());
    });
}

#[test]
fn stalled_tls_only_receives_client_hello_on_every_attempt() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (client, _) = fixture(&listener);
    let id = AttemptId {
        job: JobId(1),
        number: 1,
    };
    let job: SubmitJob=serde_json::from_value(serde_json::json!({
        "spec":{"name":"payload","command":["true"],"image":"busybox","resources":{"cpus":1,"memory":1000}},
        "idempotency_key":"key","context":{"submitter":"owner","machine":"test","project":"test"}
    })).unwrap();
    std::thread::scope(|s| {
        let run = s.spawn(|| {
            assert!(client.submit(&job).is_err());
            assert!(
                client
                    .put_artifact(&ArtifactChunk {
                        sha256: "0".repeat(64),
                        offset: 65536,
                        last: true,
                        bytes: b"archive".to_vec()
                    })
                    .is_err()
            );
            assert!(
                client
                    .logs(
                        id.job,
                        &LogQuery {
                            attempt: 1,
                            offset: 97,
                            limit: 32
                        }
                    )
                    .is_err()
            );
            assert!(
                client
                    .read_output(
                        id,
                        &OutputQuery {
                            path: "file".to_owned().try_into().unwrap(),
                            offset: 7,
                            limit: 8
                        }
                    )
                    .is_err()
            );
        });
        // Every operation also makes one retry after an interrupted handshake.
        listener.set_nonblocking(true).unwrap();
        for _ in 0..8 {
            let start = Instant::now();
            let mut sock = loop {
                if let Ok((stream, _)) = listener.accept() {
                    break stream;
                }
                assert!(start.elapsed() < Duration::from_secs(3) && !run.is_finished());
                std::thread::sleep(Duration::from_millis(2));
            };
            sock.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut header = [0; 5];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 22);
            let mut hello = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
            sock.read_exact(&mut hello).unwrap();
            assert_eq!(hello[0], 1);
            assert_eq!(
                hello.len(),
                u32::from_be_bytes([0, hello[1], hello[2], hello[3]]) as usize + 4
            );
            for needle in [
                b"/v1/jobs".as_slice(),
                b"payload",
                b"archive",
                b"Bearer ",
                &[b'a'; 64],
            ] {
                assert!(!hello.windows(needle.len()).any(|s| s == needle));
            }
            assert!(
                matches!(sock.read(&mut [0]),Err(e) if matches!(e.kind(),std::io::ErrorKind::WouldBlock|std::io::ErrorKind::TimedOut))
            );
        }
        run.join().unwrap();
    });
}
