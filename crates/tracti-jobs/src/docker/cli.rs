//! Only direct read-only recovery inspection may use a deterministic
//! name. Mutation and log operands always use verified full IDs.
use super::{
    evidence::Info,
    files::{self, Secrets},
    journal::{Journal, Record, Run},
    process,
};
use crate::input::valid_digest;
use anyhow::{Result, ensure};
use chrono::{DateTime, Datelike, Utc};
use rustix::process::{getegid, geteuid};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tracti_model::jobs::*;

const PS: &str =
    r#"[{{json .ID}},{{json (.Label "tracti.worker")}},{{json (.Label "tracti.controller")}}]"#;
const INSPECT: &str =
    r#"[{{json .Id}},{{json .Name}},{{json .Config.Labels}},{{json .State}},{{json .Mounts}}]"#;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct State {
    status: String,
    pid: u32,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    exit_code: i32,
    #[serde(rename = "OOMKilled")]
    #[serde(default)]
    oom_killed: Option<bool>,
}

#[derive(Deserialize, Debug, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    source: String,
    destination: String,
    #[serde(rename = "RW")]
    writable: bool,
}

impl Mount {
    fn bind(source: &Path, destination: &str, writable: bool) -> Result<Self> {
        let source = source
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid source"))?;
        // Docker parses --mount as CSV. Neither half may inject fields.
        for text in [source, destination] {
            ensure!(text.starts_with('/') && !text.contains([',', '"', '\n', '\r', '\0']));
        }
        Ok(Self {
            kind: "bind".into(),
            source: source.into(),
            destination: destination.into(),
            writable,
        })
    }

    fn arg(&self) -> String {
        let mode = if self.writable { "" } else { ",readonly" };
        format!(
            "--mount=type=bind,src={},dst={},bind-recursive=disabled{mode}",
            self.source, self.destination
        )
    }
}

const VERIFY: Duration = Duration::from_secs(10);
const MUTATE: Duration = Duration::from_secs(30);

fn run(cmd: &mut Command, timeout: Duration) -> Result<Vec<u8>> {
    let (status, bytes) = process::output(cmd, process::deadline(timeout), MAX_FRAME_BYTES)?;
    ensure!(status.success());
    Ok(bytes)
}

pub(super) fn account_home(getent: &OsStr) -> io::Result<PathBuf> {
    let uid = geteuid().as_raw();
    let invalid = || io::Error::other("account lookup unavailable");
    let bytes = run(
        Command::new(getent)
            .env_clear()
            .args(["passwd", &uid.to_string()]),
        VERIFY,
    )
    .map_err(|_| invalid())?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let mut lines = text.lines();
    let fields: Vec<_> = lines.next().ok_or_else(invalid)?.split(':').collect();
    if fields.len() != 7
        || lines.next().is_some()
        || fields[2].parse::<u32>() != Ok(uid)
        || !Path::new(fields[5]).is_absolute()
        || fields[5].contains('\0')
    {
        return Err(invalid());
    }
    Ok(fields[5].into())
}

fn volume_path(path: &Path, root: &Path, getent: &OsStr) -> Result<PathBuf> {
    ensure!(path.is_absolute());
    let resolved = path.canonicalize()?;
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("no home"))?;
    let account = account_home(getent)?;
    check_protected(path, &resolved, root, [&home, &account])?;
    let meta = resolved.metadata()?;
    ensure!(meta.is_dir() || meta.is_file());
    Ok(resolved)
}

fn check_protected(path: &Path, resolved: &Path, root: &Path, homes: [&Path; 2]) -> Result<()> {
    let mut protected = vec![
        root.to_owned(),
        "/var/run/docker.sock".into(),
        "/run/docker.sock".into(),
    ];
    for home in homes {
        ensure!(home.is_absolute());
        // Canonicalize the home first, even if .ssh or .config is absent.
        for base in [home.to_owned(), home.canonicalize()?] {
            protected.extend([base.join(".ssh"), base.join(".config")]);
        }
    }
    for denied in protected {
        // Only a genuinely absent protected entry may use the spelling
        // under its canonical home. A dangling link has an unknown target.
        let real = match denied.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => denied.clone(),
            Err(e) => return Err(e.into()),
            Ok(meta) => match denied.canonicalize() {
                Ok(path) => path,
                Err(_) if meta.is_symlink() => anyhow::bail!("unresolved protected link"),
                Err(e) => return Err(e.into()),
            },
        };
        for blocked in [&denied, &real] {
            for candidate in [path, resolved] {
                ensure!(!candidate.starts_with(blocked) && !blocked.starts_with(candidate));
            }
        }
    }
    Ok(())
}

