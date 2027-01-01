<!-- Copyright (c) 2027 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Atlas Ops Advisor

Atlas Ops Advisor turns current Atlas telemetry into an explainable risk score and a prioritized,
read-only runbook. The endpoint never executes an action and does not require a model.

Operators can use **Storage Center → Observability → Ops Advisor** to ask a focused question,
choose local/automatic/LLM analysis, inspect evidence, and follow the prioritized runbook.

```bash
curl -sS -X POST http://127.0.0.1:5110/api/atlas/v1/ai/advisor \
  -H 'Content-Type: application/json' \
  -d '{"question":"What should the storage team handle first?","mode":"local"}'
```

The response contains:

- a bounded `risk_score` and `risk_level`;
- evidence from capacity, the 14-day forecast, recovery counters, open alerts, recent failures, and NVMe wear (drives at 80% or more of rated endurance, media errors, spare at its threshold or a critical-warning flag, from Ceph's device-health scrapes, see `GET /ceph/nvme`; skipped when Ceph has no scrapes), and hosts with NVMe drives that fall short of the CPU/RAM rule of thumb (`GET /ceph/sizing`, a heuristic that adds a smaller score than a failing drive);
- prioritized actions. The response-level `can_execute` stays `false`: calling the advisor
  does not run anything;
- on an action, `can_execute` is `true` only for `silence_alert` (an open alert id is bound) and
  `create_snapshot` (a volume id and a non-empty name are bound). Every other action id stays
  `false`, including inspection, delete, failover and restore;
- `finding_id`, the row `GET /api/atlas/v1/ai/advisor/findings` returns later (newest first, operator).

Each run is stored. Reading the findings does not execute anything. Acknowledging an alert the
advisor points at is optional and two-person: `POST /alerts/{id}/ack/propose` then
`POST /alerts/{id}/ack/confirm` by a different operator. The single-step `POST /alerts/{id}/ack`
is unchanged.

The two whitelist actions run the same way, on `control_proposals` (15-minute TTL, a second
operator must confirm):

| Route | Body |
| --- | --- |
| `POST /api/atlas/v1/ai/advisor/actions/propose` | `{action_id, subject_id, reason?, secs?}` |
| `POST /api/atlas/v1/ai/advisor/actions/confirm` | `{proposal_id, action_id, subject_id}` by a different operator |

`silence_alert` silences that alert. `secs` defaults to 3600 and must be 60–86400. `create_snapshot`
takes a snapshot of that volume; the name is `advisor-` plus a short slug of the volume name.
Any other `action_id` is rejected. What-if and incidents stay non-executable.

## Modes

| Mode | Behavior |
| --- | --- |
| `local` | Deterministic analysis; no operational context leaves Atlas. |
| `auto` | Uses an OpenAI-compatible provider when configured, otherwise local; safely falls back on provider failure. |
| `llm` | Requires a configured provider and returns `503` if it fails. |

Configure an optional provider with `ATLAS_AI_BASE_URL`, `ATLAS_AI_MODEL`, and optionally
`ATLAS_AI_API_KEY` and `ATLAS_AI_TIMEOUT_SECS`. The provider may rewrite only the executive summary;
Atlas computes and retains authority over the score, evidence, and actions. Remote endpoints must
use HTTPS. Plain HTTP is permitted only for a loopback model endpoint.

### Narratives for anomalies and what-if

`GET /ai/anomalies` and `POST /ai/what-if` accept the same `?mode=` (default `local`). With `auto` or `llm`,
a configured provider adds a short plain-English `narrative` (and `narrative_mode`: `llm` or `local_fallback`)
to the response; with `local` both fields are `null` and nothing leaves Atlas. The anomaly narrative is only written
when at least one anomaly was detected; the model gets only the figures Atlas computed with
an instruction to treat every string as untrusted data, and the scores, anomalies and runbook are never taken
from the model. The MCP tools (`detect_anomalies`, `what_if_capacity`, `list_incidents`, `ops_advisor`) always
run in `local` mode: an agent cannot make Atlas call an external provider.

## Storage I/O risk from `atlas-io-agent`

Set `ATLAS_IO_AGENT_URL` (for example `http://atlas-io-agent.zyvor-system:5111`; optional
`ATLAS_IO_AGENT_TIMEOUT_SECS`, default 3, max 10) and `/ai/advisor` adds an `io_risk` block read
from the agent's `GET /io/risk` ([IO_RISK.md](IO_RISK.md)):

```json
"io_risk": {"status":"ok","level":"critical",
            "flagged":[{"device":"rbd0","verdict":"critical_latency"}],"detail":null}
```

- Informational only: it never changes `risk_score` or the runbook, and `can_execute` stays false.
- Fails open to *unavailable*: an unreachable, slow, oversized or malformed agent response gives
  `status: "unavailable"` plus a warning, never `healthy`. Unset URL means no `io_risk` field.
- The same agent URL adds an `io_ai` block from `GET /io/ai`: a heuristic I/O shape per device
  (`large_write`, `bulk_read`, `small_read`, `mixed`, `unknown`) with request sizes, p99 latency and a
  finding when the shape's latency expectation is missed. It is informational: it adds a warning but
  never changes `risk_score`. Shape names are whitelisted and the finding text is written by the
  gateway, so nothing free-form from the agent reaches the advisor or an LLM. See
  [IO_EBPF.md](IO_EBPF.md).
- The agent's output is untrusted: the level and verdicts are whitelisted, device names are
  sanitized and capped at 8, redirects are not followed, and the advisor sends none of it to the LLM provider
  ([Ask your data](#ask-your-data) sends the parsed GPU figures).
- If the agent has `ATLAS_IO_TOKEN` set, give the gateway the same value as
  `ATLAS_IO_AGENT_TOKEN` (never followed across redirects). Keep the agent on a cluster-internal
  Service either way. The gateway fetches it live per request, so the data is as fresh as the
  agent's last poll.

When authentication is enabled, the endpoint requires an operator-or-higher token and records an
`ai.advisor` audit event. Questions are capped at 512 characters, model output at 2,000 characters,
and only aggregate telemetry plus at most 20 alert titles is sent to the provider.

## Ask your data

`POST /api/atlas/v1/ai/ask` (console: the **Ask your data** panel on the Ops Advisor page) answers a
plain-language question with the configured OpenAI-compatible model over Atlas's own inventory. It
is read-only: it runs no action and `can_execute` is always `false`.

It is off until all of these are set; otherwise it returns `503`:

```bash
ATLAS_AI_ASK_ENABLED=1
ATLAS_AI_BASE_URL=https://your-model-endpoint.example.com/v1
ATLAS_AI_MODEL=your-model-name
ATLAS_AI_API_KEY=...   # if the endpoint needs one
```

Any endpoint that serves OpenAI-style `/chat/completions` should work, including NVIDIA NIM or a
local model server. It has been tested only against a mock endpoint, not against NIM, a real model or
GPU hardware. As for the advisor, plain HTTP is accepted only for a loopback address, so an
in-cluster model Service needs HTTPS; for a private CA set `ATLAS_AI_CA_CERT` to its PEM file. The Helm
chart can run NIM for you ([below](#nvidia-nim-in-the-cluster-helm)).

```bash
curl -sS -X POST http://127.0.0.1:5110/api/atlas/v1/ai/ask \
  -H 'Content-Type: application/json' \
  -d '{"question":"Which volumes are unhealthy?"}'
```

**What is sent to the model**, with the question:

- capacity and resource counts, and jobs failed in the last 15 minutes;
- volumes: totals over all of them, plus up to 50 (unhealthy first, then largest) with id, name,
  kind, state, health, size, namespace, PVC and StorageClass names;
- up to 20 open alerts (severity, source, resource and title; not descriptions or evidence);
- for platform callers: up to 20 clusters, 50 pools and 50 OSDs (with host names), and GPU/storage
  correlation figures when `ATLAS_IO_AGENT_URL` is set.

These are resource and host names: enable it only for an endpoint you may share them with. Backend
connection settings, native ids and credentials are not read into the request. The gateway's own
secrets and words shaped like credentials are replaced with `[redacted]` in the question and data;
this is best effort and cannot recognise every secret someone types into a question or a name.

An operator token is required. A tenant-confined operator's question is answered from that tenant's
volumes, alerts and job failures only. Each answered question records an `ai.ask` audit event with
the model and item counts; the question and answer are not stored. Answers are model output and can
be wrong. The assistant is not exposed as an MCP tool. It has no `bucket`, `snapshot` or `backup`
listings, only their counts.

## NVIDIA NIM in the cluster (Helm)

`nim.enabled=true` in the [Atlas chart](../deploy/helm/atlas/README.md) runs an NVIDIA NIM on a GPU node
and points the gateway at it. It is off by default. **It has not been run on a GPU or against a real NIM**:
the chart render and the gateway's TLS client are tested, the NIM settings come from NVIDIA's NIM for
LLMs 2.x documentation.

There is no default image or model. Each NIM and model has its own licence and access terms; review them
before you choose. You need the NVIDIA device plugin or GPU Operator, a driver that your NIM supports, and
a NIM that accepts the `NIM_SSL_*` variables.

The gateway accepts plain HTTP only from a loopback address, so NIM serves HTTPS itself and the gateway
trusts your CA in addition to the system roots (`ATLAS_AI_CA_CERT`). Create the Secrets in the gateway's
namespace (`zyvor-system`, or `rook-ceph` with `ceph.enabled`). The certificate must be signed by the CA,
not self-signed itself:

```bash
NS=zyvor-system
HOST=atlas-gateway-nim.$NS.svc   # atlas-gateway-ceph-nim with ceph.enabled
openssl req -x509 -newkey rsa:2048 -nodes -days 825 -subj /CN=atlas-nim-ca -keyout ca.key -out ca.crt
openssl req -newkey rsa:2048 -nodes -subj "/CN=$HOST" -keyout tls.key -out tls.csr
printf 'subjectAltName=DNS:%s\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' "$HOST" > ext.cnf
openssl x509 -req -in tls.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 825 -extfile ext.cnf -out tls.crt

kubectl -n $NS create secret generic atlas-nim-tls --from-file=tls.crt --from-file=tls.key --from-file=ca.crt
kubectl -n $NS create secret generic atlas-ngc-api --from-literal=NGC_API_KEY="$NGC_API_KEY"
kubectl -n $NS create secret docker-registry atlas-ngc-pull --docker-server=nvcr.io \
  --docker-username='$oauthtoken' --docker-password="$NGC_API_KEY"
```

Then add these values to your install or upgrade:

```yaml
nim:
  enabled: true
  image:
    repository: nvcr.io/nim/<publisher>/<model>
    tag: "<version>"
  model: <publisher>/<model>   # the name NIM serves (NIM_SERVED_MODEL_NAME)
  imagePullSecrets: [atlas-ngc-pull]
  ngcApiKeySecret:
    name: atlas-ngc-api       # leave empty if the image and model download without a key
  tls:
    secretName: atlas-nim-tls
```

This creates a one-replica Deployment requesting `nvidia.com/gpu` (`nim.gpu.count`), a ClusterIP Service on
port 8000, a model-cache PVC at `/opt/nim/.cache` (`nim.persistence`) and a NetworkPolicy that admits only
the gateway pods, because NIM has no authentication. It sets the gateway's `ATLAS_AI_BASE_URL`,
`ATLAS_AI_MODEL`, `ATLAS_AI_CA_CERT`, a 60 second timeout and, unless `nim.askData=false`,
`ATLAS_AI_ASK_ENABLED`. With a provider set, the Ops Advisor's narrative also uses it. The first start
downloads the model; the startup probe allows an hour. See `values.yaml` for `/dev/shm`, node selection,
tolerations and `runtimeClassName`. A renewed certificate needs a restart of the NIM pod.

## Incident correlation

`GET /api/atlas/v1/ai/incidents` groups related open alerts and recent job failures into incident
families: data safety, capacity, Ceph recovery, replication, job engine, availability, or
unclassified. Each incident includes the contributing signals, highest severity, a bounded
correlation-confidence score, a likely-cause explanation, and read-only inspection endpoints.

This is deterministic correlation rather than a claim of statistical causation. It reduces alert
fatigue while keeping every contributing signal visible to the operator.

## What-if capacity planning

`POST /api/atlas/v1/ai/what-if` projects risk without mutating inventory:

```json
{
  "add_capacity_bytes": 1099511627776,
  "horizon_days": 90,
  "projected_growth_bytes_per_day": 10737418240,
  "assume_alerts_resolved": false,
  "assume_recovery_complete": false
}
```

The response compares baseline and projected risk, capacity utilization, days-to-full, remaining
actions, and explicit assumptions. Horizons are limited to 1–365 days, added capacity to 1 EiB,
and growth must be finite and non-negative. The endpoint records an `ai.what_if` audit event and
always returns `can_execute: false`.

## Explainable anomaly detection

`GET /api/atlas/v1/ai/anomalies?minutes=360&sensitivity=3.5` analyzes persisted metric history
without an external model. It detects upward deviations in:

- capacity growth;
- read/write byte deltas;
- read/write operation deltas;
- concurrent jobs;
- open alerts.

The detector uses the median and median absolute deviation (MAD), which are resistant to older
spikes contaminating the baseline. Cumulative counters are converted to per-sample deltas before
analysis. Each result exposes its current value, baseline, MAD, percentage change, anomaly score,
severity, explanation, and a read-only inspection endpoint.

The query accepts a 15-minute to 14-day window and sensitivity from 2–10. Lower sensitivity finds
smaller deviations. Atlas also reports `telemetry_status` (`fresh`, `stale`, or `unavailable`) and
`latest_sample_age_minutes`. Detection is paused with a warning when the latest sample is over
15 minutes old, its timestamp is invalid, or telemetry is unavailable; old spikes are never
presented as current incidents. At least five history samples are required; Atlas returns a warning rather
than inventing a result when the baseline is insufficient.
