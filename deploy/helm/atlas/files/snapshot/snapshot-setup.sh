#!/bin/sh
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Create the Kubernetes snapshot pieces that are missing: VolumeSnapshot and VolumeGroupSnapshot CRDs,
# snapshot-controller, VolumeSnapshotClasses and VolumeGroupSnapshotClasses. Only ever `create`s: nothing existing is applied over, patched or deleted.
# Used by the Helm hook Job, scripts/deploy-ceph-gateway-remote.sh and deploy/rook-ceph-lab/up.sh.
#
# Env:
#   KUBECTL              command to run (default: kubectl)
#   SNAPSHOT_CONTROLLER  auto (default: install unless one is found) | install | skip
#   CONTROLLER_IMAGE     snapshot-controller image (for mirrors / air-gapped clusters)
#   ROOK_NAMESPACE       Rook namespace; empty skips the Ceph classes
#   RBD_CLASS            class name for Ceph RBD (default zyvor-rbd-snapclass, what Atlas asks for)
#   CEPHFS_CLASS         class name for CephFS (default zyvor-cephfs-snapclass)
#   NATIVE_CLASS         class name for native.atlas.zyvor.ai; empty skips it
#   GROUP_SNAPSHOTS      skip (default) | auto: opt in to VolumeGroupSnapshot CRDs and classes. Rook turns
#                        group snapshots on in its CSI sidecars once the CRDs exist, and a sidecar older
#                        than them then stops handling every snapshot. With skip, a controller installed
#                        here runs with the feature off. auto is refused (as skip, with a warning) while a
#                        Ceph CSI provisioner runs a csi-snapshotter older than v8.4 or of unreadable version
#   RBD_GROUP_CLASS      group class for Ceph RBD (default zyvor-rbd-groupsnapclass)
#   CEPHFS_GROUP_CLASS   group class for CephFS (default zyvor-cephfs-groupsnapclass)
#   RBD_GROUP_POOL       RBD pool of the group class; empty takes the one the StorageClasses name
#   CEPHFS_GROUP_FSNAME  CephFS filesystem of the group class; empty likewise
set -eu

KUBECTL="${KUBECTL:-kubectl}"
MODE="${SNAPSHOT_CONTROLLER:-auto}"
IMAGE="${CONTROLLER_IMAGE:-registry.k8s.io/sig-storage/snapshot-controller:v8.7.0}"
ROOK_NAMESPACE="${ROOK_NAMESPACE:-}"
RBD_CLASS="${RBD_CLASS:-zyvor-rbd-snapclass}"
CEPHFS_CLASS="${CEPHFS_CLASS:-zyvor-cephfs-snapclass}"
NATIVE_CLASS="${NATIVE_CLASS:-}"
GROUPS_MODE="${GROUP_SNAPSHOTS:-skip}"
RBD_GROUP_CLASS="${RBD_GROUP_CLASS:-zyvor-rbd-groupsnapclass}"
CEPHFS_GROUP_CLASS="${CEPHFS_GROUP_CLASS:-zyvor-cephfs-groupsnapclass}"
RBD_GROUP_POOL="${RBD_GROUP_POOL:-}"
CEPHFS_GROUP_FSNAME="${CEPHFS_GROUP_FSNAME:-}"
DIR="${SNAP_DIR:-$(dirname "$0")}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
WARNINGS=0

case "$MODE" in auto | install | skip) ;; *) echo "SNAPSHOT_CONTROLLER must be auto, install or skip" >&2; exit 2 ;; esac
case "$GROUPS_MODE" in auto | skip) ;; *) echo "GROUP_SNAPSHOTS must be auto or skip" >&2; exit 2 ;; esac
# Cleared when the group API cannot be used; a controller installed here then runs with it off.
GROUPS_OK=1
[ "$GROUPS_MODE" != skip ] || GROUPS_OK=""

info() { echo "snapshot-setup: $*"; }
warn() { WARNINGS=$((WARNINGS + 1)); echo "snapshot-setup: WARNING: $*"; }

# `kubectl create` that treats "already exists" as success and every other error as failure.
create() {
  if $KUBECTL create -f "$1" >"$TMP/out" 2>"$TMP/err"; then
    cat "$TMP/out"
    return 0
  fi
  cat "$TMP/out"
  if [ ! -s "$TMP/err" ] || grep -v '(AlreadyExists)' "$TMP/err" | grep -q .; then
    cat "$TMP/err" >&2
    return 1
  fi
  info "some objects already existed and were left as they are"
}

