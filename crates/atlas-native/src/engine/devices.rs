// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Which of a node's devices are offered writes, and which refuse them. A node's devices share
//! its failure domain, so a replica may go to any one of them: a device that fails is passed
//! over without giving up the node's others. How many replicas a write needs, and that each is
//! on a different node, does not change.

use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use super::{NativeEngine, NativeError, NodeRuntime};
use crate::device::BlockStore;

#[derive(Debug, Default)]
pub(super) struct DeviceHealth(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// Not offered writes before this: a request to it failed.
    down_until: Option<Instant>,
    /// The write that last backed it off lacked room.
    no_room: bool,
    /// It reported that it refuses writes until its node restarts, and since when. Only its own
    /// later report clears this.
    failed_since: Option<Instant>,
}

impl DeviceHealth {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn offered(&self) -> bool {
        self.lock().offered()
    }

    /// Forgets what was held against the device, for one accepted back.
    pub(super) fn clear(&self) {
        *self.lock() = State::default();
    }
}

impl State {
    fn offered(&self) -> bool {
        self.down_until.is_none_or(|t| Instant::now() >= t)
    }

    /// Backs off for a reason other than a failed write. One still running keeps its reason.
    fn back_off(&mut self, retry_after: Duration) {
        if self.offered() {
            self.no_room = false;
        }
        self.down_until = Some(Instant::now() + retry_after);
    }
}

/// Whether `e` says that `device`'s node could not be reached, rather than that the device
/// failed a request the node answered. A local device has no node to lose.
pub(super) fn node_unreachable(device: &dyn BlockStore, e: &NativeError) -> bool {
    device.endpoint().is_some() && matches!(e, NativeError::Io(_))
}

impl NativeEngine {
    pub(super) fn has_offered_device(&self, node: &NodeRuntime) -> bool {
        self.offered_devices(node).0
    }

    /// Whether any device of `node` is offered writes, and whether one that is not was backed
    /// off for lack of room.
    pub(super) fn offered_devices(&self, node: &NodeRuntime) -> (bool, bool) {
        node.device_health
            .iter()
            .fold((false, false), |(any, full), d| {
                let state = d.lock();
                let offered = state.offered();
                (any || offered, full || (!offered && state.no_room))
            })
    }

    /// Whether device `i` of `node` is backed off for lack of room.
    pub(super) fn device_lacked_room(&self, node: &NodeRuntime, i: usize) -> bool {
        let state = node.device_health[i].lock();
        !state.offered() && state.no_room
    }

    /// `node`'s device indexes in the order to try them for one write: round-robin.
    pub(super) fn device_order(&self, node: &NodeRuntime) -> impl Iterator<Item = usize> {
        let n = node.devices.len();
        let start = node.next_device.fetch_add(1, Ordering::Relaxed) % n;
        (0..n).map(move |k| (start + k) % n)
    }

