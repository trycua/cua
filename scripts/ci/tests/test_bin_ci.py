"""Tests for bin/ci: which checks a change selects, fix parsing, the hook, and workflow sync."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]


def load():
    loader = importlib.machinery.SourceFileLoader("bin_ci", str(REPO / "bin/ci"))
    spec = importlib.util.spec_from_loader("bin_ci", loader)
    mod = importlib.util.module_from_spec(spec)
    sys.modules["bin_ci"] = mod  # dataclasses look the module up
    loader.exec_module(mod)
    return mod


ci = load()


def sh_script(path):
    """Argv that runs a #!/bin/sh script: Windows cannot execute one, so Git for Windows' bash does."""
    return [ci.BASH, Path(path).as_posix()] if os.name == "nt" else [str(path)]


class FakeContext:
    """Routes without cargo or the docs runner."""

    def __init__(self, generators=(), crate_hits=()):
        self.notes = []
        self.rust_env = {}
        self._generators = list(generators)
        self._crate_hits = set(crate_hits)

    def docs_generators(self, changes):
        return self._generators

    def crate_trigger(self, changes, ws_root, roots, path_rx):
        return bool(changes.touches(path_rx)) or bool(self._crate_hits & set(roots))


def ids(files, **kw):
    changes = ci.Changes("HEAD", "HEAD", files)
    return {c.id for c in ci.static_checks(changes, FakeContext(**kw))}


