"""
Modal app for CUA documentation crawling and MCP server

This app provides:
1. Scheduled daily crawling of cua.ai/docs stored in a Modal volume
2. MCP server that serves documentation search over the crawled data

Usage:
    modal deploy docs/scripts/modal_app.py
"""

import base64
import json
import re
import sqlite3
from pathlib import Path

import modal

# Define the Modal app
app = modal.App("cua-docs-mcp")

# Create persistent volumes for storing data
docs_volume = modal.Volume.from_name("cua-docs-data", create_if_missing=True)
code_volume = modal.Volume.from_name("cua-code-index", create_if_missing=True)

# GitHub token secret for cloning
github_secret = modal.Secret.from_name("github-secret", required_keys=["GITHUB_TOKEN"])

# AWS IAM role ARN for OIDC-based S3 write access (no static keys needed)
# Role created in cloud repo: terraform/aws/docs-mcp-storage/main.tf
S3_WRITE_ROLE_ARN = "arn:aws:iam::296062593712:role/modal-docs-mcp-write-role"
S3_BUCKET_NAME = "trycua-docs-mcp-data"
S3_BUCKET_REGION = "us-west-2"

# Define the container image with all dependencies
image = (
    modal.Image.debian_slim(python_version="3.12")
    .apt_install("git")
    .pip_install(
        "playwright>=1.40.0",
        # Pinned exactly, and kept in step with docs-mcp-server/uv.lock.
        #
        # This job writes docs.lance; docs-mcp-server reads it. Both also build
        # embeddings through lancedb.embeddings.get_registry(). These specs used
        # to be ">=" on both sides, which looks symmetric but is not: this image
        # re-resolves on every run while the server's versions froze at whenever
        # its Docker image was last built. The two drifted apart, the writer
        # started emitting newer-format Lance manifests, and the server could no
        # longer open the table -- reporting it as a missing database.
        #
        # If you change these, relock docs-mcp-server and rebuild its image in
        # the same change, so reader and writer move together.
        "lancedb==0.37.1",
        "sentence-transformers==5.7.0",
        "pyarrow==27.0.0",
        "fastapi>=0.100.0",
        # The served app is docs-mcp-server/main.py, and docs_mcp_public.py relies
        # on how these wrap errors and requests, so keep them in step with uv.lock.
        "fastmcp==3.4.16",
        "mcp==1.30.0",
        "sse-starlette==3.4.8",
        "pydantic>=2.0.0",
        "pandas>=2.0.0",
        "markdown-it-py>=3.0.0",
        "markitdown>=0.0.1",
        "boto3>=1.34.0",
    )
    .run_commands("playwright install --with-deps chromium")
    .add_local_file(Path(__file__).parent / "crawl_docs.py", "/root/crawl_docs.py")
    .add_local_file(Path(__file__).parent / "docs-mcp-server" / "docs_index.py", "/root/docs_index.py")
    .add_local_file(Path(__file__).parent / "docs-mcp-server" / "main.py", "/root/docs_mcp_server.py")
    .add_local_file(Path(__file__).parent / "docs_mcp_public.py", "/root/docs_mcp_public.py")
)

# Volume mount paths
VOLUME_PATH = "/data"
CRAWLED_DATA_PATH = f"{VOLUME_PATH}/crawled_data"
DB_PATH = f"{VOLUME_PATH}/docs_db"

# Code index volume mount path
CODE_VOLUME_PATH = "/code_data"
CODE_REPO_PATH = f"{CODE_VOLUME_PATH}/repo"
CODE_DB_PATH = f"{CODE_VOLUME_PATH}/code_db"


# =============================================================================
# Crawling Functions
# =============================================================================


@app.function(
    image=image,
    volumes={VOLUME_PATH: docs_volume},
    timeout=3600,  # 1 hour timeout
    cpu=2.0,
    memory=4096,
)
async def crawl_docs():
    """Crawl CUA documentation and save to volume"""
    from crawl_docs import CuaDocsCrawler

    print("Starting documentation crawl...")
    summary = await CuaDocsCrawler(Path(CRAWLED_DATA_PATH)).crawl_all()

    # Commit changes to volume
    docs_volume.commit()
    return summary


def _publish_dir(s3, bucket: str, local_dir, prefix: str) -> int:
    """Publish local_dir to s3://bucket/prefix, removing anything stale.

    Uploads every file, then deletes keys under the prefix that the current
    build did not write. Plain upload-only publishing is what broke docs
    vector search: the indexer rebuilds docs.lance from scratch, but old
    files were never removed from S3, so manifests from a previous Lance
    format lingered next to the new ones. Lance then refused to open the
    table ("Found multiple manifest naming schemes in the same directory:
    V1 and V2") and the server reported it as a missing database.

    This legacy code-index publisher is not atomic: a consumer can observe
    partially uploaded files. Docs use immutable generations and a commit marker.
    """
    uploaded_keys = set()
    count = 0
    for fpath in sorted(local_dir.rglob("*")):
        if fpath.is_file():
            key = f"{prefix}{fpath.relative_to(local_dir).as_posix()}"
            s3.upload_file(str(fpath), bucket, key)
            uploaded_keys.add(key)
            count += 1

    stale = []
    for page in s3.get_paginator("list_objects_v2").paginate(
        Bucket=bucket, Prefix=prefix
    ):
        for obj in page.get("Contents", []):
            if obj["Key"] not in uploaded_keys:
                stale.append({"Key": obj["Key"]})

    for batch_start in range(0, len(stale), 1000):
        s3.delete_objects(
            Bucket=bucket,
            Delete={"Objects": stale[batch_start : batch_start + 1000]},
        )
    if stale:
        print(f"  Removed {len(stale)} stale object(s) under {prefix}")

    return count


