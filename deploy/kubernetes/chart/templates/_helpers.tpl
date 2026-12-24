{{/* The start of every name. */}}
{{- define "nova.name" -}}
{{- .Release.Name | trunc 40 | trimSuffix "-" -}}
{{- end -}}

{{/* What all objects of one release have. Selectors use it, so it must never change. */}}
{{- define "nova.selector" -}}
app.kubernetes.io/name: nova
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "nova.labels" -}}
{{ include "nova.selector" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ .Chart.Name }}-{{ .Chart.Version }}
{{- end -}}

{{/* The pod that accepts writes. */}}
{{- define "nova.writeTo" -}}
{{- $first := printf "%s-0" (include "nova.name" .) -}}
{{- .Values.writeTo | default $first -}}
{{- end -}}

{{/* A StatefulSet with servers of one role. Takes the root and the role: primary or replica. */}}
{{- define "nova.servers" -}}
{{- $root := .root -}}
{{- $values := .root.Values -}}
{{- $name := include "nova.name" .root -}}
{{- $isReplica := eq .role "replica" -}}
{{- $hasReplicas := gt (int $values.replicas) 0 -}}
{{- $tag := $values.image.tag -}}
{{- if and (not $isReplica) $values.image.primaryTag -}}
{{- $tag = $values.image.primaryTag -}}
{{- end -}}
{{- $scheme := "HTTP" -}}
{{- if $values.tls.secretName -}}
{{- $scheme = "HTTPS" -}}
{{- end -}}
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: {{ $name }}{{ if $isReplica }}-replica{{ end }}
  labels:
    {{- include "nova.labels" $root | nindent 4 }}
    app.kubernetes.io/component: {{ .role }}
