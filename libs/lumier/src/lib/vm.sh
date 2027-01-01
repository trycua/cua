#!/usr/bin/env bash

# Initialize global flags
export PULL_IN_PROGRESS=0

# curl for the Lume API. The server accepts loopback Host names only, and
# requires its API token: LUME_API_TOKEN, or (for loopback hosts and
# host.docker.internal) the host's server.token mounted at LUME_API_TOKEN_FILE.
lume_curl() {
    local api_host="${LUME_API_HOST:-host.docker.internal}"
    local api_host_lc
    api_host_lc="$(printf '%s' "$api_host" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
    local token="${LUME_API_TOKEN:-}"
    local token_file="${LUME_API_TOKEN_FILE:-/run/lume/server.token}"
    token="${token#"${token%%[![:space:]]*}"}"
    token="${token%"${token##*[![:space:]]}"}"
    if [ -z "$token" ] && [ -r "$token_file" ] && [ ! -d "$token_file" ]; then
        case "$api_host_lc" in
            localhost|127.0.0.1|::1|"[::1]"|host.docker.internal)
                token="$(< "$token_file")"
                token="${token#"${token%%[![:space:]]*}"}"
                token="${token%"${token##*[![:space:]]}"}"
                ;;
        esac
    fi
    if [ -z "$token" ]; then
        echo "Warning: no Lume API token. Mount ~/.lume/server.token at $token_file or set LUME_API_TOKEN." >&2
        curl -H "Host: localhost:${LUME_API_PORT:-7777}" "$@"
        return
    fi
    case "$token" in
        *\"*|*\\*|*[[:cntrl:]]*)
            echo "Error: Lume API token contains unsupported characters." >&2
            return 1
            ;;
    esac
    # Passed as a config file, so the token is not in the process arguments.
    curl -K <(printf 'header = "Authorization: Bearer %s"\n' "$token") \
      -H "Host: localhost:${LUME_API_PORT:-7777}" "$@"
}

# A JSON object from key=string and key:=json arguments.
lume_json() {
    python3 -c '
import json, sys
out = {}
for arg in sys.argv[1:]:
    key, _, value = arg.partition("=")
    raw = key.endswith(":")
    out[key[:-1] if raw else key] = json.loads(value) if raw else value
print(json.dumps(out))
' "$@"
}

# A string as one URL path segment or query value.
url_encode() {
    python3 -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""))' "$1"
}

lume_api_url() {
    printf 'http://%s:%s/lume/%s' "${LUME_API_HOST:-host.docker.internal}" "${LUME_API_PORT:-7777}" "$1"
}

# Debug output goes to stderr: callers capture stdout. VNC URLs hold a password.
lume_debug() {
    if [[ "${LUMIER_DEBUG:-0}" == "1" ]]; then
        printf '[DEBUG] %s\n' "$*" | sed -E 's|(vnc:[^"]*:)[^"@]*@|\1***@|g' >&2
    fi
}

