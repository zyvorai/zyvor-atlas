// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The read-ahead windows of a mount, and when they must go. A window is a copy of file data, so
//! it is dropped when this mount changes the file, when it is opened (close-to-open), and, under
//! cache leases, when the file's lease is recalled. A window that ended at the end of the file is
//! also dropped once the file is known to be longer: serving it would give a short read, which
//! the kernel fills with zeros up to the size it knows.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::cache::TtlCache;

/// A read-ahead window: its file offset and the bytes read from there.
pub type Window = (u64, Arc<Vec<u8>>);

/// Files whose drops are remembered one by one; beyond this all of them are folded into one.
const MAX_DROPPED: usize = 64 * 1024;

pub struct ReadAhead {
    windows: TtlCache<u64, Window>,
    ttl: Duration,
    /// The size of a full read-ahead: a shorter window ended at the end of the file.
    full: usize,
    seq: u64,
    /// Every file counts as dropped up to here.
    floor: u64,
    dropped: HashMap<u64, u64>,
}

impl ReadAhead {
    pub fn new(ttl: Duration, full: usize) -> Self {
        let ttl = if full > 0 { ttl } else { Duration::ZERO };
        Self {
            windows: TtlCache::new(ttl),
            ttl,
            full,
            seq: 0,
            floor: 0,
            dropped: HashMap::new(),
        }
    }

    pub fn get(&mut self, ino: u64) -> Option<Window> {
        self.windows.get(&ino)
    }

    /// To call before fetching data for [`Self::put`], which takes the mark returned.
    pub fn begin(&self) -> u64 {
        self.seq
    }

    /// Keeps `window` for the TTL, and no longer than `lease` if given, unless `ino` was
    /// dropped since `mark`: the data may predate the reason.
    pub fn put(&mut self, ino: u64, mark: u64, window: Window, lease: Option<Instant>) {
        if self.dropped.get(&ino).copied().unwrap_or(0).max(self.floor) > mark {
            return;
        }
        let mut until = Instant::now() + self.ttl;
        if let Some(lease) = lease {
            until = until.min(lease);
        }
        self.windows.put_until(ino, window, until);
    }

    /// Forgets the window of `ino`, and any being fetched.
    pub fn drop_file(&mut self, ino: u64) {
        self.seq += 1;
        if self.dropped.len() >= MAX_DROPPED && !self.dropped.contains_key(&ino) {
            self.floor = self.seq;
            self.dropped.clear();
        }
        self.dropped.insert(ino, self.seq);
        self.windows.remove(&ino);
    }

    /// The file is `size` bytes long.
    pub fn file_size(&mut self, ino: u64, size: u64) {
        let outgrown = self.windows.get(&ino).is_some_and(|(at, data)| {
            data.len() < self.full && size > at.saturating_add(data.len() as u64)
        });
        if outgrown {
            self.drop_file(ino);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(at: u64, len: usize) -> Window {
        (at, Arc::new(vec![1; len]))
    }

    fn cache() -> ReadAhead {
        ReadAhead::new(Duration::from_secs(60), 100)
    }

    #[test]
    fn a_window_fetched_before_a_drop_is_not_kept() {
        let mut r = cache();
        let mark = r.begin();
        r.drop_file(1);
        r.put(1, mark, window(0, 10), None);
        assert!(r.get(1).is_none());
        // Other files are not affected, nor later fetches.
        r.put(2, mark, window(0, 10), None);
        assert!(r.get(2).is_some());
        r.put(1, r.begin(), window(0, 10), None);
        assert!(r.get(1).is_some());
        r.drop_file(1);
        assert!(r.get(1).is_none());
    }

    #[test]
    fn forgetting_the_drops_forgets_no_drop() {
        let mut r = cache();
        let mark = r.begin();
        for ino in 0..=MAX_DROPPED as u64 {
            r.drop_file(ino);
        }
        assert!(r.dropped.len() <= MAX_DROPPED);
        r.put(0, mark, window(0, 10), None);
        assert!(r.get(0).is_none());
        r.put(0, r.begin(), window(0, 10), None);
        assert!(r.get(0).is_some());
    }

    #[test]
    fn a_window_does_not_outlive_its_lease() {
        let mut r = cache();
        r.put(1, r.begin(), window(0, 10), Some(Instant::now()));
        assert!(r.get(1).is_none());
        r.put(
            1,
            r.begin(),
            window(0, 10),
            Some(Instant::now() + Duration::from_secs(5)),
        );
        assert!(r.get(1).is_some());
    }

    #[test]
    fn a_short_window_goes_once_the_file_is_longer() {
        let mut r = cache();
        r.put(1, r.begin(), window(20, 10), None);
        r.file_size(1, 30);
        r.file_size(1, 5);
        assert!(r.get(1).is_some());
        r.file_size(1, 31);
        assert!(r.get(1).is_none());
        // A full window answers nothing past its end, so a longer file does not matter.
        r.put(1, r.begin(), window(0, 100), None);
        r.file_size(1, 1000);
        assert!(r.get(1).is_some());
    }

    #[test]
    fn no_read_ahead_keeps_nothing() {
        let mut r = ReadAhead::new(Duration::from_secs(60), 0);
        r.put(1, r.begin(), window(0, 0), None);
        assert!(r.get(1).is_none());
    }
}