    /// Whether to offer device `i` a write: it is not backed off, and if it refused writes
    /// before, it says that it no longer does. An error means its node could not be reached to
    /// ask.
    pub(super) fn device_usable(&self, node: &NodeRuntime, i: usize) -> Result<bool, NativeError> {
        let health = &node.device_health[i];
        if !health.offered() {
            return Ok(false);
        }
        if health.lock().failed_since.is_none() {
            return Ok(true);
        }
        match self.probe_device(node, i) {
            Ok(failed) => Ok(!failed),
            Err(e) if node_unreachable(node.devices[i].as_ref(), &e) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// The next device of `node` to offer a write in `term`, if any. An error means that this
    /// engine could not tell, not that the node has no device to offer.
    pub(super) fn next_device(
        &self,
        node: &NodeRuntime,
        term: u64,
    ) -> Result<Option<usize>, NativeError> {
        self.learn_space(term)?;
        Ok(self.device_order(node).find(|&i| {
            matches!(self.device_usable(node, i), Ok(true))
                && matches!(self.holds_space(node, i, term), Ok(true))
        }))
    }

    fn back_off(&self, node: &NodeRuntime, i: usize) {
        node.device_health[i]
            .lock()
            .back_off(self.cfg.node_retry_after);
    }

    /// Asks device `i` whether it refuses writes until reopened, and records the answer.
    pub(super) fn probe_device(&self, node: &NodeRuntime, i: usize) -> Result<bool, NativeError> {
        match node.devices[i].probe() {
            Ok(Some(cause)) => {
                let newly = {
                    let mut state = node.device_health[i].lock();
                    state.back_off(self.cfg.node_retry_after);
                    let newly = state.failed_since.is_none();
                    state.failed_since.get_or_insert_with(Instant::now);
                    newly
                };
                if newly {
                    crate::log_line!(
                        "atlas-native: node {} device {i} refuses writes: {cause}",
                        node.spec.id
                    );
                }
                Ok(true)
            }
            Ok(None) => {
                node.device_health[i].lock().failed_since = None;
                self.recheck_space(node, i)?;
                Ok(self.space_lost_since(node, i).is_some())
            }
            Err(e) => {
                // A node that cannot be reached is the node's state, not the device's.
                if !node_unreachable(node.devices[i].as_ref(), &e) {
                    self.back_off(node, i);
                }
                Err(e)
            }
        }
    }

    /// Probes each device of `node`. False if none answered, or the node could not be reached
    /// about its first one. (Not about a later one: a node too old to serve several devices
    /// closes the connection on being asked, and is otherwise fine.)
    pub(super) fn probe_node_devices(&self, node: &NodeRuntime) -> bool {
        let mut answered = false;
        for (i, device) in node.devices.iter().enumerate() {
            match self.probe_device(node, i) {
                Ok(_) => answered = true,
                Err(e) if i == 0 && node_unreachable(device.as_ref(), &e) => {
                    node.health.set_full(false);
                    return false;
                }
                Err(_) => {}
            }
        }
        answered
    }

    /// A write to device `i`, which its node answered, failed; `no_room` if for lack of space.
    pub(super) fn device_write_failed(&self, node: &NodeRuntime, i: usize, no_room: bool) {
        {
            let mut state = node.device_health[i].lock();
            state.back_off(self.cfg.node_retry_after);
            state.no_room = no_room;
        }
        // All of this before the probe: another write succeeding meanwhile then clears the
        // back-off and its reason together, never one of the two.
        if node.devices.len() == 1 {
            self.back_off_node(node, Some(no_room));
        } else {
            node.health.set_full(no_room);
            node.health.failures.fetch_add(1, Ordering::Relaxed);
        }
        // The answer is recorded; an unanswered question leaves the back-off.
        let _ = self.probe_device(node, i);
    }

    /// A read from device `i` failed. A node that cannot be reached, or whose only device this
    /// is, is backed off; one device failing leaves the node's others in use.
    pub(super) fn read_failed(&self, node: &NodeRuntime, i: usize, e: &NativeError) {
        if node.devices.len() == 1 || node_unreachable(node.devices[i].as_ref(), e) {
            self.mark_down(node);
        } else {
            node.health.failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A client writing directly reported that its writes to `node` failed. It was given the
    /// devices `leased`: if one of several now refuses writes, only that one is set aside.
    /// Otherwise the node is backed off.
    pub(super) fn client_write_failed(&self, node: &NodeRuntime, leased: &BTreeSet<usize>) {
        let mut refusing = false;
        // A node with one device is backed off whatever it would answer, so it is not asked;
        // and one that cannot be reached is asked once, as the commit waits for it.
        if node.devices.len() > 1 {
            for &i in leased.iter().filter(|i| **i < node.devices.len()) {
                match self.probe_device(node, i) {
                    Ok(failed) => refusing |= failed,
                    Err(e) if node_unreachable(node.devices[i].as_ref(), &e) => break,
                    Err(_) => {}
                }
            }
        }
        if refusing {
            node.health.failures.fetch_add(1, Ordering::Relaxed);
        } else {
            self.mark_down(node);
        }
    }

    /// Since when device `i` of `node` has taken no writes and its parts want moving: it
    /// refuses them, or it lost space and awaits being rejoined.
    fn unwritable_since(&self, node: &NodeRuntime, i: usize) -> Option<Instant> {
        let refusing = node
            .device_health
            .get(i)
            .and_then(|d| d.lock().failed_since);
        refusing.or_else(|| self.space_lost_since(node, i))
    }

    pub(super) fn is_failed(&self, node: &NodeRuntime, i: usize) -> bool {
        self.unwritable_since(node, i).is_some()
    }

    pub(super) fn known_failed(&self, node: &NodeRuntime) -> Vec<usize> {
        (0..node.devices.len())
            .filter(|&i| self.is_failed(node, i))
            .collect()
    }

    /// Asks every device of every node not backed off whether it refuses writes, in parallel
    /// across nodes.
    pub fn probe_devices(&self) {
        std::thread::scope(|s| {
            for n in self.nodes.iter().filter(|n| self.is_up(n)) {
                s.spawn(move || self.probe_node_devices(n));
            }
        });
    }

    /// Devices known to have taken no writes for at least `after` (they refuse them, or lost
    /// space), as `(node id, index)`.
    pub fn failed_devices(&self, after: Duration) -> BTreeSet<(String, usize)> {
        let now = Instant::now();
        self.nodes
            .iter()
            .flat_map(|n| {
                (0..n.devices.len())
                    .filter(move |&i| {
                        self.unwritable_since(n, i)
                            .is_some_and(|t| now.duration_since(t) >= after)
                    })
                    .map(move |i| (n.spec.id.clone(), i))
            })
            .collect()
    }
}
