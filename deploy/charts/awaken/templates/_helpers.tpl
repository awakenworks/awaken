{{- define "awaken.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "awaken.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "awaken.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "awaken.labels" -}}
helm.sh/chart: {{ include "awaken.chart" . }}
app.kubernetes.io/name: {{ include "awaken.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "awaken.selectorLabels" -}}
app.kubernetes.io/name: {{ include "awaken.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "awaken.defaultTag" -}}
{{- printf "v%s" .Chart.AppVersion -}}
{{- end -}}

{{- define "awaken.image" -}}
{{- $tag := default (include "awaken.defaultTag" .root) .image.tag -}}
{{- printf "%s:%s" .image.repository $tag -}}
{{- end -}}

{{- define "awaken.coordinatorInternalUrl" -}}
{{- if .Values.worker.serverUrl -}}
{{- .Values.worker.serverUrl -}}
{{- else -}}
{{- printf "http://%s-coordinator-internal:%d" (include "awaken.fullname" .) (int .Values.coordinator.service.internalPort) -}}
{{- end -}}
{{- end -}}
