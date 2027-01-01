{{/*
Copyright (c) 2027 ZyvorAI Labs Private Limited.
SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
*/}}

{{- define "atlas.name" -}}
{{- .Values.nameOverride | default .Chart.Name -}}
{{- end -}}

{{- define "atlas.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride -}}
{{- else -}}
{{- $name := include "atlas.name" . -}}
{{- if .Values.ceph.enabled -}}
{{- printf "%s-gateway-ceph" $name -}}
{{- else -}}
{{- printf "%s-gateway" $name -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "atlas.namespace" -}}
{{- if .Values.ceph.enabled -}}
{{- .Values.ceph.rookNamespace -}}
{{- else -}}
{{- .Values.namespace.name -}}
{{- end -}}
{{- end -}}

{{- define "atlas.labels" -}}
app: {{ include "atlas.fullname" . }}
app.kubernetes.io/name: {{ include "atlas.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "atlas.authSecretName" -}}
{{- if .Values.auth.createSecret -}}
{{- include "atlas.fullname" . }}-auth
{{- else -}}
{{- .Values.auth.existingSecret -}}
{{- end -}}
{{- end -}}

{{- define "atlas.stateBackupEndpoint" -}}
{{- .Values.stateBackup.endpoint -}}
{{- end -}}

{{/* Cluster-scoped names must be unique per release: two installs (or one next to the raw
     deploy/k8s manifest, which owns `atlas-gateway-readonly`) would otherwise collide on the
     ClusterRole/ClusterRoleBinding. */}}
{{- define "atlas.clusterRoleName" -}}
{{- printf "%s-%s-readonly" (include "atlas.fullname" .) (include "atlas.namespace" .) -}}
{{- end -}}

{{/* Name of the Secret holding the console's TLS certificate and key. */}}
{{- define "atlas.tlsSecretName" -}}
{{- default (printf "%s-tls" (include "atlas.fullname" .)) .Values.service.https.secretName -}}
{{- end }}

{{/* One gateway pod per topology domain (values podAntiAffinity). */}}
{{- define "atlas.podAntiAffinity" -}}
{{- $term := dict "topologyKey" .Values.podAntiAffinity.topologyKey "labelSelector" (dict "matchLabels" (dict "app" (include "atlas.fullname" .))) -}}
{{- if eq .Values.podAntiAffinity.type "required" -}}
podAntiAffinity:
  requiredDuringSchedulingIgnoredDuringExecution:
    {{- toYaml (list $term) | nindent 4 }}
{{- else if eq .Values.podAntiAffinity.type "preferred" -}}
podAntiAffinity:
  preferredDuringSchedulingIgnoredDuringExecution:
    {{- toYaml (list (dict "weight" 100 "podAffinityTerm" $term)) | nindent 4 }}
{{- else -}}
{{- fail "podAntiAffinity.type must be required or preferred" -}}
{{- end -}}
{{- end -}}

{{/* Values a production profile must not be rendered without. */}}
{{- define "atlas.validateProduction" -}}
{{- if ne .Values.database.kind "postgres" }}{{ fail "production profile: database.kind must be postgres" }}{{ end }}
{{- if not .Values.database.existingSecret }}{{ fail "production profile: set database.existingSecret to a Secret holding the Postgres URL" }}{{ end }}
{{- if .Values.auth.createSecret }}{{ fail "production profile: auth.createSecret must be false; create the auth Secret yourself" }}{{ end }}
{{- if has (toString .Values.image.tag) (list "dev" "latest") }}{{ fail "production profile: pin an immutable image.tag (add -f values-release.yaml)" }}{{ end }}
{{- if .Values.oidc.enabled }}
{{- if not (hasPrefix "https://" .Values.oidc.issuerUrl) }}{{ fail "production profile: set oidc.issuerUrl to your identity provider's https issuer" }}{{ end }}
{{- if not (hasPrefix "https://" .Values.oidc.redirectUrl) }}{{ fail "production profile: set oidc.redirectUrl to https://<your host>/api/atlas/v1/auth/oidc/callback" }}{{ end }}
{{- if not .Values.oidc.clientId }}{{ fail "production profile: set oidc.clientId" }}{{ end }}
{{- if not .Values.oidc.clientSecretName }}{{ fail "production profile: set oidc.clientSecretName" }}{{ end }}
{{- end }}
{{- end -}}

{{/* PriorityClass of the gateway pod; empty when none is wanted. Cluster-scoped, so the created
     name is unique per release. */}}
{{- define "atlas.priorityClassName" -}}
{{- if .Values.priorityClass.name -}}
{{- .Values.priorityClass.name -}}
{{- else if .Values.priorityClass.create -}}
{{- printf "%s-%s" (include "atlas.fullname" .) (include "atlas.namespace" .) -}}
{{- end -}}
{{- end -}}

{{/* Name of the optional NIM Deployment, Service and PVC. */}}
{{- define "atlas.nimName" -}}
{{- printf "%s-nim" (include "atlas.fullname" .) -}}
{{- end -}}