#[test]
fn protects_login_home_and_socket_even_with_different_environment_home() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let homes = [dir.join("env"), dir.join("account")];
    for home in &homes {
        fs::create_dir(home).unwrap();
    }
    for path in [
        homes[0].join(".ssh/id"),
        homes[1].join(".config/sub"),
        homes[1].clone(),
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
    ] {
        assert!(check_protected(&path, &path, &dir.join("state"), [&homes[0], &homes[1]]).is_err());
    }
}

pub(super) struct Create {
    pub store: Option<files::StoreVersion>,
    cmd: Command,
    mounts: Vec<Mount>,
}

pub(super) struct Owned {
    pub id: String,
    mounts: Vec<Mount>,
    pub oom_killed: bool,
    pub container: Container,
    pub pid: Option<u32>,
}

impl Owned {
    pub fn needs_stop(&self) -> bool {
        match self.container.unconfirmed_status.as_deref() {
            Some("dead" | "removing") => false,
            Some(_) => true, // Identity is verified, but this could still be a writer.
            None => self.container.started_at.is_some() && self.container.exit.is_none(),
        }
    }

    pub fn collectible(&self, confirmed_exit: bool) -> bool {
        self.container.exit.is_some()
            || matches!(
                self.container.unconfirmed_status.as_deref(),
                Some("dead" | "removing")
            )
            || (self.container.unconfirmed_status.is_some() && confirmed_exit)
    }
}

pub(super) struct Cli<'a> {
    pub getent: &'a OsStr,
    pub program: &'a OsStr,
    pub root: &'a Path,
    // One Cli spans every batch and single-ID fallback of an inventory.
    pub oom_deadline: std::cell::OnceCell<std::time::Instant>,
    pub journal: &'a Journal,
}

