# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Check the Rust cache contract across workflows, reusable jobs and composites."""

from collections import defaultdict
import json
from pathlib import Path
import re
import sys

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from check_no_larger_runners import labels_for  # noqa: E402
from ci_component_scope import LANES  # noqa: E402

GITHUB = Path(__file__).resolve().parents[2]
CACHE = "./.github/actions/rust-cache"
QUICK = "github.event_name == 'pull_request' || github.event_name == 'merge_group'"
AUTOMATIC = {"push", "schedule", "workflow_run"}


def eligible(events, condition):
    """Restrict potential writers by explicit event/ref gates, ignoring build outcomes."""
    condition = str(condition)
    refs = re.findall(r"github.ref == '([^']+)'", condition)
    if (condition.lower() == "false" or "github.ref != 'refs/heads/main'" in condition
            or (refs and "refs/heads/main" not in refs)):
        return set()
    allowed = set(re.findall(r"github.event_name == '([^']+)'", condition))
    excluded = set(re.findall(r"github.event_name != '([^']+)'", condition))
    return (events & allowed if allowed else events) - excluded


def workflow_events(workflows):
    """A reusable job inherits the calling workflow's event, but not its env."""
    events = defaultdict(set)
    for name, workflow in workflows.items():
        triggers = workflow[True]  # YAML 1.1 reads 'on' as True.
        if not isinstance(triggers, dict):
            triggers = dict.fromkeys([triggers] if isinstance(triggers, str) else triggers)
        events[name].update({"schedule", "workflow_run", "workflow_dispatch", "pull_request",
                             "merge_group"}.intersection(triggers))
        if "push" in triggers:
            push = triggers["push"] or {}
            branches = push.get("branches", [] if "tags" in push else ["main"])
            if "main" in branches and "main" not in push.get("branches-ignore", []):
                events[name].add("push")
    changed = True
    while changed:
        changed = False
        for name, workflow in workflows.items():
            for job in workflow["jobs"].values():
                target = job.get("uses", "").removeprefix("./.github/workflows/")
                if target in workflows:
                    inherited = eligible(events[name], job.get("if"))
                    if inherited - events[target]:
                        events[target].update(inherited)
                        changed = True
    return events


def matrix_rows(workflow, job):
    """Resolve only matrix axes used by a cache family or runner label."""
    matrix = job.get("strategy", {}).get("matrix", {})
    if "os" in matrix and "needs.changes.outputs.legs_" in str(matrix):
        lane = "spacesd" if "legs_test" in workflow["jobs"]["changes"]["outputs"] else "contract-clients"
        return [{"os": label} for label in LANES[lane]["labels"].values()]
    if "needs.scope.outputs.matrix" in str(matrix):
        # The docs planner lists its native driver platforms in the scope job.
        planner = "\n".join(step.get("run", "") for step in workflow["jobs"]["scope"]["steps"])
        rows = re.findall(r'\{"library": "cua-driver", .*?\}', planner)
        assert rows, "No native driver docs rows"
        return [json.loads(row) for row in rows]
    if "part" in matrix:
        return [{"part": part} for part in matrix["part"]]
    if "include" not in matrix:
        return [{}]
    rows = matrix["include"]
    if isinstance(rows, list):
        return rows
    # Inline fromJSON and the literal JSON rows emitted by image planners.
    for planner in ("meta", "electron-plan"):
        if f"needs.{planner}.outputs." in rows:
            steps = workflow["jobs"][planner]["steps"]
            rows = "\n".join(step.get("run", "") for step in steps)
    result = [json.loads(obj) for obj in re.findall(r'\{[^{}\n]*"(?:runner|os)"\s*:\s*"[^{}\n]+\}', rows)]
    assert result, f"Unrecognized runner matrix {matrix}"
    return result