@app.function(
    image=image,
    volumes={VOLUME_PATH: docs_volume, CODE_VOLUME_PATH: code_volume},
    timeout=1800,  # 30 minutes
    cpu=1.0,
    memory=2048,
)
def sync_to_s3(
    bucket: str = S3_BUCKET_NAME, publish_docs: bool = True, publish_code: bool = True
):
    """Sync generated databases from Modal volumes to S3.

    Uses Modal OIDC federation to assume an AWS IAM role for write access.
    No static AWS credentials needed — the IAM role trust policy is scoped
    to this Modal workspace and app (terraform/aws/docs-mcp-storage/main.tf).

    Args:
        bucket: S3 bucket name to upload to
        publish_docs: Publish the verified docs generation and its pointer.
        publish_code: Publish the legacy code index independently of docs.
    """
    import os

    import boto3

    print(f"Syncing databases to s3://{bucket}/ ...")

    # Use Modal's OIDC token (auto-injected env var) to assume AWS IAM role
    oidc_token = os.environ["MODAL_IDENTITY_TOKEN"]

    sts = boto3.client("sts", region_name=S3_BUCKET_REGION)
    creds = sts.assume_role_with_web_identity(
        RoleArn=S3_WRITE_ROLE_ARN,
        RoleSessionName="modal-docs-mcp-s3-sync",
        WebIdentityToken=oidc_token,
        DurationSeconds=3600,
    )["Credentials"]

    s3 = boto3.client(
        "s3",
        region_name=S3_BUCKET_REGION,
        aws_access_key_id=creds["AccessKeyId"],
        aws_secret_access_key=creds["SecretAccessKey"],
        aws_session_token=creds["SessionToken"],
    )

    uploaded = 0
    docs_volume.reload()
    code_volume.reload()

    # Publish only a complete pair. The consumer must activate current.json last.
    from docs_index import publish_generation

    docs_db_dir = Path(DB_PATH)
    pointer_path = docs_db_dir / "current.json"
    if publish_docs:
        if not pointer_path.exists():
            raise RuntimeError("No verified docs generation is available to publish")
        pointer = json.loads(pointer_path.read_text())
        generation = docs_db_dir / "generations" / pointer["build_id"]
        manifest = json.loads((generation / "manifest.json").read_text())
        from docs_index import pointer_for
        if pointer != pointer_for(manifest):
            raise ValueError("Docs publication pointer mismatch")
        uploaded += publish_generation(s3, bucket, generation, manifest)

    # --- code databases ---
    code_db_dir = Path(CODE_DB_PATH)
    if publish_code and code_db_dir.exists():
        # Aggregated SQLite
        code_sqlite = code_db_dir / "code_index.sqlite"
        if code_sqlite.exists():
            key = "code_db/code_index.sqlite"
            print(f"  Uploading {code_sqlite} -> {key}")
            s3.upload_file(str(code_sqlite), bucket, key)
            uploaded += 1

        # Aggregated LanceDB directory
        code_lance = code_db_dir / "code_index.lancedb"
        if code_lance.exists():
            uploaded += _publish_dir(
                s3, bucket, code_lance, "code_db/code_index.lancedb/"
            )
            print("  Uploaded code LanceDB directory")

    print(f"S3 sync complete: {uploaded} files uploaded to s3://{bucket}/")
    return {"bucket": bucket, "files_uploaded": uploaded}


@app.function(
    image=image,
    volumes={VOLUME_PATH: docs_volume},
    schedule=modal.Cron("0 6 * * *"),  # Daily at 6 AM UTC
    timeout=3600,
)
async def scheduled_crawl():
    """Scheduled daily crawl of documentation"""
    print("Running scheduled crawl...")
    summary = await crawl_docs.remote.aio()

    # Regenerate databases after crawl
    print("Generating databases...")
    await generate_docs_indexes.remote.aio()

    # Sync docs databases to S3
    print("Syncing docs databases to S3...")
    sync_result = sync_to_s3.remote(publish_code=False)
    print(f"S3 sync result: {sync_result}")

    print(f"Scheduled crawl complete: {summary}")
    return summary