class Routing(unittest.TestCase):
    def test_workflow_change_runs_actionlint_and_sync(self):
        got = ids([".github/workflows/ci-gate.yml"])
        self.assertIn("actionlint", got)
        self.assertIn("bin-ci-tests", got)

    def test_spaces_app_change_runs_prettier_on_the_changed_files(self):
        self.assertIn("spaces-prettier", ids(["apps/cua-spaces-web/src/main.tsx"]))
        self.assertIn("spaces-prettier", ids(["apps/cua-spaces/package.json"]))
        self.assertNotIn("spaces-prettier", ids(["apps/cua-spaces-macos/README.md"]))
        self.assertNotIn("spaces-prettier", ids(["apps/cua-spaces-web/gone.ts"]))

    def test_jev_use_source_change_runs_its_format_check(self):
        self.assertIn("jev-use-format", ids(["libs/cua-driver/examples/jev-use/python/core.py"]))
        self.assertIn("jev-use-format", ids(["libs/cua-driver/examples/jev-use/typescript/run.ts"]))
        self.assertIn("jev-use-format", ids(["libs/cua-driver/examples/jev-use/pyproject.toml"]))
        self.assertNotIn("jev-use-format", ids(["libs/cua-driver/examples/jev-use/README.md"]))
        self.assertNotIn("jev-use-format", ids(["libs/cua-driver/examples/action-read-overlap/x.py"]))

    def test_nested_cargo_manifest_runs_the_cargo_lockfile_check(self):
        # PR 6358: a libs/cua crate's manifest changed and nested workspaces'
        # Cargo.lock files (examples/, tests/e2e/) drifted.
        changes = ci.Changes("HEAD", "HEAD", ["libs/cua/crates/cua-vmm/Cargo.toml"])
        lock = [c for c in ci.static_checks(changes, FakeContext()) if c.id == "lockfiles"]
        self.assertEqual(len(lock), 1)
        self.assertIn("--kind cargo", lock[0].cmd)
        self.assertNotIn("--kind uv", lock[0].cmd)

    def test_sdk_source_runs_the_bindings_checks(self):
        got = ids(["libs/cua/crates/cua-sdk/src/lib.rs"])
        self.assertIn("sdk-bindings", got)
        self.assertIn("spaces-app-bindings", got)

    def test_sdk_node_runtime_inputs_run_lockfile_check(self):
        for path in (
            "libs/cua/scripts/build-node-runtime.mjs",
            "libs/cua/scripts/node-runtime-Cargo.lock",
            "libs/cua/typescript/package.json",
            "libs/cua/typescript/package-lock.json",
        ):
            self.assertIn("sdk-node-runtime-lock", ids([path]), path)
        self.assertNotIn("sdk-node-runtime-lock", ids(["libs/cua/scripts/README.md"]))

    def test_spaces_crate_runs_the_contract_check(self):
        self.assertIn("spaces-contract", ids(["libs/cua/crates/cua-spaces/src/spaces.rs"], crate_hits={"cua-spaces"}))
        self.assertNotIn("spaces-contract", ids(["libs/cua/crates/cua-image/src/manifest.rs"]))

    def test_driver_contract_crate_runs_contract_and_bindings(self):
        got = ids(["libs/cua-driver/rust/crates/cua-driver-contract/src/outputs.rs"],
                  crate_hits={"cua-driver-contract", "cua-driver-sdk"})
        self.assertIn("driver-contract", got)
        self.assertIn("driver-bindings", got)

    def test_driver_node_runtime_inputs_run_lockfile_check(self):
        for path in (
            "libs/cua-driver/scripts/build-node-runtime.mjs",
            "libs/cua-driver/scripts/node-runtime-Cargo.lock",
            "libs/cua-driver/typescript/package.json",
            "libs/cua-driver/typescript/package-lock.json",
        ):
            self.assertIn("driver-node-runtime-lock", ids([path]), path)
        self.assertNotIn("driver-node-runtime-lock", ids(["libs/cua-driver/scripts/README.md"]))

    def test_docs_page_runs_code_block_and_image_ref_checks(self):
        got = ids(["docs/content/docs/spaces/guides/connect-your-agent.mdx"])
        self.assertIn("docs-code-blocks", got)
        self.assertIn("docs-image-refs", got)

    def test_docs_reference_rows_come_from_the_router(self):
        got = ids(["libs/cua/crates/cua-spaces/src/x.rs"], generators=["spaces", "cua-sdk"])
        self.assertIn("docs-ref:spaces", got)
        self.assertIn("docs-ref:cua-sdk", got)

    def test_image_refs_gate_runs_for_any_change(self):
        self.assertIn("image-refs", ids(["README.md"]))

    def test_python_checks_mirror_ci_scope(self):
        # PR 6318: a uv.lock change made black fail a file the PR never touched.
        for files, want in ((["tests/e2e/cua-sdk/python/conftest.py"], 1), (["uv.lock"], 1), (["libs/cua-bench/x.py"], 0)):
            checks = ci.python_checks(ci.Changes("HEAD", "HEAD", files))
            self.assertEqual(len(checks), want, files)
        self.assertIn("black --check libs/python tests", ci.python_checks(ci.Changes("HEAD", "HEAD", ["uv.lock"]))[0].cmd)

    def test_web_ui_change_runs_typecheck_design_lint_and_tests(self):
        changes = ci.Changes("HEAD", "HEAD", ["apps/cua-spaces-web/src/main.tsx"])
        got = {c.id for c in ci.web_checks(changes)}
        self.assertTrue({"web:apps/cua-spaces-web:typecheck", "web:apps/cua-spaces-web:design-lint",
                         "web:apps/cua-spaces-web:test"} <= got)
        self.assertFalse(any(i.startswith("web:apps/cua-spaces-desktop") for i in got))

    def test_full_mode_selects_everything(self):
        changes = ci.Changes("HEAD", "HEAD", [], full=True)
        got = {c.id for c in ci.static_checks(changes, FakeContext(generators=["spaces"]))}
        for want in ("lockfiles", "actionlint", "sdk-bindings", "spaces-contract", "driver-contract", "docs-ref:spaces"):
            self.assertIn(want, got)