def platforms(workflow, job, row, step):
    if "matrix." in job["runs-on"] and row:
        labels = [row.get("os") or row["runner"]]
    else:
        labels = labels_for(workflow, job)
    condition = step.get("if", "")
    if "matrix.library" in condition and "cua-driver" not in condition:
        labels = ["ubuntu-latest"]  # The SDK docs generators run only on Linux.
    runners = set(re.findall(r"(?:ubuntu|windows|macos)-[.a-z0-9-]+", " ".join(labels)))
    assert runners, job["runs-on"]
    for runner in runners:
        os = {"ubuntu": "Linux", "windows": "Windows", "macos": "macOS"}[runner.split("-")[0]]
        if condition.startswith("runner.os ==") and f"'{os}'" not in condition:
            continue
        if condition == f"runner.os != '{os}'":
            continue
        arm = runner.endswith("-arm") or (os == "macOS" and not runner.endswith("-intel"))
        yield os, "ARM64" if arm else "X64"


def families(inputs, os, row):
    """Match the action's shared-key / first workspace rule. 'key' is ignored."""
    family = inputs.get("shared-key", "")
    if "runner.os ==" in family:
        platform, yes, no = re.findall(r"'([^']*)'", family)
        family = yes if platform == os else no
    if QUICK in family:
        fast, full = re.findall(r"&& '([^']*)' \|\| '([^']*)'", family)[0]
        if row.get("part", "driver") == "driver":
            yield fast, False  # Only PRs and merge groups read the fast arm.
        family = full
    if "matrix.part ==" in family:
        part, yes, no = re.findall(r"'([^']*)'", family)
        family = family.partition("${{")[0] + (yes if row["part"] == part else no)
    if not family:
        first = inputs.get("workspaces", "").strip().split("\n")[0]
        family = re.sub(r"\s", "", first.partition("->")[0]) or "root"
    assert "${{" not in family, f"Unrecognized shared-key expression {family}"
    yield re.sub(r"[^A-Za-z0-9]", "-", family)[:60], True


def cargo_env(*levels):
    return {key: str(value) for level in levels for key, value in level.get("env", {}).items()
            if key.startswith("CARGO_")}


def cache_env(steps, index, env):
    """A PR-only cache step reads the profile exported on PRs before rust-cache."""
    if steps[index].get("if") == "github.event_name == 'pull_request'":
        env = env.copy()
        for step in steps[:index]:
            run = step.get("run", "")
            if step.get("if") == "github.event_name == 'pull_request'" and "$GITHUB_ENV" in run:
                env.update(re.findall(r"^(CARGO_\w+)=(.+)$", run, re.MULTILINE))
    return env


def cache_users(steps, env, events, actions, row, params=None):
    """Follow local composites and account for Cargo overrides on build steps."""
    for index, step in enumerate(steps):
        uses = step.get("uses")
        if uses != CACHE and uses not in actions:
            continue
        part = re.match(r"matrix.part == '([^']+)'", step.get("if", ""))
        if part and row["part"] != part[1]:
            continue
        possible = eligible(events, step.get("if"))
        inputs = dict(step.get("with", {}))
        for key, value in inputs.items():
            if isinstance(value, str):
                value = re.sub(r"\$\{\{ matrix\.(\w+) \}\}", lambda m: str(row[m[1]]), value)
                if params and key == "shared-key":
                    value = re.sub(r"\$\{\{ inputs\.(\w+) \}\}", lambda m: params[m[1]], value)
                inputs[key] = value
        if uses in actions:
            if uses.endswith("/spaces-rust-slice") and (
                inputs.get("compile-cache", "none") == "none" or inputs.get("build") == "false"
            ):
                continue
            if uses.endswith("/build-cua-under-test"):
                inputs.setdefault("components", actions[uses]["inputs"]["components"]["default"])
            yield from cache_users(actions[uses]["runs"]["steps"], env | cargo_env(step),
                                   possible, actions, row, inputs)
            continue

        save = inputs.get("save-if", "")
        saves = eligible(possible, save) & (AUTOMATIC | {"workflow_dispatch"})
        if str(inputs.get("preload")).lower() == "true":
            saves.clear()
        if "inputs.compile-cache" in str(save) and params["compile-cache"] != "seed":
            saves.clear()
        if "matrix.part ==" in str(save) and f"matrix.part == '{row['part']}'" not in save:
            saves.clear()
        if "steps.components.outputs." in inputs.get("shared-key", ""):
            # Multi-component jobs read the doctor matrix's individual caches.
            components = params["components"].split()
            slot = int(re.search(r"component(\d)", inputs["shared-key"])[1])
            if slot >= len(components):
                continue
            inputs["shared-key"] = re.sub(r"\$\{\{.*?\}\}", components[slot], inputs["shared-key"])
            if len(components) > 1:
                saves.clear()
        settings = cache_env(steps, index, env) | cargo_env(step) | {"CARGO_INCREMENTAL": "0"}
        for build in steps[index + 1:]:
            if "run" in build:
                settings.update(cargo_env(build))
                for unset in re.findall(r"-u (CARGO_\w+)", build["run"]):
                    settings.pop(unset, None)
        yield step, inputs, settings, saves