# =============================================================================
# Database Generation Functions
# =============================================================================
#
# The MCP server provides access to two types of query databases:
#
# 1. DOCUMENTATION DATABASES (from cua.ai/docs crawl):
#    - SQLite FTS5 Database (docs.sqlite):
#      * `pages` table: stores URL, title, category, and plain-text content
#      * `pages_fts` virtual table: FTS5 full-text search index
#      * FTS is rebuilt once for the immutable generation
#      * Built by: generate_docs_indexes()
#
#    - LanceDB Vector Database (docs.lance/):
#      * DocsChunk schema: text, vector (384-dim), url, title, category, chunk_index
#      * Uses sentence-transformers/all-MiniLM-L6-v2 for embeddings
#      * Chunks searchable text into overlapping windows without dropping short pages
#      * Built by: generate_docs_indexes()
#
# 2. CODE INDEX DATABASES (from git tags):
#    Per-component databases (built in parallel):
#    - SQLite FTS5 Database (code_index_<component>.sqlite per component):
#      * `code_files` table: component, version, file_path, content, language
#      * `code_files_fts` virtual table: FTS5 full-text search index
#      * Indexes source files (.py, .ts, .js, .tsx) from all git tags
#      * Built by: index_component() called from generate_code_index_parallel()
#
#    - LanceDB Vector Database (code_index_<component>.lancedb/ per component):
#      * CodeFile schema: text, vector (384-dim), component, version, file_path, language
#      * Only embeds files under 100KB to avoid memory issues
#      * Built by: index_component() called from generate_code_index_parallel()
#
#    Aggregated databases (for MCP server queries):
#    - code_index.sqlite: Unified SQLite with all components' data + FTS5 index
#    - code_index.lancedb: Unified LanceDB with all components' vectors
#    - Built by: aggregate_code_databases() after parallel indexing completes
#
# Database Build Process:
# 1. scheduled_crawl() runs daily at 6 AM UTC:
#    - Calls crawl_docs() to crawl cua.ai/docs
#    - Calls generate_docs_indexes() to build and validate the pair from one snapshot
#
# 2. scheduled_code_index() runs daily at 5 AM UTC (before docs):
#    - Calls generate_code_index_parallel() which:
#      a. Clones/updates the git repository (bare clone)
#      b. Groups all git tags by component (agent, computer, etc.)
#      c. Dispatches parallel index_component() workers per component
#      d. Each worker builds its own SQLite + LanceDB
#    - Calls aggregate_code_databases() to merge per-component DBs into unified DBs
#
# Note: Modal volumes don't support atomic rename operations, so LanceDB is
# built in a temp directory first, then copied to the volume.
# =============================================================================


@app.function(
    image=image,
    volumes={VOLUME_PATH: docs_volume},
    timeout=1800,
    cpu=2.0,
    memory=8192,
)
async def generate_docs_indexes():
    """Build and validate both docs indexes before committing a generation."""
    import shutil
    import tempfile
    from docs_index import build_generation, load_corpus, pointer_for, verify_files, write_json

    docs_volume.reload()
    corpus = load_corpus(Path(CRAWLED_DATA_PATH) / "_corpus.json")
    staging = Path(tempfile.mkdtemp(prefix="docs-generation-"))
    path, manifest = build_generation(corpus, staging)
    root = Path(DB_PATH)
    destination = root / "generations" / manifest["build_id"]
    shutil.copytree(path, destination)
    verify_files(destination, manifest)
    # Modal commits make the complete generation visible before its pointer.
    docs_volume.commit()
    write_json(root / "current.json", pointer_for(manifest))
    docs_volume.commit()
    return {"build_id": manifest["build_id"], "pages": len(manifest["included_urls"]),
            "chunks": manifest["chunk_count"], "exclusions": manifest["exclusions"]}


@app.function(image=image, volumes={VOLUME_PATH: docs_volume}, timeout=1800)
async def generate_vector_db():
    """Compatibility entry point: rebuild the paired docs indexes."""
    return await generate_docs_indexes.remote.aio()


@app.function(image=image, volumes={VOLUME_PATH: docs_volume}, timeout=1800)
async def generate_sqlite_db():
    """Compatibility entry point: rebuild the paired docs indexes."""
    return await generate_docs_indexes.remote.aio()


# =============================================================================
# Code Index Generation Functions
# =============================================================================

REPO_URL = "https://github.com/trycua/cua.git"


def sync_repo(repo_path: Path) -> None:
    """Clone or update the bare repository without writing the token anywhere.

    A token in the clone URL is stored in the repository's config on the volume,
    and git failures print it. It goes to git through the environment instead.
    """
    import os
    import subprocess

    env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
    token = env.pop("GITHUB_TOKEN", "")
    if token:
        credentials = base64.b64encode(f"x-access-token:{token}".encode()).decode()
        env.update(
            GIT_CONFIG_COUNT="1",
            GIT_CONFIG_KEY_0="http.https://github.com/.extraheader",
            GIT_CONFIG_VALUE_0=f"Authorization: Basic {credentials}",
        )
    else:
        print("Warning: No GITHUB_TOKEN found, using unauthenticated access")

    if repo_path.exists():
        print("Fetching latest tags...")
        # Replaces the URL of clones made when it still carried a token.
        subprocess.run(
            ["git", "remote", "set-url", "origin", REPO_URL], cwd=repo_path, env=env, check=True
        )
        subprocess.run(
            ["git", "fetch", "--force", "--tags", "origin"], cwd=repo_path, env=env, check=True
        )
    else:
        print("Cloning repository...")
        repo_path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["git", "clone", "--bare", REPO_URL, str(repo_path)], env=env, check=True
        )


# Source file extensions to index
SOURCE_EXTENSIONS = {".py", ".ts", ".js", ".tsx"}
MAX_FILE_SIZE_SQLITE = 1_000_000  # 1MB for SQLite
MAX_FILE_SIZE_EMBEDDINGS = 100_000  # 100KB for embeddings


