#!/usr/bin/env python3
"""
Azure Batch orchestration script for Windows Arena benchmark.

Usage:
    python run_azure_batch.py --experiments_json experiments.json
    python run_azure_batch.py --exp_name gpt4o --num_workers 1 --model_name gpt-4o
"""

import argparse
import base64
import json
import logging
import os
import re
import shlex
import signal
import sys
import time
import traceback
from datetime import datetime, timedelta
from pathlib import Path
from typing import Any, Callable, Dict, Iterator, List, Optional, Tuple

import azure.batch.models as batchmodels

# Azure Batch SDK
from azure.batch import BatchServiceClient
from azure.batch.batch_auth import SharedKeyCredentials

# Azure Storage SDK
from azure.storage.blob import (
    BlobServiceClient,
    ContainerSasPermissions,
    generate_container_sas,
)

# ============================================================================
# Configuration Loading
# ============================================================================


def load_config() -> Dict[str, Any]:
    """Load Azure configuration from .env.local file"""
    script_dir = Path(__file__).parent
    env_path = script_dir / ".." / ".env.local"

    config = {}
    with env_path.resolve().open("r") as f:
        for line in f:
            line = line.strip()
            # Skip empty lines and comments
            if not line or line.startswith("#"):
                continue
            # Parse KEY=value
            if "=" in line:
                key, value = line.split("=", 1)
                config[key.strip()] = value.strip()

    return config


def parse_bool(text: str) -> bool:
    """An argparse type for true/false."""
    try:
        return {"true": True, "false": False}[text.lower()]
    except KeyError:
        raise argparse.ArgumentTypeError(f"expected true or false, got {text!r}") from None