def workflow_caches(workflow, actions, events):
    for job_id, job in workflow["jobs"].items():
        steps = job.get("steps", [])
        if not any(s.get("uses") == CACHE or s.get("uses") in actions for s in steps):
            continue
        env = cargo_env(workflow, job)
        possible = eligible(events, job.get("if"))
        for row in matrix_rows(workflow, job):
            for cache, inputs, settings, saves in cache_users(steps, env, possible, actions, row):
                for os, arch in platforms(workflow, job, row, cache):
                    for family, on_main in families(inputs, os, row):
                        if f"runner.os != '{os}'" in str(inputs.get("save-if", "")):
                            on_main = False
                        if saves and on_main:
                            fast = str(inputs.get("fast-link")).lower() == "true"
                            assert fast == family.endswith("-fast"), (job_id, family)
                        yield (os, arch, family), job_id, settings, saves if on_main else set()


def test_rust_cache_families_have_matching_cargo_env_and_main_writers():
    actions = {}
    for path in (GITHUB / "actions").glob("*/action.y*ml"):
        data = path.read_text()
        if CACHE in data:
            action = yaml.safe_load(data)
            if any(step.get("uses") == CACHE for step in action["runs"].get("steps", [])):
                actions[f"./.github/actions/{path.parent.name}"] = action
    workflows = {}
    for path in sorted((GITHUB / "workflows").glob("*.y*ml")):
        data = path.read_text()
        if "./.github/" in data:
            workflows[path.name] = yaml.load(data, Loader=getattr(yaml, "CSafeLoader", yaml.SafeLoader))
    events = workflow_events(workflows)
    users = defaultdict(dict)
    readers = defaultdict(set)
    writers = defaultdict(set)
    automatic_readers = set()
    for name, workflow in workflows.items():
        for key, job_id, settings, saves in workflow_caches(workflow, actions, events[name]):
            job_name = f"{name}/{job_id}"
            users[key[2]][job_name] = settings
            readers[key].add(job_name)
            writers[key].update(saves)
            if events[name] - {"workflow_dispatch"}:
                automatic_readers.add(key)
    assert users
    problems = []
    # A manual warm-up on main can seed an on-demand release (e.g. Electron
    # macOS). Every family used in automated CI needs an automatic writer.
    for key in sorted(readers):
        if not writers[key] or (key in automatic_readers and not writers[key] & AUTOMATIC):
            problems.append(f"{key} has no writer on main: {sorted(readers[key])}")
    for family, jobs in sorted(users.items()):
        for field in sorted(set().union(*jobs.values())):
            values = {job: settings.get(field) for job, settings in jobs.items()}
            if len(set(values.values())) != 1:
                problems.append(f"{family} has inconsistent {field}: {values}")
    assert not problems, "\n" + "\n".join(problems)

    # The first writer wins the immutable daily key. Matching CARGO_*
    # variables alone cannot distinguish test, fast-link and shipping units.
    windows = {key[2]: jobs for key, jobs in readers.items() if key[:2] == ("Windows", "X64")}
    assert "libs-cua-driver-rust" not in windows  # retire the mixed archive
    assert "ci-cua-driver-contract-clients.yml/runtime-parity" in windows["windows-unit"]
    assert windows["cua-driver-e2e-browser"] == {
        "e2e-rust-standalone-browser-build.yml/build",
        "e2e-rust-windows.yml/desktop-driver",
        "e2e-rust-windows.yml/installer",
    }
    browser = workflows["e2e-rust-standalone-browser-build.yml"]["jobs"]["build"]
    seed = next(s["with"] for s in browser["steps"] if s.get("uses") == CACHE)
    assert "!inputs.driver_from_cd" in seed["save-if"]
    assert "!inputs.driver_from_gate" in seed["save-if"]
    assert "steps.source.outputs.commit == github.sha" in seed["save-if"]