def parse_tag(tag: str) -> tuple[str, str]:
    """Parse a git tag into component and version."""
    if tag.startswith("v") and len(tag) > 1 and tag[1].isdigit():
        return ("cua", tag[1:])
    match = re.match(r"^(.+)-v(\d+\.\d+\.\d+.*)$", tag)
    if match:
        return (match.group(1), match.group(2))
    raise ValueError(f"Cannot parse tag: {tag}")


def detect_language(file_path: str) -> str:
    """Detect programming language from file extension."""
    ext = Path(file_path).suffix.lower()
    return {".py": "python", ".ts": "typescript", ".tsx": "typescript", ".js": "javascript"}.get(
        ext, "unknown"
    )


def group_tags_by_component(tags: list[str]) -> dict[str, list[str]]:
    """Group git tags by their component."""
    grouped: dict[str, list[str]] = {}
    for tag in tags:
        try:
            component, _ = parse_tag(tag)
            if component not in grouped:
                grouped[component] = []
            grouped[component].append(tag)
        except ValueError:
            continue
    return grouped


@app.function(
    image=image,
    volumes={CODE_VOLUME_PATH: code_volume},
    secrets=[github_secret],
    timeout=3600,  # 1 hour per component
    cpu=2.0,
    memory=8192,
)
def index_component(component: str, tags: list[str], repo_path: str) -> dict:
    """Index a single component's tags into its own SQLite and LanceDB.

    Each component gets its own databases to enable parallel processing.

    Args:
        component: The component name (e.g., "agent", "computer")
        tags: List of git tags for this component
        repo_path: Path to the bare git repository

    Returns:
        Dict with indexing statistics
    """
    import shutil
    import subprocess
    import tempfile

    import lancedb
    from lancedb.embeddings import get_registry
    from lancedb.pydantic import LanceModel, Vector

    print(f"[{component}] Starting indexing of {len(tags)} tags...")
    code_volume.reload()

    DB_DIR = Path(CODE_DB_PATH)
    DB_DIR.mkdir(parents=True, exist_ok=True)

    # Build off the volume: a failed run must leave the component's last good
    # databases in place, not a partial one for the aggregation to publish.
    TMP_DIR = Path(tempfile.mkdtemp(prefix=f"code_index_{component}_"))
    SQLITE_PATH = TMP_DIR / "code.sqlite"
    TMP_LANCE_DIR = TMP_DIR / "code.lancedb"

    conn = sqlite3.connect(SQLITE_PATH)
    cursor = conn.cursor()

    cursor.execute("""
        CREATE TABLE code_files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            component TEXT NOT NULL,
            version TEXT NOT NULL,
            file_path TEXT NOT NULL,
            content TEXT NOT NULL,
            language TEXT NOT NULL,
            UNIQUE(component, version, file_path)
        )
    """)
    cursor.execute("CREATE INDEX idx_component ON code_files(component)")
    cursor.execute("CREATE INDEX idx_version ON code_files(component, version)")

    cursor.execute("""
        CREATE VIRTUAL TABLE code_files_fts USING fts5(
            content,
            component UNINDEXED,
            version UNINDEXED,
            file_path UNINDEXED,
            content='code_files',
            content_rowid='id'
        )
    """)

    cursor.execute("""
        CREATE TRIGGER code_files_ai AFTER INSERT ON code_files BEGIN
            INSERT INTO code_files_fts(rowid, content, component, version, file_path)
            VALUES (new.id, new.content, new.component, new.version, new.file_path);
        END;
    """)
    conn.commit()

    # Initialize LanceDB
    model = get_registry().get("sentence-transformers").create(name="all-MiniLM-L6-v2")

    class CodeFile(LanceModel):
        text: str = model.SourceField()
        vector: Vector(model.ndims()) = model.VectorField()
        component: str
        version: str
        file_path: str
        language: str

    lance_db = lancedb.connect(TMP_LANCE_DIR)
    lance_table = lance_db.create_table("code", schema=CodeFile, mode="overwrite")

    # Process tags for this component
    total_files = 0
    total_embedded = 0
    failed_tags = []
    COMMIT_BATCH_SIZE = 10

    for i, tag in enumerate(tags):
        print(f"[{component}] [{i + 1}/{len(tags)}] Processing {tag}")

        try:
            _, version = parse_tag(tag)
        except ValueError as e:
            print(f"[{component}]   Skipping: {e}")
            failed_tags.append(tag)
            continue

        # Get files at this tag
        try:
            result = subprocess.run(
                ["git", "ls-tree", "-r", "--name-only", tag],
                cwd=repo_path,
                check=True,
                capture_output=True,
                text=True,
            )
            files = [
                f.strip()
                for f in result.stdout.strip().split("\n")
                if f.strip() and Path(f.strip()).suffix.lower() in SOURCE_EXTENSIONS
            ]
        except subprocess.CalledProcessError:
            failed_tags.append(tag)
            continue

        lance_batch = []

        for file_path in files:
            try:
                result = subprocess.run(
                    ["git", "show", f"{tag}:{file_path}"],
                    cwd=repo_path,
                    check=True,
                    capture_output=True,
                )
                content = result.stdout.decode("utf-8", errors="replace")
                if "\x00" in content[:1024]:
                    continue  # Skip binary
            except (subprocess.CalledProcessError, UnicodeDecodeError):
                continue

            language = detect_language(file_path)
            content_size = len(content)

            # Add to SQLite
            if content_size <= MAX_FILE_SIZE_SQLITE:
                cursor.execute(
                    "INSERT OR REPLACE INTO code_files (component, version, file_path, content, language) VALUES (?, ?, ?, ?, ?)",
                    (component, version, file_path, content, language),
                )
                total_files += 1

            # Queue for LanceDB
            if content_size <= MAX_FILE_SIZE_EMBEDDINGS:
                lance_batch.append(
                    {
                        "text": content,
                        "component": component,
                        "version": version,
                        "file_path": file_path,
                        "language": language,
                    }
                )

        # Batch commits
        if (i + 1) % COMMIT_BATCH_SIZE == 0:
            conn.commit()
            print(f"[{component}]   Committed batch at tag {i + 1}/{len(tags)}")

        # Add to LanceDB
        if lance_batch:
            lance_table.add(lance_batch)
            total_embedded += len(lance_batch)

    # Final commit
    conn.commit()
    conn.close()

    # Copy both databases to the volume
    shutil.copyfile(SQLITE_PATH, DB_DIR / f"code_index_{component}.sqlite")
    lance_dest = DB_DIR / f"code_index_{component}.lancedb"
    if lance_dest.exists():
        shutil.rmtree(lance_dest)
    shutil.copytree(TMP_LANCE_DIR, lance_dest)
    shutil.rmtree(TMP_DIR)
    code_volume.commit()

    # Clean up LanceDB resources
    del lance_table
    del lance_db

    print(f"[{component}] Complete: {total_files} files, {total_embedded} embedded")
    return {
        "component": component,
        "files": total_files,
        "embedded": total_embedded,
        "failed_tags": len(failed_tags),
        "tags_processed": len(tags),
    }