def load_args(argv: Optional[List[str]] = None) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Parse command line arguments.

    Returns:
        All arguments, and only those that were given (not left at their default)
    """
    parser = argparse.ArgumentParser(description="Run Windows Arena benchmark on Azure Batch")

    # Experiment parameters (same as run_azure.py)
    parser.add_argument("--agent", default="navi", help="Agent to use (default: navi)")
    parser.add_argument(
        "--docker_img_name",
        default="winarenamlacr.azurecr.io/winarena:latest",
        help="Docker image name (defaults to ACR)",
    )
    parser.add_argument("--exp_name", default="exp0", help="Experiment name")
    parser.add_argument("--num_workers", type=int, default=1, help="Number of parallel workers")
    parser.add_argument(
        "--json_name", default="evaluation_examples_windows/test_all.json", help="Test JSON file"
    )
    parser.add_argument("--model_name", default="gpt-4o-mini", help="Model name")
    parser.add_argument("--som_origin", default="oss", help="SOM origin (oss, a11y, mixed)")
    parser.add_argument("--a11y_backend", default="uia", help="Accessibility backend (uia, win32)")

    # Azure Batch specific parameters
    parser.add_argument(
        "--pool_vm_size",
        default="Standard_D4s_v3",
        help="VM size for pool (default: Standard_D4s_v3)",
    )
    parser.add_argument(
        "--pool_node_count", type=int, default=None, help="Fixed pool size (default: num_workers)"
    )
    parser.add_argument(
        "--auto_cleanup",
        type=parse_bool,
        default=True,
        help="Delete pool after job completion",
    )

    # Batch experiment management
    parser.add_argument("--experiments_json", help="Path to JSON file with multiple experiments")
    parser.add_argument(
        "--update_json",
        action="store_true",
        help="Write the given arguments into every experiment of --experiments_json, run nothing",
    )

    args = vars(parser.parse_args(argv))
    # argparse leaves an attribute that is already there alone unless it is given.
    unset = object()
    given = vars(parser.parse_args(argv, argparse.Namespace(**dict.fromkeys(args, unset))))
    given = {key: value for key, value in given.items() if value is not unset}
    if args["update_json"]:
        if not args["experiments_json"]:
            parser.error("--update_json needs --experiments_json")
        if "exp_name" in given:
            parser.error("--exp_name would give every experiment the same name")
    return args, given


def load_experiments(json_path: str) -> Dict[str, Any]:
    """Load experiments from JSON file"""
    with open(json_path, "r") as f:
        return json.load(f)


def save_experiments(experiments: Dict[str, Any], json_path: str):
    """Save experiments to JSON file"""
    with open(json_path, "w") as f:
        json.dump(experiments, f, indent=2)


# ============================================================================
# Azure Client Setup
# ============================================================================


def create_batch_client(azure_config: Dict[str, Any]) -> BatchServiceClient:
    """Create Azure Batch client with credentials"""
    credentials = SharedKeyCredentials(
        account_name=azure_config["AZURE_BATCH_ACCOUNT_NAME"],
        key=azure_config["AZURE_BATCH_ACCOUNT_KEY"],
    )
    return BatchServiceClient(
        credentials=credentials, batch_url=f"https://{azure_config['AZURE_BATCH_ACCOUNT_URL']}"
    )


def create_blob_client(azure_config: Dict[str, Any]) -> BlobServiceClient:
    """Create Azure Blob Storage client"""
    connection_string = (
        f"DefaultEndpointsProtocol=https;"
        f"AccountName={azure_config['AZURE_STORAGE_ACCOUNT_NAME']};"
        f"AccountKey={azure_config['AZURE_STORAGE_ACCOUNT_KEY']};"
        f"EndpointSuffix=core.windows.net"
    )
    return BlobServiceClient.from_connection_string(connection_string)


# ============================================================================
# Secrets
# ============================================================================


def task_secrets(azure_config: Dict[str, Any]) -> Dict[str, str]:
    """The environment variables of a task that only the task may see."""
    secrets = {"AZURE_STORAGE_SAS": azure_config.get("AZURE_STORAGE_SAS", "")}
    if azure_config.get("OPENAI_API_KEY"):
        secrets["OPENAI_API_KEY"] = azure_config["OPENAI_API_KEY"]
    elif azure_config.get("AZURE_API_KEY") and azure_config.get("AZURE_ENDPOINT"):
        secrets["AZURE_API_KEY"] = azure_config["AZURE_API_KEY"]
        secrets["AZURE_ENDPOINT"] = azure_config["AZURE_ENDPOINT"]
    else:
        raise ValueError(
            "Either OPENAI_API_KEY or both AZURE_API_KEY and AZURE_ENDPOINT must be provided"
        )
    return secrets


def secrets_blob(blob_service: BlobServiceClient, azure_config: Dict[str, Any], job_id: str) -> Any:
    """The blob with the secrets of a job, in the input container the nodes mount.

    Everything in a task (command line, environment settings, resource file URLs)
    is shown to everyone who can read the job. Reading this blob takes access to
    the storage account.
    """
    return blob_service.get_blob_client(
        container=azure_config["AZURE_STORAGE_CONTAINER_INPUT"], blob=secrets_path(job_id)
    )


def secrets_path(job_id: str) -> str:
    """Name of the secrets blob, which is also its path under the mount."""
    return f".cua-secrets/{job_id}.env"


def secrets_script(secrets: Dict[str, str]) -> bytes:
    """``secrets`` as a shell script that exports them."""
    return "".join(f"export {k}={shlex.quote(v)}\n" for k, v in secrets.items()).encode()


# ============================================================================
# Waiting and Cleanup
# ============================================================================

#: Failed reads in a row after which a wait gives up. One dropped connection
#: must not end (and delete) a run of many hours.
MAX_POLL_FAILURES = 5
DELETE_ATTEMPTS = 5


def poll(read: Callable[[], Any], what: str, interval: float, timeout: timedelta) -> Iterator[Any]:
    """Yield ``read()`` every ``interval`` seconds; TimeoutError after ``timeout``."""
    deadline = time.monotonic() + timeout.total_seconds()
    failures = 0
    while time.monotonic() < deadline:
        try:
            value = read()
        except Exception as e:
            failures += 1
            if failures >= MAX_POLL_FAILURES:
                raise
            logging.warning(f"Cannot read {what} ({failures}/{MAX_POLL_FAILURES}): {e}")
        else:
            failures = 0
            yield value
        time.sleep(interval)
    raise TimeoutError(f"Gave up waiting for {what} after {timeout}")


def delete_resource(what: str, delete: Callable[[], Any]) -> bool:
    """Delete something, with retries. Returns whether it is gone (or going)."""
    for attempt in range(1, DELETE_ATTEMPTS + 1):
        try:
            delete()
            logging.info(f"Deleted {what}")
            return True
        except Exception as e:
            text = f"{type(e).__name__} {e}"
            if re.search(r"(Pool|Job|Blob|Resource)NotFound|(Pool|Job)BeingDeleted", text):
                return True
            logging.warning(f"Cannot delete {what} ({attempt}/{DELETE_ATTEMPTS}): {e}")
            if attempt < DELETE_ATTEMPTS:
                time.sleep(2**attempt)
    return False


# ============================================================================
# Pool Management
# ============================================================================


def container_registries(
    docker_image: str, azure_config: Dict[str, Any]
) -> Optional[List[batchmodels.ContainerRegistry]]:
    """The private registry ``docker_image`` needs, for the pool's container configuration.

    This is the field Batch has for registry credentials, and Batch logs in with
    them itself. A command line is shown to everyone who can read the pool.
    (A managed identity here needs a pool that has one. Only the management API
    creates such pools; this script uses the account key.)
    """
    server = azure_config.get("AZURE_ACR_SERVER", "")
    if not server or docker_image.split("/", 1)[0] != server:
        return None
    username = azure_config.get("AZURE_ACR_USERNAME")
    password = azure_config.get("AZURE_ACR_PASSWORD")
    if not username or not password:
        raise ValueError(
            f"{docker_image} is in {server}: set AZURE_ACR_USERNAME and AZURE_ACR_PASSWORD"
        )
    return [
        batchmodels.ContainerRegistry(registry_server=server, user_name=username, password=password)
    ]


def create_pool(
    batch_client: BatchServiceClient,
    pool_id: str,
    vm_size: str,
    node_count: int,
    docker_image: str,
    azure_config: Dict[str, Any],
) -> None:
    """Create a container-enabled pool with privileged mode support"""

    logging.info(f"Creating pool {pool_id} with {node_count} nodes of size {vm_size}...")

    # Container configuration
    # Note: We don't pre-fetch the image here because it's ~40GB and would fill the temp disk
    # Instead, the start task moves Docker to the OS disk, and Batch pulls the image
    # (logged in to container_registries) when the first task starts on a node
    container_conf = batchmodels.ContainerConfiguration(
        type="dockerCompatible",
        container_image_names=[],
        container_registries=container_registries(docker_image, azure_config),
    )

    # Virtual machine configuration using Ubuntu with container support
    # Use OSDisk with larger size to accommodate large container images (~40GB for winarena)
    os_disk = batchmodels.OSDisk(
        ephemeral_os_disk_settings=None,  # Use managed disk, not ephemeral
        caching=batchmodels.CachingType.read_write,
        managed_disk=batchmodels.ManagedDisk(
            storage_account_type=batchmodels.StorageAccountType.standard_lrs
        ),
        disk_size_gb=128,  # Large enough for ~40GB container image + OS + temp space
    )

    vm_configuration = batchmodels.VirtualMachineConfiguration(
        image_reference=batchmodels.ImageReference(
            publisher="microsoft-azure-batch",
            offer="ubuntu-server-container",
            sku="20-04-lts",
            version="latest",
        ),
        node_agent_sku_id="batch.node.ubuntu 20.04",
        container_configuration=container_conf,
        os_disk=os_disk,
    )

    # Start task to prepare the node: configure Docker to use the OS disk instead of
    # the temp disk (for large images).
    # Its command line is readable by anyone who can read the pool: no secrets in it.
    # Note: No need to stop systemd-resolved/named/nginx - with --privileged mode,
    # the container has its own network namespace and dnsmasq runs isolated inside it.
    start_task_script = """#!/bin/bash