# Send a change to the Lume API: lume_send METHOD PATH [JSON]. A failure is
# reported with the server's answer.
lume_send() {
    local method="$1" path="$2" response
    local args=(-sS --fail-with-body --connect-timeout 10 -X "$method")
    if [ "$path" != pull ]; then
        args+=(--max-time 5000)  # an image pull takes as long as it takes
    fi
    if [ $# -gt 2 ]; then
        args+=(-H "Content-Type: application/json" -d "$3")
    fi
    lume_debug "$method /lume/$path ${3:-}"
    if ! response=$(lume_curl "${args[@]}" "$(lume_api_url "$path")"); then
        echo "Error: Lume API $method /lume/$path failed: $response" >&2
        return 1
    fi
    lume_debug "$response"
}

# Split [registry/][organization/]image[:tag] into REGISTRY, ORGANIZATION and
# IMAGE_NAME. An organization can have several parts. As in Docker, the first
# part is a registry only if it looks like a host.
parse_image_reference() {
    local repository=""
    IMAGE_NAME="${1##*/}"
    REGISTRY="ghcr.io"
    ORGANIZATION="trycua"
    if [[ "$1" == */* ]]; then
        repository="${1%/*}"
    fi
    case "${repository%%/*}" in
        *.*|*:*|localhost)
            REGISTRY="${repository%%/*}"
            repository="${repository#"$REGISTRY"}"
            repository="${repository#/}"
            ;;
    esac
    ORGANIZATION="${repository:-$ORGANIZATION}"
}

start_vm() {
    # Determine storage path for VM
    STORAGE_PATH="$HOST_STORAGE_PATH"
    if [ -z "$STORAGE_PATH" ]; then
        STORAGE_PATH="storage_${VM_NAME}"
    fi

    # Check if VM exists and its status using JSON format - quietly
    VM_INFO=$(lume_get "$VM_NAME" "$STORAGE_PATH")
    vm_status=$(extract_json_field "status" "$VM_INFO")

    # Check if VM not found error
    if [[ $VM_INFO == *"Virtual machine not found"* ]]; then
        parse_image_reference "$VERSION"
        echo "Pulling VM image $IMAGE_NAME..."
        lume_pull "$IMAGE_NAME" "$VM_NAME" "$STORAGE_PATH" "$REGISTRY" "$ORGANIZATION" || return 1
    elif [ -z "$vm_status" ]; then
        echo "Error: could not get VM '$VM_NAME' from the Lume API: ${VM_INFO:-no answer}" >&2
        return 1
    elif [ "$vm_status" = "running" ]; then
        # Settings and shared directories only apply to a VM that starts anew
        lume_stop "$VM_NAME" "$STORAGE_PATH" || return 1
    fi

    # Format memory size for display purposes
    MEMORY_DISPLAY="$RAM_SIZE"
    if [[ ! "$RAM_SIZE" == *"GB"* && ! "$RAM_SIZE" == *"MB"* ]]; then
        MEMORY_DISPLAY="${RAM_SIZE}MB"
    fi
    
    # Set VM parameters using the wrapper function
    if [[ "$LUMIER_DEBUG" == "1" ]]; then
        echo "Updating VM settings: cpu=$CPU_CORES memory=$MEMORY_DISPLAY display=$DISPLAY"
    fi
    lume_set "$VM_NAME" "$STORAGE_PATH" "$CPU_CORES" "$RAM_SIZE" "$DISPLAY" || return 1

    # Share the host directory if there is one
    local run_args=(--storage "$STORAGE_PATH")
    if [ -d "/shared" ]; then
        if [ -n "$HOST_SHARED_PATH" ]; then
            run_args+=("--shared-dir=$HOST_SHARED_PATH")
        else
            echo "Warning: /shared volume exists but HOST_SHARED_PATH is not set. Cannot mount volume."
        fi
    fi

    # The API answers once it accepted the request; the VM boots after that
    lume_run "${run_args[@]}" "$VM_NAME" || return 1

    # Wait for VM to be running and VNC URL to be available
    vm_ip=""
    vnc_url=""
    max_attempts=30
    attempt=0
    
    while [ $attempt -lt $max_attempts ]; do
        VM_INFO=$(lume_get "$VM_NAME" "$STORAGE_PATH")
        
        # Extract status, IP address, and VNC URL using the helper function
        vm_status=$(extract_json_field "status" "$VM_INFO")
        vm_ip=$(extract_json_field "ipAddress" "$VM_INFO")
        vnc_url=$(extract_json_field "vncUrl" "$VM_INFO")

        # Check if VM status is 'running' and we have IP and VNC URL
        if [ "$vm_status" = "running" ] && [ -n "$vm_ip" ] && [ -n "$vnc_url" ]; then
            break
        fi
        
        sleep 2
        attempt=$((attempt + 1))
    done
    
    if [ $attempt -ge $max_attempts ]; then
        echo "Timed out waiting for VM to start or VNC URL to become available."
        lume_stop "$VM_NAME" "$STORAGE_PATH" > /dev/null 2>&1
        return 1
    fi

    # Parse VNC URL to extract password and port
    VNC_PASSWORD=$(echo "$vnc_url" | sed -n 's/.*:\(.*\)@.*/\1/p')
    VNC_PORT=$(echo "$vnc_url" | sed -n 's/.*:\([0-9]\+\)$/\1/p')
    
    # Wait for SSH to become available
    wait_for_ssh "$vm_ip" "$HOST_USER" "$HOST_PASSWORD" 5 20

    # Export VNC variables for entry.sh to use
    export VNC_PORT
    export VNC_PASSWORD
    
    # Execute on-logon.sh if present
    on_logon_script="/run/lifecycle/on-logon.sh"
    
    # Only show detailed logs in debug mode
    if [ "${LUMIER_DEBUG:-0}" == "1" ]; then
        echo "Running on-logon.sh hook script on VM..."
    fi
    
    # Check if script exists
    if [ ! -f "$on_logon_script" ]; then
        echo "Warning: on-logon.sh hook script not found at $on_logon_script"
    else
        # Execute the remote script
        # The VM is up either way, so a failed hook does not stop it.
        execute_remote_script "$vm_ip" "$HOST_USER" "$HOST_PASSWORD" "$on_logon_script" "$VNC_PASSWORD" "$HOST_SHARED_PATH" ||
            echo "Warning: the on-logon hook did not run to completion." >&2
    fi
}

# Print the VM's JSON (or the API's error) from the storage location
lume_get() {
    local path response
    path="vms/$(url_encode "$1")?storage=$(url_encode "$2")"
    lume_debug "GET /lume/$path"
    response=$(lume_curl --connect-timeout 10 --max-time 60 -s "$(lume_api_url "$path")")
    lume_debug "$response"
    echo "$response"
}

# Set VM properties
lume_set() {
    local vm_name="$1"
    local storage="$2"
    local cpu="${3:-4}"
    local memory="${4:-8192}"
    local display="${5:-1024x768}"

    if [[ "$memory" =~ ^[0-9]+$ ]]; then
        # A plain number is in MB
        memory="$(awk "BEGIN { printf \"%.1f\", $memory/1024 }")GB"
    fi

    local body
    body=$(lume_json "cpu:=$cpu" "memory=$memory" "display=$display" "storage=$storage") || return 1
    lume_send PATCH "vms/$(url_encode "$vm_name")" "$body"
}

stop_vm() {
    local in_cleanup=${1:-false} # Optional first argument to indicate if called from cleanup trap
    echo "Stopping VM '$VM_NAME'..."
    STORAGE_PATH="$HOST_STORAGE_PATH"
    
    # Only show storage path in debug mode
    if [[ "$LUMIER_DEBUG" == "1" ]]; then
        echo "STORAGE_PATH: $STORAGE_PATH"
    fi
    
    VM_INFO=$(lume_get "$VM_NAME" "$STORAGE_PATH")
    vm_status=$(extract_json_field "status" "$VM_INFO")

    if [ "$vm_status" == "running" ]; then
        lume_stop "$VM_NAME" "$STORAGE_PATH"
    elif [ "$vm_status" == "stopped" ]; then
        echo "VM '$VM_NAME' is already stopped."
    elif [ "$in_cleanup" = true ]; then
        # If we are in the cleanup trap and status is unknown or VM not found, 
        # still attempt a stop just in case.
        echo "VM status is unknown ('$vm_status') or VM not found during cleanup. Attempting stop anyway."
        lume_stop "$VM_NAME" "$STORAGE_PATH"
        sleep 5
        echo "VM '$VM_NAME' stop command issued as a precaution."
    else
        echo "VM status is unknown ('$vm_status') or VM not found. Not attempting stop."
    fi
}

# Stop a VM in a storage location
lume_stop() {
    lume_send POST "vms/$(url_encode "$1")/stop" "$(lume_json "storage=$2")"
}

# Pull a VM image
lume_pull() {
    local image="$1"      # Image name with tag
    local vm_name="$2"    # Name for the new VM
    local storage="$3"    # Storage location
    local registry="${4:-ghcr.io}"  # Registry, default is ghcr.io
    local organization="${5:-trycua}" # Organization, default is trycua

    # Mark that pull is in progress for interrupt handling
    export PULL_IN_PROGRESS=1

    echo "Pulling image $image from $registry/$organization..."
    echo "You can check the pull progress using: lume logs -f"

    # A pull can take an hour, and `docker stop` must not wait for it.
    local status=0
    interruptible lume_send POST pull "$(lume_json "image=$image" "name=$vm_name" "registry=$registry" \
        "organization=$organization" "storage=$storage")" || status=1

    export PULL_IN_PROGRESS=0
    return "$status"
}

# Run a VM without a display, with an optional shared directory
lume_run() {
    # Parse args
    local fields=("noDisplay:=true" "recoveryMode:=false")
    local vm_name="lume_vm"
    while [[ $# -gt 0 ]]; do
        case $1 in
            --shared-dir=*)
                fields+=("sharedDirectories:=[$(lume_json "hostPath=${1#*=}" "readOnly:=false")]")
                shift
                ;;
            --storage)
                fields+=("storage=$2")
                shift 2
                ;;
            *)
                # Assume last arg is VM name if not an option
                vm_name="$1"
                shift
                ;;
        esac
    done

    lume_send POST "vms/$(url_encode "$vm_name")/run" "$(lume_json "${fields[@]}")"
}

# Delete a VM from a storage location
lume_delete() {
    lume_send DELETE "vms/$(url_encode "$1")?storage=$(url_encode "$2")"
}