def test_sdk_e2e_pr_builds_read_ci_families_without_duplicate_nightly_builds():
    ci = yaml.safe_load((GITHUB / "workflows/ci-cua-sdk.yml").read_text())
    e2e = yaml.safe_load((GITHUB / "workflows/e2e-cua-sdk.yml").read_text())
    for part in ("sdk", "cli", "fixtures"):
        job_id = f"build-{part}"
        producer = ci["jobs"][job_id]
        consumer = e2e["jobs"][job_id]
        family = f"libs-cua-{job_id}"
        assert next(step for step in producer["steps"] if step.get("uses") == CACHE)["with"]["shared-key"] == family
        assert "github.event_name != 'schedule'" in consumer["if"]
        shipping = cargo_env(e2e, consumer)
        (step, inputs, settings, saves), = cache_users(consumer["steps"], shipping, {"pull_request", "schedule"}, {}, {})
        assert step["if"] == "github.event_name == 'pull_request'"
        assert inputs["shared-key"] == family and inputs["save-if"] == "false"
        assert (settings, saves) == (cargo_env(ci, producer) | {"CARGO_INCREMENTAL": "0"}, set())
        assert not any(key.startswith("CARGO_PROFILE_RELEASE_") for key in shipping)
        assert shipping["CARGO_PROFILE_DEV_DEBUG"] == "line-tables-only"


def test_sdk_nightly_seeds_replace_unused_build_artifacts_within_budget():
    jobs = yaml.safe_load((GITHUB / "workflows/e2e-cua-sdk.yml").read_text())["jobs"]
    total_mib = 0
    for part in ("rust-tests", "images"):
        job = jobs[f"build-{part}"]
        assert "github.event_name != 'schedule'" not in job["if"]
        assert job["permissions"] == {"actions": "read", "contents": "read"}
        cache, = [s for s in job["steps"] if s.get("uses") == CACHE]
        assert cache["id"] == "cache" and "if" not in cache
        inputs = cache["with"]
        assert inputs["shared-key"] == f"cua-e2e-{part}"
        assert inputs["seed-workflow"] == "e2e-cua-sdk.yml"
        assert "pr-save" not in inputs and "save-if" not in inputs
        total_mib += int(inputs["size"].removesuffix("M"))
        seed, build = [s for s in job["steps"] if s.get("uses", "").startswith("actions/upload-artifact@")]
        assert "github.event_name == 'schedule'" in seed["if"] and "github.ref == 'refs/heads/main'" in seed["if"]
        assert seed["continue-on-error"] and seed["with"]["retention-days"] == 2
        assert seed["with"]["name"] == "${{ steps.cache.outputs.seed-name }}"
        assert seed["with"]["path"] == "${{ steps.cache.outputs.dir }}"
        pack = next(s for s in job["steps"] if "ci-artifacts.sh pack" in s.get("run", ""))
        assert pack["if"] == build["if"] == "github.event_name != 'schedule'"
        assert build["with"]["name"] == f"cua-e2e-build-{part}"
    # The former five, unconsumed nightly artifacts totaled 2.22 GB on Dec 23.
    assert total_mib * 1024**2 < 2_220_000_000
    live = jobs["live"]["steps"]
    assert any("ci-setup.sh --images --disks" in s.get("run", "") for s in live)
    assert any("test_sharding.py" in s.get("run", "") for s in live)
    reader = next(s["with"] for s in live if s.get("uses") == CACHE)
    assert reader["shared-key"] == "cua-e2e-images" and reader["save-if"] == "false"


