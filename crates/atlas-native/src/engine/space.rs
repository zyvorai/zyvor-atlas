// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Devices that lost space: a replaced, wiped or cut short disk.
//!
//! A device never shrinks, and the catalog only refers to space that was durably written, so one
//! that is shorter than what the catalog refers to (its replicas and its free ranges) is not the
//! device that space was written to. Appending to it would hand out offsets the catalog already
//! uses, and its free ranges lie past its end. Such a device is offered no writes until an
//! operator accepts it ([`NativeEngine::rejoin_device`]): it may as well be a disk that failed
//! to mount, with the data still on it.
//!
//! It is noticed before the first write to a device in a term, by any append that lands below
//! what the catalog used, and by the periodic device probes. What was found is held in memory
//! for the term; a new leader looks again.
//!
//! The check is of the length alone, and each metadata group knows only its own space: with
//! several groups, one that referred to nothing on the device may lengthen it again before
//! another looks. Reads never depend on any of this, as every replica is checked against its
//! checksum.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{atomic::Ordering, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use super::{NativeEngine, NativeError, NodeRuntime, RepairStats};

type DeviceKey = (String, usize);

#[derive(Debug, Default)]
pub(super) struct Space(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// The term the rest was learnt in.
    term: Option<u64>,
    /// How far into each device the catalog referred when the term was first seen, and what
    /// this engine appended since.
    end: BTreeMap<DeviceKey, u64>,
    /// Devices whose length was found to cover `end`.
    checked: BTreeSet<DeviceKey>,
    /// Devices found shorter, and since when.
    lost: BTreeMap<DeviceKey, Instant>,
}