set -ex
echo "Starting node configuration..."

# Configure Docker to use OS disk for data (the 128GB managed disk we configured)
echo "Configuring Docker to use OS disk for image storage..."
mkdir -p /var/lib/docker_new
systemctl stop docker 2>/dev/null || true

# Create Docker daemon config to use the new data-root
mkdir -p /etc/docker
cat > /etc/docker/daemon.json << 'DOCKEREOF'
{"data-root": "/var/lib/docker_new", "storage-driver": "overlay2"}
DOCKEREOF

cat /etc/docker/daemon.json

# Start Docker with new config
systemctl start docker
df -h
echo "Node startup complete"
"""
    # Encode the script as base64 to avoid shell escaping issues
    encoded_script = base64.b64encode(start_task_script.encode()).decode()

    start_task = batchmodels.StartTask(
        command_line=f'/bin/bash -c "echo {encoded_script} | base64 -d | bash"',
        user_identity=batchmodels.UserIdentity(
            auto_user=batchmodels.AutoUserSpecification(
                scope=batchmodels.AutoUserScope.pool,
                elevation_level=batchmodels.ElevationLevel.admin,
            )
        ),
        wait_for_success=True,
        max_task_retry_count=2,
    )

    # Pool specification
    pool = batchmodels.PoolAddParameter(
        id=pool_id,
        vm_size=vm_size,
        virtual_machine_configuration=vm_configuration,
        target_dedicated_nodes=node_count,
        target_low_priority_nodes=0,
        start_task=start_task,
        task_scheduling_policy=batchmodels.TaskSchedulingPolicy(
            node_fill_type=batchmodels.ComputeNodeFillType.pack
        ),
        enable_inter_node_communication=False,
        task_slots_per_node=1,
        mount_configuration=[
            batchmodels.MountConfiguration(
                azure_blob_file_system_configuration=batchmodels.AzureBlobFileSystemConfiguration(
                    account_name=azure_config["AZURE_STORAGE_ACCOUNT_NAME"],
                    account_key=azure_config["AZURE_STORAGE_ACCOUNT_KEY"],
                    container_name=azure_config["AZURE_STORAGE_CONTAINER_INPUT"],
                    relative_mount_path="input",  # Will mount to $AZ_BATCH_NODE_MOUNTS_DIR/input
                    blobfuse_options="-o attr_timeout=240 -o entry_timeout=240 -o negative_timeout=120 --file-cache-timeout-in-seconds=120",
                )
            )
        ],
    )

    try:
        batch_client.pool.add(pool)
        logging.info(f"Pool {pool_id} created successfully")
    except batchmodels.BatchErrorException as e:
        if "PoolExists" in str(e):
            logging.info(f"Pool {pool_id} already exists, reusing...")
        else:
            raise


def wait_for_pool_ready(
    batch_client: BatchServiceClient, pool_id: str, target_nodes: int, timeout_minutes: int = 30
) -> bool:
    """Wait for pool nodes to be ready"""

    logging.info(f"Waiting for pool {pool_id} to be ready...")

    def read() -> Tuple[Any, List[Any]]:
        pool = batch_client.pool.get(pool_id)
        steady = pool.allocation_state == batchmodels.AllocationState.steady
        return pool, list(batch_client.compute_node.list(pool_id)) if steady else []

    for pool, nodes in poll(read, f"pool {pool_id}", 30, timedelta(minutes=timeout_minutes)):
        logging.info(
            f"Pool allocation state: {pool.allocation_state}, "
            f"dedicated nodes: {pool.current_dedicated_nodes}/{pool.target_dedicated_nodes}"
        )
        if pool.allocation_state != batchmodels.AllocationState.steady:
            continue

        # Neither is going to change, and the other nodes are billed meanwhile.
        if pool.resize_errors:
            reasons = "; ".join(f"{e.code}: {e.message}" for e in pool.resize_errors)
            raise RuntimeError(f"Pool {pool_id} did not get its nodes: {reasons}")
        failed_nodes = [
            n for n in nodes if n.state == batchmodels.ComputeNodeState.start_task_failed
        ]
        if failed_nodes:
            for node in failed_nodes:
                info = node.start_task_info and node.start_task_info.failure_info
                logging.error(f"  Node {node.id}: {info.message if info else 'Unknown error'}")
            raise RuntimeError(f"The start task failed on {len(failed_nodes)} nodes of {pool_id}")

        ready = (batchmodels.ComputeNodeState.idle, batchmodels.ComputeNodeState.running)
        ready_nodes = [n for n in nodes if n.state in ready]
        if len(ready_nodes) >= target_nodes:
            logging.info(f"Pool {pool_id} is ready with {len(ready_nodes)} nodes")
            return True

    raise AssertionError("unreachable: poll() raises when time is up")


# ============================================================================
# Job Management
# ============================================================================


def create_job(batch_client: BatchServiceClient, job_id: str, pool_id: str):
    """Create a job on the specified pool"""

    logging.info(f"Creating job {job_id} on pool {pool_id}...")

    job = batchmodels.JobAddParameter(
        id=job_id,
        pool_info=batchmodels.PoolInformation(pool_id=pool_id),
        # A job without tasks counts as complete: terminate_job here could end it
        # before its tasks are added. See finish_job_with_its_tasks().
        on_all_tasks_complete=batchmodels.OnAllTasksComplete.no_action,
        on_task_failure=batchmodels.OnTaskFailure.no_action,
    )

    try:
        batch_client.job.add(job)
        logging.info(f"Job {job_id} created successfully")
    except batchmodels.BatchErrorException as e:
        if "JobExists" in str(e):
            logging.info(f"Job {job_id} already exists")
        else:
            raise


def finish_job_with_its_tasks(batch_client: BatchServiceClient, job_id: str):
    """End the job when its tasks end; call this once they are all added."""
    batch_client.job.patch(
        job_id,
        batchmodels.JobPatchParameter(
            on_all_tasks_complete=batchmodels.OnAllTasksComplete.terminate_job
        ),
    )


# ============================================================================
# Storage Operations
# ============================================================================


def generate_container_sas_url(
    azure_config: Dict[str, Any],
    container_name: str,
    permissions: str = "rl",
    expiry_hours: int = 48,
) -> str:
    """Generate SAS URL for a blob container"""

    sas_token = generate_container_sas(
        account_name=azure_config["AZURE_STORAGE_ACCOUNT_NAME"],
        container_name=container_name,
        account_key=azure_config["AZURE_STORAGE_ACCOUNT_KEY"],
        permission=ContainerSasPermissions(
            read="r" in permissions,
            list="l" in permissions,
            write="w" in permissions,
            delete="d" in permissions,
        ),
        expiry=datetime.utcnow() + timedelta(hours=expiry_hours),
    )

    return f"https://{azure_config['AZURE_STORAGE_ACCOUNT_NAME']}.blob.core.windows.net/{container_name}?{sas_token}"


def create_output_files(azure_config: Dict[str, Any], exp_name: str, worker_id: int) -> list:
    """Create output file upload specification"""

    # Shown to everyone who can read the task: it must not open other results.
    container_url = generate_container_sas_url(
        azure_config, azure_config["AZURE_STORAGE_CONTAINER_OUTPUT"], permissions="w"
    )

    return [
        # Upload Batch stdout/stderr
        batchmodels.OutputFile(
            file_pattern="../std*.txt",
            destination=batchmodels.OutputFileDestination(
                container=batchmodels.OutputFileBlobContainerDestination(
                    container_url=container_url, path=f"{exp_name}/worker_{worker_id}/logs"
                )
            ),
            upload_options=batchmodels.OutputFileUploadOptions(
                upload_condition=batchmodels.OutputFileUploadCondition.task_completion
            ),
        ),
        # Upload all output files from agent_outputs
        batchmodels.OutputFile(
            file_pattern="agent_outputs/**/*",
            destination=batchmodels.OutputFileDestination(
                container=batchmodels.OutputFileBlobContainerDestination(
                    container_url=container_url, path=f"{exp_name}/worker_{worker_id}"
                )
            ),
            upload_options=batchmodels.OutputFileUploadOptions(
                upload_condition=batchmodels.OutputFileUploadCondition.task_completion
            ),
        ),
    ]


# ============================================================================
# Task Creation
# ============================================================================


def create_task(
    batch_client: BatchServiceClient,
    job_id: str,
    task_id: str,
    worker_id: int,
    num_workers: int,
    exp_name: str,
    config: Dict[str, Any],
    azure_config: Dict[str, Any],
) -> None:
    """Create a task for a single worker"""

    logging.info(f"Creating task {task_id} (worker {worker_id}/{num_workers})...")

    # Environment variables. Everyone who can read the task can read them, so the
    # secrets come from secrets_blob() instead.
    env_settings = [
        batchmodels.EnvironmentSetting(name="WORKER_ID", value=str(worker_id)),
        batchmodels.EnvironmentSetting(name="NUM_WORKERS", value=str(num_workers)),
        batchmodels.EnvironmentSetting(name="EXP_NAME", value=exp_name),
        # Storage settings for azcopy
        batchmodels.EnvironmentSetting(
            name="AZURE_STORAGE_ACCOUNT", value=azure_config["AZURE_STORAGE_ACCOUNT_NAME"]
        ),
        batchmodels.EnvironmentSetting(
            name="AZURE_STORAGE_CONTAINER", value=azure_config["AZURE_STORAGE_CONTAINER_INPUT"]
        ),
    ]

    # Container settings with privileged mode for NET_ADMIN capability
    # Mount the blobfuse mount point into the container
    # Note: The winarena image has entrypoint ["/bin/bash", "-c"], so command_line should be
    # the script content directly (not wrapped in /bin/bash -c again)
    # Using taskWorkingDirectory sets container's cwd to the task working directory and
    # stdout/stderr are captured to stdout.txt/stderr.txt
    container_settings = batchmodels.TaskContainerSettings(
        image_name=config["docker_img_name"],
        container_run_options=(
            "--privileged "
            "--shm-size=16g "
            "-v /mnt/batch/tasks/fsmounts/input:/mnt/input "  # No :ro - VM needs write access to storage
        ),
        working_directory=batchmodels.ContainerWorkingDirectory.task_working_directory,
    )

    # The script that runs inside the container. It is encoded as a whole, so no
    # shell on the way (the node's, or the image's entrypoint ["/bin/bash", "-c"])
    # expands or splits any of it.
    result_dir = f"agent_outputs/{exp_name}"
    client = [
        "python",
        "run.py",
        *("--agent_name", config["agent"]),
        *("--worker_id", str(worker_id)),
        *("--num_workers", str(num_workers)),
        *("--test_all_meta_path", config["json_name"]),
        *("--model", config["model_name"]),
        *("--som_origin", config["som_origin"]),
        *("--a11y_backend", config["a11y_backend"]),
        *("--emulator_ip", "172.30.0.2"),
    ]
    script = f"""set -e