impl Cli<'_> {
    fn command(&self, operation: &str) -> Result<Command> {
        let mut cmd = Command::new(self.program);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .arg("--host=unix:///var/run/docker.sock")
            .arg(format!("--config={}", self.root.join("docker").display()))
            .arg(operation)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    pub fn info(&self) -> Result<Info> {
        let bytes = run(
            self.command("info")?.args(["--format", "{{json .}}"]),
            VERIFY,
        )?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn controller(&self) -> &str {
        self.journal
            .controller
            .as_deref()
            .expect("enrollment checked")
    }

    fn labels(&self, attempt: AttemptId, digest: &str) -> [(&'static str, String); 5] {
        [
            ("tracti.worker", self.journal.worker_id.clone()),
            ("tracti.controller", self.controller().into()),
            ("tracti.job", attempt.job.0.to_string()),
            ("tracti.attempt", attempt.number.to_string()),
            ("tracti.digest", digest.into()),
        ]
    }

    pub fn prepare(&self, launch: &Launch, policy: &WorkerPolicy) -> Result<Create> {
        let spec = &launch.resolved.spec;
        let r = &spec.resources;
        let uid = geteuid().as_raw();
        let gid = getegid().as_raw();
        let mut cmd = self.command("create")?;
        cmd.args([
            "--pull=never",
            "--runtime=runc",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--init",
            "--pids-limit=256",
            "--ipc=private",
            "--cgroupns=private",
            "--restart=no",
            "--rm=false",
            "--log-driver=json-file",
            "--log-opt=max-size=50m",
            "--log-opt=max-file=3",
        ])
        .arg(format!("--name={}", launch.attempt.container_name()))
        .arg(format!("--user={uid}:{gid}"))
        .arg(format!("--memory={}", r.memory))
        .arg(format!("--memory-swap={}", r.memory))
        .arg(format!("--shm-size={}", r.shm_bytes()))
        .arg(if r.burst {
            format!(
                "--cpu-shares={}",
                u64::from(r.cpus).saturating_mul(1024).min(262144)
            )
        } else {
            format!("--cpus={}", r.cpus)
        })
        .arg(match spec.network {
            Network::None => "--network=none",
            Network::On => "--network=bridge",
        });
        for (key, value) in self.labels(launch.attempt, &launch.resolved.digest) {
            cmd.arg(format!("--label={key}={value}"));
        }
        let mut mounts = vec![];
        if let Some(source) = &launch.resolved.artifact {
            let tree = self.root.join("artifacts").join(&source.sha256);
            mounts.push(Mount::bind(&tree, "/work", false)?);
            cmd.arg("--workdir=/work");
        }
        let outputs = self
            .root
            .join("outputs")
            .join(launch.attempt.job.0.to_string());
        mounts.push(Mount::bind(&outputs, &spec.outputs, true)?);
        for v in &spec.volumes {
            let local = policy
                .volumes
                .get(&v.name)
                .ok_or_else(|| anyhow::anyhow!("unknown volume"))?;
            let path = volume_path(Path::new(&local.path), self.root, self.getent)?;
            mounts.push(Mount::bind(
                &path,
                &v.target,
                !local.read_only && !v.read_only,
            )?);
        }
        mounts.sort_by(|a, b| a.destination.cmp(&b.destination));
        cmd.args(mounts.iter().map(Mount::arg));
        for (name, value) in spec.env.values() {
            cmd.arg("-e").arg(format!("{name}={value}"));
        }
        let (secrets, store) = files::secrets(self.root, &spec.secrets)?;
        for (name, value) in secrets {
            cmd.arg("-e").arg(&name).env(name, value);
        }
        cmd.arg("--").arg(&spec.image).args(&spec.command);
        Ok(Create { cmd, mounts, store })
    }

    pub fn create(&self, mut create: Create, attempt: AttemptId) -> Result<String> {
        // Durable acceptance, not a lock inherited by a stuck CLI, fences
        // replay after an interrupted or timed-out create/start.
        let output = run(&mut create.cmd, MUTATE)?;
        let id = std::str::from_utf8(&output)?.trim();
        ensure!(valid_digest(id));
        ensure!(self.ids(Some(attempt))?.iter().any(|listed| listed == id));
        let owned = self.inspect(id)?;
        // Image-declared extra volumes or a changed mount layout are unsafe.
        ensure!(
            owned.container.attempt == attempt
                && owned.mounts == create.mounts
                && owned.container.started_at.is_none()
                && owned.container.exit.is_none()
                && owned.container.unconfirmed_status.is_none()
        );
        Ok(owned.id)
    }

    pub fn start(&self, id: &str) -> Result<()> {
        let start = run(self.command("start")?.arg(id), MUTATE)?;
        ensure!(std::str::from_utf8(&start)?.trim() == id);
        Ok(())
    }

    fn ids(&self, target: Option<AttemptId>) -> Result<Vec<String>> {
        let mut cmd = self.command("ps")?;
        cmd.args(["--all", "--no-trunc"])
            .arg(format!(
                "--filter=label=tracti.worker={}",
                self.journal.worker_id
            ))
            .arg(format!(
                "--filter=label=tracti.controller={}",
                self.controller()
            ));
        if let Some(target) = target {
            cmd.arg(format!("--filter=label=tracti.job={}", target.job.0))
                .arg(format!("--filter=label=tracti.attempt={}", target.number));
        }
        // Bound each row, not the combined size of all retained exits.
        let (status, ids) = process::stdout(
            cmd.args(["--format", PS]),
            process::deadline(VERIFY),
            |pipe| {
                use std::io::{BufRead, BufReader, Read};
                let mut reader = BufReader::new(pipe);
                let mut ids = Vec::new();
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let n = reader
                        .by_ref()
                        .take(MAX_FRAME_BYTES as u64 + 1)
                        .read_until(b'\n', &mut line)?;
                    if n == 0 {
                        break;
                    }
                    ensure!(n <= MAX_FRAME_BYTES && line.last() == Some(&b'\n'));
                    let (id, worker, controller): (String, String, String) =
                        serde_json::from_slice(&line)?;
                    ensure!(
                        valid_digest(&id)
                            && worker == self.journal.worker_id
                            && controller == self.controller()
                    );
                    ids.push(id);
                }
                Ok(ids)
            },
        )?;
        ensure!(status.success());
        Ok(ids)
    }

    pub fn inspect(&self, id: &str) -> Result<Owned> {
        self.inspect_if_present(id)?
            .ok_or_else(|| anyhow::anyhow!("container missing"))
    }

    // Docker may publish the OOM event before updating State.OOMKilled.
    // An absent event (bounded history), lookup failure or SIGKILL alone
    // is inconclusive. Never let a secondary probe invalidate an exit.
    fn oom_evidence(&self, id: &str, state: &State) -> OomEvidence {
        if state.oom_killed == Some(true) {
            return OomEvidence::Inspect;
        }
        if state.exit_code != 137 {
            return OomEvidence::Unknown;
        }
        let probe = || -> Result<OomEvidence> {
            let deadline = *self
                .oom_deadline
                .get_or_init(|| std::time::Instant::now() + Duration::from_secs(3));
            if std::time::Instant::now() >= deadline {
                return Ok(OomEvidence::Unknown);
            }
            let since = state.started_at.timestamp().saturating_sub(1).to_string();
            let now = Utc::now();
            let until = (state.finished_at + chrono::Duration::milliseconds(250))
                .min(now + chrono::Duration::milliseconds(250))
                .max(now)
                .to_rfc3339();
            let mut events = self.command("events")?;
            events.args([
                "--filter=type=container",
                "--filter=event=oom",
                &format!("--filter=container={id}"),
                "--since",
                &since,
                "--until",
                &until,
                "--format",
                "{{.Action}} {{.Actor.ID}}",
            ]);
            if let Ok((status, out)) = process::output(&mut events, deadline, 64 * 1024)
                && status.success()
                && out
                    .split(|&b| b == b'\n')
                    .any(|line| line.strip_prefix(b"oom ") == Some(id.as_bytes()))
            {
                return Ok(OomEvidence::Event);
            }
            let (status, out) = process::output(
                self.command("container")?.args([
                    "inspect",
                    "--format",
                    "{{.State.OOMKilled}}",
                    id,
                ]),
                deadline,
                64,
            )?;
            Ok(if status.success() && out.trim_ascii() == b"true" {
                OomEvidence::Inspect
            } else {
                OomEvidence::Unknown
            })
        };
        probe().unwrap_or_default()
    }

    fn inspect_if_present(&self, id: &str) -> Result<Option<Owned>> {
        let (status, out) = process::output(
            self.command("container")?
                .args(["inspect", "--format", INSPECT, id]),
            process::deadline(VERIFY),
            MAX_FRAME_BYTES,
        )?;
        if !status.success() {
            // Concurrent removal is benign only if a fresh, verified
            // ownership listing confirms absence. Malformed replies and
            // conflicting labels below are never treated as disappearance.
            ensure!(!self.ids(None)?.iter().any(|listed| listed == id));
            return Ok(None);
        }
        self.verify_or_retire(&out, id)
    }

    // A missing listing is insufficient evidence for a fence or deletion.
    // Require an explicit negative response for each independent operand.
    // Never interpret malformed output, a timeout or a daemon error as absence.
    pub fn direct(&self, attempt: AttemptId) -> Result<Option<Owned>> {
        use std::io::Read;
        let name = attempt.container_name();
        let recorded = self.journal.container_ids.get(&name);
        let mut found: Option<Owned> = None;
        for target in recorded.into_iter().chain([&name]) {
            ensure!(target == &name || valid_digest(target));
            let (status, bytes) = process::merged_status(
                self.command("container")?
                    .args(["inspect", "--format", INSPECT, target]),
                process::deadline(VERIFY),
                |reader| {
                    let mut bytes = Vec::new();
                    reader
                        .take(MAX_FRAME_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)?;
                    ensure!(bytes.len() <= MAX_FRAME_BYTES);
                    Ok(bytes)
                },
            )?;
            if !status.success() {
                ensure!(
                    status.code() == Some(1)
                        && bytes.trim_ascii()
                            == format!("Error response from daemon: No such container: {target}")
                                .as_bytes()
                );
                continue;
            }
            let Some(owned) = self.verify_or_retire(&bytes, target)? else {
                continue;
            };
            ensure!(owned.container.attempt == attempt);
            if let Some(previous) = &found {
                ensure!(previous.id == owned.id);
            }
            found = Some(owned);
        }
        Ok(found)
    }

    fn verify_or_retire(&self, out: &[u8], target: &str) -> Result<Option<Owned>> {
        // Decode the identity envelope independently. Only the payload of
        // a verified journal entry may degrade to an unconfirmed observation.
        type Inspection = (
            String,
            String,
            BTreeMap<String, String>,
            serde_json::Value,
            serde_json::Value,
        );
        let (id, name, labels, state, mounts): Inspection = serde_json::from_slice(out)?;
        ensure!(valid_digest(&id));
        let label = |key: &str| {
            labels
                .get(key)
                .ok_or_else(|| anyhow::anyhow!("missing label"))
        };
        let attempt = AttemptId {
            job: JobId(label("tracti.job")?.parse()?),
            number: label("tracti.attempt")?.parse()?,
        };
        let name = name.strip_prefix('/').unwrap_or(&name).to_owned();
        ensure!(attempt.container_name() == name && (target == id || target == name));
        ensure!(
            self.journal
                .container_ids
                .get(&name)
                .is_none_or(|recorded| recorded == &id)
        );
        let record = self.journal.attempts.get(&name);
        let digest = record
            .and_then(Record::digest)
            .ok_or_else(|| anyhow::anyhow!("unrecognized attempt"))?;
        for (key, value) in self.labels(attempt, digest) {
            ensure!(label(key)? == &value);
        }
        let oom_killed = state.get("OOMKilled").and_then(|v| v.as_bool()) == Some(true);
        let (Ok(state), Ok(mut mounts)) = (
            serde_json::from_value::<State>(state),
            serde_json::from_value::<Vec<Mount>>(mounts),
        ) else {
            let Some(Record::Accepted { reservation, .. } | Record::Collecting { reservation, .. }) =
                record
            else {
                anyhow::bail!("unexpected container")
            };
            return Ok(Some(Owned {
                id,
                oom_killed,
                pid: None,
                mounts: vec![],
                container: Container {
                    attempt,
                    name,
                    digest: digest.into(),
                    reservation: reservation.clone(),
                    resident: None,
                    unconfirmed_status: Some("undecodable".into()),
                    started_at: None,
                    exit: None,
                },
            }));
        };
        let mut started_at = (state.started_at.year() > 1).then_some(state.started_at);
        if self.journal.late_creates.contains(&name) {
            // Only the original launch could start it, and it never got
            // past create. A fence is permanent even after collection.
            ensure!(
                state.status == "created"
                    && started_at.is_none()
                    && state.pid == 0
                    && state.finished_at.year() == 1
            );
            // A concurrent inventory may have removed it, or rm may have
            // succeeded without a reply. Verify disappearance independently.
            if self.remove_id(&id).is_err() {
                ensure!(!self.ids(None)?.contains(&id));
            }
            return Ok(None);
        }
        let Some(Record::Accepted { reservation, .. } | Record::Collecting { reservation, .. }) =
            record
        else {
            anyhow::bail!("unexpected container")
        };
        let mut unconfirmed_status = None;
        let exit = match state.status.as_str() {
            "created" if started_at.is_none() => None,
            "running" | "paused" if started_at.is_some() => None,
            "exited" | "dead" | "removing" if state.finished_at.year() > 1 => {
                if state.status != "exited" {
                    // Keep the reported timestamps, but do not establish
                    // quiescence until the non-forced removal succeeds.
                    unconfirmed_status = Some(state.status.clone());
                }
                let oom_evidence = self.oom_evidence(&id, &state);
                Some(ExitStatus {
                    code: state.exit_code,
                    oom: oom_evidence != OomEvidence::Unknown,
                    oom_evidence,
                    finished_at: state.finished_at,
                })
            }
            _ => {
                if !matches!(state.status.as_str(), "dead" | "removing") {
                    started_at = None;
                }
                unconfirmed_status = Some(state.status);
                None
            }
        };
        let pid = (state.pid != 0
            && started_at.is_some()
            && exit.is_none()
            && unconfirmed_status.is_none())
        .then_some(state.pid);
        mounts.sort_by(|a, b| a.destination.cmp(&b.destination));
        Ok(Some(Owned {
            pid,
            id,
            oom_killed,
            mounts,
            container: Container {
                attempt,
                name,
                digest: digest.to_owned(),
                reservation: reservation.clone(),
                resident: None,
                unconfirmed_status,
                started_at,
                exit,
            },
        }))
    }

    pub fn inventory(
        &self,
        target: Option<AttemptId>,
        all: &mut BTreeMap<AttemptId, Owned>,
    ) -> Result<()> {
        let mut insert = |item: Owned| -> Result<()> {
            ensure!(target.is_none_or(|attempt| attempt == item.container.attempt));
            ensure!(all.insert(item.container.attempt, item).is_none());
            Ok(())
        };
        // Thousands of retained exits must not mean thousands of processes
        // within one Inspect deadline. Verify the full ID on every row.
        for ids in self.ids(target)?.chunks(64) {
            if ids.len() > 1
                && let Ok(bytes) = run(
                    self.command("container")?
                        .args(["inspect", "--format", INSPECT])
                        .args(ids),
                    VERIFY,
                )
            {
                let mut rows = std::str::from_utf8(&bytes)?.lines();
                for id in ids {
                    let row = rows
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("missing inspection"))?;
                    if let Some(item) = self.verify_or_retire(row.as_bytes(), id)? {
                        insert(item)?;
                    }
                }
                ensure!(rows.next().is_none());
            } else {
                // A concurrent removal can fail the whole batch. The single
                // lookup independently verifies absence before skipping an ID.
                for id in ids {
                    if let Some(item) = self.inspect_if_present(id)? {
                        insert(item)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn stop(&self, owned: &Owned, grace: u32) -> Result<Owned> {
        run(
            self.command("stop")?
                .arg(format!("--timeout={grace}"))
                .arg(&owned.id),
            MUTATE + Duration::from_secs(grace.into()),
        )?;
        self.inspect(&owned.id)
    }

    // Positive evidence from the exact ID remains useful even after
    // eviction of the create event. Only a complete lifetime proves no run.
    pub fn removed_run(&self, id: &str) -> Result<Run> {
        ensure!(valid_digest(id));
        let out = run(
            self.command("events")?.args([
                "--filter=type=container",
                &format!("--filter=container={id}"),
                "--since=1",
                &format!("--until={}", Utc::now().to_rfc3339()),
                "--format",
                r#"{{.Action}} {{.Actor.ID}} {{.TimeNano}} {{index .Actor.Attributes "exitCode"}}"#,
            ]),
            VERIFY,
        )?;
        let mut created = false;
        let mut destroyed = false;
        let mut run = Run::default();
        for line in std::str::from_utf8(&out)?.lines() {
            let mut fields = line.split_ascii_whitespace();
            let action = fields.next();
            ensure!(fields.next() == Some(id) && !destroyed);
            let at = DateTime::from_timestamp_nanos(fields.next().unwrap_or_default().parse()?);
            match action {
                Some("create") => {
                    ensure!(!created);
                    created = true;
                }
                Some("start") => ensure!(run.started_at.replace(at).is_none()),
                Some("oom") => run.oom_evidence = OomEvidence::Event,
                Some("die") => {
                    ensure!(run.exit.is_none());
                    run.execution = Execution::Started;
                    if let Some(code) = fields.next().and_then(|s| s.parse().ok()) {
                        run.exit = Some(ExitStatus {
                            code,
                            oom: false,
                            oom_evidence: OomEvidence::Unknown,
                            finished_at: at,
                        });
                    }
                }
                Some("destroy") => destroyed = true,
                _ => (),
            }
        }
        if created
            && destroyed
            && run.execution == Execution::Unknown
            && run.started_at.is_none()
            && run.oom_evidence == OomEvidence::Unknown
        {
            run.execution = Execution::NeverStarted;
        }
        Ok(run)
    }

    pub fn remove(&self, owned: &Owned) -> Result<()> {
        self.remove_id(&owned.id)
    }

    fn remove_id(&self, id: &str) -> Result<()> {
        let out = run(self.command("rm")?.args(["--volumes", id]), MUTATE)?;
        ensure!(std::str::from_utf8(&out)?.trim() == id);
        Ok(())
    }

    pub fn logs(
        &self,
        owned: &Owned,
        offset: u64,
        limit: u32,
        secrets: &Secrets,
    ) -> Result<LogChunk> {
        // Merge Docker's two payload streams in write order. Drain with
        // bounded memory and discard even the partial result on CLI error.
        process::merged(
            self.command("logs")?.arg(&owned.id),
            process::deadline(Duration::from_secs(30)),
            |reader| files::logs(reader, offset, limit, secrets),
        )
    }
}