spec:
  replicas: {{ if $isReplica }}{{ $values.replicas }}{{ else }}1{{ end }}
  serviceName: {{ $name }}-pods
  selector:
    matchLabels:
      {{- include "nova.selector" $root | nindent 6 }}
      app.kubernetes.io/component: {{ .role }}
  template:
    metadata:
      labels:
        {{- include "nova.selector" $root | nindent 8 }}
        app.kubernetes.io/component: {{ .role }}
      {{- with $values.podAnnotations }}
      annotations:
        {{- toYaml . | nindent 8 }}
      {{- end }}
    spec:
      # Kubernetes would otherwise set variables such as NOVA_PORT for the Services, which Nova and nova-cli would take
      # for settings.
      enableServiceLinks: false
      automountServiceAccountToken: false
      terminationGracePeriodSeconds: {{ $values.terminationGracePeriodSeconds }}
      {{- with $values.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with $values.nodeSelector }}
      nodeSelector:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with $values.tolerations }}
      tolerations:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with $values.affinity }}
      affinity:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        # The volume and the files of the Secrets belong to this group.
        fsGroup: 65532
        fsGroupChangePolicy: OnRootMismatch
        seccompProfile:
          type: RuntimeDefault
      {{- if $hasReplicas }}
      topologySpreadConstraints:
        - maxSkew: 1
          topologyKey: kubernetes.io/hostname
          whenUnsatisfiable: ScheduleAnyway
          labelSelector:
            matchLabels:
              {{- include "nova.selector" $root | nindent 14 }}
      {{- end }}
      containers:
        - name: nova
          image: {{ printf "%s:%s" $values.image.repository (toString $tag) | quote }}
          imagePullPolicy: {{ $values.image.pullPolicy }}
          env:
            # Not /data itself: many disks have a directory lost+found there, and Nova wants one of its own.
            - name: NOVA_DATA_DIR
              value: /data/nova
            - name: NOVA_STATUS_LISTEN
              value: 0.0.0.0:7423
            - name: NOVA_PASSWORD_FILE
              value: /etc/nova/password
            {{- if $values.tls.secretName }}
            # For nova-cli in the pod.
            - name: NOVA_LISTEN
              value: 127.0.0.1:7422
            - name: NOVA_TLS_LISTEN
              value: 0.0.0.0:7425
            - name: NOVA_TLS_CERT_FILE
              value: /etc/nova-tls/tls.crt
            - name: NOVA_TLS_KEY_FILE
              value: /etc/nova-tls/tls.key
            - name: NOVA_STATUS_TLS
              value: "true"
            {{- else }}
            - name: NOVA_LISTEN
              value: 0.0.0.0:7422
            {{- end }}
            {{- if $values.http.enabled }}
            - name: NOVA_HTTP_LISTEN
              value: 0.0.0.0:7424
            {{- if $values.tls.secretName }}
            - name: NOVA_HTTP_TLS
              value: "true"
            {{- end }}
            {{- end }}
            {{- if $hasReplicas }}
            # Lets others follow this server. A replica needs it for when it is promoted.
            - name: NOVA_REPLICATION
              value: "true"
            - name: NOVA_FAILOVER
              value: "off"
            - name: NOVA_USERS_FILE
              value: /etc/nova/users.toml
            - name: NOVA_PRIMARY_USER
              value: replica
            - name: NOVA_PRIMARY_PASSWORD_FILE
              value: /etc/nova/replica-password
            {{- if $values.tls.secretName }}
            - name: NOVA_PRIMARY_TLS
              value: "true"
            {{- if $values.tls.caKey }}
            - name: NOVA_PRIMARY_TLS_CA
              value: /etc/nova-tls/{{ $values.tls.caKey }}
            {{- end }}
            {{- else }}
            - name: NOVA_PRIMARY_ALLOW_UNENCRYPTED
              value: "true"
            {{- end }}
            {{- end }}
            {{- if or $isReplica (ne (include "nova.writeTo" $root) (printf "%s-0" $name)) }}
            # Only counts for an empty disk. Afterwards, the role that is stored there does.
            - name: NOVA_REPLICA_OF
              value: {{ include "nova.writeTo" $root }}.{{ $name }}-pods:{{ if $values.tls.secretName }}7425{{ else }}7422{{ end }}
            - name: NOVA_MAX_REPLICA_LAG_MS
              value: {{ $values.replication.maxLagMs | int | quote }}
            {{- end }}
            {{- range $setting, $value := $values.settings }}
            - name: NOVA_{{ $setting | upper }}
              value: {{ $value | toString | quote }}
            {{- end }}
          ports:
            - name: nova
              containerPort: {{ if $values.tls.secretName }}7425{{ else }}7422{{ end }}
            - name: status
              containerPort: 7423
            {{- if $values.http.enabled }}
            - name: http
              containerPort: 7424
            {{- end }}
          # Answers from the start on, also while Nova reads a long log. It fails only for what a restart repairs, and
          # never because the disk is full.
          livenessProbe:
            httpGet:
              path: /health
              port: status
              scheme: {{ $scheme }}
            periodSeconds: 10
            timeoutSeconds: 5
            failureThreshold: 6
          readinessProbe:
            httpGet:
              path: /ready
              port: status
              scheme: {{ $scheme }}
            periodSeconds: 5
            timeoutSeconds: 5
          {{- with $values.resources }}
          resources:
            {{- toYaml . | nindent 12 }}
          {{- end }}
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: ["ALL"]
          volumeMounts:
            - name: data
              mountPath: /data
            # The whole directory, not single files: only then do changes of the Secret arrive while Nova runs.
            - name: secret
              mountPath: /etc/nova
              readOnly: true
            {{- if $values.tls.secretName }}
            - name: tls
              mountPath: /etc/nova-tls
              readOnly: true
            {{- end }}
            {{- with $values.extraVolumeMounts }}
            {{- toYaml . | nindent 12 }}
            {{- end }}
      volumes:
        - name: secret
          secret:
            secretName: {{ $values.existingSecret }}
            defaultMode: 0440
        {{- if $values.tls.secretName }}
        - name: tls
          secret:
            secretName: {{ $values.tls.secretName }}
            defaultMode: 0440
        {{- end }}
        {{- with $values.extraVolumes }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
  volumeClaimTemplates:
    - metadata:
        name: data
      spec:
        accessModes: ["ReadWriteOnce"]
        {{- with $values.storage.className }}
        storageClassName: {{ . }}
        {{- end }}
        resources:
          requests:
            storage: {{ $values.storage.size }}
{{- end -}}

{{/* The ports of a Service for clients. */}}
{{- define "nova.ports" -}}
- name: nova
  port: {{ if .Values.tls.secretName }}7425{{ else }}7422{{ end }}
  targetPort: nova
{{- if .Values.http.enabled }}
- name: http
  port: 7424
  targetPort: http
{{- end }}
{{- end -}}