echo 'Starting Windows Arena task for worker {worker_id}...'
echo 'Timestamp:' $(date)
echo 'Working directory:' $(pwd)
. {shlex.quote(f"/mnt/input/{secrets_path(job_id)}")}
echo 'Mount contents (/mnt/input):'
ls -la /mnt/input/ 2>/dev/null || echo 'Mount empty or not accessible'
# azcopy, because blobfuse has I/O issues with large files
echo 'Downloading storage files using azcopy (this may take a few minutes)...'
mkdir -p /storage
azcopy copy "https://${{AZURE_STORAGE_ACCOUNT}}.blob.core.windows.net/${{AZURE_STORAGE_CONTAINER}}/storage/*?${{AZURE_STORAGE_SAS}}" /storage/ --recursive
echo 'Storage contents:'
ls -la /storage/ 2>/dev/null || echo 'Storage empty or not accessible'
mkdir -p ./{result_dir}
echo 'Testing NET_ADMIN capability...'
ip link add dummy0 type dummy 2>/dev/null && echo 'NET_ADMIN: OK' || echo 'NET_ADMIN: FAILED'
ip link delete dummy0 2>/dev/null || true
echo 'Starting Windows VM...'
/entry_setup.sh
echo 'Running benchmark client...'
cd /client
{shlex.join(client)} --result_dir "$AZ_BATCH_TASK_WORKING_DIR/{result_dir}"
echo 'Task completed successfully'
"""
    encoded_script = base64.b64encode(script.encode()).decode()
    # From a file: a program that reads stdin would eat a piped script.
    command_line = (
        f'"echo {encoded_script} | base64 -d > /tmp/cua-task.sh && exec bash /tmp/cua-task.sh"'
    )

    # No resource files needed - using blobfuse mount instead

    # Output file specifications
    output_files = create_output_files(azure_config, exp_name, worker_id)

    task = batchmodels.TaskAddParameter(
        id=task_id,
        command_line=command_line,
        container_settings=container_settings,
        environment_settings=env_settings,
        # No resource_files - using blobfuse mount instead
        output_files=output_files,
        user_identity=batchmodels.UserIdentity(
            auto_user=batchmodels.AutoUserSpecification(
                scope=batchmodels.AutoUserScope.pool,
                elevation_level=batchmodels.ElevationLevel.admin,
            )
        ),
        constraints=batchmodels.TaskConstraints(
            max_wall_clock_time=timedelta(hours=12), retention_time=timedelta(days=7)
        ),
    )

    batch_client.task.add(job_id, task)
    logging.info(f"Task {task_id} created successfully")


# ============================================================================
# Monitoring
# ============================================================================


def wait_for_tasks_complete(
    batch_client: BatchServiceClient, job_id: str, num_tasks: int, timeout_hours: int = 12
) -> bool:
    """Wait for the ``num_tasks`` tasks of a job; returns whether all succeeded"""

    logging.info(f"Waiting for job {job_id} tasks to complete...")

    def read() -> List[Any]:
        return list(batch_client.task.list(job_id))

    for tasks in poll(read, f"job {job_id}", 60, timedelta(hours=timeout_hours)):
        completed = [t for t in tasks if t.state == batchmodels.TaskState.completed]
        running = [t for t in tasks if t.state == batchmodels.TaskState.running]
        failed = [t for t in completed if not t.execution_info or t.execution_info.exit_code != 0]

        logging.info(
            f"Tasks: {len(completed)}/{num_tasks} completed, {len(running)} running, {len(failed)} failed"
        )

        if len(completed) >= num_tasks:
            for t in failed:
                exit_code = t.execution_info.exit_code if t.execution_info else "N/A"
                logging.warning(f"  Task {t.id} failed: exit code {exit_code}")
            return not failed

    raise AssertionError("unreachable: poll() raises when time is up")


def get_task_output(
    batch_client: BatchServiceClient, job_id: str, task_id: str, filename: str = "stdout.txt"
) -> str:
    """Retrieve task output file content"""
    try:
        chunks = batch_client.file.get_from_task(job_id, task_id, filename)
        return b"".join(chunks).decode("utf-8", errors="replace")
    except Exception as e:
        return f"Error retrieving {filename}: {e}"


# ============================================================================
# Main Orchestration
# ============================================================================


def launch_experiment(config: Dict[str, Any]) -> bool:
    """Run a single experiment on Azure Batch.

    Returns:
        Whether every worker succeeded

    Raises:
        RuntimeError: Something of this run could not be deleted
    """

    # Load Azure configuration
    azure_config = load_config()

    # Validate configuration
    required_batch_keys = [
        "AZURE_BATCH_ACCOUNT_NAME",
        "AZURE_BATCH_ACCOUNT_URL",
        "AZURE_BATCH_ACCOUNT_KEY",
        "AZURE_STORAGE_ACCOUNT_NAME",
        "AZURE_STORAGE_ACCOUNT_KEY",
        "AZURE_STORAGE_CONTAINER_INPUT",
        "AZURE_STORAGE_CONTAINER_OUTPUT",
    ]

    missing_keys = [k for k in required_batch_keys if k not in azure_config]
    if missing_keys:
        raise ValueError(f"Missing required configuration keys: {missing_keys}")

    secrets = task_secrets(azure_config)
    exp_name = config["exp_name"]
    # It ends up in ids (at most 64 characters) and in paths.
    if not re.fullmatch(r"[A-Za-z0-9_-]{1,35}", exp_name):
        raise ValueError(f"exp_name must be 1 to 35 of A-Z a-z 0-9 _ -, got {exp_name!r}")

    # Create clients
    batch_client = create_batch_client(azure_config)

    # Generate unique IDs
    timestamp = datetime.now().strftime("%Y%m%d%H%M%S")
    pool_id = f"winarena-pool-{exp_name}-{timestamp}"
    job_id = f"winarena-job-{exp_name}-{timestamp}"

    num_workers = config.get("num_workers", 1)
    pool_node_count = config.get("pool_node_count") or num_workers
    vm_size = config.get("pool_vm_size", "Standard_D4s_v3")

    blob = secrets_blob(create_blob_client(azure_config), azure_config, job_id)
    success = False

    try:
        # Before the pool: its nodes see the mount as it was when they started
        blob.upload_blob(secrets_script(secrets))

        # Create pool
        create_pool(
            batch_client=batch_client,
            pool_id=pool_id,
            vm_size=vm_size,
            node_count=pool_node_count,
            docker_image=config["docker_img_name"],
            azure_config=azure_config,
        )

        # Wait for pool to be ready
        wait_for_pool_ready(batch_client, pool_id, pool_node_count)

        # Create job
        create_job(batch_client, job_id, pool_id)

        # Create tasks for each worker
        for worker_id in range(num_workers):
            task_id = f"worker-{worker_id}"
            create_task(
                batch_client=batch_client,
                job_id=job_id,
                task_id=task_id,
                worker_id=worker_id,
                num_workers=num_workers,
                exp_name=exp_name,
                config=config,
                azure_config=azure_config,
            )

        finish_job_with_its_tasks(batch_client, job_id)

        # Wait for completion
        success = wait_for_tasks_complete(batch_client, job_id, num_workers)

        # Print task outputs for debugging
        for worker_id in range(num_workers):
            task_id = f"worker-{worker_id}"
            logging.info(f"\n=== Output from {task_id} ===")
            output = get_task_output(batch_client, job_id, task_id)
            logging.info(output[:5000] if len(output) > 5000 else output)

    except Exception as e:
        logging.error(f"Experiment failed: {e}")
        traceback.print_exc()

    finally:
        logging.info("Cleaning up resources...")
        steps = [(f"secrets blob {blob.blob_name}", blob.delete_blob)]
        if config.get("auto_cleanup", True):
            # The pool first: it is what costs money.
            steps = [
                (f"pool {pool_id}", lambda: batch_client.pool.delete(pool_id)),
                (f"job {job_id}", lambda: batch_client.job.delete(job_id)),
                *steps,
            ]
        # Every step runs, whatever happens to the others.
        leftovers = [what for what, delete in steps if not delete_resource(what, delete)]
        if leftovers:
            logging.error(
                f"COULD NOT DELETE {', '.join(leftovers)}. Delete them by hand: "
                "a pool is billed until it is gone."
            )

    if leftovers:
        raise RuntimeError(f"could not delete {', '.join(leftovers)}")
    return success


def launch_batch(experiments: Dict[str, Any], json_path: str) -> bool:
    """Launch multiple experiments sequentially.

    Returns:
        Whether all of them are done. One that failed runs again next time.
    """

    all_done = True
    for exp_name, config in experiments.items():
        # Skip internal metadata keys
        if exp_name.startswith("_"):
            continue

        if config.get("_done", "_stop_time" in config):
            logging.info(f"Skipping completed experiment: {exp_name}")
            continue

        if "_start_time" in config and "_done" not in config:
            response = (
                input(f"Experiment '{exp_name}' was already started. Continue? (yes/no/skip): ")
                .strip()
                .lower()
            )
            if response == "skip":
                logging.info(f"Skipping experiment: {exp_name}")
                all_done = False
                continue
            elif response != "yes":
                logging.info("Aborting...")
                return False

        logging.info(f"\n{'='*60}")
        logging.info(f"Launching experiment: {exp_name}")
        logging.info(f"{'='*60}\n")

        for key in ("_done", "_stop_time", "_error"):
            config.pop(key, None)
        config["_start_time"] = time.strftime("%Y-%m-%d %H:%M:%S")
        save_experiments(experiments, json_path)

        try:
            config["_done"] = launch_experiment(config)
            if not config["_done"]:
                config["_error"] = "the experiment failed; see the log"
        except Exception as e:
            logging.error(f"Experiment {exp_name} failed: {e}")
            traceback.print_exc()
            config["_done"] = False
            config["_error"] = str(e)
        config["_stop_time"] = time.strftime("%Y-%m-%d %H:%M:%S")
        all_done = all_done and config["_done"]

        save_experiments(experiments, json_path)

    logging.info("\nAll experiments completed." if all_done else "\nNot all experiments completed.")
    return all_done


# ============================================================================
# Entry Point
# ============================================================================


def setup_logging():
    """Setup logging configuration"""
    log_directory = "./azure_batch_logs"
    os.makedirs(log_directory, exist_ok=True)
    log_filename = f"run_{datetime.now().strftime('%Y-%m-%d_%H-%M-%S')}.log"

    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s - %(levelname)s - %(message)s",
        handlers=[
            logging.StreamHandler(),
            logging.FileHandler(os.path.join(log_directory, log_filename)),
        ],
    )

    return os.path.join(log_directory, log_filename)


def main() -> int:
    args, given = load_args()

    # Without a handler SIGTERM ends Python at once, and the pool stays (billed).
    signal.signal(signal.SIGTERM, lambda signum, frame: sys.exit(128 + signum))
    log_file = setup_logging()
    logging.info(f"Logging to: {log_file}")

    if not args["experiments_json"]:
        return 0 if launch_experiment(args) else 1

    json_path = args["experiments_json"]
    experiments = load_experiments(json_path)
    if not args["update_json"]:
        return 0 if launch_batch(experiments, json_path) else 1

    for exp_name, config in experiments.items():
        if not exp_name.startswith("_"):
            config.update(
                {k: v for k, v in given.items() if k not in ("experiments_json", "update_json")}
            )
    save_experiments(experiments, json_path)
    logging.info(f"Updated {json_path} with CLI arguments")
    return 0


if __name__ == "__main__":
    sys.exit(main())
