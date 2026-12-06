{{/*
trestle's generic workload chart: each entry of `services` is a Deployment (a StatefulSet
when it keeps `data`) with a Service of the same name, each entry of `jobs` a one-shot Job run
after every install and upgrade, and each entry of `serviceAliases` an extra Service. Every
name is the compose service name, so in-cluster DNS matches the compose network's.
*/}}

{{- define "workload.labels" -}}
app.kubernetes.io/component: {{ .name }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/part-of: trestle
trestle.dev/module: {{ .root.Values.module | default .root.Chart.Name | quote }}
{{- end }}

{{- define "workload.selector" -}}
app.kubernetes.io/component: {{ .name }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
{{- end }}

{{/* A container from a service or job entry: { c, name, root }. */}}
{{- define "workload.container" -}}
{{- $t := .root.Values.global.trestle -}}
- name: {{ .name }}
  image: {{ .c.image | quote }}
  {{- /* Never `Always` for a `:latest` tag: an image loaded into a kind node is used as is. */}}
  imagePullPolicy: {{ .c.imagePullPolicy | default "IfNotPresent" }}
  {{- with .c.command }}
  command: {{ toJson . }}
  {{- end }}
  {{- with .c.args }}
  args: {{ toJson . }}
  {{- end }}
  {{- if or .c.env .c.envFiles .c.passEnv }}
  env:
    {{- range $file := .c.envFiles }}
    {{- range $var, $key := (required (printf "no env file %s" $file) (index $t.envFiles $file)) }}
    - name: {{ $var }}
      valueFrom:
        secretKeyRef: { name: {{ $t.launchSecret }}, key: {{ $key }} }
    {{- end }}
    {{- end }}
    {{- range $var := .c.passEnv }}
    - name: {{ $var }}
      valueFrom:
        secretKeyRef: { name: {{ $t.launchSecret }}, key: {{ $var }}, optional: true }
    {{- end }}
    {{- range $var, $value := .c.env }}
    - name: {{ $var }}
      value: {{ $value | toString | toJson }}
    {{- end }}
  {{- end }}
  {{- with .c.ports }}
  ports:
    {{- range . }}
    - name: {{ .name }}
      containerPort: {{ .port }}
    {{- end }}
  {{- end }}
  {{- with .c.probe }}
  readinessProbe:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- if or .c.files .c.data .c.volumeMounts }}
  volumeMounts:
    {{- range $i, $f := .c.files }}
    - name: {{ printf "%s-f%d" $.name $i }}
      mountPath: {{ $f.mountPath }}
      subPath: content
      readOnly: true
    {{- end }}
    {{- with .c.data }}
    - name: data
      mountPath: {{ .mountPath }}
    {{- end }}
    {{- with .c.volumeMounts }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- end }}
{{- end }}

{{/* The volumes a container entry's `files` mount: { c, root }. */}}
{{- define "workload.fileVolumes" -}}
{{- $t := .root.Values.global.trestle -}}
{{- range $i, $f := .c.files }}
- name: {{ printf "%s-f%d" $.name $i }}
  {{- if hasKey $t.configs $f.path }}
  configMap:
    name: {{ index $t.configs $f.path }}
  {{- else if hasKey $t.secretFiles $f.path }}
  secret:
    secretName: {{ $t.launchSecret }}
    items:
      - key: {{ index $t.secretFiles $f.path }}
        path: content
  {{- else }}
  {{- fail (printf "%s mounts %s, which the chart has no file for" $.name $f.path) }}
  {{- end }}
{{- end }}
{{- end }}

{{/* Init containers that wait until each of `waitFor` accepts connections: { c, root }. */}}
{{- define "workload.waits" -}}
{{- $t := .root.Values.global.trestle -}}
{{- range $dep := .c.waitFor }}
{{- with index $t.ports $dep }}
- name: wait-{{ $dep }}
  image: {{ $t.waitImage | quote }}
  imagePullPolicy: IfNotPresent
  command: ["sh", "-c", {{ printf "until nc -z -w 2 %s %v; do echo waiting for %s; sleep 2; done" $dep . $dep | toJson }}]
{{- end }}
{{- end }}
{{- end }}
