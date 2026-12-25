#!/usr/bin/env bash
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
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

echo "helm-production-check: ok"
