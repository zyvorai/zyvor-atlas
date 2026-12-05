#!/usr/bin/env bash
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Back up and restore the SQLite database of an Atlas gateway running on Kubernetes (raw manifests
# or Helm chart). An upgraded database cannot be opened by an older gateway, so a rollback across a
# schema migration needs a backup taken before the upgrade (docs/DAY2.md, "Rolling back the
# gateway"). Postgres installs use pg_dump / pg_restore instead; this script refuses them.
#
# Usage (on a host whose kubectl reaches the cluster):
#   scripts/gateway-db.sh backup  <file.tar>   # stops the gateway, copies the database, starts it
#   scripts/gateway-db.sh restore <file.tar>   # stops the gateway, restores, LEAVES IT STOPPED
#
# `restore` leaves the gateway at 0 replicas so a newer image cannot migrate the restored database
# again: make sure the Deployment runs the old image, then scale it up. The database it replaces is
# kept on the volume under replaced-<time>/.
#
# Environment: NAMESPACE (zyvor-system), DEPLOY (atlas-gateway), KUBECTL (kubectl),
# HELPER_IMAGE (busybox:1.36).
set -euo pipefail

NS="${NAMESPACE:-zyvor-system}"
DEPLOY="${DEPLOY:-atlas-gateway}"
KUBECTL="${KUBECTL:-kubectl}"
HELPER_IMAGE="${HELPER_IMAGE:-busybox:1.36}"
HELPER="${DEPLOY}-db-helper"

die() { echo "gateway-db: $*" >&2; exit 1; }
kc() { $KUBECTL -n "$NS" "$@"; }

[[ $# == 2 && ( "$1" == backup || "$1" == restore ) ]] || die "usage: $0 backup|restore <file.tar>"
ACTION="$1" FILE="$2"

if [[ "$ACTION" == backup ]]; then
  [[ ! -e "$FILE" ]] || die "$FILE exists; not overwriting it"
else
  # Checked before anything is stopped.
  tar -tf "$FILE" 2>/dev/null | grep -qx 'atlas\.db' || die "$FILE is not a tar archive holding atlas.db"
fi

jp() { kc get deploy "$DEPLOY" -o "jsonpath=$1"; }
url="$(jp '{.spec.template.spec.containers[0].env[?(@.name=="ATLAS_DATABASE_URL")].value}')"
[[ "$url" == sqlite:* ]] || die "deploy/$DEPLOY does not use SQLite; for Postgres use pg_dump / pg_restore"
claim="$(jp '{.spec.template.spec.volumes[?(@.persistentVolumeClaim)].persistentVolumeClaim.claimName}')"
[[ -n "$claim" && "$claim" != *" "* ]] || die "cannot tell which claim of deploy/$DEPLOY holds the database"
replicas="$(jp '{.spec.replicas}')"

restart=0
partial=""
cleanup() {
  kc delete pod "$HELPER" --ignore-not-found --wait=true >/dev/null || true
  [[ -z "$partial" ]] || rm -f "$partial"
  if [[ "$restart" == 1 ]]; then
    kc scale deploy "$DEPLOY" --replicas="$replicas" || echo "gateway-db: scale deploy/$DEPLOY back to $replicas by hand" >&2
  fi
}
trap cleanup EXIT

# A backup restarts what it stopped, whatever happens; a restore never does.
[[ "$ACTION" == backup ]] && restart=1
kc scale deploy "$DEPLOY" --replicas=0
for _ in $(seq 90); do
  pods="$(kc get pods -l "app=$DEPLOY" -o name)"
  [[ -z "$pods" ]] && break
  sleep 2
done
[[ -z "$pods" ]] || die "the gateway pod did not stop: $pods"

kc delete pod "$HELPER" --ignore-not-found --wait=true >/dev/null
kc apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata:
  name: $HELPER
spec:
  restartPolicy: Never
  securityContext:
    runAsUser: 10001
    runAsGroup: 10001
    fsGroup: 10001
  containers:
    - name: helper
      image: $HELPER_IMAGE
      command: ["sleep", "3600"]
      volumeMounts:
        - name: data
          mountPath: /data
  volumes:
    - name: data
      persistentVolumeClaim:
        claimName: $claim
YAML
kc wait --for=condition=Ready "pod/$HELPER" --timeout=180s >/dev/null

if [[ "$ACTION" == backup ]]; then
  partial="$FILE.partial"
  (umask 077; kc exec "$HELPER" -- sh -c 'cd /data && tar -cf - atlas.db*' >"$partial")
  tar -tf "$partial" | grep -qx 'atlas\.db' || die "the copy holds no atlas.db"
  mv "$partial" "$FILE"
  partial=""
  echo "gateway-db: wrote $FILE (it holds credentials hashes and audit data; keep it private)"
else
  # Unpacked beside the live files first, so a broken transfer changes nothing.
  # shellcheck disable=SC2016  # expanded by the shell in the helper pod
  kc exec -i "$HELPER" -- sh -ec '
    cd /data
    rm -rf incoming && mkdir incoming
    tar -xf - -C incoming
    test -s incoming/atlas.db
    old="replaced-$(date +%Y%m%d%H%M%S)"
    mkdir "$old"
    for f in atlas.db*; do if [ -e "$f" ]; then mv "$f" "$old/"; fi; done
    mv incoming/atlas.db* . && rmdir incoming
    echo "gateway-db: the replaced database is in $old/ on the volume"
  ' <"$FILE"
  echo "gateway-db: restored. deploy/$DEPLOY is left at 0 replicas (it had $replicas)."
  want="$replicas"
  [[ "$want" != 0 ]] || want=1
  echo "gateway-db: once it runs the old image: $KUBECTL -n $NS scale deploy $DEPLOY --replicas=$want"
fi