# 0. Sidecar guard. The group CRDs make Rook turn group snapshots on in its csi-snapshotter sidecars.
# v8.0-v8.1 then watch v1alpha1 and v8.2-v8.3 v1beta1, neither of which these CRDs store, and stop
# handling every snapshot. v8.4 is the first that reads the stored v1beta2. Every namespace is read:
# the CRDs are cluster-wide.
if [ -n "$GROUPS_OK" ]; then
  sidecars="$($KUBECTL get deployments -A -o jsonpath='{range .items[*]}{.metadata.namespace}{"/"}{.metadata.name}{" "}{.spec.template.spec.containers[?(@.name=="csi-snapshotter")].image}{"\n"}{end}')"
  old="$(printf '%s\n' "$sidecars" |
    grep -E '/[^ ]*(rbd\.csi\.ceph\.com-ctrlplugin|cephfs\.csi\.ceph\.com-ctrlplugin|csi-rbdplugin-provisioner|csi-cephfsplugin-provisioner)[^ /]* [^ ]' |
    grep -Ev ':v(8\.([4-9]|[1-9][0-9])|9|[1-9][0-9])\.[^/]*$' | tr '\n' ';' || true)"
  if [ -n "$old" ]; then
    GROUPS_OK=""
    warn "volume group snapshots NOT set up: csi-snapshotter older than v8.4, or of unreadable version, in: ${old%;}. Upgrade Rook first (docs/SNAPSHOTS.md). If the group CRDs already exist, keep CSI_ENABLE_VOLUME_GROUP_SNAPSHOT \"false\" in rook-ceph-operator-config."
  fi
fi

# 1. CRDs
# crd GROUP KIND: create it if missing; fails when the one in the cluster does not serve v1.
crd() {
  # Called on the left of `||`, where `set -e` is off: every failure has to exit by hand.
  name="$2.$1"
  # An assignment of its own, so a failed lookup stops the script instead of reading as "missing".
  found="$($KUBECTL get crd "$name" --ignore-not-found -o name)" || exit 1
  served=" v1 "
  if [ -z "$found" ]; then
    create "$DIR/$1_$2.yaml" || exit 1
  else
    served=" $($KUBECTL get crd "$name" -o jsonpath='{range .spec.versions[?(@.served==true)]}{.name} {end}') " || exit 1
    info "CRD $name exists (serves:${served% }); left as it is"
  fi
  $KUBECTL wait --for=condition=Established "crd/$name" --timeout=60s >/dev/null || exit 1
  case "$served" in *" v1 "*) return 0 ;; esac
  warn "CRD $name does not serve v1; upgrade it (Atlas will not)"
  return 1
}

for kind in volumesnapshotclasses volumesnapshotcontents volumesnapshots; do
  # A CRD without v1 is only warned about.
  crd snapshot.storage.k8s.io "$kind" || true
done
if [ "$GROUPS_MODE" = skip ]; then
  info "volume group snapshots: not requested (GROUP_SNAPSHOTS=auto enables them, docs/SNAPSHOTS.md)"
elif [ -n "$GROUPS_OK" ]; then
  for kind in volumegroupsnapshotclasses volumegroupsnapshotcontents volumegroupsnapshots; do
    crd groupsnapshot.storage.k8s.io "$kind" || GROUPS_OK=""
  done
fi

# 2. snapshot-controller
if [ "$MODE" = skip ]; then
  info "snapshot-controller: skipped on request"
else
  existing=""
  if [ "$MODE" = auto ]; then
    workloads="$($KUBECTL get deployments,statefulsets -A -o jsonpath='{range .items[*]}{.metadata.namespace}{"/"}{.metadata.name}{" "}{.spec.template.spec.containers[*].name}{" "}{.spec.template.spec.containers[*].image}{"\n"}{end}')"
    existing="$(printf '%s\n' "$workloads" | grep 'snapshot-controller' | cut -d' ' -f1 | tr '\n' ' ' || true)"
    if [ -z "$existing" ]; then
      leases="$($KUBECTL get leases -A -o jsonpath='{range .items[*]}{.metadata.namespace}{"/"}{.metadata.name}{"\n"}{end}')"
      existing="$(printf '%s\n' "$leases" | grep '/snapshot-controller-leader$' | sed 's/^/lease /' | tr '\n' ' ' || true)"
    fi
  fi
  if [ -n "$existing" ]; then
    info "snapshot-controller already present ($existing); not installing another"
    info "(if that is stale and no controller is running, re-run with SNAPSHOT_CONTROLLER=install)"
    if [ -n "$GROUPS_OK" ] &&
      printf '%s\n' "${workloads:-}" | grep -Eq 'snapshot-controller:v([0-7]\.|8\.[0-6]\.)'; then
      warn "the existing snapshot-controller is older than v8.7.0: VolumeGroupSnapshot needs v8.7.0, or v8.6 with --feature-gates=CSIVolumeGroupSnapshot=true (docs/SNAPSHOTS.md)"
    fi
  else
    sed "s|image: registry.k8s.io/sig-storage/snapshot-controller:.*|image: $IMAGE|" \
      "$DIR/setup-snapshot-controller.yaml" >"$TMP/controller.yaml"
    if [ -z "$GROUPS_OK" ]; then
      # v8.7.0 has the feature on by default and then needs the v1 group CRDs.
      awk '{ print } /- "--leader-election=true"/ { sub(/- .*/, "- \"--feature-gates=CSIVolumeGroupSnapshot=false\""); print }' \
        "$TMP/controller.yaml" >"$TMP/controller.gated"
      mv "$TMP/controller.gated" "$TMP/controller.yaml"
    fi
    create "$DIR/rbac-snapshot-controller.yaml"
    create "$TMP/controller.yaml"
    $KUBECTL -n kube-system rollout status deployment/snapshot-controller --timeout=150s ||
      warn "snapshot-controller is not ready yet; check: kubectl -n kube-system get pods"
  fi