class Graph(unittest.TestCase):
    ws = ci.Workspace("libs/x", {"a": "a", "b": "b", "c": "c", "d": "d"},
                      {"a": [], "b": ["a"], "c": ["b"], "d": []})

    def test_dependents_are_transitive(self):
        self.assertEqual(ci.dependents(self.ws, ["a"]), ["b", "c"])
        self.assertEqual(ci.dependents(self.ws, ["d"]), [])

    def test_deps_closure(self):
        self.assertEqual(ci.deps_closure(self.ws, ["c"]), {"a", "b", "c"})

    def test_package_of_finds_the_owning_crate(self):
        self.assertEqual(ci.package_of("libs/cua/crates/cua-sdk/src/lib.rs"), ("libs/cua/crates/cua-sdk", "cua-sdk"))
        self.assertIsNone(ci.package_of("README.md"))


class Fixes(unittest.TestCase):
    def test_lockfile_fix_commands_come_from_the_checker_output(self):
        check = ci.Check("lockfiles", "t", "true", fix_from_output=r"^FAIL .*?; fix: (.+)$")
        with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as fh:
            fh.write("ok    libs/cua/Cargo.lock\n"
                     "FAIL  examples/streaming/rust/Cargo.lock drifted; fix: (cd examples/streaming/rust && cargo update --workspace)\n"
                     "::error::lockfile drift: (cd examples/streaming/rust && cargo update --workspace)\n")
        try:
            r = ci.Result(check, "FAIL", log=Path(fh.name))
            self.assertEqual(ci.fix_commands(r), ["(cd examples/streaming/rust && cargo update --workspace)"])
        finally:
            os.unlink(fh.name)

    def test_excerpt_prefers_error_lines(self):
        with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as fh:
            fh.write("   Compiling foo v1\nnoise\nDiff in /x/src/a.rs:776:\nmore noise\n")
        try:
            self.assertEqual(ci.excerpt(Path(fh.name)), ["Diff in /x/src/a.rs:776:"])
        finally:
            os.unlink(fh.name)


class Windows(unittest.TestCase):
    def test_a_rustc_error_fails(self):
        # PR 6355: Unix-only code left an unused import on Windows.
        log = "error: unused import: `AsyncBufReadExt`\n  --> crates\\cua-spaces\\src\\tree_hub.rs:32:17\nerror: could not compile `cua-spaces` (lib)\n"
        self.assertEqual(ci.classify_xwin(log, 101)[0], "FAIL")

    def test_a_c_dependency_that_cannot_cross_build_only_warns(self):
        log = "error: failed to run custom build command for `audiopus_sys v0.2.2`\nwarning: build failed, waiting for other jobs to finish...\n"
        status, detail = ci.classify_xwin(log, 101)
        self.assertEqual(status, "warn")
        self.assertIn("audiopus_sys", detail)

    def test_clean_build_passes(self):
        self.assertEqual(ci.classify_xwin("Finished", 0)[0], "pass")


