#!/usr/bin/env bash
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Renders deploy/helm/atlas-native with the S3 gateway's direct reads and writes: off by default,
# the flags, grant key and data-node certificate when on, and the refused combinations.
# Needs only `helm`; nothing is installed.
set -euo pipefail
cd "$(dirname "$0")/.."
CHART=deploy/helm/atlas-native

COMMON=(
  --set s3.enabled=true --set-json 's3.buckets=[{"bucket":"a","fs":"a"}]'
  --set-json 's3.credentials.keys=[{"access_key":"k","secret_key":"s"}]'
)
BOTH=(--set s3.directReads=true --set s3.directWrites=true --set grantKey.enabled=true)
fail() { echo "FAIL: $*" >&2; exit 1; }
has() { grep -qF -- "$1" <<<"$out" || fail "missing $1"; }
lacks() { ! grep -qF -- "$1" <<<"$out" || fail "unexpected $1"; }
refused() { # <text the error must name> <helm args...>
  local want=$1 err
  shift
  if err=$(helm template rel "$CHART" "${COMMON[@]}" "$@" 2>&1); then fail "rendered: $*"; fi
  grep -qF -- "$want" <<<"$err" || fail "refusal of $* does not name $want: $err"
}

out=$(helm template rel "$CHART" "${COMMON[@]}")
for s in --direct --rdma --data- grant_key_file grant-key ATLAS_NATIVE_RDMA; do lacks "$s"; done

out=$(helm template rel "$CHART" "${COMMON[@]}" "${BOTH[@]}")
has '- --direct-reads'
has '- --direct-writes'
has '- --data-plaintext'
has '"grant_key_file": "/etc/atlas-native/grant/grant-key"'
has 'name: rel-atlas-native-grant'
has 'secretName: rel-atlas-native-grant'
lacks '- --rdma'

out=$(helm template rel "$CHART" "${COMMON[@]}" --set s3.directReads=true \
  --set tls.enabled=true --set tls.existingSecret=node-tls --set s3.dataNodeTls.existingSecret=s3-data)
has '- --data-ca-file=/etc/atlas-native-s3/data-tls/ca.crt'
has '- --data-identity-file=/etc/atlas-native-s3/data-tls/tls.key'
has 'secretName: s3-data'
lacks '- --data-plaintext'
lacks grant_key_file

out=$(helm template rel "$CHART" "${COMMON[@]}" "${BOTH[@]}" --set grantKey.existingSecret=my-grant \
  --set s3.rdma.enabled=true --set s3.rdma.gidIndex=3 --set node.rdma=true)
has '- --rdma-gid-index=3'
has 'name: ATLAS_NATIVE_RDMA'
has 'secretName: my-grant'
lacks 'name: rel-atlas-native-grant'

refused grantKey --set s3.directWrites=true
refused s3.directReads --set s3.rdma.enabled=true --set node.rdma=true
refused node.rdma "${BOTH[@]}" --set s3.rdma.enabled=true
refused plaintext "${BOTH[@]}" --set s3.rdma.enabled=true --set node.rdma=true \
  --set tls.enabled=true --set tls.existingSecret=node-tls --set s3.dataNodeTls.existingSecret=s3-data
refused s3.dataNodeTls.existingSecret --set s3.directReads=true \
  --set tls.enabled=true --set tls.existingSecret=node-tls
echo "ok: S3 gateway direct paths render as documented"
