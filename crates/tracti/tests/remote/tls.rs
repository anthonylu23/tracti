//! Provide rustls streams for the Python HTTP fault fixtures. Python
//! hands us an already connected loopback socket on stdin and one end
//! of a private socketpair on stderr. No extra network listener or CA.
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use std::{fs, io, os::fd::AsFd, sync::Arc, time::Duration};
use tokio::net::{TcpStream, UnixStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracti_model::jobs::JOBS_TLS_NAME;

#[test]
fn transport() {
    let Ok(side) = std::env::var("FIXTURE_TLS_SIDE") else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let tcp = std::net::TcpStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
        let pipe = std::os::unix::net::UnixStream::from(
            io::stderr().as_fd().try_clone_to_owned().unwrap(),
        );
        assert!(tcp.peer_addr().unwrap().ip().is_loopback());
        tcp.set_nonblocking(true).unwrap();
        pipe.set_nonblocking(true).unwrap();
        let tcp = TcpStream::from_std(tcp).unwrap();
        let mut pipe = UnixStream::from_std(pipe).unwrap();
        let cert = CertificateDer::from(fs::read("cert.der").unwrap());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let versions = &[&rustls::version::TLS13];
        let mut tls: tokio_rustls::TlsStream<TcpStream> = match side.as_str() {
            "client" => {
                let mut roots = RootCertStore::empty();
                roots.add(cert).unwrap();
                let config = ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(versions)
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                TlsConnector::from(Arc::new(config))
                    .connect(JOBS_TLS_NAME.try_into().unwrap(), tcp)
                    .await
                    .unwrap()
                    .into()
            }
            "server" => {
                let key = PrivatePkcs8KeyDer::from(fs::read("key.der").unwrap());
                let config = ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(versions)
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(vec![cert], key.into())
                    .unwrap();
                TlsAcceptor::from(Arc::new(config))
                    .accept(tcp)
                    .await
                    .unwrap()
                    .into()
            }
            _ => unreachable!(),
        };
        // Several scenarios intentionally close mid-response.
        let _ = tokio::time::timeout(
            Duration::from_secs(170),
            tokio::io::copy_bidirectional(&mut tls, &mut pipe),
        )
        .await;
    });
}
