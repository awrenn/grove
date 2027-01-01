{{- define "grove.gatewayService" -}}
{{- if .Values.openshell.enabled -}}
{{- include "openshell.fullname" .Subcharts.openshell -}}
{{- else -}}
{{- .Values.gatewayService | default "openshell" -}}
{{- end -}}
{{- end -}}
{{- define "grove.gatewayClientSecret" -}}
{{- if .Values.openshell.enabled -}}
{{- .Values.openshell.server.tls.clientTlsSecretName | default "openshell-client-tls" -}}
{{- else -}}
{{- .Values.gatewayClientSecret | default "openshell-client-tls" -}}
{{- end -}}
{{- end -}}
{{- define "grove.gateway" -}}
{{- $name := include "grove.gatewayService" . -}}
{{- if .Values.openshell.enabled -}}
{{- $port := include "openshell.servicePort" .Subcharts.openshell -}}
{{- $short := printf "https://%s.%s.svc:%s" $name .Release.Namespace $port -}}
{{- if and (ne .Values.clusterDomain "cluster.local") (empty .Values.openshell.server.grpcEndpoint) -}}
{{- fail (printf "Set openshell.server.grpcEndpoint=%s for custom cluster DNS" $short) -}}
{{- end -}}
{{- .Values.gateway | default $short -}}
{{- else -}}
{{- .Values.gateway | default (printf "https://%s.%s.svc.%s:%d" $name .Release.Namespace .Values.clusterDomain (int .Values.gatewayPodPort)) -}}
{{- end -}}
{{- end -}}
{{- define "grove.gitea" -}}
{{- if .Values.gitea.enabled -}}
{{- printf "grove-gitea.%s.svc.%s" .Release.Namespace .Values.clusterDomain -}}
{{- else -}}
{{- required "Set gitea.host for an external server" .Values.gitea.host -}}
{{- end -}}
{{- end -}}

{{/* Let Kubernetes select the default on creation. Keep its choice on upgrade. */}}
{{- define "grove.claimClass" -}}
{{- $class := .class -}}
{{- if eq $class nil -}}
  {{- with (lookup "v1" "PersistentVolumeClaim" .namespace .name) -}}
    {{- $class = .spec.storageClassName -}}
  {{- end -}}
{{- end -}}
{{- if ne $class nil -}}
storageClassName: {{ $class | quote }}
{{- end -}}
{{- end -}}
