//! Separate jobs sockets. No job service is ever added to the usage router.
use super::*;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use rustls::{
    RootCertStore, ServerConfig,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime},
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinSet,
    time::{Instant as Clock, timeout_at},
};
use tokio_rustls::TlsAcceptor;

const HANDSHAKE: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(30);

/// The lock follows the acceptor, including during bind retries and shutdown.
#[derive(Clone)]
pub struct JobIdentity {
    tls: TlsAcceptor,
    _lock: Arc<std::fs::File>,
}
impl JobIdentity {
    pub fn new(cert: Vec<u8>, key: Vec<u8>, lock: std::fs::File) -> anyhow::Result<Self> {
        let cert = CertificateDer::from(cert);
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone())?;
        WebPkiServerVerifier::builder_with_provider(roots.into(), provider.clone())
            .build()?
            .verify_server_cert(&cert, &[], &JOBS_TLS_NAME.try_into()?, &[], UnixTime::now())?;
        let pair = rustls::sign::CertifiedKey::from_der(
            vec![cert],
            PrivatePkcs8KeyDer::from(key).into(),
            &provider,
        )?;
        anyhow::ensure!(
            pair.key
                .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
                .is_some(),
            "expected an ECDSA P-256 jobs key"
        );
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(pair)));
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.max_early_data_size = 0;
        Ok(Self {
            tls: TlsAcceptor::from(Arc::new(config)),
            _lock: Arc::new(lock),
        })
    }
}

type Publication = (Vec<SocketAddr>, JobIdentity, oneshot::Receiver<()>);

pub struct JobPublisher {
    pub(super) jobs: JobRoutes,
    ready: oneshot::Sender<Publication>,
}

pub(crate) struct Runtime {
    jobs: JobRoutes,
    hosts: Arc<Vec<String>>,
    ready: oneshot::Receiver<Publication>,
}

pub(crate) fn channel(local: String, hosts: Vec<String>) -> (JobPublisher, Runtime) {
    let jobs = JobRoutes::new(local, None);
    let (tx, rx) = oneshot::channel();
    (
        JobPublisher {
            jobs: jobs.clone(),
            ready: tx,
        },
        Runtime {
            jobs,
            hosts: Arc::new(hosts),
            ready: rx,
        },
    )
}

fn address(value: &str, allow_unspecified: bool) -> Option<SocketAddr> {
    let mut addr = value.parse::<SocketAddr>().ok().or_else(|| {
        value
            .parse::<IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, 7879))
    })?;
    // Keep native IPv6 scope IDs and distinct loopback bind targets.
    addr.set_ip(addr.ip().to_canonical());
    (allow_unspecified || !addr.ip().is_unspecified()).then_some(addr)
}

impl JobPublisher {
    pub fn addresses(&self, listen: &[String], allow_unspecified: bool) -> Vec<SocketAddr> {
        let mut result = Vec::new();
        for value in listen {
            if let Some(addr) = address(value, allow_unspecified) {
                if !result.contains(&addr) {
                    result.push(addr);
                }
            } else {
                eprintln!("tracti jobs: refused invalid or unspecified jobs listen address");
            }
        }
        result
    }
    /// Dropping the guard stops the listener even if the companion exits
    /// before the usage server (for example, on a failed takeover).
    #[must_use]
    pub fn publish(
        self,
        addresses: Vec<SocketAddr>,
        identity: JobIdentity,
        api: Arc<Api>,
        token: impl Fn() -> Option<[u8; 64]> + Send + Sync + 'static,
    ) -> impl Drop {
        let (guard, exited) = oneshot::channel();
        if self.ready.is_closed() {
            return guard;
        }
        if self.jobs.enable(api, token) {
            let _ = self.ready.send((addresses, identity, exited));
        } else {
            eprintln!("tracti jobs: cannot start jobs credential refresher");
        }
        guard
    }
}

