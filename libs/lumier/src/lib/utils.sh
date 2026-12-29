#!/usr/bin/env bash

# The timeout covers a VM that has an address but does not answer yet.
SSH_OPTIONS=(-q -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR
    -o ConnectTimeout=10)

# Run a command that can take long. bash runs traps only between foreground
# commands or during `wait`, so without this `docker stop` would kill the
# container before cleanup could stop the VM.
interruptible() {
    "$@" <&0 &
    wait $!
}

# Function to wait for SSH to become available
wait_for_ssh() {
    local host_ip=$1
    local user=$2
    local password=$3
    local retry_interval=${4:-5}   # Default retry interval is 5 seconds
    local max_retries=${5:-20}    # Default maximum retries is 20 (0 for infinite)

    # Only show waiting message in debug mode
    if [ "${LUMIER_DEBUG:-0}" == "1" ]; then
        echo "Waiting for SSH to become available on $host_ip..."
    fi

    local retry_count=0
    while true; do
        # Try to connect via SSH
        # Add -q for completely silent operation, redirect stderr to /dev/null
        SSHPASS="$password" interruptible sshpass -e ssh "${SSH_OPTIONS[@]}" "$user@$host_ip" "exit" 2>/dev/null

        # Check the exit status of the SSH command
        if [ $? -eq 0 ]; then
            echo "SSH is ready on $host_ip!"
            return 0
        fi

        # Increment retry count
        ((retry_count++))
        
        # Exit if maximum retries are reached
        if [ $max_retries -ne 0 ] && [ $retry_count -ge $max_retries ]; then
            echo "Maximum retries reached. SSH is not available."
            return 1
        fi

        # Only show retry messages in debug mode
        if [ "${LUMIER_DEBUG:-0}" == "1" ]; then
            echo "SSH not ready. Retrying in $retry_interval seconds... (Attempt $retry_count)"
        fi
        interruptible sleep "$retry_interval"
    done
}

# Function to execute a script on a remote server using sshpass
execute_remote_script() {
    local host="$1"
    local user="$2"
    local password="$3"
    local script_path="$4"
    local vnc_password="$5"
    local data_folder="$6"

    # Check if all required arguments are provided
    if [ -z "$host" ] || [ -z "$user" ] || [ -z "$password" ] || [ -z "$script_path" ] || [ -z "$vnc_password" ]; then
        echo "Usage: execute_remote_script <host> <user> <password> <script_path> <vnc_password> [data_folder]"
        return 1
    fi

    # The VM always sees shared folders at this path, regardless of container path
    local shared_folder_path=""
    if [ -n "$data_folder" ]; then
        shared_folder_path="/Volumes/My Shared Files"
    fi

    # Everything goes over stdin: values quoted for bash, and nothing in the
    # VM's process list.
    local script_content
    script_content=$(
        printf 'set -- %q %q\n' "$vnc_password" "$data_folder"
        printf 'export VNC_PASSWORD=%q\n' "$vnc_password"
        if [ -n "$shared_folder_path" ]; then
            printf 'export SHARED_FOLDER_PATH=%q\n' "$shared_folder_path"
        fi
        printf 'export VNC_DEBUG=%q\n' "${LUMIER_DEBUG:-0}"
        cat "$script_path"
    ) || return 1

    local errors=/dev/null
    if [[ "${LUMIER_DEBUG:-0}" == "1" ]]; then
        errors=/dev/stderr
        echo "[DEBUG] Executing $script_path on $user@$host"
    fi

    if ! SSHPASS="$password" interruptible sshpass -e ssh "${SSH_OPTIONS[@]}" "$user@$host" "bash -s" 2>"$errors" <<<"$script_content"; then
        echo "Failed to execute script on remote host $host." >&2
        return 1
    fi
}

# Print a top-level field of a JSON object: nothing if it is missing or null, or
# if the input is not a JSON object.
extract_json_field() {
    printf '%s' "$2" | python3 -c '
import json, sys
try:
    value = json.load(sys.stdin).get(sys.argv[1])
except (ValueError, AttributeError):
    value = None
if value is not None:
    print(value if isinstance(value, str) else json.dumps(value))
' "$1"
}

extract_json_field_from_file() {
    local field_name=$1
    local json_file=$2
    local json_text
    json_text=$(<"$json_file")
    extract_json_field "$field_name" "$json_text"
}

extract_json_field_from_text() {
    local field_name=$1
    local json_text=$2
    extract_json_field "$field_name" "$json_text"
}
