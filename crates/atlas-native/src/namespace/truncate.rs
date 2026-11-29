// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! A truncate into an extent as one command, so that no failure leaves the extent shortened
//! under the old size. Without it the same truncate is [`FsOp::InstallFileExtent`] followed by
//! [`FsOp::SetAttr`]; the command does exactly what those two do.

use serde::{Deserialize, Serialize};

use super::{FsId, FsOp, InodeKind, SetAttr};
use crate::{
    acl::{self, Acl},
    metadata::{Catalog, ExtentId, ExtentRef, MetaError},
    raft::CAP_ATOMIC_TRUNCATE,
};

/// Installs `extent`, the cell at `logical_offset` without what lies past the new size, and
/// applies `attr`, whose size is where that extent ends: both or neither.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TruncateExtent {
    pub fs: FsId,
    pub ino: u64,
    pub logical_offset: u64,
    pub extent: ExtentRef,
    pub attr: SetAttr,
    pub now_ns: i64,
}

impl Catalog {
    pub(super) fn truncate_extent(
        &mut self,
        t: &TruncateExtent,
        gc: &mut Vec<ExtentId>,
    ) -> Result<(), MetaError> {
        self.check_truncate_extent(t)?;
        // Neither can refuse anything now.
        self.apply_fs(
            &FsOp::InstallFileExtent {
                fs: t.fs.clone(),
                ino: t.ino,
                logical_offset: t.logical_offset,
                extent: t.extent.clone(),
                // At most the file's size: a truncate does not grow it here.
                size: t.logical_offset + t.extent.len() as u64,
                now_ns: t.now_ns,
                replica: false,
            },
            gc,
        )?;
        self.apply_fs(
            &FsOp::SetAttr {
                fs: t.fs.clone(),
                ino: t.ino,
                attr: t.attr.clone(),
                now_ns: t.now_ns,
            },
            gc,
        )?;
        // The log now holds a command only builds with this capability decode.
        self.features |= CAP_ATOMIC_TRUNCATE;
        Ok(())
    }