fi

# 3. VolumeSnapshotClasses
# class NAME DRIVER MODE [PARAMETERS_FILE]
#   MODE by-name: Atlas asks for this name, so create it whenever the name is absent.
#   MODE by-driver: any class of the driver will do; do not add a competing one.
class() {
  name="$1"
  driver="$2"
  mode="$3"
  classes="$($KUBECTL get volumesnapshotclasses.snapshot.storage.k8s.io -o jsonpath='{range .items[*]}{.metadata.name}{"|"}{.driver}{"|"}{.metadata.annotations.snapshot\.storage\.kubernetes\.io/is-default-class}{"\n"}{end}')"
  have="$(printf '%s\n' "$classes" | awk -F'|' -v n="$name" '$1 == n { print $2 }')"
  if [ -n "$have" ]; then
    [ "$have" = "$driver" ] || warn "VolumeSnapshotClass $name exists for driver $have, not $driver; left as it is"
    info "VolumeSnapshotClass $name exists; left as it is"
    return 0
  fi
  # KubeVirt refuses to pick among several classes of one driver unless one is marked default.
  others="$(printf '%s\n' "$classes" | awk -F'|' -v d="$driver" '$2 == d { printf "%s ", $1 }')"
  driver_default="$(printf '%s\n' "$classes" | awk -F'|' -v d="$driver" '$2 == d && $3 == "true" { print $1 }')"
  any_default="$(printf '%s\n' "$classes" | awk -F'|' '$3 == "true" { print $1 }')"
  mark=""
  if [ -n "$others" ] && [ -z "$driver_default" ]; then
    if [ "$mode" = by-driver ]; then
      info "$driver already has VolumeSnapshotClass(es) ${others}; not adding $name (pass snapshot_class to Atlas to use one of them)"
      return 0
    fi
    if [ -z "$any_default" ]; then
      mark=1
      info "marking $name default, so KubeVirt can still choose among $driver classes (${others}and $name)"
    else
      warn "$driver has several VolumeSnapshotClasses (${others}and $name) and none is default; KubeVirt VM snapshots will fail until you mark one of them default (another driver's class is already default, so Atlas does not mark one)"
    fi
  fi
  {
    printf 'apiVersion: snapshot.storage.k8s.io/v1\nkind: VolumeSnapshotClass\n'
    printf 'metadata:\n  name: %s\n  labels:\n    app.kubernetes.io/part-of: atlas\n' "$name"
    [ -z "$mark" ] || printf '  annotations:\n    snapshot.storage.kubernetes.io/is-default-class: "true"\n'
    printf 'driver: %s\ndeletionPolicy: Delete\n' "$driver"
    [ -z "${4:-}" ] || cat "$4"
  } >"$TMP/class.yaml"
  create "$TMP/class.yaml"
}

