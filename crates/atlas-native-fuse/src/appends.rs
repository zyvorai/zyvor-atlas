// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Writes through handles opened with `O_APPEND`. The offset the kernel gives them comes from a
//! size that another mount may since have outgrown, so they are not placed there: they are kept
//! apart from write-back and sent as appends, which the cluster puts at the file's end.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

/// Appended bytes of one file not yet sent. Locked while they are sent, so a file's appends
/// reach the cluster one at a time and in order.
#[derive(Debug, Default)]
pub struct Pending {
    /// Whole write calls, in order.
    pub data: Vec<u8>,
    /// Where the kernel put the first of them.
    pub at: u64,
}

#[derive(Debug)]
pub struct Appends {
    /// Names this mount to the cluster, which applies each `(writer, seq)` once.
    pub writer: String,
    seq: AtomicU64,
    files: Mutex<HashMap<u64, Arc<Mutex<Pending>>>>,
    /// Where the kernel believes a file with unsent appends ends.
    ends: Mutex<HashMap<u64, u64>>,
    /// Set once the cluster was found unable to append.
    pub warned: AtomicBool,
}

impl Appends {
    pub fn new(writer: String) -> Self {
        Self {
            writer,
            seq: AtomicU64::new(0),
            files: Mutex::default(),
            ends: Mutex::default(),
            warned: AtomicBool::new(false),
        }
    }

    pub fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The pending appends of `ino`.
    pub fn file(&self, ino: u64) -> Option<Arc<Mutex<Pending>>> {
        let mut files = self.files.lock().ok()?;
        Some(files.entry(ino).or_default().clone())
    }

    /// [`Self::file`] of a file that has been appended to.
    pub fn existing(&self, ino: u64) -> Option<Arc<Mutex<Pending>>> {
        self.files.lock().ok()?.get(&ino).cloned()
    }

    /// Every file that has been appended to.
    pub fn inos(&self) -> Vec<u64> {
        self.files
            .lock()
            .map(|f| f.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Forgets `ino` if nothing of it is pending and nobody is using it.
    pub fn tidy(&self, ino: u64) {
        if let Ok(mut files) = self.files.lock() {
            let idle = files.get(&ino).is_some_and(|f| {
                Arc::strong_count(f) == 1 && f.try_lock().is_ok_and(|p| p.data.is_empty())
            });
            if idle {
                files.remove(&ino);
            }
        }
    }

    pub fn grow(&self, ino: u64, end: u64) {
        if let Ok(mut ends) = self.ends.lock() {
            let e = ends.entry(ino).or_default();
            *e = (*e).max(end);
        }
    }

    pub fn sent(&self, ino: u64) {
        if let Ok(mut ends) = self.ends.lock() {
            ends.remove(&ino);
        }
    }

    pub fn end(&self, ino: u64) -> Option<u64> {
        self.ends.lock().ok()?.get(&ino).copied()
    }
}
