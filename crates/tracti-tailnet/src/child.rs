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
        pending.retain_mut(|child| {
            if matches!(child.try_wait(), Ok(Some(_))) {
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
        if matches!(child.try_wait(), Ok(Some(_))) {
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