# ceph_class NAME KIND(rbd|cephfs) MODE WORKLOAD_PATTERN
ceph_class() {
  driver="$ROOK_NAMESPACE.$2.csi.ceph.com"
  found="$($KUBECTL get csidriver "$driver" --ignore-not-found -o name)"
  if [ -z "$found" ]; then
    warn "CSI driver $driver is not installed: no $2 VolumeSnapshotClass created. Install it (Rook), then re-run."
    return 0
  fi
  printf 'parameters:\n  clusterID: %s\n  csi.storage.k8s.io/snapshotter-secret-name: rook-csi-%s-provisioner\n  csi.storage.k8s.io/snapshotter-secret-namespace: %s\n' \
    "$ROOK_NAMESPACE" "$2" "$ROOK_NAMESPACE" >"$TMP/params.yaml"
  class "$1" "$driver" "$3" "$TMP/params.yaml"
  # The csi-snapshotter sidecar is part of Rook's CSI configuration; Atlas only checks for it.
  deploys="$($KUBECTL -n "$ROOK_NAMESPACE" get deployments -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.spec.template.spec.containers[*].name}{" "}{.spec.template.spec.containers[*].image}{" "}{.spec.template.spec.containers[*].args}{"\n"}{end}')"
  provisioner="$(printf '%s\n' "$deploys" | grep -E "^[^ ]*($4)" || true)"
  if [ -z "$provisioner" ]; then
    warn "could not find the $2 CSI provisioner in $ROOK_NAMESPACE to check for the csi-snapshotter sidecar"
  elif ! printf '%s\n' "$provisioner" | grep -q 'csi-snapshotter'; then
    warn "the $2 CSI provisioner has no csi-snapshotter sidecar: $2 snapshots will never become ready. Set snapshotPolicy: volumeSnapshot (or volumeGroupSnapshot) for the $2 driver in Rook's ceph-csi-drivers chart (docs/SNAPSHOTS.md)."
  elif [ -n "$GROUPS_OK" ] &&
    ! printf '%s\n' "$provisioner" | grep -Eq 'CSIVolumeGroupSnapshot=true|csi-snapshotter:v(8\.([7-9]|[1-9][0-9])|9\.)'; then
    warn "the $2 csi-snapshotter sidecar does not have volume group snapshots enabled: set snapshotPolicy: volumeGroupSnapshot for the $2 driver (docs/SNAPSHOTS.md)"
  fi
}

# group_class NAME KIND(rbd|cephfs) PARAMETER(pool|fsName) VALUE
group_class() {
  driver="$ROOK_NAMESPACE.$2.csi.ceph.com"
  # ceph_class has already reported an absent driver.
  found="$($KUBECTL get csidriver "$driver" --ignore-not-found -o name)"
  [ -n "$found" ] || return 0
  found="$($KUBECTL get volumegroupsnapshotclasses.groupsnapshot.storage.k8s.io "$1" --ignore-not-found -o name)"
  if [ -n "$found" ]; then
    info "VolumeGroupSnapshotClass $1 exists; left as it is"
    return 0
  fi
  value="$4"
  if [ -z "$value" ]; then
    params="$($KUBECTL get storageclasses -o jsonpath="{range .items[*]}{.provisioner}{\"|\"}{.parameters.$3}{\"\\n\"}{end}")"
    value="$(printf '%s\n' "$params" | awk -F'|' -v d="$driver" '$1 == d && $2 != "" { print $2 }' | sort -u)"
  fi
  if [ -z "$value" ] || [ "$(printf '%s\n' "$value" | wc -l)" -ne 1 ]; then
    warn "no VolumeGroupSnapshotClass $1: the StorageClasses of $driver do not name exactly one $3. Set it (docs/SNAPSHOTS.md) and re-run."
    return 0
  fi
  {
    printf 'apiVersion: groupsnapshot.storage.k8s.io/v1\nkind: VolumeGroupSnapshotClass\n'
    printf 'metadata:\n  name: %s\n  labels:\n    app.kubernetes.io/part-of: atlas\n' "$1"
    printf 'driver: %s\ndeletionPolicy: Delete\n' "$driver"
    printf 'parameters:\n  clusterID: %s\n  %s: %s\n' "$ROOK_NAMESPACE" "$3" "$value"
    printf '  csi.storage.k8s.io/group-snapshotter-secret-name: rook-csi-%s-provisioner\n' "$2"
    printf '  csi.storage.k8s.io/group-snapshotter-secret-namespace: %s\n' "$ROOK_NAMESPACE"
  } >"$TMP/group-class.yaml"
  create "$TMP/group-class.yaml"
}

if [ -n "$ROOK_NAMESPACE" ]; then
  ceph_class "$RBD_CLASS" rbd by-name 'rbd\.csi\.ceph\.com-ctrlplugin|csi-rbdplugin-provisioner'
  ceph_class "$CEPHFS_CLASS" cephfs by-driver 'cephfs\.csi\.ceph\.com-ctrlplugin|csi-cephfsplugin-provisioner'
  if [ -n "$GROUPS_OK" ]; then
    group_class "$RBD_GROUP_CLASS" rbd pool "$RBD_GROUP_POOL"
    group_class "$CEPHFS_GROUP_CLASS" cephfs fsName "$CEPHFS_GROUP_FSNAME"
  fi
fi
[ -z "$NATIVE_CLASS" ] || class "$NATIVE_CLASS" native.atlas.zyvor.ai by-driver

found="$($KUBECTL get crd virtualmachines.kubevirt.io --ignore-not-found -o name)"
[ -n "$found" ] || info "KubeVirt is not installed (Atlas does not install it); VirtualMachineSnapshot needs it"

info "done, $WARNINGS warning(s)"