@app.function(
    image=image,
    volumes={CODE_VOLUME_PATH: code_volume},
    secrets=[github_secret],
    timeout=3600,  # 1 hour
    cpu=1.0,
    memory=4096,
)
def generate_code_index_parallel(max_concurrent: int = 4) -> dict:
    """Generate code search index with parallel component processing.

    This function:
    1. Clones/updates the git repository
    2. Groups tags by component
    3. Dispatches parallel workers to index each component
    4. Each component gets its own SQLite and LanceDB

    Args:
        max_concurrent: Maximum number of concurrent component indexing jobs

    Returns:
        Aggregated statistics from all component workers
    """
    import subprocess

    print(f"Starting parallel code indexing (max {max_concurrent} concurrent)...")

    REPO_PATH = Path(CODE_REPO_PATH)

    sync_repo(REPO_PATH)
    # Workers run in other containers, which see only committed changes.
    code_volume.commit()

    # Get all tags
    result = subprocess.run(
        ["git", "tag"], cwd=REPO_PATH, check=True, capture_output=True, text=True
    )
    all_tags = [t.strip() for t in result.stdout.strip().split("\n") if t.strip()]
    print(f"Found {len(all_tags)} tags")

    # Group tags by component
    component_tags = group_tags_by_component(all_tags)
    print(f"Components found: {list(component_tags.keys())}")
    for comp, tags in component_tags.items():
        print(f"  {comp}: {len(tags)} tags")

    # Dispatch parallel workers using Modal's map
    repo_path_str = str(REPO_PATH)
    args = [(comp, tags, repo_path_str) for comp, tags in component_tags.items()]

    print(f"Dispatching {len(args)} parallel indexing jobs...")

    # Process results with error handling for individual component failures
    results = []
    failed_components = []

    # Results come back in input order, so each one belongs to its component.
    outcomes = index_component.starmap(args, return_exceptions=True)
    for (comp_name, tags, _), result in zip(args, outcomes, strict=True):
        if isinstance(result, Exception):
            error_msg = str(result)
            print(f"[{comp_name}] Component indexing failed: {error_msg}")
            failed_components.append(
                {
                    "component": comp_name,
                    "error": error_msg,
                    "files": 0,
                    "embedded": 0,
                    "failed_tags": len(tags),
                }
            )
        else:
            results.append(result)
            print(f"[{comp_name}] Component indexing succeeded")

    # Aggregate results from successful components
    total_files = sum(r["files"] for r in results)
    total_embedded = sum(r["embedded"] for r in results)
    total_failed = sum(r["failed_tags"] for r in results)

    # Add failed component stats
    total_failed += sum(f["failed_tags"] for f in failed_components)

    summary = {
        "total_files": total_files,
        "total_embedded": total_embedded,
        "total_failed_tags": total_failed,
        "components": results,
        "failed_components": failed_components,
        "success_count": len(results),
        "failure_count": len(failed_components),
    }

    print("\nParallel indexing complete:")
    print(f"  Total files: {total_files}")
    print(f"  Total embedded: {total_embedded}")
    print(f"  Components indexed: {len(results)}")
    if failed_components:
        print(f"  Components failed: {len(failed_components)}")
        for fc in failed_components:
            print(f"    - {fc['component']}: {fc['error'][:100]}")

    return summary


