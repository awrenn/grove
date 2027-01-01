#!/usr/bin/env bash
# Run against a disposable Grove installation with the tools_restart.py harness.
set -euo pipefail
context=${1:?Expected disposable k3d context}
namespace=${2:?Expected test namespace}
[[ "$context" == k3d-* && "$(kubectl config current-context)" == "$context" ]]
k() { kubectl --context "$context" -n "$namespace" "$@"; }
request() { "${GROVE_BIN:-grove}" --context "$context" -n "$namespace" agent request "$1"; }
k get configmap grove-runtime -o json | jq -e '.data["pairs.json"] | fromjson | .entrypoint[-1] == "/opt/grove/tools_restart.py"' >/dev/null
name="probe-$RANDOM"
uid=$(request "$(jq -nc --arg name "$name" '{action:"create",name:$name,labels:{},instructions:"Exercise the tools route."}')" | jq -er .uid)
run=$(request "$(jq -nc --arg name "$name" --arg uid "$uid" '{action:"run",name:$name,uid:$uid,task:"Verify tools continuity"}')")
query=$(jq -c --arg name "$name" --arg uid "$uid" '{action:"runStatus",name:$name,uid:$uid,runName:.name,runUid:.uid}' <<<"$run")
run_uid=$(jq -er .uid <<<"$run")
wait_phase() {
    local end=$((SECONDS+150)) status
    while (( SECONDS < end )); do
        status=$(request "$query")
        [[ $(jq -r .phase <<<"$status") == "$1" ]] && return 0
        jq -e '.terminal != true' <<<"$status" >/dev/null || break
        sleep 1
    done
    echo "Run $run_uid did not reach $1" >&2
    return 1
}
pair() {
    k get pods -o json | jq -ce '[.items[] | select(.metadata.name | contains("--")) |
        [.metadata.uid, .status.containerStatuses[0].restartCount]] | sort | select(length==2)'
}
ready() {
    k get endpointslice -l kubernetes.io/service-name=agent-operator -o json |
        jq '[.items[].endpoints[]? | select(.conditions.ready)] | length'
}
wait_phase Running
sleep 6
before=$(pair)
[[ $(ready) == 1 ]]
k rollout restart deployment/agent-operator
end=$((SECONDS+60))
while [[ $(ready) != 0 ]]; do (( SECONDS < end )); sleep 0.2; done
start=$(date +%s.%N)
sleep 4
stop=$(date +%s.%N)
[[ $(ready) == 0 ]]
k rollout status deployment/agent-operator --timeout=60s
[[ $(pair) == "$before" ]]
wait_phase Succeeded
k exec deployment/agent-operator -c controller -- agent-controller receipt "$run_uid" |
    jq -e --argjson a "$start" --argjson b "$stop" '
        select(.failure == null) | .answer | fromjson |
        {total:length, failures:map(select(.[1]!="ok"))|length,
         before:map(select(.[0]<$a))|length, during:map(select(.[0]>$a and .[0]<$b))|length,
         after:map(select(.[0]>$b))|length} |
        select(.failures==0 and .before>0 and .during>0 and .after>0)'
