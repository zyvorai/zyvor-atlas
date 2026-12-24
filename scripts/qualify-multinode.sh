#!/usr/bin/env bash
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
# Checks a multi-replica Atlas install on YOUR cluster (current kubectl context). See
# docs/QUALIFICATION.md. Read-only unless --disrupt is given, which deletes gateway pods one at a
# time. A clean run is evidence about that cluster only; it does not make Atlas production-supported.
#
#   ATLAS_TOKEN=<platform operator token> scripts/qualify-multinode.sh [--disrupt]
#
# Env: ATLAS_NAMESPACE (rook-ceph), ATLAS_DEPLOYMENT (atlas-gateway-ceph), ATLAS_MIN_NODES (3),
# ATLAS_LOCAL_PORT (15110), KUBECTL (kubectl).
# Needs: kubectl, curl, python3.
set -uo pipefail

NS=${ATLAS_NAMESPACE:-rook-ceph}
DEPLOY=${ATLAS_DEPLOYMENT:-atlas-gateway-ceph}
MIN=${ATLAS_MIN_NODES:-3}
PORT=${ATLAS_LOCAL_PORT:-15110}
read -r -a KC <<<"${KUBECTL:-kubectl}"
DISRUPT=0
case "${1:-}" in
  "") ;;
  --disrupt) DISRUPT=1 ;;
  *) echo "usage: $0 [--disrupt]" >&2; exit 2 ;;
esac
for tool in "${KC[0]}" curl python3; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 2; }
done

PASS=0 FAIL=0 SKIP=0 PF_PID=""
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }
skip() { echo "SKIP  $*"; SKIP=$((SKIP + 1)); }
k() { "${KC[@]}" -n "$NS" "$@"; }
stop_forward() {
  if [ -n "$PF_PID" ]; then
    kill "$PF_PID" 2>/dev/null
    wait "$PF_PID" 2>/dev/null
    PF_PID=""
  fi
}
trap stop_forward EXIT

# Forward $PORT to one pod's plain HTTP port and wait for it to answer.
forward() {
  stop_forward
  k port-forward "pod/$1" "$PORT:5110" >/dev/null 2>&1 &
  PF_PID=$!
  for _ in $(seq 1 30); do
    curl -fsS -m 2 "http://127.0.0.1:$PORT/livez" >/dev/null 2>&1 && return 0
    sleep 1
  done
  return 1
}

# The token goes to curl on stdin so it never appears in a process list.
authed() { printf 'header = "Authorization: Bearer %s"\n' "$ATLAS_TOKEN" | curl -K - -sS -m 60 "$@"; }

pods() {
  k get pods -l "app=$DEPLOY" --field-selector=status.phase=Running \
    -o jsonpath='{range .items[?(@.status.containerStatuses[0].ready==true)]}{.metadata.name}{" "}{.spec.nodeName}{"\n"}{end}'
}

ready_nodes=$("${KC[@]}" get nodes \
  -o jsonpath='{range .items[*]}{.status.conditions[?(@.type=="Ready")].status}{"\n"}{end}' | grep -c '^True$')
if [ "$ready_nodes" -ge "$MIN" ]; then pass "$ready_nodes nodes are Ready"
else fail "$ready_nodes nodes are Ready, need $MIN"; fi

if ! k get deploy "$DEPLOY" >/dev/null 2>&1; then
  fail "deployment $NS/$DEPLOY not found"
  echo "passed=$PASS failed=$FAIL skipped=$SKIP"
  exit 1
fi
want=$(k get deploy "$DEPLOY" -o jsonpath='{.spec.replicas}')
have=$(pods | grep -c .)
if [ "$want" -ge "$MIN" ] && [ "$have" -eq "$want" ]; then pass "$have of $want replicas ready"
else fail "$have of $want replicas ready, want at least $MIN"; fi

distinct=$(pods | awk '{print $2}' | sort -u | grep -c .)
if [ "$distinct" -eq "$have" ] && [ "$distinct" -ge "$MIN" ]; then pass "replicas are on $distinct distinct nodes"
else fail "$have replicas on $distinct distinct nodes"; fi

allowed=$(k get pdb "$DEPLOY" -o jsonpath='{.status.disruptionsAllowed}' 2>/dev/null)
if [ "${allowed:-0}" -ge 1 ]; then pass "PodDisruptionBudget allows $allowed disruption(s)"
else fail "no PodDisruptionBudget for $DEPLOY, or it allows no disruption"; fi

if k get pvc "$DEPLOY-data" >/dev/null 2>&1; then fail "a SQLite data PVC $DEPLOY-data exists"
else pass "no SQLite data PVC"; fi

while read -r pod node; do
  if forward "$pod" && curl -fsS -m 10 "http://127.0.0.1:$PORT/readyz" >/dev/null; then
    pass "$pod ($node) /readyz"
  else
    fail "$pod ($node) /readyz"
  fi
done < <(pods)

if [ -z "${ATLAS_TOKEN:-}" ]; then
  skip "doctor and cross-replica token checks: set ATLAS_TOKEN to a platform operator token"
else
  # Every replica must accept the same token (shared JWT secret) and report no failed check.
  while read -r pod node; do
    if ! forward "$pod"; then fail "$pod: port-forward"; continue; fi
    if ! body=$(authed -f "http://127.0.0.1:$PORT/api/atlas/v1/doctor"); then
      fail "$pod: doctor request refused or failed"
      continue
    fi
    if report=$(python3 -c '
import json, sys
checks = json.load(sys.stdin).get("checks", [])
for c in checks:
    if c["status"] in ("warn", "fail"):
        print("      %s %s: %s" % (c["status"], c["id"], c["reason"]))
ids = {c["id"] for c in checks}
if "production_database" not in ids:
    print("      production checks did not run (deploymentProfile, or an older image)")
    sys.exit(1)
sys.exit(any(c["status"] == "fail" for c in checks))
' <<<"$body"); then
      pass "$pod ($node) doctor has no failed check"
    else
      fail "$pod ($node) doctor"
    fi
    [ -n "$report" ] && echo "$report"
  done < <(pods)
fi

if [ "$DISRUPT" -eq 0 ]; then
  skip "pod loss: re-run with --disrupt (deletes gateway pods one at a time)"
elif [ "$FAIL" -ne 0 ]; then
  skip "pod loss: not disrupting an install that already fails checks"
else
  for victim in $(pods | awk '{print $1}'); do
    survivor=$(pods | awk -v v="$victim" '$1 != v {print $1; exit}')
    if ! forward "$survivor"; then fail "$survivor: port-forward"; continue; fi
    if ! k delete pod "$victim" --wait=false >/dev/null; then fail "could not delete $victim"; continue; fi
    errors=0
    for _ in $(seq 1 20); do
      curl -fsS -m 5 "http://127.0.0.1:$PORT/readyz" >/dev/null 2>&1 || errors=$((errors + 1))
      sleep 1
    done
    if [ "$errors" -eq 0 ]; then pass "$survivor stayed ready while $victim was deleted"
    else fail "$survivor failed $errors of 20 readiness requests while $victim was deleted"; fi
    # A terminating pod still looks ready: wait for it to go before picking the next survivor.
    k wait --for=delete "pod/$victim" --timeout=180s >/dev/null 2>&1
    if k rollout status "deploy/$DEPLOY" --timeout=300s >/dev/null; then pass "replicas recovered after $victim"
    else fail "replicas did not recover after $victim"; break; fi
  done
fi

echo "passed=$PASS failed=$FAIL skipped=$SKIP"
[ "$FAIL" -eq 0 ]