@app.function(
    image=image,
    volumes={CODE_VOLUME_PATH: code_volume},
    timeout=1800,  # 30 minutes
    cpu=2.0,
    memory=8192,
)
def aggregate_code_databases() -> dict:
    """Aggregate per-component databases into unified SQLite and LanceDB.

    This function runs after parallel indexing to create single aggregated
    databases that the MCP server can query directly, avoiding runtime
    aggregation overhead.

    Creates:
    - code_index.sqlite: Unified SQLite with FTS5 from all components
    - code_index.lancedb: Unified LanceDB with vectors from all components

    Returns:
        Dict with aggregation statistics
    """
    import shutil
    import tempfile

    import lancedb
    from lancedb.embeddings import get_registry
    from lancedb.pydantic import LanceModel, Vector

    print("Aggregating component databases...")
    code_volume.reload()

    DB_DIR = Path(CODE_DB_PATH)

    # Find all component SQLite databases
    component_dbs = list(DB_DIR.glob("code_index_*.sqlite"))
    if not component_dbs:
        raise RuntimeError("No component databases found to aggregate")

    print(f"Found {len(component_dbs)} component databases to aggregate")

    # Build off the volume; the last good unified databases stay until both are done.
    TMP_DIR = Path(tempfile.mkdtemp(prefix="code_index_agg_"))

    # === Aggregate SQLite databases ===
    TMP_SQLITE = TMP_DIR / "code_index.sqlite"
    conn = sqlite3.connect(TMP_SQLITE.as_uri(), uri=True)
    cursor = conn.cursor()

    # Create main table
    cursor.execute("""
        CREATE TABLE code_files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            component TEXT NOT NULL,
            version TEXT NOT NULL,
            file_path TEXT NOT NULL,
            content TEXT NOT NULL,
            language TEXT NOT NULL,
            UNIQUE(component, version, file_path)
        )
    """)
    cursor.execute("CREATE INDEX idx_component ON code_files(component)")
    cursor.execute("CREATE INDEX idx_version ON code_files(component, version)")

    # Create FTS5 virtual table
    cursor.execute("""
        CREATE VIRTUAL TABLE code_files_fts USING fts5(
            content,
            component UNINDEXED,
            version UNINDEXED,
            file_path UNINDEXED,
            content='code_files',
            content_rowid='id'
        )
    """)

    # Create FTS triggers BEFORE inserting data
    cursor.execute("""
        CREATE TRIGGER code_files_ai AFTER INSERT ON code_files BEGIN
            INSERT INTO code_files_fts(rowid, content, component, version, file_path)
            VALUES (new.id, new.content, new.component, new.version, new.file_path);
        END;
    """)
    conn.commit()

    # Copy data from each component database
    total_rows = 0
    for db_path in component_dbs:
        component_name = db_path.stem.replace("code_index_", "")
        print(f"  Aggregating {component_name}...")

        # Attach component database
        cursor.execute("ATTACH DATABASE ? AS comp", (f"{db_path.as_uri()}?mode=ro",))

        # Copy data (triggers will populate FTS automatically)
        cursor.execute("""
            INSERT INTO code_files (component, version, file_path, content, language)
            SELECT component, version, file_path, content, language FROM comp.code_files
        """)
        rows_copied = cursor.rowcount
        total_rows += rows_copied
        print(f"    Copied {rows_copied} rows from {component_name}")

        # Commit before detaching to release locks on the attached database
        conn.commit()
        cursor.execute("DETACH DATABASE comp")

    conn.close()
    print(f"SQLite aggregation complete: {total_rows} total rows")

    # === Aggregate LanceDB databases ===
    TMP_LANCE_DIR = TMP_DIR / "code_index.lancedb"

    # Initialize embedding model and schema
    model = get_registry().get("sentence-transformers").create(name="all-MiniLM-L6-v2")

    class CodeFile(LanceModel):
        text: str = model.SourceField()
        vector: Vector(model.ndims()) = model.VectorField()
        component: str
        version: str
        file_path: str
        language: str

    lance_db = lancedb.connect(TMP_LANCE_DIR)
    lance_table = lance_db.create_table("code", schema=CodeFile, mode="overwrite")

    # Find and aggregate all component LanceDBs
    component_lance_dirs = list(DB_DIR.glob("code_index_*.lancedb"))
    total_vectors = 0

    for lance_dir in component_lance_dirs:
        component_name = lance_dir.stem.replace("code_index_", "").replace(".lancedb", "")
        print(f"  Aggregating vectors from {component_name}...")

        # A component that cannot be read fails the run: skipping it would publish
        # an index that is silently missing it.
        comp_db = lancedb.connect(lance_dir)
        comp_table = comp_db.open_table("code")

        # Preserve the vectors instead of embedding the text again.
        rows = comp_table.to_arrow()
        if rows.num_rows:
            lance_table.add(rows)
            total_vectors += rows.num_rows
            print(f"    Added {rows.num_rows} vectors from {component_name}")

        del comp_table
        del comp_db

    # Close and copy to volume
    del lance_table
    del lance_db

    shutil.copyfile(TMP_SQLITE, DB_DIR / "code_index.sqlite")
    AGGREGATED_LANCE = DB_DIR / "code_index.lancedb"
    if AGGREGATED_LANCE.exists():
        shutil.rmtree(AGGREGATED_LANCE)
    shutil.copytree(TMP_LANCE_DIR, AGGREGATED_LANCE)
    shutil.rmtree(TMP_DIR)

    # Commit changes to volume
    code_volume.commit()

    print(f"LanceDB aggregation complete: {total_vectors} total vectors")
    print("Aggregation complete!")

    return {
        "sqlite_rows": total_rows,
        "lance_vectors": total_vectors,
        "components_aggregated": len(component_dbs),
    }


