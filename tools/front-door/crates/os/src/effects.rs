//! Process-wide counts of what a command did to the host, so a command that has
//! nothing to do can be held to doing nothing by count rather than by time.
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static SPAWNS: AtomicU64 = AtomicU64::new(0);
static SYNCS: AtomicU64 = AtomicU64::new(0);
static WRITE_LOCKS: AtomicU64 = AtomicU64::new(0);

/// Counts since this process started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effects {
    /// Child processes started.
    #[serde(default)]
    pub spawns: u64,
    /// Durable file or directory syncs requested.
    #[serde(default)]
    pub syncs: u64,
    /// Exclusive advisory locks requested.
    #[serde(default)]
    pub write_locks: u64,
}

impl Effects {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

pub fn read() -> Effects {
    Effects {
        spawns: SPAWNS.load(Relaxed),
        syncs: SYNCS.load(Relaxed),
        write_locks: WRITE_LOCKS.load(Relaxed),
    }
}

/// CPU milliseconds this process and its finished children have used.
pub fn cpu_millis() -> u64 {
    crate::sys::resources::cpu_millis()
}

pub(crate) fn spawned() {
    SPAWNS.fetch_add(1, Relaxed);
}

pub(crate) fn synced() {
    SYNCS.fetch_add(1, Relaxed);
}

pub(crate) fn write_locked() {
    WRITE_LOCKS.fetch_add(1, Relaxed);
}
