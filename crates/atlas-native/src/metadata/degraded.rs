// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Adding copies to an extent that was committed with fewer than configured.

use super::{Catalog, MetaError, ReplicaRef};
use crate::raft::CAP_DEGRADED_WRITES;

impl Catalog {
    /// Applies [`super::MetaCommand::AddReplica`]. A refused one changes nothing.
    pub(super) fn add_replica(&mut self, id: &str, new: &ReplicaRef) -> Result<(), MetaError> {
        let e = self
            .extents
            .get(id)
            .ok_or_else(|| MetaError::NotFound(id.to_string()))?;
        let invalid = |why: &str| Err(MetaError::Invalid(format!("extent {id} {why}")));
        if e.tombstoned || e.refs == 0 {
            return invalid("is no longer referenced");
        }
        if e.extent.ec.is_some() || e.extent.object.is_some() || e.extent.replicas.is_empty() {
            return invalid("is not stored as plain replicas");
        }
        if e.extent.replicas.iter().any(|r| r.node_id == new.node_id) {
            return invalid("already has a replica on that node");
        }
        let (len, delta) = (e.extent.stored_len(), e.extent.delta);
        if let Some(e) = self.extents.get_mut(id) {
            e.extent.replicas.push(new.clone());
        }
        self.free
            .reserve(&new.node_id, new.device_index, new.offset, len);
        if delta {
            self.delta_totals.pending_bytes += len;
        }
        self.features |= CAP_DEGRADED_WRITES;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        metadata::{Catalog, ExtentRef, MetaCommand, ReplicaRef},
        raft::CAP_DEGRADED_WRITES,
    };

    fn replica(node: &str, offset: u64) -> ReplicaRef {
        ReplicaRef {
            node_id: node.into(),
            device_index: 0,
            offset,
        }
    }

    /// A volume holding one extent `x` with copies on `a` and `b`.
    fn catalog() -> Catalog {
        let mut c = Catalog::default();
        let commands = [
            MetaCommand::CreateVolume {
                id: "v".into(),
                name: "v".into(),
                size_bytes: 4096,
            },
            MetaCommand::InstallExtent {
                volume_id: "v".into(),
                logical_offset: 0,
                extent: ExtentRef {
                    id: "x".into(),
                    logical_offset: 0,
                    payload_len: 4096,
                    raw_len: 0,
                    checksum: [0; 32],
                    content: None,
                    replicas: vec![replica("a", 0), replica("b", 0)],
                    ec: None,
                    created_ms: 0,
                    object: None,
                    delta: false,
                },
            },
        ];
        for (i, cmd) in commands.iter().enumerate() {
            c.apply(1, i as u64 + 1, cmd).unwrap();
        }
        c
    }

    fn add(id: &str, node: &str) -> MetaCommand {
        MetaCommand::AddReplica {
            extent_id: id.into(),
            new: replica(node, 8192),
        }
    }

    #[test]
    fn it_adds_a_copy_and_records_the_capability() {
        let mut c = catalog();
        c.apply(1, 3, &add("x", "c")).unwrap();
        assert_eq!(c.extents["x"].extent.replicas.len(), 3);
        assert_ne!(c.features & CAP_DEGRADED_WRITES, 0);
    }

    #[test]
    fn a_refused_one_changes_nothing() {
        let c = catalog();
        for cmd in [add("y", "c"), add("x", "a")] {
            let mut after = c.clone();
            assert!(after.apply(1, 3, &cmd).is_err(), "{cmd:?}");
            assert_eq!(after.extents["x"].extent.replicas.len(), 2);
            assert_eq!(after.features, 0);
            assert_eq!(
                serde_json::to_value(&after.free).unwrap(),
                serde_json::to_value(&c.free).unwrap()
            );
        }
    }

    #[test]
    fn older_builds_do_not_know_the_commands() {
        for (cmd, tag) in [
            (MetaCommand::AllowDegradedWrites, "allow_degraded_writes"),
            (add("x", "c"), "add_replica"),
        ] {
            assert_eq!(serde_json::to_value(&cmd).unwrap()["type"], tag);
        }
    }
}
