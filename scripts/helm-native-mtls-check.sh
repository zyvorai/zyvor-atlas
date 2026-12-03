#!/usr/bin/env bash
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Renders deploy/helm/atlas-native with httpTls.requireClientCert=true and checks that every
# gateway (NFS, SMB, S3, CSI controller and node, replication) is given the client certificate,
# that the cert-manager Certificate is rendered, and that a missing client Secret is refused.
# Needs only `helm`; nothing is installed.
set -euo pipefail
cd "$(dirname "$0")/.."
CHART=deploy/helm/atlas-native

COMMON=(
  --set httpTls.enabled=true --set httpTls.existingSecret=http-tls
  --set nfs.enabled=true --set-json 'nfs.exports=[{"fs":"a","clients":["10.0.0.0/8"]}]'
  --set smb.enabled=true --set-json 'smb.shares=[{"name":"a","fs":"a"}]'
  --set-json 'smb.users.list=[{"name":"u","password":"p","uid":1000,"gid":1000}]'
  --set s3.enabled=true --set-json 's3.buckets=[{"bucket":"a","fs":"a"}]'
  --set-json 's3.credentials.keys=[{"access_key":"k","secret_key":"s"}]'
  --set csi.enabled=true
  --set replication.enabled=true --set-json 'replication.jobs=[{"fs":"a"}]'
  --set replication.target.tokenSecret=t --set-json 'replication.target.endpoints=["https://dr:7480"]'
  --set replication.target.caSecret=tca --set replication.target.clientSecret=target-client
)
fail() { echo "FAIL: $*" >&2; exit 1; }
count() { grep -c -- "$1" <<<"$out" || true; }

# 1. requireClientCert with an existing client Secret.
out=$(helm template rel "$CHART" "${COMMON[@]}" \
  --set httpTls.requireClientCert=true --set httpTls.client.existingSecret=gw-client)
[ "$(count 'secretName: gw-client')" -eq 6 ] || fail "want gw-client mounted once each by s3, nfs, smb, csi controller, csi node and the replicator"
for flag in '--identity-file=/etc/atlas-native-s3/http-client/tls.crt' \
  '--identity-file=/etc/atlas-native-s3/http-client/tls.key' \
  '--mount-arg=--identity-file=/etc/atlas-native-nfs/http-client/tls.crt' \
  '--mount-arg=--identity-file=/etc/atlas-native-nfs/http-client/tls.key' \
  '--mount-arg=--identity-file=/etc/atlas-native-smb/http-client/tls.crt' \
  '--mount-arg=--identity-file=/etc/atlas-native-smb/http-client/tls.key' \
  '--identity-file=/etc/atlas-native-csi/http-client/tls.crt' \
  '--source-identity-file=/etc/atlas-native-replicate/source-client/tls.crt' \
  '--target-identity-file=/etc/atlas-native-replicate/target-client/tls.key'; do
  grep -qF -- "$flag" <<<"$out" || fail "missing $flag"
done
[ "$(count '- --identity-file=/etc/atlas-native-csi/http-client/tls.crt')" -eq 2 ] ||
  fail "CSI controller and node both need the identity"
grep -q 'client_ca' <<<"$out" || fail "node config lacks client_ca"
grep -q 'kind: Certificate' <<<"$out" && fail "no Certificate without certManager.enabled"

# 2. cert-manager renders the client Certificate and the gateways mount its Secret.
out=$(helm template rel "$CHART" "${COMMON[@]}" \
  --set httpTls.requireClientCert=true --set httpTls.client.certManager.enabled=true \
  --set httpTls.client.certManager.issuerRef.name=ca --set httpTls.client.certManager.issuerRef.kind=Issuer)
grep -q 'secretName: rel-atlas-native-http-client' <<<"$out" || fail "gateways do not mount the cert-manager Secret"
grep -q 'name: rel-atlas-native-http-client' <<<"$out" || fail "no client Certificate"
grep -qF 'usages: ["client auth"]' <<<"$out" || fail "client Certificate lacks the client auth usage"

# 3. Without a client certificate source the render is refused, naming the value.
if err=$(helm template rel "$CHART" "${COMMON[@]}" --set httpTls.requireClientCert=true 2>&1); then
  fail "requireClientCert without a client Secret rendered"
fi
grep -q 'httpTls.client.existingSecret' <<<"$err" || fail "refusal does not name httpTls.client.existingSecret: $err"

# An empty issuerRef and requireClientCert without HTTPS are refused too.
if err=$(helm template rel "$CHART" "${COMMON[@]}" --set httpTls.requireClientCert=true \
  --set httpTls.client.certManager.enabled=true 2>&1); then
  fail "certManager without issuerRef rendered"
fi
grep -q 'httpTls.client.certManager.issuerRef.name' <<<"$err" || fail "unexpected refusal: $err"
if err=$(helm template rel "$CHART" "${COMMON[@]}" --set httpTls.enabled=false \
  --set httpTls.requireClientCert=true 2>&1); then
  fail "requireClientCert without httpTls.enabled rendered with gateways"
fi
grep -q 'needs httpTls.enabled' <<<"$err" || fail "unexpected refusal: $err"

# 4. Off by default: no identity anywhere, and the replication target client only on request.
out=$(helm template rel "$CHART" "${COMMON[@]}" --set replication.target.clientSecret=)
grep -q 'identity-file' <<<"$out" && fail "identity flags rendered without requireClientCert"
grep -q 'http-client' <<<"$out" && fail "http-client volume rendered without requireClientCert"

echo "helm-native-mtls-check: ok"