    /// Everything either half could refuse, and that the command is the cut of one cell, before
    /// anything changes. Reads the catalog and the command only, never configuration. (A
    /// replica filesystem has already refused it, as any client change.)
    fn check_truncate_extent(&self, t: &TruncateExtent) -> Result<(), MetaError> {
        t.extent.check()?;
        let (at, len) = (t.logical_offset, t.extent.len() as u64);
        let invalid = |what: &str| {
            Err(MetaError::Invalid(format!(
                "truncate of inode {}: the extent at {at} {what}",
                t.ino
            )))
        };
        let end = match at.checked_add(len) {
            Some(end) if len > 0 && t.attr.size == Some(end) => end,
            _ => return invalid("must hold bytes and end at the new size"),
        };
        let inode = self.filesystem(&t.fs)?.inode(t.ino)?;
        let InodeKind::File { extents, .. } = &inode.kind else {
            return Err(MetaError::IsDir(format!(
                "inode {} is not a regular file",
                t.ino
            )));
        };
        let reaches_in = extents.range(..at).next_back().is_some_and(|(start, id)| {
            let covered = self.extents.get(id).map_or(0, |m| m.extent.len() as u64);
            start + covered > at
        });
        // With nothing else starting under it, it is the last extent below the new size, and
        // once its cell's deltas are gone the size change finds none to refuse.
        if reaches_in || extents.range(at..end).any(|(start, _)| *start != at) {
            return invalid("overlaps another");
        }
        self.check_byte_quota(&t.fs, t.ino, &[(at, len)])?;
        if let (Some(_), Some(raw)) = (t.attr.mode, inode.xattrs.get(acl::ACCESS)) {
            Acl::parse(raw)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        metadata::{DeltaItem, DeltaTarget, MetaCommand, ReplicaRef},
        namespace::{FsQuota, NodeType, XattrMode, ROOT_INO},
        raft_snapshot::{Incoming, Outgoing, SnapshotChunk},
        store::{load_checkpoint, CatalogStore, CATALOG_STORE},
    };

    const GRID: u64 = 4096;

    fn extent(id: &str, len: u64, delta: bool) -> ExtentRef {
        ExtentRef {
            id: id.into(),
            logical_offset: 0,
            payload_len: len as usize,
            raw_len: 0,
            checksum: [0; 32],
            content: None,
            replicas: vec![ReplicaRef {
                node_id: "n".into(),
                device_index: 0,
                // Anywhere, as long as no two extents share it.
                offset: id.bytes().fold(0, |h, b| h * 31 + u64::from(b)) * GRID,
            }],
            ec: None,
            created_ms: 0,
            object: None,
            delta,
        }
    }

    fn apply(c: &mut Catalog, op: FsOp) -> Result<Vec<ExtentId>, MetaError> {
        let index = c.applied_index + 1;
        c.apply(1, index, &MetaCommand::Fs { op })
    }

    fn mknode(c: &mut Catalog, fs: &str, name: &str, node_type: NodeType) -> u64 {
        let op = FsOp::Mknode {
            fs: fs.into(),
            parent: ROOT_INO,
            name: name.into(),
            op_id: String::new(),
            node_type,
            target: None,
            rdev: 0,
            mode: 0o644,
            create_mode: None,
            uid: 1,
            gid: 1,
            now_ns: 2,
        };
        apply(c, op).unwrap();
        let f = c.filesystem(fs).unwrap();
        f.lookup(ROOT_INO, name).unwrap()
    }

    fn install(ino: u64, at: u64, id: &str, len: u64) -> FsOp {
        FsOp::InstallFileExtent {
            fs: "f".into(),
            ino,
            logical_offset: at,
            extent: extent(id, len, false),
            size: at + len,
            now_ns: 3,
            replica: false,
        }
    }

    /// An access ACL that says more than the mode: owner, a named user, group, mask, other.
    fn acl_bytes() -> Vec<u8> {
        let mut v = 2u32.to_le_bytes().to_vec();
        let undefined = u32::MAX;
        for (tag, perm, id) in [
            (0x01u16, 6u16, undefined),
            (0x02, 6, 7),
            (0x04, 4, undefined),
            (0x10, 6, undefined),
            (0x20, 4, undefined),
        ] {
            v.extend(tag.to_le_bytes());
            v.extend(perm.to_le_bytes());
            v.extend(id.to_le_bytes());
        }
        v
    }

    /// The inode [`setup`]'s file gets.
    const A: u64 = ROOT_INO + 1;

    fn snapshot(id: &str) -> FsOp {
        FsOp::SnapshotFs {
            id: id.into(),
            fs: "f".into(),
            name: id.into(),
            now_ns: 5,
        }
    }

    /// Builds file `a` of three cells with an access ACL, shared with a snapshot, then a delta
    /// on the second and third cells.
    fn setup() -> Vec<FsOp> {
        let mut ops = vec![
            FsOp::CreateFs {
                fs: "f".into(),
                name: "fs".into(),
                now_ns: 1,
                extent_bytes: Some(GRID),
            },
            FsOp::Mknode {
                fs: "f".into(),
                parent: ROOT_INO,
                name: "a".into(),
                op_id: String::new(),
                node_type: NodeType::File,
                target: None,
                rdev: 0,
                mode: 0o644,
                create_mode: None,
                uid: 1,
                gid: 1,
                now_ns: 2,
            },
        ];
        for (i, id) in ["e0", "e1", "e2"].into_iter().enumerate() {
            ops.push(install(A, i as u64 * GRID, id, GRID));
        }
        ops.push(FsOp::SetXattr {
            fs: "f".into(),
            ino: A,
            name: acl::ACCESS.into(),
            value: acl_bytes(),
            mode: XattrMode::Set,
            now_ns: 4,
        });
        ops.push(snapshot("s"));
        let items = [(GRID, "d1"), (2 * GRID, "d2")]
            .map(|(cell, id)| DeltaItem {
                target: DeltaTarget::File {
                    fs: "f".into(),
                    ino: A,
                },
                cell,
                at: 8,
                extent: extent(id, 16, true),
                now_ns: 6,
            })
            .to_vec();
        ops.push(FsOp::AppendDeltas { items });
        ops
    }

    fn catalog() -> (Catalog, u64) {
        let mut c = Catalog::default();
        for op in setup() {
            apply(&mut c, op).unwrap();
        }
        assert_eq!(c.filesystem("f").unwrap().lookup(ROOT_INO, "a").unwrap(), A);
        (c, A)
    }

    /// Cuts `ino` to 100 bytes into its second cell, changing the mode, owner and mtime too.
    fn cut(ino: u64) -> TruncateExtent {
        TruncateExtent {
            fs: "f".into(),
            ino,
            logical_offset: GRID,
            extent: extent("cut", 100, false),
            attr: SetAttr {
                size: Some(GRID + 100),
                mode: Some(0o600),
                uid: Some(9),
                mtime_ns: Some(77),
                ..SetAttr::default()
            },
            now_ns: 8,
        }
    }

    #[test]
    fn it_does_what_the_install_and_the_setattr_do() {
        let (mut one, a) = catalog();
        let mut two = one.clone();
        let t = cut(a);
        let gc_one = apply(&mut one, FsOp::TruncateExtent(t.clone())).unwrap();
        let mut gc_two = apply(
            &mut two,
            FsOp::InstallFileExtent {
                fs: t.fs.clone(),
                ino: a,
                logical_offset: GRID,
                extent: t.extent.clone(),
                size: GRID + 100,
                now_ns: t.now_ns,
                replica: false,
            },
        )
        .unwrap();
        gc_two.extend(
            apply(
                &mut two,
                FsOp::SetAttr {
                    fs: t.fs,
                    ino: a,
                    attr: t.attr,
                    now_ns: t.now_ns,
                },
            )
            .unwrap(),
        );
        // Both deltas are dead; the cells the snapshot holds are not.
        assert_eq!(gc_one, gc_two);
        assert_eq!(gc_one, ["d1", "d2"]);
        assert_eq!(one.features, two.features | CAP_ATOMIC_TRUNCATE);
        assert_eq!(one.delta_totals, two.delta_totals);
        one.check_delta_invariants().unwrap();
        // Apart from that bit and the index the second command took, the same catalog.
        two.features = one.features;
        two.applied_index = one.applied_index;
        assert_eq!(
            serde_json::to_value(&one).unwrap(),
            serde_json::to_value(&two).unwrap()
        );
        let i = one.filesystem("f").unwrap().inode(a).unwrap();
        assert_eq!((i.size(), i.uid, i.mtime_ns), (GRID + 100, 9, 77));
        assert_eq!(i.mode & 0o700, 0o600);
    }

    #[test]
    fn a_rejected_one_changes_nothing() {
        let (mut c, a) = catalog();
        let dir = mknode(&mut c, "f", "d", NodeType::Dir);
        // A file with no extent yet, so that a cut of it adds bytes the quota has to allow.
        let hole = mknode(&mut c, "f", "hole", NodeType::File);
        let used = c.filesystem("f").unwrap().usage.unwrap().used_bytes;
        let quota = FsQuota {
            max_bytes: Some(used),
            max_inodes: None,
        };
        let set_quota = FsOp::SetQuota {
            fs: "f".into(),
            max_bytes: quota.max_bytes,
            max_inodes: quota.max_inodes,
        };
        apply(&mut c, set_quota).unwrap();
        let replica = FsOp::CreateReplica {
            fs: "r".into(),
            name: "r".into(),
            now_ns: 9,
            extent_bytes: GRID,
        };
        apply(&mut c, replica).unwrap();

        let changed = |f: &dyn Fn(&mut TruncateExtent)| {
            let mut t = cut(a);
            f(&mut t);
            t
        };
        let at = |t: &mut TruncateExtent, at: u64, len: u64| {
            t.logical_offset = at;
            t.extent = extent("cut", len, false);
            t.attr.size = at.checked_add(len);
        };
        type Refusal = fn(&MetaError) -> bool;
        let invalid: Refusal = |e| matches!(e, MetaError::Invalid(_));
        let not_found: Refusal = |e| matches!(e, MetaError::NotFound(_));
        let cases: Vec<(&str, TruncateExtent, Refusal)> = vec![
            (
                "a size past the extent",
                changed(&|t| t.attr.size = Some(GRID + 101)),
                invalid,
            ),
            ("no size", changed(&|t| t.attr.size = None), invalid),
            ("no bytes", changed(&|t| at(t, GRID, 0)), invalid),
            (
                "an end past u64",
                changed(&|t| {
                    at(t, u64::MAX - 1, 100);
                    t.attr.size = Some(98);
                }),
                invalid,
            ),
            (
                "over the next cell",
                changed(&|t| at(t, 0, GRID + 1)),
                invalid,
            ),
            (
                "inside the cell before",
                changed(&|t| at(t, 100, 100)),
                invalid,
            ),
            (
                "a bad extent",
                changed(&|t| t.extent.object = Some("o".into())),
                invalid,
            ),
            ("no filesystem", changed(&|t| t.fs = "g".into()), not_found),
            ("no inode", changed(&|t| t.ino = 999), not_found),
            ("a directory", changed(&|t| t.ino = dir), |e| {
                matches!(e, MetaError::IsDir(_))
            }),
            ("over quota", changed(&|t| t.ino = hole), |e| {
                matches!(e, MetaError::Quota(_))
            }),
            ("a replica", changed(&|t| t.fs = "r".into()), |e| {
                matches!(e, MetaError::ReadOnly(_))
            }),
        ];
        let refused = |c: &mut Catalog, what: &str, t: TruncateExtent, why: Refusal| {
            let before = serde_json::to_value(&*c).unwrap();
            let totals = c.delta_totals;
            let e = apply(c, FsOp::TruncateExtent(t)).unwrap_err();
            assert!(why(&e), "{what}: {e:?}");
            assert_eq!(serde_json::to_value(&*c).unwrap(), before, "{what}");
            assert_eq!(c.delta_totals, totals, "{what}");
        };
        for (what, t, why) in cases {
            refused(&mut c, what, t, why);
        }
        // An access ACL that cannot be read stops the mode change, and so the whole command.
        let inode = c.fs_mut("f").unwrap().inode_mut(a).unwrap();
        inode.xattrs.insert(acl::ACCESS.into(), vec![1, 2, 3]);
        refused(&mut c, "a bad ACL", cut(a), |_| true);
        // Without a mode change the ACL is not read, as with the two commands.
        let mut t = cut(a);
        t.attr.mode = None;
        apply(&mut c, FsOp::TruncateExtent(t)).unwrap();
        c.check_delta_invariants().unwrap();
    }

    /// What replicas must agree on: everything but where in the log they are.
    fn state(c: &Catalog) -> serde_json::Value {
        let mut v = serde_json::to_value(c).unwrap();
        v["applied_index"] = serde_json::Value::Null;
        v["current_term"] = serde_json::Value::Null;
        v
    }

    #[test]
    fn replay_reload_and_snapshot_transfer_reach_the_same_state() {
        let mut ops = setup();
        let cut_at = ops.len();
        ops.push(FsOp::TruncateExtent(cut(A)));
        // A refused one in the log is refused again on every replay.
        let mut refused = cut(A);
        refused.ino = 999;
        ops.push(FsOp::TruncateExtent(refused));
        ops.push(snapshot("t"));
        let mut again = cut(A);
        again.logical_offset = 0;
        again.extent = extent("again", 10, false);
        again.attr.size = Some(10);
        ops.push(FsOp::TruncateExtent(again));
        let log: Vec<MetaCommand> = ops.into_iter().map(|op| MetaCommand::Fs { op }).collect();
        // Through the log's encoding, as a replay reads it.
        let log: Vec<MetaCommand> = log
            .iter()
            .map(|c| serde_json::from_slice(&serde_json::to_vec(c).unwrap()).unwrap())
            .collect();
        let run = |c: &mut Catalog, i: usize| {
            let r = c.apply_committed(1, i as u64 + 1, &log[i]);
            assert_eq!(r.is_err(), i == cut_at + 1, "command {i}: {r:?}");
        };
        let mut straight = Catalog::default();
        (0..log.len()).for_each(|i| run(&mut straight, i));
        straight.check_delta_invariants().unwrap();
        assert_eq!(straight.features, CAP_ATOMIC_TRUNCATE);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CATALOG_STORE);
        let mut store = CatalogStore::open(&path).unwrap();
        let mut reloaded = Catalog::default();
        for i in 0..log.len() {
            run(&mut reloaded, i);
            store.checkpoint(&mut reloaded).unwrap();
            drop(reloaded);
            drop(store);
            store = CatalogStore::open(&path).unwrap();
            reloaded = load_checkpoint(dir.path(), &store).unwrap();
        }
        assert_eq!(state(&reloaded), state(&straight));
        assert_eq!(reloaded.delta_totals, straight.delta_totals);

        // A follower that gets a snapshot from before or after the first cut and replays the
        // rest.
        for half in [cut_at, cut_at + 1] {
            let mut leader = Catalog::default();
            (0..half).for_each(|i| run(&mut leader, i));
            let follower = tempfile::tempdir().unwrap();
            let wire = |o: &Outgoing| -> SnapshotChunk {
                serde_json::from_slice(&serde_json::to_vec(&o.chunk).unwrap()).unwrap()
            };
            let mut out = Outgoing::start(leader.clone(), 0);
            let SnapshotChunk::Header { catalog } = wire(&out) else {
                panic!("a transfer starts with the header");
            };
            let mut inc = Incoming::start(follower.path(), out.index, *catalog).unwrap();
            loop {
                out.advance(0).unwrap();
                if out.is_done() {
                    break;
                }
                inc.stage(wire(&out)).unwrap();
            }
            let path = follower.path().join(CATALOG_STORE);
            std::fs::rename(inc.finish(), &path).unwrap();
            let store = CatalogStore::open(&path).unwrap();
            let mut installed = load_checkpoint(follower.path(), &store).unwrap();
            assert_eq!(installed.features, leader.features);
            (half..log.len()).for_each(|i| run(&mut installed, i));
            installed.check_delta_invariants().unwrap();
            assert_eq!(state(&installed), state(&straight));
        }
    }

    #[test]
    fn it_is_a_command_older_builds_do_not_know() {
        let (_, a) = catalog();
        let op = FsOp::TruncateExtent(cut(a));
        let text = serde_json::to_string(&op).unwrap();
        assert!(text.contains(r#""op":"truncate_extent""#), "{text}");
        assert_eq!(serde_json::from_str::<FsOp>(&text).unwrap(), op);
    }
}
