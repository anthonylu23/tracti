//! Shared child lifecycle for bounded jobs commands. Reserve room to reap
//! before spawn, even if all other children are stuck in kernel I/O.
use std::{
    io,
    ops::{Deref, DerefMut},
    process::{Child, Command},
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const LIMIT: usize = 128;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PENDING: Mutex<Vec<Child>> = Mutex::new(Vec::new());
static WAKE: Condvar = Condvar::new();
static READY: OnceLock<bool> = OnceLock::new();

fn reaper() {
    let mut pending = PENDING.lock().unwrap();
    loop {
        while pending.is_empty() {
            pending = WAKE.wait(pending).unwrap();
        }
        // Only Ok(None) means the child is still waiting for an exit.
        pending.retain_mut(|child| {
            if !matches!(child.try_wait(), Ok(None)) {
                LIVE.fetch_sub(1, Ordering::Relaxed);
                false
            } else {
                true
            }
        });
        if !pending.is_empty() {
            pending = WAKE
                .wait_timeout(pending, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
}

pub struct ManagedChild(Option<Child>);
impl Deref for ManagedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.0.as_ref().unwrap()
    }
}
impl DerefMut for ManagedChild {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let mut child = self.0.take().unwrap();
        if !matches!(child.try_wait(), Ok(None)) {
            LIVE.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        // Release pipes promptly. No caller waits for a child to exit.
        drop(child.stdin.take());
        drop(child.stdout.take());
        drop(child.stderr.take());
        PENDING.lock().unwrap().push(child);
        WAKE.notify_one();
    }
}

pub trait SpawnManaged {
    fn spawn_managed(&mut self) -> io::Result<ManagedChild>;
}

fn reserve(live: &AtomicUsize, ready: bool) -> io::Result<()> {
    if !ready {
        return Err(io::Error::other("child reaper unavailable"));
    }
    if live.fetch_add(1, Ordering::Relaxed) >= LIMIT {
        live.fetch_sub(1, Ordering::Relaxed);
        return Err(io::Error::other("child reaper full"));
    }
    Ok(())
}

impl SpawnManaged for Command {
    fn spawn_managed(&mut self) -> io::Result<ManagedChild> {
        let ready = READY.get_or_init(|| {
            std::thread::Builder::new()
                .name("jobs-reaper".into())
                .spawn(reaper)
                .is_ok()
        });
        reserve(&LIVE, *ready)?;
        self.spawn()
            .map(|child| ManagedChild(Some(child)))
            .inspect_err(|_| {
                LIVE.fetch_sub(1, Ordering::Relaxed);
            })
    }
}

#[test]
fn no_child_without_reaper_capacity() {
    let live = AtomicUsize::new(0);
    assert!(reserve(&live, false).is_err());
    for _ in 0..LIMIT {
        reserve(&live, true).unwrap();
    }
    assert!(reserve(&live, true).is_err());
    live.fetch_sub(1, Ordering::Relaxed);
    reserve(&live, true).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn already_reaped_child_leaves_pending_set() {
    use rustix::process::{Pid, WaitOptions, waitpid};
    // Other tests also spawn managed children. Isolate the process-wide
    // slot count so a concurrent spawn or exit cannot mask a leak.
    const ISOLATED: &str = "TRACTI_TEST_ISOLATED_REAPER";
    if std::env::var_os(ISOLATED).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--test-threads=4",
            ])
            .env(ISOLATED, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let c = Command::new("/bin/sleep")
        .arg("30")
        .spawn_managed()
        .unwrap();
    let id = c.id();
    drop(c);
    {
        // Exclude the reaper until the queued child has been reaped
        // externally. Its next try_wait must see ECHILD.
        let mut pending = PENDING.lock().unwrap();
        let child = pending.iter_mut().find(|c| c.id() == id).unwrap();
        assert_eq!(LIVE.load(Ordering::Relaxed), 1);
        child.kill().unwrap();
        waitpid(Pid::from_raw(id as i32), WaitOptions::empty()).unwrap();
    }
    for _ in 0..100 {
        if PENDING.lock().unwrap().is_empty() {
            assert_eq!(LIVE.load(Ordering::Relaxed), 0);
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("reaper retained child after ECHILD");
}
