#!/bin/sh
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Create the Kubernetes snapshot pieces that are missing: VolumeSnapshot CRDs, snapshot-controller
# and VolumeSnapshotClasses. Only ever `create`s: nothing existing is applied over, patched or deleted.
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
set -eu

KUBECTL="${KUBECTL:-kubectl}"
MODE="${SNAPSHOT_CONTROLLER:-auto}"
IMAGE="${CONTROLLER_IMAGE:-registry.k8s.io/sig-storage/snapshot-controller:v8.2.0}"
ROOK_NAMESPACE="${ROOK_NAMESPACE:-}"
RBD_CLASS="${RBD_CLASS:-zyvor-rbd-snapclass}"
CEPHFS_CLASS="${CEPHFS_CLASS:-zyvor-cephfs-snapclass}"
NATIVE_CLASS="${NATIVE_CLASS:-}"
DIR="${SNAP_DIR:-$(dirname "$0")}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
WARNINGS=0

case "$MODE" in auto | install | skip) ;; *) echo "SNAPSHOT_CONTROLLER must be auto, install or skip" >&2; exit 2 ;; esac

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

# 1. CRDs
for kind in volumesnapshotclasses volumesnapshotcontents volumesnapshots; do
  crd="$kind.snapshot.storage.k8s.io"
  # An assignment of its own, so a failed lookup stops the script instead of reading as "missing".
  found="$($KUBECTL get crd "$crd" --ignore-not-found -o name)"
  if [ -z "$found" ]; then
    create "$DIR/snapshot.storage.k8s.io_$kind.yaml"
  else
    served="$($KUBECTL get crd "$crd" -o jsonpath='{range .spec.versions[?(@.served==true)]}{.name} {end}')"
    info "CRD $crd exists (serves: $served); left as it is"
    case " $served " in *" v1 "*) ;; *) warn "CRD $crd does not serve v1; upgrade it (Atlas will not)" ;; esac
  fi
  $KUBECTL wait --for=condition=Established "crd/$crd" --timeout=60s >/dev/null
done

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
  else
    sed "s|image: registry.k8s.io/sig-storage/snapshot-controller:.*|image: $IMAGE|" \
      "$DIR/setup-snapshot-controller.yaml" >"$TMP/controller.yaml"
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
  deploys="$($KUBECTL -n "$ROOK_NAMESPACE" get deployments -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.spec.template.spec.containers[*].name}{"\n"}{end}')"
  provisioner="$(printf '%s\n' "$deploys" | grep -E "^[^ ]*($4)" || true)"
  if [ -z "$provisioner" ]; then
    warn "could not find the $2 CSI provisioner in $ROOK_NAMESPACE to check for the csi-snapshotter sidecar"
  elif ! printf '%s\n' "$provisioner" | grep -q 'csi-snapshotter'; then
    warn "the $2 CSI provisioner has no csi-snapshotter sidecar: $2 snapshots will never become ready. Set snapshotPolicy: volumeSnapshot for the $2 driver in Rook's ceph-csi-drivers chart (docs/SNAPSHOTS.md)."
  fi
}

if [ -n "$ROOK_NAMESPACE" ]; then
  ceph_class "$RBD_CLASS" rbd by-name 'rbd\.csi\.ceph\.com-ctrlplugin|csi-rbdplugin-provisioner'
  ceph_class "$CEPHFS_CLASS" cephfs by-driver 'cephfs\.csi\.ceph\.com-ctrlplugin|csi-cephfsplugin-provisioner'
fi
[ -z "$NATIVE_CLASS" ] || class "$NATIVE_CLASS" native.atlas.zyvor.ai by-driver

found="$($KUBECTL get crd virtualmachines.kubevirt.io --ignore-not-found -o name)"
[ -n "$found" ] || info "KubeVirt is not installed (Atlas does not install it); VirtualMachineSnapshot needs it"

info "done, $WARNINGS warning(s)"