@app.function(
    image=image,
    volumes={CODE_VOLUME_PATH: code_volume},
    secrets=[github_secret],
    timeout=3600,  # 1 hour
    cpu=2.0,
    memory=8192,
)
async def generate_code_index():
    """Generate code search index from all git tags"""
    import shutil
    import subprocess
    import tempfile

    import lancedb
    from lancedb.embeddings import get_registry
    from lancedb.pydantic import LanceModel, Vector

    print("Generating code search index...")

    REPO_PATH = Path(CODE_REPO_PATH)
    DB_DIR = Path(CODE_DB_PATH)

    DB_DIR.mkdir(parents=True, exist_ok=True)

    sync_repo(REPO_PATH)

    # Get all tags
    result = subprocess.run(
        ["git", "tag"], cwd=REPO_PATH, check=True, capture_output=True, text=True
    )
    all_tags = [t.strip() for t in result.stdout.strip().split("\n") if t.strip()]
    print(f"Found {len(all_tags)} tags")

    # Build off the volume; the last good unified databases stay until both are done.
    TMP_DIR = Path(tempfile.mkdtemp(prefix="code_index_all_"))
    SQLITE_PATH = TMP_DIR / "code_index.sqlite"

    conn = sqlite3.connect(SQLITE_PATH)
    cursor = conn.cursor()

    cursor.execute("""
        CREATE TABLE code_files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            component TEXT NOT NULL,
            version TEXT NOT NULL,
            file_path TEXT NOT NULL,
            content TEXT NOT NULL,
            language TEXT NOT NULL,
            UNIQUE(component, version, file_path)
        )
    """)
    cursor.execute("CREATE INDEX idx_component ON code_files(component)")
    cursor.execute("CREATE INDEX idx_version ON code_files(component, version)")

    cursor.execute("""
        CREATE VIRTUAL TABLE code_files_fts USING fts5(
            content,
            component UNINDEXED,
            version UNINDEXED,
            file_path UNINDEXED,
            content='code_files',
            content_rowid='id'
        )
    """)

    # FTS triggers
    cursor.execute("""
        CREATE TRIGGER code_files_ai AFTER INSERT ON code_files BEGIN
            INSERT INTO code_files_fts(rowid, content, component, version, file_path)
            VALUES (new.id, new.content, new.component, new.version, new.file_path);
        END;
    """)
    conn.commit()

    # Initialize LanceDB
    TMP_LANCE_DIR = TMP_DIR / "code_index.lancedb"
    model = get_registry().get("sentence-transformers").create(name="all-MiniLM-L6-v2")

    class CodeFile(LanceModel):
        text: str = model.SourceField()
        vector: Vector(model.ndims()) = model.VectorField()
        component: str
        version: str
        file_path: str
        language: str

    lance_db = lancedb.connect(TMP_LANCE_DIR)
    lance_table = lance_db.create_table("code", schema=CodeFile, mode="overwrite")

    # Process each tag
    total_files = 0
    total_embedded = 0
    failed_tags = []
    COMMIT_BATCH_SIZE = 10  # Commit every 10 tags for better performance

    for i, tag in enumerate(all_tags):
        print(f"[{i + 1}/{len(all_tags)}] Processing {tag}")

        try:
            component, version = parse_tag(tag)
        except ValueError as e:
            print(f"  Skipping: {e}")
            failed_tags.append(tag)
            continue

        # Get files at this tag
        try:
            result = subprocess.run(
                ["git", "ls-tree", "-r", "--name-only", tag],
                cwd=REPO_PATH,
                check=True,
                capture_output=True,
                text=True,
            )
            files = [
                f.strip()
                for f in result.stdout.strip().split("\n")
                if f.strip() and Path(f.strip()).suffix.lower() in SOURCE_EXTENSIONS
            ]
        except subprocess.CalledProcessError:
            failed_tags.append(tag)
            continue

        lance_batch = []

        for file_path in files:
            try:
                result = subprocess.run(
                    ["git", "show", f"{tag}:{file_path}"],
                    cwd=REPO_PATH,
                    check=True,
                    capture_output=True,
                )
                content = result.stdout.decode("utf-8", errors="replace")
                if "\x00" in content[:1024]:
                    continue  # Skip binary
            except (subprocess.CalledProcessError, UnicodeDecodeError):
                continue

            language = detect_language(file_path)
            content_size = len(content)

            # Add to SQLite
            if content_size <= MAX_FILE_SIZE_SQLITE:
                cursor.execute(
                    "INSERT OR REPLACE INTO code_files (component, version, file_path, content, language) VALUES (?, ?, ?, ?, ?)",
                    (component, version, file_path, content, language),
                )
                total_files += 1

            # Queue for LanceDB
            if content_size <= MAX_FILE_SIZE_EMBEDDINGS:
                lance_batch.append(
                    {
                        "text": content,
                        "component": component,
                        "version": version,
                        "file_path": file_path,
                        "language": language,
                    }
                )

        # Batch commits: commit every COMMIT_BATCH_SIZE tags
        if (i + 1) % COMMIT_BATCH_SIZE == 0:
            conn.commit()
            print(f"  Committed batch at tag {i + 1}/{len(all_tags)}")

        # Add to LanceDB
        if lance_batch:
            lance_table.add(lance_batch)
            total_embedded += len(lance_batch)

    # Final commit for any remaining tags
    conn.commit()
    conn.close()

    # Copy both databases to the volume
    del lance_table
    del lance_db
    shutil.copyfile(SQLITE_PATH, DB_DIR / "code_index.sqlite")
    lance_dest = DB_DIR / "code_index.lancedb"
    if lance_dest.exists():
        shutil.rmtree(lance_dest)
    shutil.copytree(TMP_LANCE_DIR, lance_dest)
    shutil.rmtree(TMP_DIR)
    code_volume.commit()

    print(f"Code index complete: {total_files} files in SQLite, {total_embedded} embedded")
    return {"files": total_files, "embedded": total_embedded, "failed_tags": len(failed_tags)}


