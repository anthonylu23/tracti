#![cfg(target_os = "linux")]
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types::CertificateDer,
};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tracti_model::jobs::{JOBS_TLS_NAME, JobsApi};

const CLI: &str = env!("CARGO_BIN_EXE_tracti");
struct Fixture(tempfile::TempDir);
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/usr/bin/false", dir.path().join("nvidia-smi")).unwrap();
        Self(dir)
    }
    fn cmd(&self) -> Command {
        let d = self.0.path();
        let mut c = Command::new(CLI);
        c.env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", d.display()))
            .env("HOME", d)
            .env("TRACTI_DB", d.join("usage.db"))
            .env("TRACTI_CONFIG", d.join("config.toml"))
            .env("TRACTI_JOBS_CONFIG", d.join("jobs.toml"))
            .env("TRACTI_JOBS_STATE", d.join("state"))
            .env("XDG_CONFIG_HOME", d.join("config"))
            .env("XDG_DATA_HOME", d.join("data"))
            .env("TRACTI_TAILSCALE", "/bin/false")
            .env("TRACTI_SSH", "/bin/false")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("TRACTI_LOG", "trace");
        c
    }
    fn token(&self, options: &[&str], ok: bool) -> Vec<u8> {
        let result = self
            .cmd()
            .args(["jobs", "token"])
            .args(options)
            .output()
            .unwrap();
        assert_eq!(result.status.success(), ok);
        if ok {
            assert!(result.stdout.starts_with(b"tj1."));
        } else {
            assert!(result.stdout.is_empty());
        }
        result.stdout
    }
    fn serve(&self, listen: &str) -> Server {
        self.serve_at(listen, "127.0.0.1:0")
    }
    fn serve_at(&self, listen: &str, usage_addr: &str) -> Server {
        let d = self.0.path();
        fs::write(
            d.join("jobs.toml"),
            format!("[orchestrator]\nenabled=true\ncontroller_id='fixture'\n{listen}\n"),
        )
        .unwrap();
        let home = tempfile::tempdir_in(d).unwrap();
        let log = home.path().join("server.log");
        let empty = tempfile::tempdir_in(home.path()).unwrap().keep();
        let child = self
            .cmd()
            .env("HOME", empty)
            .args([
                "serve",
                "--listen",
                usage_addr,
                "--no-pull",
                "--no-poll",
                "--machine",
                "test",
            ])
            .stderr(fs::File::create(log).unwrap())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Server { child, home }
    }
    fn tls(
        &self,
        addr: SocketAddr,
        version: &'static rustls::SupportedProtocolVersion,
    ) -> StreamOwned<ClientConnection, TcpStream> {
        let cert = fs::read(self.0.path().join("state/orchestrator/tls/cert.der")).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(cert)).unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let socket = TcpStream::connect(addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        StreamOwned::new(
            ClientConnection::new(Arc::new(config), JOBS_TLS_NAME.try_into().unwrap()).unwrap(),
            socket,
        )
    }
}
struct Server {
    child: Child,
    home: tempfile::TempDir,
}
impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
impl Server {
    fn log(&self) -> String {
        fs::read_to_string(self.home.path().join("server.log")).unwrap()
    }
    fn wait(&self, marker: &str) -> String {
        let start = Instant::now();
        loop {
            let text = self.log();
            if text.contains(marker) {
                return text;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "missing {marker}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    fn address(&self, marker: &str) -> SocketAddr {
        let text = self.wait(marker);
        text.split_once(marker)
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    fn stop(&mut self) {
        use rustix::process::{Pid, Signal, kill_process};
        let start = Instant::now();
        kill_process(Pid::from_raw(self.child.id() as i32).unwrap(), Signal::TERM).unwrap();
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_millis(3200),
                "shutdown exceeded runtime wait plus slack"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(self.child.wait().unwrap().success());
    }
}

fn usage(addr: SocketAddr, path: &str) -> String {
    let mut socket = TcpStream::connect(addr).unwrap();
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    reply
        .lines()
        .filter(|s| !s.to_lowercase().starts_with("date:"))
        .collect()
}

#[test]
fn scheduler_alone_never_publishes_jobs_on_usage() {
    let f = Fixture::new();
    let mut server = f.serve("");
    let addr = server.address("usage.db on ");
    let start = Instant::now();
    while !f.0.path().join("state/orchestrator/wake.sock").exists() {
        assert!(start.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(usage(addr, "/v1/status").starts_with("HTTP/1.1 200"));
    assert_eq!(usage(addr, "/v1/jobs"), usage(addr, "/unknown"));
    server.stop();
}

#[test]
fn serve_never_creates_or_repairs_the_identity() {
    let f = Fixture::new();
    let dir = f.0.path().join("state/orchestrator/tls");
    for damaged in [false, true] {
        if damaged {
            f.token(&[], true);
            fs::write(dir.join("key.der"), b"broken-key-marker").unwrap();
        }
        let mut server = f.serve("listen=['127.0.0.1:0']");
        server.wait("run tracti jobs token");
        let addr = server.address("usage.db on ");
        assert!(usage(addr, "/v1/status").starts_with("HTTP/1.1 200"));
        assert_eq!(usage(addr, "/v1/jobs"), usage(addr, "/unknown"));
        let start = Instant::now();
        while !dir.parent().unwrap().join("wake.sock").exists() {
            assert!(start.elapsed() < Duration::from_secs(4));
            std::thread::sleep(Duration::from_millis(10));
        }
        server.stop();
        let log = server.log();
        assert_eq!(log.matches("run tracti jobs token").count(), 1);
        assert!(!log.contains("jobs: listening on ") && !log.contains("broken-key-marker"));
        if damaged {
            assert_eq!(fs::read(dir.join("key.der")).unwrap(), b"broken-key-marker");
        } else {
            assert!(!dir.exists());
        }
    }
}

#[test]
fn tls_is_exclusive_and_a_restart_requires_the_new_pin() {
    let f = Fixture::new();
    let line = f.token(&[], true);
    let mut server = f.serve("listen=['127.0.0.1:0']");
    let usage_addr = server.address("usage.db on ");
    let addr = server.address("jobs: listening on ");
    let url = format!("https://{addr}");
    let cfg = f.0.path().join("jobs.toml");
    tracti_client::jobs_config::save_remote(&cfg, &url, line.as_slice()).unwrap();
    let client = tracti_client::JobsClient::new(&url, &cfg).unwrap();
    assert!(client.list().unwrap().is_empty());
    for path in ["/v1/jobs", "/v1/jobs/nodes", "/v1/jobs/1/logs"] {
        assert_eq!(usage(usage_addr, path), usage(usage_addr, "/unknown"));
    }
    let mut plain = TcpStream::connect(addr).unwrap();
    plain
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    plain
        .write_all(b"GET /v1/jobs HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut bytes = Vec::new();
    if let Err(e) = plain.read_to_end(&mut bytes) {
        assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset);
    }
    assert!(!bytes.starts_with(b"HTTP"));
    let mut old = f.tls(addr, &rustls::version::TLS12);
    assert!(old.write_all(b"GET /").is_err());
    let mut held = f.tls(addr, &rustls::version::TLS13);
    let bearer = std::str::from_utf8(&line[4..68]).unwrap();
    write!(held,"POST /v1/jobs HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nContent-Length: 42\r\nExpect: 100-continue\r\n\r\n").unwrap();
    let mut buf = [0; 25];
    held.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"HTTP/1.1 100 Continue\r\n\r\n");
    let mut partial = f.tls(addr, &rustls::version::TLS13);
    partial
        .write_all(b"GET /v1/jobs HTTP/1.1\r\nHost: loc")
        .unwrap();
    let _stalled = TcpStream::connect(addr).unwrap();
    let before = material(&f);
    f.token(&["--rotate", "--rotate-tls"], false);
    assert!(before == material(&f));
    f.token(&["--rotate-tls"], false);
    server.stop();
    let log = server.log();
    let key = fs::read(f.0.path().join("state/orchestrator/tls/key.der")).unwrap();
    use base64::{Engine, engine::general_purpose::STANDARD};
    assert!(
        !log.contains(&STANDARD.encode(&key))
            && !log.contains(bearer)
            && !log.contains(std::str::from_utf8(&line[69..133]).unwrap())
    );
    let new = f.token(&["--rotate-tls"], true);
    let mut server = f.serve(&format!("listen=['{addr}']"));
    server.wait("jobs: listening on ");
    assert_eq!(
        client.list().unwrap_err().kind,
        tracti_model::ApiErrorKind::Forbidden
    );
    tracti_client::jobs_config::save_remote(&cfg, &url, new.as_slice()).unwrap();
    assert!(
        tracti_client::JobsClient::new(&url, &cfg)
            .unwrap()
            .list()
            .unwrap()
            .is_empty()
    );
    server.stop();
}

#[test]
fn retries_a_busy_address_without_blocking_another_or_shutdown() {
    let f = Fixture::new();
    f.token(&[], true);
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = busy.local_addr().unwrap();
    let waiting = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = waiting.local_addr().unwrap();
    let mut server = f.serve(&format!(
        "listen=['{addr}','127.0.0.1:0','{second}','malformed']"
    ));
    server.wait(&format!("cannot bind {addr}"));
    server.wait(&format!("cannot bind {second}"));
    let ready = server.address("jobs: listening on ");
    let check = |addr| {
        let mut socket = f.tls(addr, &rustls::version::TLS13);
        socket
            .write_all(b"GET /unknown HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut text = String::new();
        socket.read_to_string(&mut text).unwrap();
        assert!(
            text.starts_with("HTTP/1.1 404") && text.to_lowercase().contains("connection: close")
        );
    };
    check(ready);
    drop(busy);
    let start = Instant::now();
    while !server.log().contains(&format!("jobs: listening on {addr}")) {
        assert!(start.elapsed() < Duration::from_secs(35));
        std::thread::sleep(Duration::from_millis(50));
    }
    check(addr);
    server.stop();
    let log = server.log();
    assert_eq!(log.matches(&format!("cannot bind {addr}")).count(), 1);
    assert_eq!(log.matches(&format!("cannot bind {second}")).count(), 1);
    assert_eq!(log.matches(&format!("listening on {addr}")).count(), 1);
    assert_eq!(log.matches("refused invalid").count(), 1);
}

fn material(f: &Fixture) -> Vec<Vec<u8>> {
    ["jobs.token", "tls/key.der", "tls/cert.der"]
        .map(|name| fs::read(f.0.path().join("state/orchestrator").join(name)).unwrap())
        .into()
}

#[test]
fn bearer_has_exact_mode_despite_restrictive_umask() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new();
    let cmd = f.cmd();
    for options in [&[][..], &["--rotate"], &["--rotate-tls"]] {
        let shell = Command::new("/bin/sh")
            .args(["-c", r#"umask 0777; exec "$0" jobs token "$@""#, CLI])
            .args(options)
            .env_clear()
            .envs(cmd.get_envs().map(|(k, v)| (k, v.unwrap())))
            .output()
            .unwrap();
        assert!(shell.status.success(), "{options:?}");
        for name in ["state", "state/orchestrator", "state/orchestrator/tls"] {
            assert_eq!(
                f.0.path().join(name).metadata().unwrap().mode() & 0o7777,
                0o700
            );
        }
        for name in ["jobs.token", "tls/key.der", "tls/cert.der"] {
            let path = f.0.path().join("state/orchestrator").join(name);
            assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
        }
    }
}

#[test]
fn failed_bearer_write_removes_only_its_stage() {
    let f = Fixture::new();
    f.token(&[], true);
    let before = material(&f);
    let dir = f.0.path().join("state/orchestrator");
    fs::write(dir.join(".token-unrelated"), "leave").unwrap();
    let cmd = f.cmd();
    let shell = Command::new("/bin/sh")
        .args([
            "-c",
            "trap '' XFSZ; ulimit -f 0; exec \"$0\" jobs token --rotate",
            CLI,
        ])
        .env_clear()
        .envs(cmd.get_envs().map(|(k, v)| (k, v.unwrap())))
        .output()
        .unwrap();
    assert!(!shell.status.success());
    assert!(material(&f) == before);
    assert_eq!(fs::read(dir.join(".token-unrelated")).unwrap(), b"leave");
    assert_eq!(
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().as_encoded_bytes().starts_with(b".token-"))
            .count(),
        1
    );
}

#[test]
fn unusable_bearer_prevents_tls_replacement() {
    let f = Fixture::new();
    f.token(&[], true);
    fs::write(f.0.path().join("state/orchestrator/jobs.token"), "invalid").unwrap();
    let before = material(&f);
    f.token(&["--rotate-tls"], false);
    assert!(material(&f) == before);
}

#[test]
fn state_directories_require_exact_mode() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    f.token(&[], true);
    for name in ["state/orchestrator", "state"] {
        let path = f.0.path().join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o1700)).unwrap();
        f.token(&[], false);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn usage_address_collision_holds_identity_through_bind_retry() {
    let f = Fixture::new();
    f.token(&[], true);
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = f.serve_at(&format!("listen=['{addr}','{addr}']"), &addr.to_string());
    server.wait(&format!("cannot bind {addr}"));
    assert_eq!(usage(addr, "/v1/jobs"), usage(addr, "/unknown"));
    let before = material(&f);
    f.token(&["--rotate-tls"], false);
    assert!(before == material(&f));
    server.stop();
    assert_eq!(
        server.log().matches(&format!("cannot bind {addr}")).count(),
        1
    );
}

#[test]
fn reject_unsafe_files_and_ignore_unpublished_identity() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let f = Fixture::new();
    let root = f.0.path().join("state/orchestrator");
    let stage = root.join(".tls-leftover");
    fs::DirBuilder::new()
        .recursive(true)
        .create(&stage)
        .unwrap();
    for dir in [&root, root.parent().unwrap()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(stage.join("key.der"), b"untouched").unwrap();
    let line = f.token(&[], true);
    let tls = root.join("tls");
    fs::set_permissions(&tls, fs::Permissions::from_mode(0o750)).unwrap();
    f.token(&[], false);
    fs::set_permissions(&tls, fs::Permissions::from_mode(0o700)).unwrap();
    let saved = root.join("saved");
    for file in ["jobs.token", "tls/key.der", "tls/cert.der"] {
        let path = root.join(file);
        fs::rename(&path, &saved).unwrap();
        symlink(&saved, &path).unwrap();
        f.token(&[], false);
        fs::remove_file(&path).unwrap();
        fs::hard_link(&saved, &path).unwrap();
        f.token(&[], false);
        fs::remove_file(&path).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &path,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        f.token(&[], false);
        fs::remove_file(&path).unwrap();
        fs::copy(&saved, &path).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(16385)
            .unwrap();
        f.token(&[], false);
        fs::rename(&saved, &path).unwrap();
        assert!(f.token(&[], true) == line);
    }
    f.token(&["--rotate-tls"], true);
    assert_eq!(fs::read(stage.join("key.der")).unwrap(), b"untouched");
}