impl Space {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What [`NativeEngine::rejoin_device`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Rejoin {
    /// The device's length when asked.
    pub length_before: u64,
    pub length: u64,
    /// The extents with a part on the device, checked and rebuilt where it no longer read back.
    pub repair: RepairStats,
}

fn key(node: &NodeRuntime, i: usize) -> DeviceKey {
    (node.spec.id.clone(), i)
}

impl NativeEngine {
    /// How far into each device the catalog refers.
    fn catalog_ends(&self) -> Result<BTreeMap<DeviceKey, u64>, NativeError> {
        self.with_catalog(|c| {
            let mut ends: BTreeMap<(&str, usize), u64> = BTreeMap::new();
            let mut note = |node, device, end: u64| {
                let at = ends.entry((node, device)).or_default();
                *at = (*at).max(end);
            };
            for m in c.extents.values() {
                let len = m.extent.stored_len();
                for r in &m.extent.replicas {
                    note(
                        r.node_id.as_str(),
                        r.device_index,
                        r.offset.saturating_add(len),
                    );
                }
            }
            for f in c.free.ranges() {
                note(
                    f.node_id.as_str(),
                    f.device_index,
                    f.offset.saturating_add(f.len),
                );
            }
            ends.into_iter()
                .map(|((n, d), end)| ((n.to_string(), d), end))
                .collect()
        })
    }

    /// How far into device `i` of `node_id` this replica's catalog refers.
    pub fn device_end(&self, node_id: &str, i: usize) -> Result<u64, NativeError> {
        Ok(self
            .catalog_ends()?
            .get(&(node_id.to_string(), i))
            .copied()
            .unwrap_or(0))
    }

    /// The state for `term`, learnt afresh if it is a new one.
    fn space_in(&self, term: u64) -> Result<MutexGuard<'_, State>, NativeError> {
        let known = |s: &State| s.term.is_some_and(|t| term <= t);
        let s = self.space.lock();
        if known(&s) {
            return Ok(s);
        }
        // Not under the lock: callers of the rest may hold the catalog's.
        drop(s);
        let ends = self.catalog_ends()?;
        let mut s = self.space.lock();
        if !known(&s) {
            s.end = ends;
            s.checked.clear();
            s.lost.clear();
            s.term = Some(term);
        }
        Ok(s)
    }

    /// Learns what the devices should hold, if `term` is new.
    pub(super) fn learn_space(&self, term: u64) -> Result<(), NativeError> {
        self.space_in(term).map(drop)
    }

    fn mark_space_lost(&self, s: &mut State, node: &NodeRuntime, i: usize, found: u64) {
        let k = key(node, i);
        let need = s.end.get(&k).copied().unwrap_or(0);
        if s.lost.insert(k.clone(), Instant::now()).is_none() {
            crate::log_line!(
                "atlas-native: node {} device {i} is shorter than what is stored on it \
                 ({found} bytes where {need} are referred to): it was replaced, wiped or cut \
                 short. It gets no writes until it is rejoined \
                 (POST /v1/data-nodes/{}/devices/{i}/rejoin, docs/NATIVE_NODE.md)",
                node.spec.id,
                node.spec.id
            );
        }
        s.checked.remove(&k);
    }

    /// Whether device `i` of `node` still has the space the catalog refers to, asking it once a
    /// term. A device that reports itself failed is left to the handling of failures.
    pub(super) fn holds_space(
        &self,
        node: &NodeRuntime,
        i: usize,
        term: u64,
    ) -> Result<bool, NativeError> {
        let k = key(node, i);
        let need = {
            let s = self.space_in(term)?;
            if s.lost.contains_key(&k) {
                return Ok(false);
            }
            if s.checked.contains(&k) {
                return Ok(true);
            }
            s.end.get(&k).copied().unwrap_or(0)
        };
        let device = &node.devices[i];
        let found = if need == 0 {
            0
        } else {
            if device.probe()?.is_some() {
                return Ok(true);
            }
            device.len()?
        };
        let mut s = self.space.lock();
        if found < need {
            self.mark_space_lost(&mut s, node, i, found);
            return Ok(false);
        }
        s.checked.insert(k);
        Ok(true)
    }

    /// Where the next append to device `i` of `node` cannot land below. Taken before the append.
    pub(super) fn space_floor(&self, node: &NodeRuntime, i: usize) -> u64 {
        self.space
            .lock()
            .end
            .get(&key(node, i))
            .copied()
            .unwrap_or(0)
    }

    /// Records that an append of `len` bytes, asked for when the floor was `floor`, landed at
    /// `offset`. False if that is space already in use, so the append must not be used.
    pub(super) fn appended(
        &self,
        node: &NodeRuntime,
        i: usize,
        floor: u64,
        offset: u64,
        len: u64,
    ) -> bool {
        let mut s = self.space.lock();
        if offset < floor {
            self.mark_space_lost(&mut s, node, i, offset);
            return false;
        }
        let at = s.end.entry(key(node, i)).or_default();
        *at = (*at).max(offset.saturating_add(len));
        true
    }

    /// Looks again at the length of device `i`, if this engine has learnt what it should be.
    pub(super) fn recheck_space(&self, node: &NodeRuntime, i: usize) -> Result<(), NativeError> {
        let need = {
            let s = self.space.lock();
            match s.end.get(&key(node, i)) {
                Some(need) => *need,
                None => return Ok(()),
            }
        };
        let found = node.devices[i].len()?;
        if found < need {
            self.mark_space_lost(&mut self.space.lock(), node, i, found);
        }
        Ok(())
    }

    /// Since when device `i` of `node` is known to have lost space.
    pub(super) fn space_lost_since(&self, node: &NodeRuntime, i: usize) -> Option<Instant> {
        self.space.lock().lost.get(&key(node, i)).copied()
    }

    /// The devices of `node` awaiting [`Self::rejoin_device`].
    pub(super) fn awaiting_rejoin(&self, node: &NodeRuntime) -> Vec<usize> {
        (0..node.devices.len())
            .filter(|&i| self.space_lost_since(node, i).is_some())
            .collect()
    }

    /// Accepts a device that lost space: lengthens it past everything the catalog refers to
    /// (and `at_least`), so that nothing stored later shares space with what was lost, offers it
    /// writes again, and rebuilds the extents with a part on it. Nothing on it is trusted: what
    /// is added reads as zeros, and every replica is still checked against its checksum.
    ///
    /// This is for an operator who knows the old contents are gone. On a device that lost
    /// nothing it changes nothing. Leader only.
    pub fn rejoin_device(
        &self,
        node_id: &str,
        i: usize,
        at_least: u64,
    ) -> Result<Rejoin, NativeError> {
        let fence = self.write_fence()?;
        let node = self.node(node_id)?;
        let Some(device) = node.devices.get(i) else {
            return Err(NativeError::NotFound(format!(
                "device {i} of data node {node_id}"
            )));
        };
        let _repair = self
            .repair_lock
            .lock()
            .map_err(|_| NativeError::Poisoned("repair"))?;
        if let Some(cause) = device.probe()? {
            return Err(NativeError::Invalid(format!(
                "device {i} of {node_id} refuses writes: {cause}"
            )));
        }
        let k = key(node, i);
        let need = self.device_end(node_id, i)?.max(at_least);
        let need = need.max(self.space_in(fence)?.end.get(&k).copied().unwrap_or(0));
        let length_before = device.len()?;
        if length_before < need {
            device.extend(fence, need)?;
        }
        let length = device.len()?;
        if length < need {
            return Err(NativeError::Remote(format!(
                "device {i} of {node_id} is {length} bytes after being lengthened to {need}"
            )));
        }
        {
            let mut s = self.space.lock();
            s.lost.remove(&k);
            s.checked.insert(k.clone());
            let at = s.end.entry(k).or_default();
            *at = (*at).max(need);
        }
        node.device_health[i].clear();
        self.wrote(node);
        node.health.failures.store(0, Ordering::Relaxed);
        crate::log_line!(
            "atlas-native: node {node_id} device {i} rejoined, {length_before} -> {length} bytes"
        );
        let ids: Vec<String> = self.with_catalog(|c| {
            c.extents
                .values()
                .filter(|m| {
                    m.extent
                        .replicas
                        .iter()
                        .any(|r| r.node_id == node_id && r.device_index == i)
                })
                .map(|m| m.extent.id.clone())
                .collect()
        })?;
        let failed = self.failed_devices(Duration::ZERO);
        let mut repair = RepairStats::default();
        for id in ids {
            self.repair_extent_with(&id, &BTreeSet::new(), &failed, fence, &mut repair)?;
        }
        Ok(Rejoin {
            length_before,
            length,
            repair,
        })
    }
}