@app.function(
    image=image,
    volumes={CODE_VOLUME_PATH: code_volume},
    secrets=[github_secret],
    schedule=modal.Cron("0 5 * * *"),  # Daily at 5 AM UTC (before docs crawl)
    timeout=7200,  # 2 hours (includes aggregation time)
)
async def scheduled_code_index():
    """Scheduled daily code index generation (uses parallel processing).

    Any failure raises, so the scheduled run is recorded as failed.
    """
    print("Running scheduled code indexing (parallel)...")
    result = await generate_code_index_parallel.remote.aio()
    print(f"Code indexing complete: {result}")

    # Aggregate component databases into unified DBs for the MCP server
    print("Aggregating component databases...")
    result["aggregation"] = aggregate_code_databases.remote()
    print(f"Aggregation complete: {result['aggregation']}")

    # Sync code databases to S3
    print("Syncing code databases to S3...")
    result["s3_sync"] = sync_to_s3.remote(publish_docs=False)
    print(f"S3 sync result: {result['s3_sync']}")

    # The components that did index are published; a failed one keeps its last
    # good databases, and still fails the run.
    if result["failed_components"]:
        failures = ", ".join(
            f"{fc['component']}: {fc['error'][:200]}" for fc in result["failed_components"]
        )
        raise RuntimeError(f"Code indexing failed for some components: {failures}")
    return result


# =============================================================================
# MCP Server
# =============================================================================


@app.function(
    image=image,
    volumes={VOLUME_PATH: docs_volume, CODE_VOLUME_PATH: code_volume},
    cpu=1.0,
    memory=2048,
    min_containers=1,  # Keep one container warm to avoid cold start latency
    # Rate limits and SSE sessions live in process memory, so run exactly one.
    max_containers=1,
)
@modal.concurrent(max_inputs=200)
@modal.asgi_app(custom_domains=["docs-mcp.cua.ai"])
def web():
    """ASGI web endpoint: the hardened docs-mcp-server over this app's volumes.

    Anyone can call it: docs_mcp_public adds the per-client and size limits.
    """
    import os
    import tempfile

    from docs_index import copy_generation

    # Keep open handles off the Modal volume so reload can see new commits.
    local_docs = Path(tempfile.mkdtemp(prefix="docs-reader-"))
    os.environ["DOCS_DB_PATH"] = str(local_docs)
    os.environ["CODE_DB_PATH"] = CODE_DB_PATH
    import docs_mcp_public
    import docs_mcp_server

    def refresh_docs():
        docs_volume.reload()
        copy_generation(Path(DB_PATH), local_docs)

    docs_mcp_server.docs_reader.refresh = refresh_docs
    # Streamable HTTP at /mcp (POST); SSE at /sse (GET) and /messages (POST)
    return docs_mcp_public.create_public_app(docs_mcp_server)


# =============================================================================
# Local testing functions
# =============================================================================


@app.local_entrypoint()
def main(
    skip_docs: bool = False,
    skip_code: bool = False,
    parallel: bool = True,
    code_only: bool = False,
):
    """Run initial crawl and database generation

    Args:
        skip_docs: Skip documentation crawl and indexing
        skip_code: Skip code indexing
        parallel: Use parallel code indexing (default: True)
        code_only: Only run code indexing (shortcut for --skip-docs)
    """
    if code_only:
        skip_docs = True

    if not skip_docs:
        print("Running initial crawl...")
        summary = crawl_docs.remote()
        print(f"Crawl summary: {summary}")

        print("Generating paired docs indexes...")
        result = generate_docs_indexes.remote()
        print(f"Docs indexes: {result}")

    if not skip_code:
        if parallel:
            print("Generating code index (parallel)...")
            code_result = generate_code_index_parallel.remote()
        else:
            print("Generating code index (sequential)...")
            code_result = generate_code_index.remote()
        print(f"Code index: {code_result}")

        if parallel:
            # Aggregate component databases for the MCP server. The sequential
            # build writes the unified databases itself.
            print("Aggregating code databases...")
            agg_result = aggregate_code_databases.remote()
            print(f"Aggregation: {agg_result}")

    print("Done! Deploy with: modal deploy docs/scripts/modal_app.py")
