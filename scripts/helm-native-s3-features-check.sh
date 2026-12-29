#!/usr/bin/env bash
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Renders deploy/helm/atlas-native with the S3 gateway's server-side encryption, lifecycle pass,
# access policies, audit log and metrics: off by default, the flags and Secret mounts when on, and the
# refused combinations. Needs only `helm`; nothing is installed.
set -euo pipefail
cd "$(dirname "$0")/.."
CHART=deploy/helm/atlas-native

COMMON=(
  --set s3.enabled=true --set-json 's3.buckets=[{"bucket":"a","fs":"a"}]'
  --set-json 's3.credentials.keys=[{"access_key":"k","secret_key":"s"}]'
  # The chart's own API token is random on each render; a named Secret makes renders comparable.
  --set apiToken.existingSecret=api
)
fail() { echo "FAIL: $*" >&2; exit 1; }
render() { out=$(helm template rel "$CHART" "${COMMON[@]}" "$@"); }
has() { grep -qF -- "$1" <<<"$out" || fail "missing $1"; }
lacks() { ! grep -qF -- "$1" <<<"$out" || fail "unexpected $1"; }
refused() { # <text the error must name> <helm args...>
  local want=$1 err
  shift
  if err=$(helm template rel "$CHART" "${COMMON[@]}" "$@" 2>&1); then fail "rendered: $*"; fi
  grep -qF -- "$want" <<<"$err" || fail "refusal of $* does not name $want: $err"
}

FLAGS=(--sse- --lifecycle- --iam-file --sts-key-file --audit-log --metrics-listen)
MOUNTS=('name: sse-keys' 'name: iam' 'name: sts-key')
VAULT_MOUNTS=('name: vault-token' 'name: vault-ca')

render
for s in "${FLAGS[@]}" "${MOUNTS[@]}" "${VAULT_MOUNTS[@]}"; do lacks "$s"; done
lacks 's3-metrics'
default=$out
# Values absent altogether, as after `helm upgrade --reuse-values`, mean off.
render --set s3.sse=null --set s3.lifecycle=null --set s3.iam=null --set s3.sts=null \
  --set s3.auditLog=null --set s3.metrics=null
[[ $out == "$default" ]] || fail "the render changes when the values are absent"

render --set s3.sse.s3.existingSecret=my-sse
has '- --sse-s3-key-file=/etc/atlas-native-s3/sse/sse-keys.json'
has 'secretName: my-sse'
has '{ name: sse-keys, mountPath: /etc/atlas-native-s3/sse, readOnly: true }'
lacks '- --sse-c'

VAULT=(--set s3.sse.s3.vault.address=https://vault:8200 --set s3.sse.s3.vault.key=atlas
  --set s3.sse.s3.vault.tokenExistingSecret=my-token)
render "${VAULT[@]}"
has '- "--sse-s3-vault-address=https://vault:8200"'
has '- "--sse-s3-vault-key=atlas"'
has '- --sse-s3-vault-token-file=/etc/atlas-native-s3/vault-token/token'
has 'secretName: my-token'
has '{ name: vault-token, mountPath: /etc/atlas-native-s3/vault-token, readOnly: true }'
lacks '--sse-s3-key-file'
lacks '--sse-s3-vault-ca-file'
lacks '--sse-s3-vault-mount'
lacks 'name: vault-ca'

render "${VAULT[@]}" --set s3.sse.s3.vault.caExistingSecret=my-ca --set s3.sse.s3.vault.mount=kms
has '- --sse-s3-vault-ca-file=/etc/atlas-native-s3/vault-ca/ca.crt'
has '- "--sse-s3-vault-mount=kms"'
has 'secretName: my-ca'
has '{ name: vault-ca, mountPath: /etc/atlas-native-s3/vault-ca, readOnly: true }'

render --set s3.sse.s3.vault=null
[[ $out == "$default" ]] || fail "the render changes without s3.sse.s3.vault"

render --set s3.sse.customerKeys=true --set s3.tls.existingSecret=my-tls
has '- --sse-c'
has '- --tls-cert='
lacks '--sse-s3-key-file'
lacks 'name: sse-keys'

render --set s3.lifecycle.intervalSecs=3600
has '- --lifecycle-interval-secs=3600'
lacks '--lifecycle-dry-run'

# Large numbers from a values file must not come out in exponent form.
render --set-json s3.lifecycle.intervalSecs=2592000 --set s3.lifecycle.dryRun=true
has '- --lifecycle-interval-secs=2592000'
has '- --lifecycle-dry-run'

render --set s3.iam.existingSecret=my-iam
has '- --iam-file=/etc/atlas-native-s3/iam/iam.json'
has 'secretName: my-iam'
has '{ name: iam, mountPath: /etc/atlas-native-s3/iam, readOnly: true }'
lacks '--sts-key-file'
lacks 'name: sts-key'

render --set s3.iam.existingSecret=my-iam --set s3.sts.existingSecret=my-sts
has '- --sts-key-file=/etc/atlas-native-s3/sts/sts.key'
has 'secretName: my-sts'

render --set s3.auditLog.enabled=true
has '- --audit-log=-'

render --set s3.metrics.enabled=true
has '- --metrics-listen=0.0.0.0:9100'
has '{ name: metrics, containerPort: 9100, protocol: TCP }'
has 'name: rel-atlas-native-s3-metrics'
lacks 'kind: ServiceMonitor'

render --set s3.metrics.enabled=true --set s3.metrics.port=9191 --set serviceMonitor.enabled=true
has '- --metrics-listen=0.0.0.0:9191'
has '- port: metrics'

render --set s3.tls.existingSecret=my-tls --set s3.sse.customerKeys=true \
  --set s3.sse.s3.existingSecret=my-sse --set s3.lifecycle.intervalSecs=60 \
  --set s3.lifecycle.dryRun=true --set s3.iam.existingSecret=my-iam \
  --set s3.sts.existingSecret=my-sts --set s3.auditLog.enabled=true --set s3.metrics.enabled=true
for s in "${FLAGS[@]}" "${MOUNTS[@]}"; do has "$s"; done

refused s3.tls.existingSecret --set s3.sse.customerKeys=true
refused s3.sse.s3.vault "${VAULT[@]}" --set s3.sse.s3.existingSecret=my-sse
for part in address key tokenExistingSecret; do
  refused s3.sse.s3.vault "${VAULT[@]}" --set "s3.sse.s3.vault.$part="
done
refused s3.sse.s3.vault --set s3.sse.s3.vault.caExistingSecret=my-ca
refused s3.lifecycle.intervalSecs --set s3.lifecycle.dryRun=true
for bad in -1 1.5 '"1h"'; do
  refused s3.lifecycle.intervalSecs --set-json "s3.lifecycle.intervalSecs=$bad"
done
refused s3.iam.existingSecret --set s3.sts.existingSecret=my-sts
refused s3.metrics.port --set s3.metrics.enabled=true --set s3.metrics.port=9000
echo "ok: S3 gateway encryption, lifecycle, policies, audit log and metrics render as documented"