def test_only_the_windows_shard_linking_all_targets_seeds_the_unit_cache():
    shard = yaml.safe_load((GITHUB / "workflows/ci-rust-windows.yml").read_text())["jobs"]["shard"]
    steps = shard["steps"]
    compile_all, = [s for s in steps if "--all-targets --no-run" in s.get("run", "")]
    writer, = [s["with"] for s in steps if s.get("uses") == CACHE]
    assert compile_all["if"] in {f"matrix.shard == {n}" for n in shard["strategy"]["matrix"]["shard"]}
    assert writer["save-if"] == "${{ github.ref == 'refs/heads/main' && " + compile_all["if"] + " }}"
    binary, = [s for s in steps if "cargo test -p cua-driver --bin cua-driver " in s.get("run", "")]
    assert "--bin cua-driver --locked |" in binary["run"]
    assert "pipe_shutdown_tests::shutdown_drains_open_control_connections" in binary["run"]


def test_driver_cache_profiles_and_producers():
    def job(workflow, name):
        return yaml.safe_load((GITHUB / f"workflows/{workflow}.yml").read_text())["jobs"][name]

    def cache(job):
        steps = job["steps"]
        if not any(s.get("uses") == CACHE for s in steps):
            assert any(s.get("uses") == "./.github/actions/windows-fast-driver" for s in steps)
            steps = yaml.safe_load((GITHUB / "actions/windows-fast-driver/action.yml").read_text())["runs"]["steps"]
        return next(step["with"] for step in steps if step.get("uses") == CACHE)

    discovery = job("ci-cua-driver-contract-clients", "mcp-client-discovery")
    assert "legs_discovery" in discovery["strategy"]["matrix"]["os"]
    clients = [job("ci-check-docs", "native-reference"),
               job("smoke-cua-driver-live", "linux"), job("smoke-cua-driver-live", "windows")]
    toolchains = set()
    for user in [discovery, *clients]:
        inputs = cache(user)
        assert inputs["shared-key"] == "cua-driver-fast"
        assert inputs["fast-link"] == "true"
        assert inputs["save-if"] == ("${{ github.ref == 'refs/heads/main' }}" if user is discovery else "false")
        toolchains.add(next(step["uses"] for step in user["steps"]
                            if step.get("uses", "").startswith("dtolnay/rust-toolchain@")))
    assert len(toolchains) == 1

    unit = cache(job("ci-rust-linux", "unit"))
    quick = cache(job("ci-cua-driver-quick", "focused"))
    assert quick["shared-key"] == unit["shared-key"]
    assert quick["dev-debug"] == unit["dev-debug"]
    assert quick["save-if"] == "false"

    for workflow, name, family in [
        ("ci-rust-linux", "unit", "linux-unit"),
        ("ci-rust-windows", "shard", "windows-unit"),
        ("ci-rust-windows", "clippy", "windows-clippy"),
        ("ci-swift-linker", "link", "macos-swift-linker"),
    ]:
        inputs = cache(job(workflow, name))
        assert inputs["shared-key"] == family
        assert inputs.get("fast-link", "false") == "false"