class Hook(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        self._root = ci.ROOT
        ci.ROOT = self.repo
        self.hooks = self.repo / ".git/hooks"

    def tearDown(self):
        ci.ROOT = self._root
        self.tmp.cleanup()

    def test_install_keeps_and_chains_an_existing_hook_then_uninstall_restores_it(self):
        self.hooks.mkdir(exist_ok=True)
        (self.hooks / "pre-push").write_text("#!/bin/sh\necho mine\n")
        self.assertEqual(ci.install_hook(force=False), 0)
        hook = (self.hooks / "pre-push").read_text()
        self.assertIn(ci.HOOK_MARKER, hook)
        self.assertIn(ci.CHAINED_HOOK, hook)
        self.assertEqual((self.hooks / ci.CHAINED_HOOK).read_text(), "#!/bin/sh\necho mine\n")
        self.assertEqual(ci.install_hook(force=False), 0)  # idempotent
        self.assertEqual(ci.uninstall_hook(), 0)
        self.assertEqual((self.hooks / "pre-push").read_text(), "#!/bin/sh\necho mine\n")

    def test_hook_runs_the_chained_hook_first_and_stops_on_its_failure(self):
        self.hooks.mkdir(exist_ok=True)
        (self.hooks / "pre-push").write_text("#!/bin/sh\necho guard-ran; exit 3\n")
        (self.hooks / "pre-push").chmod(0o755)
        ci.install_hook(force=False)
        out = subprocess.run(sh_script(self.hooks / "pre-push") + ["origin", "url"], input="refs/heads/x 1 refs/heads/x 0\n",
                             capture_output=True, text=True, cwd=self.repo)
        self.assertEqual(out.returncode, 3)
        self.assertIn("guard-ran", out.stdout)

    def test_quick_hook_default_and_explicit_override(self):
        ci.install_hook(force=False, quick=True)
        stub = self.repo / "bin/ci"
        stub.parent.mkdir()
        stub.write_text('#!/bin/sh\necho "$@"\n')
        stub.chmod(0o755)
        for override, expected in [("", "--quick"), ("--full", "--full")]:
            out = subprocess.run(sh_script(self.hooks / "pre-push"), cwd=self.repo,
                                 env={**os.environ, "CUA_LOCAL_CI_ARGS": override, "CUA_SKIP_LOCAL_CI": "0"},
                                 input="refs/heads/x 1 refs/heads/x 0\n", text=True, capture_output=True, check=True)
            self.assertEqual(out.stdout.strip(), "--hook " + expected)

    def test_linked_worktree_push_isolates_git_in_checks_but_preserves_the_chain(self):
        # A push from a linked worktree exports GIT_DIR. Leaking it to a
        # fixture's git init/add can reconfigure the real repo and replace its index.
        with tempfile.TemporaryDirectory() as scratch:
            linked = Path(scratch) / "linked"
            remote = Path(scratch) / "remote.git"
            fixture = Path(scratch) / "fixture"
            env = {**os.environ, "CUA_SKIP_LOCAL_CI": "0", "FIXTURE": fixture.as_posix()}

            def git(*args, cwd=self.repo):
                return subprocess.run(
                    ["git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
                     "-c", "commit.gpgSign=false", "-c", "core.hooksPath=" + self.hooks.as_posix(), *args],
                    env=env, cwd=cwd, capture_output=True, text=True, check=True,
                ).stdout.strip()

            git("init", "--bare", str(remote))
            git("commit", "--allow-empty", "-m", "base")
            git("worktree", "add", "--detach", str(linked), "HEAD")
            original = self.hooks / "pre-push"
            original.write_text('#!/bin/sh\nset -eu\ntest -n "$GIT_DIR"\ncat > chain-refs\n')
            original.chmod(0o755)
            self.assertEqual(ci.install_hook(force=False, quick=True), 0)
            stub = linked / "bin/ci"
            stub.parent.mkdir()
            stub.write_text("""#!/bin/sh
set -eu
cmp chain-refs -
for key in $(git rev-parse --local-env-vars); do
    if printenv "$key" >/dev/null; then exit 1; fi
done
git init -q "$FIXTURE"
echo test > "$FIXTURE/only-in-fixture"
git -C "$FIXTURE" add only-in-fixture
""")
            stub.chmod(0o755)
            git("push", str(remote), "HEAD:refs/heads/check", cwd=linked)
            self.assertEqual(git("ls-files", cwd=fixture), "only-in-fixture")
            self.assertEqual(git("ls-files", cwd=linked), "")
            self.assertEqual(git("config", "--local", "core.bare"), "false")

    def test_skip_variable(self):
        ci.install_hook(force=False)
        out = subprocess.run(sh_script(self.hooks / "pre-push") + ["origin", "url"], input="", capture_output=True, text=True,
                             cwd=self.repo, env={**os.environ, "CUA_SKIP_LOCAL_CI": "1"})
        self.assertEqual(out.returncode, 0)
        self.assertIn("skipped", out.stderr)

    def test_deleting_a_branch_checks_nothing(self):
        zero = "0" * 40
        self.assertTrue(ci.hook_refs_are_deletions(f"(delete) {zero} refs/heads/x abc\n"))
        self.assertFalse(ci.hook_refs_are_deletions(f"refs/heads/x abc refs/heads/x {zero}\n"))


class ChangeSet(unittest.TestCase):
    """What a run reads from git, in a scratch repository with one commit after its base."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name).resolve()
        for name, value in (("ROOT", self.repo), ("build_plan", ci.build_plan)):
            self.addCleanup(setattr, ci, name, getattr(ci, name))
            setattr(ci, name, value)
        self.addCleanup(os.chdir, os.getcwd())
        self.git("init", "-q")
        (self.repo / "moved.rs").write_text("fn main() {}\n" * 20)
        self.commit("base")
        self.base = self.git("rev-parse", "HEAD")

    def git(self, *args):
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.org", "-c", "commit.gpgSign=false",
                               "-c", "core.hooksPath=/dev/null", *args], cwd=self.repo, capture_output=True, text=True, check=True).stdout.strip()

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)

    def test_names_come_back_whole_and_a_move_reports_both_places(self):
        (self.repo / "crate").mkdir()
        (self.repo / "moved.rs").rename(self.repo / "crate/moved.rs")
        (self.repo / "caf\u00e9.py").write_text("x = 1\n")
        self.commit("change")
        (self.repo / "new \u00fc.sh").write_text("true\n")
        self.assertEqual(ci.changed_files(self.base), sorted(["caf\u00e9.py", "crate/moved.rs", "moved.rs", "new \u00fc.sh"]))

    def test_a_failing_git_stops_the_run(self):
        # Unrelated histories have no merge base: the diff fails, which is not "nothing changed".
        self.git("checkout", "-q", "--orphan", "other")
        self.commit("unrelated")
        with self.assertRaises(SystemExit) as stop:
            ci.changed_files(self.base)
        self.assertNotIn(stop.exception.code, (0, None))

    def run_with_check(self, cmd):
        (self.repo / "x.txt").write_text("x\n")
        self.commit("change")
        tested = self.git("rev-parse", "HEAD")
        ci.build_plan = lambda changes, ctx: [ci.Check("t", "t", cmd)]
        self.assertEqual(ci.main(["--quick", "--base", self.base]), 0)
        return tested, json.loads((self.repo / ".git/bin-ci/last-run.json").read_text())

    def test_a_commit_made_during_the_run_cannot_be_signed_off(self):
        tested, state = self.run_with_check("git -c user.name=t -c user.email=t@example.org -c commit.gpgSign=false "
                                            "-c core.hooksPath=/dev/null commit -q --allow-empty -m later")
        self.assertEqual((state["head"], state["clean"]), (tested, False))

    def test_an_undisturbed_run_can_be_signed_off(self):
        tested, state = self.run_with_check("true")
        self.assertEqual((state["head"], state["clean"]), (tested, True))

    def test_save_state_defaults_to_current_tree_and_rejects_drift_from_start(self):
        results = [ci.Result(ci.Check("t", "t", "true"), "pass")]
        default_clean = ci.save_state(results, "quick", 1.0, base=self.base)
        self.assertEqual((default_clean["head"], default_clean["clean"]), (self.base, True))

        start_clean = ci.tree_state()
        (self.repo / "dirty.txt").write_text("x\n")
        self.assertFalse(ci.save_state(results, "quick", 1.0)["clean"])
        self.assertFalse(ci.save_state(results, "quick", 1.0, start=start_clean)["clean"])

        start_dirty = ci.tree_state()
        self.commit("later")
        for start in (start_clean, start_dirty):
            state = ci.save_state(results, "quick", 1.0, start=start, base=self.base)
            self.assertEqual((state["head"], state["clean"]), (self.base, False))


class Sync(unittest.TestCase):
    def test_every_mirrored_command_is_still_in_its_workflow(self):
        missing = []
        for cid, wf, text in ci.all_check_refs():
            path = REPO / ".github/workflows" / wf
            if not path.exists() or text not in path.read_text():
                missing.append(f"{cid}: {wf}: {text}")
        self.assertEqual(missing, [])


if __name__ == "__main__":
    unittest.main()