impl Runtime {
    pub(crate) async fn run(self, stopped: impl Future<Output = ()>) {
        tokio::pin!(stopped);
        let ready = tokio::select! {
            biased;
            _=&mut stopped=>{self.jobs.stop_lookup();return;}
            ready=self.ready=>ready,
        };
        let Ok((addrs, identity, exited)) = ready else {
            return;
        };
        let app = self.jobs.clone().router(self.hosts);
        let (shutdown, rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        for addr in addrs {
            tasks.spawn(bind(addr, app.clone(), identity.clone(), rx.clone()));
        }
        tokio::select! {
            _ = stopped => {},
            _ = exited => {},
        }
        let deadline = Clock::now() + crate::DRAIN;
        shutdown.send_replace(true);
        self.jobs.stop_lookup();
        // Dropping the JoinSets cancels any remaining connections even
        // when an unrelated usage request keeps the runtime alive.
        let _ = timeout_at(deadline, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
}

async fn bind(
    addr: SocketAddr,
    app: Router,
    identity: JobIdentity,
    mut stopped: watch::Receiver<bool>,
) {
    let mut first = true;
    loop {
        let bound = tokio::select! {
            biased;
            _=stopped.wait_for(|s|*s)=>return,
            bound=TcpListener::bind(addr)=>bound,
        };
        match bound {
            Ok(listener) => {
                eprintln!(
                    "tracti jobs: listening on {}",
                    listener.local_addr().unwrap_or(addr)
                );
                serve_limited(
                    listener,
                    app,
                    identity,
                    stopped,
                    Arc::new(Semaphore::new(CONNECTIONS)),
                    peer_key,
                )
                .await;
                return;
            }
            Err(_) if first => {
                eprintln!("tracti jobs: cannot bind {addr}, retrying every 30 seconds");
                first = false;
            }
            Err(_) => {}
        }
        tokio::select! {_=stopped.wait_for(|s|*s)=>return,_=tokio::time::sleep(RETRY)=>{}}
    }
}

pub(super) async fn serve_limited(
    listener: TcpListener,
    app: Router,
    identity: JobIdentity,
    mut stopped: watch::Receiver<bool>,
    slots: Arc<Semaphore>,
    key: fn(IpAddr) -> IpAddr,
) {
    let app = app.layer(axum::middleware::from_fn_with_state(
        stopped.clone(),
        limit_body,
    ));
    let mut peers = HashMap::<IpAddr, Arc<Semaphore>>::new();
    let mut children = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            biased;
            _=stopped.wait_for(|s|*s)=>break,
            _=children.join_next(),if !children.is_empty()=>continue,
            result=listener.accept()=>result,
        };
        let Ok((socket, addr)) = accepted else {
            tokio::select! {_=stopped.wait_for(|s|*s)=>break,_=tokio::time::sleep(Duration::from_secs(1))=>continue}
        };
        let deadline = Clock::now() + HANDSHAKE;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        if peers.len() >= CONNECTIONS {
            peers.retain(|_, s| s.available_permits() < PER_PEER);
        }
        let Ok(peer_slot) = peers
            .entry(key(addr.ip()))
            .or_insert_with(|| Arc::new(Semaphore::new(PER_PEER)))
            .clone()
            .try_acquire_owned()
        else {
            continue;
        };
        let mut stop = stopped.clone();
        let identity = identity.clone();
        let app = app.clone();
        children.spawn(async move {
            let _slots = (slot, peer_slot);
            let handshake = tokio::select! {
                biased;
                _=stop.wait_for(|s|*s)=>return,
                result=timeout_at(deadline,identity.tls.accept(socket))=>result,
            };
            let Ok(Ok(socket)) = handshake else { return };
            let service = TowerToHyperService::new(app.layer(axum::Extension(ConnectInfo(addr))));
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADERS)
                .serve_connection(TokioIo::new(socket), service);
            tokio::pin!(conn);
            tokio::select! {
                _=async { let _ = stop.wait_for(|s| *s).await; } => {
                    conn.as_mut().graceful_shutdown();
                    let _=conn.await;
                }
                _=&mut conn=>{}
            }
        });
    }
    drop(listener);
    while children.join_next().await.is_some() {}
}
