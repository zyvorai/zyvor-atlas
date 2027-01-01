#!/usr/bin/env bash
# Copyright (c) 2027 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Renders deploy/helm/atlas with the production profile and checks its shape and its refusals.
# Needs only `helm`; nothing is installed.
set -euo pipefail
cd "$(dirname "$0")/.."
CHART=deploy/helm/atlas
PROD=(-f "$CHART/values-release.yaml" -f "$CHART/values-production.yaml")
SITE=(--set oidc.issuerUrl=https://idp.example.com --set oidc.clientId=atlas
  --set oidc.redirectUrl=https://atlas.example.com/api/atlas/v1/auth/oidc/callback)

fail() { echo "helm-production-check: $*" >&2; exit 1; }
has() { grep -qF -- "$1" <<<"$out" || fail "missing in render: $1"; }
lacks() { ! grep -qF -- "$1" <<<"$out" || fail "unexpected in render: $1"; }
refuses() { # <message> <helm args...>
  local want=$1 err
  shift
  if err=$(helm template rel "$CHART" "$@" 2>&1); then fail "rendered, expected: $want"; fi
  grep -qF -- "$want" <<<"$err" || fail "wrong refusal, expected '$want': $err"
}

helm lint "$CHART" >/dev/null

out=$(helm template rel "$CHART" "${PROD[@]}" "${SITE[@]}")
has "replicas: 3"
has "kind: PodDisruptionBudget"
has "requiredDuringSchedulingIgnoredDuringExecution"
has "maxSurge: 0"
has "sessionAffinity: ClientIP"
has "ATLAS_DEPLOYMENT_PROFILE"
lacks "kind: PersistentVolumeClaim"
lacks "PGSSLROOTCERT"

out=$(helm template rel "$CHART" "${PROD[@]}" "${SITE[@]}" --set database.caSecretName=pg-ca)
has 'value: "/etc/atlas-postgres-ca/ca.crt"'
has "secretName: pg-ca"

# The default render is unchanged by the profile's additions.
out=$(helm template rel "$CHART")
lacks "kind: PodDisruptionBudget"
lacks "podAntiAffinity"
lacks "sessionAffinity"
lacks "ATLAS_DEPLOYMENT_PROFILE"

# User affinity is kept alongside the generated anti-affinity.
out=$(helm template rel "$CHART" --set podAntiAffinity.enabled=true \
  --set 'affinity.nodeAffinity.requiredDuringSchedulingIgnoredDuringExecution.nodeSelectorTerms[0].matchExpressions[0].key=zone' \
  --set 'affinity.nodeAffinity.requiredDuringSchedulingIgnoredDuringExecution.nodeSelectorTerms[0].matchExpressions[0].operator=Exists')
has "nodeAffinity"
has "preferredDuringSchedulingIgnoredDuringExecution"

refuses "set oidc.issuerUrl" "${PROD[@]}"
refuses "pin an immutable image.tag" -f "$CHART/values-production.yaml" "${SITE[@]}"
refuses "database.kind must be postgres" "${PROD[@]}" "${SITE[@]}" --set database.kind=sqlite --set replicaCount=1
refuses "auth.createSecret must be false" "${PROD[@]}" "${SITE[@]}" --set auth.createSecret=true
refuses "requires database.kind: postgres" --set replicaCount=2

# The optional NIM deployment: absent by default, no default image or model, HTTPS wiring when on.
out=$(helm template rel "$CHART")
lacks "nvidia.com/gpu"
lacks "ATLAS_AI_"
NIM=(--set nim.enabled=true --set nim.image.repository=registry.example/nim --set nim.image.tag=1
  --set nim.model=example/model --set nim.tls.secretName=nim-tls)
refuses "set nim.image.repository" --set nim.enabled=true
refuses "set nim.model" "${NIM[@]}" --set nim.model=
refuses "set nim.tls.secretName" "${NIM[@]}" --set nim.tls.secretName=
out=$(helm template rel "$CHART" "${NIM[@]}")
has "nvidia.com/gpu: 1"
has "https://atlas-gateway-nim.zyvor-system.svc:8000/v1"
has "ATLAS_AI_CA_CERT"
has "NIM_SSL_MODE"
has "kind: NetworkPolicy"
lacks "NGC_API_KEY"

echo "helm-production-check: ok"
