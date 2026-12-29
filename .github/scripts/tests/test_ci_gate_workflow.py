import json
import os
import re
from pathlib import Path
import subprocess

import pytest
import yaml


ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / '.github/workflows'
GATE = yaml.safe_load((WORKFLOWS / 'ci-gate.yml').read_text())
STEPS = {step.get('name'): step for step in GATE['jobs']['ci-gate']['steps']}
SCRIPT = STEPS['Wait for every other workflow on the pull request head']['run']


@pytest.mark.parametrize('filename', [
    'ci-contributor-attribution.yml',
    'ci-release-metadata.yml',
])
def test_required_workflow_queue_wiring(filename):
    workflow = yaml.safe_load((WORKFLOWS / filename).read_text())
    assert 'merge_group' in workflow[True]
    for job in workflow['jobs'].values():
        assert job['if'] in (
            "github.event_name != 'merge_group'",
            "always() && github.event_name != 'merge_group'",
        )


@pytest.mark.parametrize(('filename', 'name'), [
    ('ci-check-docs-links.yml', 'check-code-blocks'),
    ('ci-check-docs-links.yml', 'check-internal-links'),
    ('ci-check-docs-links.yml', 'check-external-links'),
    ('ci-cua-spaces.yml', 'frontend'),
])
def test_stalled_checkout_fails_before_the_job_deadline(filename, name):
    job = yaml.safe_load((WORKFLOWS / filename).read_text())['jobs'][name]
    checkout, = [step for step in job['steps'] if step.get('uses', '').startswith('actions/checkout@')]
    assert 0 < checkout['timeout-minutes'] < job['timeout-minutes']
    assert not checkout.get('continue-on-error')


def test_gate_wiring():
    assert set(GATE[True]) == {'pull_request', 'merge_group'}
    assert GATE[True]['pull_request']['types'] == [
        'opened', 'synchronize', 'reopened', 'ready_for_review',
        'edited', 'labeled', 'unlabeled',
    ]
    assert GATE['jobs']['ci-gate']['name'] == 'ci-gate'
    assert 'if' not in GATE['jobs']['ci-gate']
    # A wedged gate must not hold a required check for six hours. Three hours
    # still leaves headroom over the longest gate run observed on main.
    assert GATE['jobs']['ci-gate']['timeout-minutes'] == 180


def test_only_new_pushes_supersede_the_gate_for_the_previous_pr_head():
    concurrency = GATE['concurrency']
    assert concurrency['group'] == (
        "ci-gate-${{ github.event_name == 'pull_request' && github.run_attempt == 1 && "
        "(github.event.action == 'opened' || github.event.action == 'synchronize') && github.ref || github.run_id }}"
    )
    assert concurrency['cancel-in-progress'] == (
        "${{ github.event_name == 'pull_request' && github.event.action == 'synchronize' }}"
    )


def test_spacesd_pushes_share_a_group_without_cancelling_the_running_build():
    workflow = yaml.safe_load((WORKFLOWS / 'ci-cua-spacesd.yml').read_text())
    assert workflow[True]['push']['branches'] == ['main']
    assert workflow['concurrency'] == {
        'group': 'ci-cua-spacesd-${{ github.workflow }}-${{ github.ref }}',
        'cancel-in-progress': "${{ github.event_name != 'push' }}",
    }


def filtered_runs(ignore_re):
    runs_src = SCRIPT[SCRIPT.index('scope_jq='):]
    end = runs_src.index('\n}\n', runs_src.index('\nruns() {')) + len('\n}\n')  # list_runs() and runs()
    runs_src = runs_src[:end]
    paths = [
        ('.github/workflows/cla.yml', 'failure', 'completed'),
        ('.github/workflows/cla.yml@refs/pull/1/merge', '', 'in_progress'),
        ('.github/workflows/ci-contributor-attribution.yml', 'failure', 'completed'),
        ('.github/workflows/claude-auto-fix.yml', 'failure', 'completed'),
        ('.github/workflows/cla.yml.bak', 'success', 'completed'),
    ]
    runs_json = json.dumps({'workflow_runs': [
        {'workflow_id': i + 1, 'id': 100 + i, 'name': path.rsplit('/', 1)[1], 'path': path,
         'event': 'pull_request', 'conclusion': conclusion or None, 'status': status}
        for i, (path, conclusion, status) in enumerate(paths)
    ]})
    script = ('api() { jq -r "${@: -1}" <<<"$RUNS_JSON"; }\n' + runs_src + 'runs\n')
    out = subprocess.run(
        ['bash', '-e', '-c', script],
        env={**os.environ, 'RUNS_JSON': runs_json, 'IGNORE_RE': ignore_re,
             'GITHUB_WORKFLOW_ID': '0', 'sha': 'abc', 'queue_sha': '', 'GITHUB_REPOSITORY': 'test/repo'},
        capture_output=True, text=True, timeout=10, check=True,
    ).stdout
    return out.strip().splitlines()


@pytest.mark.parametrize('ignore_re', ['', 'unrelated-area[.]yml'])
def test_gate_never_waits_on_the_cla_workflow(ignore_re):
    rows = filtered_runs(ignore_re)
    assert [row.split('\t')[2] for row in rows] == [
        'ci-contributor-attribution.yml', 'cla.yml.bak',
    ]
    failing = run_gate('\n'.join(rows))
    assert failing.returncode == 1, failing.stderr
    assert 'ci-contributor-attribution.yml: fail' in failing.stdout
    passing = run_gate('\n'.join(
        row.replace('\tfailure\t', '\tsuccess\t') for row in rows
    ))
    assert passing.returncode == 0, passing.stderr


MOCK = '''
set -uo pipefail
api() {
  case "$*" in
    *'/check-runs?'*) printf 'check-runs\n' >&2; printf '%s' "${CHECK_RUNS:-}" ;;
    *'/jobs?filter=all&per_page=1'*)
      if [[ -n "${ZERO_JOBS_FAIL:-}" ]]; then return 1; fi
      if [[ "$*" == *'/10/jobs?'* ]]; then
        printf '%s' "${OLDER_ZERO_JOBS-$([[ -z "$OLDER_JOBS" ]] && printf true || printf false)}"
      else
        printf '%s' "${ZERO_JOBS-$([[ -z "$JOBS" ]] && printf true || printf false)}"
      fi ;;
    *'/jobs?'*)
      if [[ "$*" == *'/10/jobs?'* ]]; then
        printf '%s' "$OLDER_JOBS"
      else
        printf '%s' "$JOBS"
      fi ;;
    *'head_sha='*)
      if [[ -n "${ROWS_DIR:-}" ]]; then
        file=
        for candidate in "$ROWS_DIR"/rows.*; do
          at=${candidate##*rows.}
          if (( at <= SECONDS )) && [[ -z "$file" || ${file##*rows.} -lt $at ]]; then file=$candidate; fi
        done
        cat "$file"
      else
        printf '%s' "$ROWS"
      fi ;;
    *) printf '999' ;;
  esac
}
sleeps=0
sleep() {
  sleeps=$((sleeps + 1))
  printf 'sleep %s\\n' "$1" >&2
  SECONDS=$((SECONDS + $1))
  if (( sleeps > MAX_SLEEPS || SECONDS > MAX_SECONDS )); then exit 124; fi
}
'''


def run_gate(rows, jobs='test\tsuccess', older_jobs=None, rows_dir=None,
             max_sleeps=4, max_seconds=10**9, queue_ref='', check_runs='', extra_env=None):
    # Mirrors the runner: GitHub runs a bare `run:` step with `bash -e`. The mocked
    # sleep advances SECONDS, so the poll schedule is observable without waiting.
    return subprocess.run(
        ['bash', '-e', '-c', MOCK + SCRIPT[SCRIPT.index('sha=$PR_SHA'):]],
        env={**os.environ, 'PR_SHA': 'abc', 'QUEUE_REF': queue_ref,
             'GITHUB_REPOSITORY': 'test/repo', 'GITHUB_RUN_ID': '99',
             'ROWS': rows, 'JOBS': jobs,
             'OLDER_JOBS': jobs if older_jobs is None else older_jobs,
             'ROWS_DIR': str(rows_dir) if rows_dir else '',
             'MAX_SLEEPS': str(max_sleeps), 'MAX_SECONDS': str(max_seconds),
             'CHECK_RUNS': check_runs, **(extra_env or {})},
        capture_output=True, text=True, timeout=10,
    )


def sleeps_of(completed):
    return [int(line.split()[1]) for line in completed.stderr.splitlines()
            if line.startswith('sleep ')]


def timeline(tmp_path, snapshots):
    """Run listings by simulated second: {0: rows, 125: rows} shows `rows` from 125 s on."""
    for at, rows in snapshots.items():
        (tmp_path / f'rows.{at}').write_text(rows)
    return tmp_path


@pytest.mark.parametrize(('rows', 'jobs', 'older_jobs', 'code', 'result'), [
    ('1\t11\tbuild\tsuccess\tcompleted\n1\t10\tbuild\tfailure\tcompleted', 'test\tsuccess', None, 0, 'build: pass'),
    ('1\t11\tbuild\tsuccess\tcompleted\n1\t10\tbuild\tcancelled\tcompleted', '', 'test\tcancelled', 0, 'build: skipped'),
    ('1\t11\tbuild\tcancelled\tcompleted\n1\t10\tbuild\tsuccess\tcompleted', 'test\tcancelled', None, 1, 'build: fail'),
    ('1\t11\tbuild\tsuccess\tcompleted\n1\t10\tbuild\tfailure\tcompleted', '', 'test\tfailure', 1, 'build: fail'),
    ('1\t11\tbuild\tskipped\tcompleted', '', None, 0, 'build: skipped'),
    # A scoped macOS sample build: the scope job ran, the sample job was skipped
    # (the jobs API reports it as skipped and the gate ignores it), so the run passes.
    ('1\t11\tinfinite-canvas\tsuccess\tcompleted', 'scope (macOS Swift sample)\tsuccess', None, 0, 'infinite-canvas: pass'),
    ('1\t11\tbuild\tsuccess\tcompleted', 'distro-smoke\tfailure', None, 0, 'build: pass'),
    ('1\t11\tbuild\tfailure\tcompleted', 'test\tfailure', None, 1, 'build: fail'),
    ('1\t11\tbuild\tneutral\tcompleted', 'test\tneutral', None, 0, 'build: pass'),
])
def test_gate_results(rows, jobs, older_jobs, code, result):
    completed = run_gate(rows, jobs, older_jobs)
    assert completed.returncode == code, completed.stderr
    assert result in completed.stdout


T0 = '2026-11-29T16:08:37Z'
T1 = '2026-11-29T16:08:38Z'


@pytest.mark.parametrize(('rows', 'jobs', 'code', 'result'), [
    # #8869: the opened and labeled events started two runs of one workflow at the same second.
    # GitHub cancelled the one with the higher id at creation (no jobs); the other was skipped.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T0}\n1\t11\tauto-merge\tskipped\tcompleted\t{T0}',
     '', 0, 'auto-merge: skipped'),
    # A cancelled run with a newer, successful sibling is superseded.
    (f'1\t11\tauto-merge\tcancelled\tcompleted\t{T0}\n1\t12\tauto-merge\tsuccess\tcompleted\t{T1}',
     'test\tsuccess', 0, 'auto-merge: pass'),
    # The sibling that supersedes it is judged: a failing one still fails the gate.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T0}\n1\t11\tauto-merge\tfailure\tcompleted\t{T0}',
     'test\tfailure', 1, 'auto-merge: fail'),
    # A lone cancelled run is never a pass.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T0}', '', 1, 'auto-merge: fail'),
    # Only an older sibling: nothing superseded the cancelled run.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T1}\n1\t11\tauto-merge\tsuccess\tcompleted\t{T0}',
     '', 1, 'auto-merge: fail'),
    # Two cancelled runs do not supersede each other.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T0}\n1\t11\tauto-merge\tcancelled\tcompleted\t{T0}',
     '', 1, 'auto-merge: fail'),
    # Without creation times nothing can be proven superseded, so the cancelled run blocks.
    ('1\t12\tauto-merge\tcancelled\tcompleted\n1\t11\tauto-merge\tskipped\tcompleted', '', 1, 'auto-merge: fail'),
])
def test_gate_ignores_runs_superseded_by_concurrency(rows, jobs, code, result):
    completed = run_gate(rows, jobs)
    assert completed.returncode == code, completed.stdout + completed.stderr
    assert result in completed.stdout


T2 = '2026-11-29T16:08:39Z'


@pytest.mark.parametrize(('rows', 'jobs', 'older_jobs', 'extra_env', 'code', 'result'), [
    # Fork PR fired opened then edited/labeled: newer approved run skipped all jobs, older stayed action_required.
    (f'1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 0, 'auto-merge: skipped'),
    # Multiple older unapproved duplicates are all skipped.
    (f'1\t12\tauto-merge\tskipped\tcompleted\t{T2}\n1\t11\tauto-merge\taction_required\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 0, 'auto-merge: skipped'),
    # Newer approved success or neutral run with only skipped jobs also supersedes older zero-job action_required.
    (f'1\t11\tauto-merge\tsuccess\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 0, 'auto-merge: skipped'),
    (f'1\t11\tauto-merge\tneutral\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 0, 'auto-merge: skipped'),
    # Newer approved success run with a real job passes immediately.
    (f'1\t11\tbuild\tsuccess\tcompleted\t{T1}\n1\t10\tbuild\taction_required\tcompleted\t{T0}',
     'test\tsuccess', '', None, 0, 'build: pass'),
    # Same-second tie-break uses run id: higher id skipped supersedes lower id action_required (including 11-digit ids).
    (f'1\t50636278342\tauto-merge\tskipped\tcompleted\t{T0}\n1\t50633568177\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 0, 'auto-merge: skipped'),
    # Same-second higher id action_required is newer and unapproved, so it fails closed.
    (f'1\t50636278342\tauto-merge\taction_required\tcompleted\t{T0}\n1\t50633568177\tauto-merge\tskipped\tcompleted\t{T0}',
     '', '', None, 1, 'auto-merge: fail'),
    # Lone or multiple unapproved action_required runs fail closed.
    (f'1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 1, 'auto-merge: fail'),
    (f'1\t11\tauto-merge\taction_required\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 1, 'auto-merge: fail'),
    # A newer unapproved action_required run after an older approved run fails closed.
    (f'1\t11\tauto-merge\taction_required\tcompleted\t{T1}\n1\t10\tauto-merge\tskipped\tcompleted\t{T0}',
     '', '', None, 1, 'auto-merge: fail'),
    (f'1\t11\tbuild\taction_required\tcompleted\t{T1}\n1\t10\tbuild\tsuccess\tcompleted\t{T0}',
     '', 'test\tsuccess', None, 1, 'build: fail'),
    # Preserves original invariant: a newer skipped run must not mask an older failure.
    (f'1\t11\tbuild\tskipped\tcompleted\t{T1}\n1\t10\tbuild\tfailure\tcompleted\t{T0}',
     '', 'test\tfailure', None, 1, 'build: fail'),
    # Skipping a superseded middle action_required continues scanning so an even older real failure still fails.
    (f'1\t12\tbuild\tskipped\tcompleted\t{T2}\n1\t11\tbuild\taction_required\tcompleted\t{T1}\n1\t10\tbuild\tfailure\tcompleted\t{T0}',
     '', 'test\tfailure', None, 1, 'build: fail'),
    # Skipping a superseded middle action_required continues scanning and finds an older passing real run.
    (f'1\t12\tbuild\tskipped\tcompleted\t{T2}\n1\t11\tbuild\taction_required\tcompleted\t{T1}\n1\t10\tbuild\tsuccess\tcompleted\t{T0}',
     '', 'test\tsuccess', None, 0, 'build: pass'),
    # Other zero-job failures (such as startup_failure) are never ignored.
    (f'1\t11\tbuild\tskipped\tcompleted\t{T1}\n1\t10\tbuild\tstartup_failure\tcompleted\t{T0}',
     '', '', None, 1, 'build: fail'),
    # An older action_required run with a non-skipped job fails closed.
    (f'1\t11\tbuild\tskipped\tcompleted\t{T1}\n1\t10\tbuild\taction_required\tcompleted\t{T0}',
     '', 'deploy\taction_required', None, 1, 'build: fail'),
    # An older action_required run with only skipped jobs (non-zero total_count) fails closed.
    (f'1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', {'OLDER_ZERO_JOBS': 'false'}, 1, 'auto-merge: fail'),
    # Empty or unexpected zero-job query output fails closed.
    (f'1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', {'OLDER_ZERO_JOBS': ''}, 1, 'auto-merge: fail'),
    # API error during zero-job verification fails closed.
    (f'1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', {'ZERO_JOBS_FAIL': '1'}, 1, ''),
    # Missing or non-UTC creation times cannot prove supersession and fail closed.
    ('1\t11\tauto-merge\tskipped\tcompleted\n1\t10\tauto-merge\taction_required\tcompleted',
     '', '', None, 1, 'auto-merge: fail'),
    (f'1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n1\t12\tauto-merge\taction_required\tcompleted\t',
     '', '', None, 1, 'auto-merge: fail'),
    (f'1\t11\tauto-merge\tskipped\tcompleted\t2026-11-29T16:08:38.500Z\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 1, 'auto-merge: fail'),
    (f'1\t11\tauto-merge\tskipped\tcompleted\t2026-11-29T16:08:38+00:00\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 1, 'auto-merge: fail'),
    # Concurrency-cancelled run alongside a newer skipped run still allows skipping an older action_required duplicate.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T1}\n1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T0}',
     '', '', None, 0, 'auto-merge: skipped'),
    # Concurrency-cancelled run alongside only action_required runs still fails closed.
    (f'1\t12\tauto-merge\tcancelled\tcompleted\t{T1}\n1\t10\tauto-merge\taction_required\tcompleted\t{T1}',
     '', '', None, 1, 'auto-merge: fail'),
    # State never leaks across distinct workflows.
    (f'1\t11\tauto-merge\tskipped\tcompleted\t{T1}\n2\t10\tother\taction_required\tcompleted\t{T0}',
     '', '', None, 1, 'other: fail'),
])
def test_gate_ignores_superseded_action_required_duplicates(rows, jobs, older_jobs, extra_env, code, result):
    completed = run_gate(rows, jobs, older_jobs, extra_env=extra_env)
    assert completed.returncode == code, completed.stdout + completed.stderr
    if result:
        assert result in completed.stdout


@pytest.mark.parametrize('newer_conclusion', ['skipped', 'success', 'neutral'])
def test_merge_queue_never_ignores_action_required_runs(newer_conclusion):
    queue = (f'1\t12\tbuild\t{newer_conclusion}\tcompleted\t{T1}\tbuild.yml\n'
             f'1\t10\tbuild\taction_required\tcompleted\t{T0}\tbuild.yml')
    completed = run_queue_gate(DONE, queue, jobs='')
    assert completed.returncode == 1, completed.stdout + completed.stderr
    assert 'build (merge queue): fail' in completed.stdout


@pytest.mark.parametrize(('payload', 'expected'), [
    ({'total_count': 0, 'jobs': []}, 'true'),
    ({'total_count': 1, 'jobs': [{'name': 'auto-merge', 'conclusion': 'skipped'}]}, 'false'),
    ({'total_count': 1, 'jobs': []}, 'false'),
    ({'total_count': 0, 'jobs': [{'name': 'auto-merge'}]}, 'false'),
    ({'total_count': 0}, 'false'),
    ({'total_count': None, 'jobs': []}, 'false'),
    ({'total_count': '0', 'jobs': []}, 'false'),
    ({}, 'false'),
])
def test_zero_jobs_jq_filter_requires_empty_count_and_array(payload, expected):
    match = re.search(r"jobs\?filter=all&per_page=1\" \\\n\s*--jq '([^']+)'", SCRIPT)
    assert match is not None
    out = subprocess.run(
        ['jq', '-r', match[1]], input=json.dumps(payload),
        capture_output=True, text=True, check=True, timeout=10,
    ).stdout.strip()
    assert out == expected


@pytest.mark.parametrize('rows', ['', '1\t11\tbuild\t\tin_progress'])
def test_gate_waits_until_timeout_without_completed_runs(rows):
    completed = run_gate(rows)
    assert completed.returncode == 124
    assert 'build: pass' not in completed.stdout


DONE = '1\t11\tbuild\tsuccess\tcompleted'
LATE_FAILURE = DONE + '\n2\t12\tlint\tfailure\tcompleted'
MIN_WINDOW = 120


def test_gate_gives_no_verdict_before_the_minimum_window():
    completed = run_gate(DONE)
    assert completed.returncode == 0, completed.stderr
    sleeps = sleeps_of(completed)
    assert sleeps[0] >= MIN_WINDOW
    assert sleeps == [MIN_WINDOW, 10]


def test_gate_catches_a_failing_run_that_appears_inside_the_window(tmp_path):
    # Identical completed listings at 30 s and 40 s would have passed this PR; the
    # failing workflow only shows up at 45 s. No poll may count before the window ends.
    rows = timeline(tmp_path, {0: DONE, 45: LATE_FAILURE})
    completed = run_gate('', rows_dir=rows)
    assert completed.returncode == 1, completed.stderr
    assert sleeps_of(completed) == [MIN_WINDOW, 10]
    assert 'build: pass' in completed.stdout
    assert 'lint: fail' in completed.stdout


def test_gate_needs_two_identical_completed_polls(tmp_path):
    rows = timeline(tmp_path, {0: '1\t11\tbuild\t\tin_progress', 125: DONE})
    completed = run_gate('', rows_dir=rows)
    assert completed.returncode == 0, completed.stderr
    assert sleeps_of(completed) == [MIN_WINDOW, 10, 10]
    assert 'build: pass' in completed.stdout


def test_gate_holds_for_a_run_that_appears_after_the_first_poll(tmp_path):
    rows = timeline(tmp_path, {0: DONE, 125: LATE_FAILURE})
    completed = run_gate('', rows_dir=rows)
    assert completed.returncode == 1, completed.stderr
    assert sleeps_of(completed) == [MIN_WINDOW, 10, 10]
    assert 'build: pass' in completed.stdout
    assert 'lint: fail' in completed.stdout


def test_gate_poll_schedule_backs_off_and_stays_within_the_api_budget():
    stuck = '1\t11\tbuild\t\tin_progress'
    completed = run_gate(stuck, max_sleeps=1000, max_seconds=3600)
    assert completed.returncode == 124
    sleeps = sleeps_of(completed)
    assert sleeps[0] == MIN_WINDOW
    intervals = sleeps[1:]
    assert intervals == sorted(intervals)
    assert set(intervals) == {10, 30, 60}
    # Fast polling only while quick PRs finish, then 30 s, then one poll a minute.
    assert intervals.count(10) == 18
    assert intervals.count(30) == 20
    # One run listing is one or two API calls; keep a long suite under 100 an hour.
    assert len(sleeps) <= 100


def test_gate_reads_the_pull_request_number_from_a_merge_queue_ref():
    ref = 'refs/heads/gh-readonly-queue/main/pr-5811-0123abcd'
    completed = run_queue_gate(DONE, QUEUE_DONE, queue_ref=ref)
    assert completed.returncode == 0, completed.stderr
    assert 'build: pass' in completed.stdout


def test_gate_fails_on_a_merge_queue_ref_without_a_pull_request_number():
    completed = run_gate(DONE, queue_ref='refs/heads/gh-readonly-queue/main/odd')
    assert completed.returncode == 1
    assert 'build: pass' not in completed.stdout


QUARANTINE_MOCK = MOCK.replace("    *) printf '999' ;;", """    *'--jq .run_attempt'*) cat "$STATE/attempt" ;;
    *) printf '999' ;;""").replace("""    *'head_sha='*)""", """    *'head_sha='*)
      if [[ -f "$STATE/reran" ]]; then printf '%s' "$ROWS_AFTER"; return; fi""") + '''
gh() { if [[ "$*" == *rerun-failed-jobs* ]]; then touch "$STATE/reran"; echo 2 > "$STATE/attempt"; else return 1; fi; }
'''


def run_quarantine_gate(tmp_path, check, attempt='1', after='1\t11\tbuild\tsuccess\tcompleted'):
    stub = tmp_path / 'flaky.py'
    stub.write_text(f'import sys; sys.stdin.read(); print({check!r})\n')
    (tmp_path / 'attempt').write_text(attempt)
    return subprocess.run(
        ['bash', '-e', '-c', QUARANTINE_MOCK + SCRIPT[SCRIPT.index('sha=$PR_SHA'):]],
        env={**os.environ, 'PR_SHA': 'abc', 'QUEUE_REF': '', 'GITHUB_REPOSITORY': 'test/repo',
             'GITHUB_RUN_ID': '99', 'ROWS': '1\t11\tbuild\tfailure\tcompleted', 'ROWS_AFTER': after,
             'JOBS': '5\tlinux-kvm (concurrent)', 'OLDER_JOBS': '', 'ROWS_DIR': '', 'STATE': str(tmp_path),
             'FLAKY_PY': str(stub), 'QUARANTINE_FILE': 'q.json', 'MAX_SLEEPS': '12', 'MAX_SECONDS': str(10**9)},
        capture_output=True, text=True, timeout=20,
    )


def test_gate_reruns_a_quarantined_flake_once_and_passes_when_it_passes(tmp_path):
    done = run_quarantine_gate(tmp_path, 'all')
    assert done.returncode == 0, done.stderr
    assert (tmp_path / 'reran').exists()
    assert 'rerunning its failed jobs once' in done.stdout
    assert done.stdout.strip().splitlines()[-1] == 'build: pass'


def test_gate_does_not_fail_on_a_quarantined_flake_that_fails_again(tmp_path):
    done = run_quarantine_gate(tmp_path, 'all', after='1\t11\tbuild\tfailure\tcompleted')
    assert done.returncode == 0, done.stderr
    assert 'build: pass (quarantined flake' in done.stdout


def test_gate_fails_a_failure_that_is_not_quarantined(tmp_path):
    done = run_quarantine_gate(tmp_path, 'none')
    assert done.returncode == 1
    assert not (tmp_path / 'reran').exists()
    assert 'build: fail' in done.stdout


def test_gate_reads_the_quarantine_list_from_the_base_commit():
    base = STEPS['Check out the selector from the base commit']['with']['sparse-checkout'].split()
    assert '/.github/flaky/quarantine.json' in base and '/.github/scripts/flaky/flaky.py' in base
    env = STEPS['Wait for every other workflow on the pull request head']['env']
    assert env['FLAKY_PY'].startswith('base/') and env['QUARANTINE_FILE'].startswith('base/')


def test_gate_fails_a_run_whose_quick_job_failed_and_skipped_the_rest():
    # `quick` failed; the heavy jobs were skipped (the jobs API lists them, the gate drops them).
    # The run is a failure, so the gate must not read the skipped jobs as a pass.
    completed = run_gate('1\t11\tbuild\tfailure\tcompleted', jobs='quick / quick\tfailure')
    assert completed.returncode == 1
    assert 'build: fail' in completed.stdout


HEAVY_WORKFLOWS = sorted(
    path for path in WORKFLOWS.glob('*.yml')
    if 'quick' in (yaml.safe_load(path.read_text()).get('jobs') or {})
    and path.name != 'ci-quick.yml'
)


def test_quick_stage_is_wired_into_heavy_workflows():
    assert HEAVY_WORKFLOWS
    for path in HEAVY_WORKFLOWS:
        workflow = yaml.safe_load(path.read_text())
        jobs = workflow['jobs']
        assert jobs['quick']['uses'] == './.github/workflows/ci-quick.yml', path.name
        # The stage starts on pull requests and merge queue entries (CUA-3856).
        assert 'merge_group' in workflow[True], path.name
        events = "(github.event_name == 'pull_request' || github.event_name == 'merge_group')"
        if path.name == 'e2e-cua-driver-release-gate.yml':
            # The gate always reports a result. Its extra preflight only runs
            # when the event can select desktop work.
            labels = ("((github.event.action != 'labeled' && github.event.action != 'unlabeled') "
                      "|| github.event.label.name == 'e2e-gate')")
            events = ("github.event_name == 'merge_group' || (github.event_name == 'pull_request' && "
                      "(github.event.pull_request.draft == false || "
                      "contains(github.event.pull_request.labels.*.name, 'e2e-gate')) && " + labels + ")")
            for job in ('quick', 'decide', 'result'):
                assert labels in jobs[job]['if']
            assert 'labeled' in workflow[True]['pull_request']['types']
            assert 'unlabeled' in workflow[True]['pull_request']['types']
            assert 'always()' in jobs['result']['if']
        assert jobs['quick']['if'] == events, path.name
        for name, job in jobs.items():
            if name == 'quick':
                continue
            needs = job.get('needs', [])
            needs = [needs] if isinstance(needs, str) else needs
            # Every job waits for `quick` directly, so it can read the scope decision: a job that only
            # waited through another job could still start (`!cancelled()`) when that job was skipped.
            assert 'quick' in needs, f'{path.name}: {name} does not wait for quick'
            assert "needs.quick.outputs.skip != 'true'" in str(job['if']), f'{path.name}: {name} ignores the scope'
            # Still runs on push and manual runs, where `quick` is skipped: a status function other than
            # the implicit success() decides.
            assert any(f in str(job['if']) for f in ('!cancelled()', 'always()', 'failure()')), f'{path.name}: {name}'


def test_quick_stage_decides_the_scope_from_the_base_commit_and_fails_closed():
    quick = yaml.safe_load((WORKFLOWS / 'ci-quick.yml').read_text())
    assert quick[True]['workflow_call']['outputs']['skip']['value'] == '${{ jobs.scope.outputs.skip }}'
    scope = quick['jobs']['scope']
    steps = {s.get('name'): s for s in scope['steps']}
    base = steps['Check out the selector from the base commit']['with']
    assert base['ref'] == '${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}'
    assert '/.github/ci-areas.json' in base['sparse-checkout']
    decide = steps['Decide whether this workflow runs']['run']
    assert 'set -euo pipefail' in decide
    assert 'python3 base/.github/scripts/ci_gate_scope.py --workflow' in decide
    # In the merge queue only the map's `queue` workflows run (--merge-queue); a base commit whose
    # selector predates the flag runs nothing there.
    assert '"${QUEUE_RUNS:-}" != true' in decide and 'skip=true' in decide
    # The selector is read on every event, so a merge queue run can ask it too.
    for name in ('Check out the selector from the base commit', "Check out the change's manifests"):
        assert 'if' not in steps[name], name


LOCAL_CI_FAST = STEPS['Check the sign-off on the pull request (fail fast)']['run']
LOCAL_CI_WAIT = STEPS['Require the sign-off on the pull request']['run']
# The stub answers head, parent and CI: Quick lookups separately. SOURCE records which one the
# gate asked. The pull request is PR_JSON; the driver-bound helper (base/.github/scripts, a real
# Python process) reads its file listing through the `gh` executable on PATH, which serves FILES_JSON.
GH_STUB = """
sleep() { echo sleep >> "$SOURCE"; }
gh() {
  case "$*" in
    *'/git/commits/'*) echo parents >> "$SOURCE"; echo "$PARENTS" ;;
    *"/$PARENT_SHA/statuses"*) echo parent >> "$SOURCE"; printf '%s\\n' "$PARENT_STATE" ;;
    *'/statuses'*)
      echo statuses >> "$SOURCE"
      if [[ $(grep -c '^statuses$' "$SOURCE") -ge 3 ]]; then printf '%s\\n' "$LATE_STATE"
      else printf '%s\\n' "$STATE"; fi ;;
    *'/workflows/ci-quick.yml/runs'*) echo quick-run >> "$SOURCE"; printf '%s\\n' "$QUICK_STATE" ;;
    *'/pulls/'*) printf '%s\\n' "$PR_JSON" ;;
    *) return 1 ;;
  esac
}
"""
GH_FILES_EXE = """#!/bin/bash
case "$*" in
  *'/files?per_page=100&page=1') [[ -z "${FILES_FAIL:-}" ]] || { echo 'HTTP 502' >&2; exit 1; }; printf '%s\\n' "$FILES_JSON" ;;
  *'/files?per_page=100&page='*) printf '[]\\n' ;;
  *) exit 1 ;;
esac
"""
HEAD_SHA = 'deadbeefcafe' + '0' * 28
PARENT_SHA = 'a' * 40
DRIVER_BOUND_REF = 'automation/cua-sandbox-driver-bound'
POST_PUBLISH_INSTALLER_REF = 'post-publish-installer-50370010127-1'
SPACES_BUNDLE_CUA_REF = 'chore/cua-spaces-bundle-cua-0.35.6'
BENCH_IMAGE_CATALOG_REF = 'images/bench-osworld-catalog'
BENCH_IMAGE_CATALOG_WEB_REF = 'images/bench-web-catalog'


def driver_bound_files():
    import sys
    sys.path.insert(0, str(ROOT / '.github/scripts'))
    import sync_cua_sandbox_driver_bound as sync
    return [{'filename': name, 'status': 'modified'} for name in sync.FILES]


def post_publish_installer_files():
    import sys
    sys.path.insert(0, str(ROOT / '.github/scripts'))
    import release_attribution
    return [{'filename': name, 'status': 'modified'} for name in sorted(release_attribution.INSTALLER_BOOKKEEPING_PATHS)]


def spaces_bundle_cua_files():
    return [{'filename': 'apps/cua-spaces-macos/BUNDLED_CUA_VERSION', 'status': 'modified'}]


def bench_image_catalog_files(bench='osworld'):
    return [
        {'filename': 'libs/images/sandbox-images.json', 'status': 'modified'},
        {'filename': f'libs/images/bench/{bench}/lock.json', 'status': 'modified'},
        {'filename': 'libs/cua-bench/cua_bench/images.py', 'status': 'modified'},
    ]


def pr_payload(head_repo='test/repo', head_ref='feat/x', pr_labels='', login='someone', user_type='User',
               base_ref='main', state='open', draft=False, sha=HEAD_SHA, changed_files=8, title='feat: x'):
    return {
        'number': 7, 'state': state, 'draft': draft, 'changed_files': changed_files, 'title': title,
        'user': {'login': login, 'type': user_type},
        'labels': [{'name': name} for name in pr_labels.split(',') if name],
        'head': {'sha': sha, 'ref': head_ref,
                 'repo': None if head_repo is None else {'full_name': head_repo}},
        'base': {'ref': base_ref, 'repo': {'full_name': 'test/repo'}},
    }


def driver_bound_pr(**changes):
    return pr_payload(**{'head_ref': DRIVER_BOUND_REF, 'login': 'cua-release-bot[bot]', 'user_type': 'Bot',
                         'changed_files': len(driver_bound_files()),
                         'title': 'fix(cua-sandbox): accept cua-driver 0.77', **changes})


def post_publish_installer_pr(**changes):
    return pr_payload(**{'head_ref': POST_PUBLISH_INSTALLER_REF, 'login': 'cua-release-bot[bot]', 'user_type': 'Bot',
                         'changed_files': 3,
                         'title': 'chore(cua-driver): advance published installer version to 0.77.0', **changes})


def spaces_bundle_cua_pr(**changes):
    return pr_payload(**{'head_ref': SPACES_BUNDLE_CUA_REF, 'login': 'cua-release-bot[bot]', 'user_type': 'Bot',
                         'changed_files': 1,
                         'title': 'fix(spaces-macos): bundle cua 0.35.6 in Cua Spaces', **changes})


def bench_image_catalog_pr(bench='osworld', **changes):
    ref = BENCH_IMAGE_CATALOG_REF if bench == 'osworld' else BENCH_IMAGE_CATALOG_WEB_REF
    return pr_payload(**{'head_ref': ref, 'login': 'cua-release-bot[bot]', 'user_type': 'Bot',
                         'changed_files': 3,
                         'title': f'chore(images): catalog bench-{bench} 20261224-1234567', **changes})


def run_local_ci(head_repo='test/repo', state='', require='true', head_ref='feat/x', pr_labels='', pr=None,
                 files=None, files_fail=False, pr_head_sha=HEAD_SHA, queue_ref='', base=None,
                 parents=1, parent_state='', quick_state=None, late_state=''):
    """Run the initial and final sign-off checks in order, as the job does.
    Returns the first failure, or the last result; `.source` is what was asked.
    `base` is the directory checked out as base/ (this checkout unless given)."""
    import sys
    import tempfile
    if pr is None:
        pr = pr_payload(head_repo=head_repo, head_ref=head_ref, pr_labels=pr_labels)
    with tempfile.TemporaryDirectory() as work, tempfile.NamedTemporaryFile('r+') as out, \
            tempfile.NamedTemporaryFile('r+') as source:
        work = Path(work)
        (work / 'base').symlink_to(ROOT if base is None else base)
        bin_dir = work / 'bin'
        bin_dir.mkdir()
        (bin_dir / 'gh').write_text(GH_FILES_EXE)
        (bin_dir / 'gh').chmod(0o755)
        (bin_dir / 'python3').symlink_to(sys.executable)
        (work / 'tmp').mkdir()
        env = {**os.environ, 'PATH': f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
               'PR_NUMBER': '' if queue_ref else '7', 'QUEUE_REF': queue_ref, 'PR_HEAD_SHA': pr_head_sha,
               'GITHUB_REPOSITORY': 'test/repo', 'RUNNER_TEMP': str(work / 'tmp'),
               'PR_JSON': json.dumps(pr), 'FILES_JSON': json.dumps(driver_bound_files() if files is None else files),
               'FILES_FAIL': '1' if files_fail else '',
               'STATE': state, 'SOURCE': source.name,
               'PARENTS': str(parents), 'PARENT_SHA': PARENT_SHA,
               'PARENT_STATE': parent_state, 'LATE_STATE': late_state,
               'QUICK_STATE': state if quick_state is None else quick_state,
               'REQUIRE_LOCAL_CI': require, 'GITHUB_OUTPUT': out.name}
        fast = subprocess.run(['bash', '-e', '-c', GH_STUB + LOCAL_CI_FAST], env=env, cwd=work,
                              capture_output=True, text=True, timeout=30)
        outputs = dict(line.split('=', 1) for line in out.read().splitlines())
        if fast.returncode != 0:
            fast.source = source.read().split()
            fast.kind = outputs.get('kind')
            return fast
        wait = subprocess.run(['bash', '-e', '-c', GH_STUB + LOCAL_CI_WAIT],
                              env={**env, 'SHA': outputs['sha'], 'KIND': outputs['kind']}, cwd=work,
                              capture_output=True, text=True, timeout=30)
        wait.stdout = fast.stdout + wait.stdout
        wait.stderr = fast.stderr + wait.stderr
        wait.source = source.read().split()
        wait.kind = outputs['kind']
    return wait


def test_every_pull_request_needs_a_sign_off_whoever_opens_it():
    # For pull requests people and agents open, the author, the labels and the commit trailers are not
    # read: a branch of this repository needs the local-ci status, a fork the CI: Quick run.
    assert 'author' not in LOCAL_CI_FAST.lower().replace('author:', '')
    for word in ('trailer', 'agent/', '.user', '.title', '.body'):
        assert word not in LOCAL_CI_FAST
        assert word not in LOCAL_CI_WAIT
    # Automated release-workflow exceptions for branches of this repository (the release App's
    # driver-bound, post-publish installer, Cua Spaces bundled cua, and benchmark image catalog
    # pull requests) are decided only by helpers read from the base commit, so a pull request
    # cannot widen them. The gate falls back to the local-ci status when a helper says anything
    # else or fails.
    assert 'python3 -I base/.github/scripts/ci_gate_driver_bound.py' in LOCAL_CI_FAST
    assert 'python3 -I base/.github/scripts/ci_gate_post_publish_installer.py' in LOCAL_CI_FAST
    assert 'python3 -I base/.github/scripts/ci_gate_spaces_bundle_cua.py' in LOCAL_CI_FAST
    assert 'python3 -I base/.github/scripts/ci_gate_bench_image_catalog.py' in LOCAL_CI_FAST
    assert LOCAL_CI_FAST.count('|| verdict=local') == 4
    assert LOCAL_CI_FAST.count('kind=driver-bound') == 1
    assert LOCAL_CI_FAST.index('kind=driver-bound') > LOCAL_CI_FAST.index('if [[ "$verdict" == driver-bound ]]')
    assert LOCAL_CI_FAST.count('kind=post-publish-installer') == 1
    assert LOCAL_CI_FAST.index('kind=post-publish-installer') > LOCAL_CI_FAST.index('if [[ "$verdict" == post-publish-installer ]]')
    assert LOCAL_CI_FAST.count('kind=spaces-bundle-cua') == 1
    assert LOCAL_CI_FAST.index('kind=spaces-bundle-cua') > LOCAL_CI_FAST.index('if [[ "$verdict" == spaces-bundle-cua ]]')
    assert LOCAL_CI_FAST.count('kind=bench-image-catalog') == 1
    assert LOCAL_CI_FAST.index('kind=bench-image-catalog') > LOCAL_CI_FAST.index('if [[ "$verdict" == bench-image-catalog ]]')
    sparse = STEPS['Check out the selector from the base commit']['with']['sparse-checkout'].split()
    assert {
        '/.github/scripts/ci_gate_bench_image_catalog.py',
        '/.github/scripts/ci_gate_driver_bound.py',
        '/.github/scripts/ci_gate_main_merge.py',
        '/.github/scripts/ci_gate_post_publish_installer.py',
        '/.github/scripts/ci_gate_spaces_bundle_cua.py',
        '/.github/scripts/release_attribution.py',
        '/.github/scripts/sync_cua_sandbox_driver_bound.py',
    } <= set(sparse)
    for helper_name in (
        'ci_gate_bench_image_catalog.py',
        'ci_gate_driver_bound.py',
        'ci_gate_post_publish_installer.py',
        'ci_gate_spaces_bundle_cua.py',
    ):
        helper = (ROOT / '.github/scripts' / helper_name).read_text()
        for field in ('labels', '"title"', '"body"', 'trailer', 'commit"'):
            assert field not in helper, (helper_name, field)
        assert 'OPENER = "cua-release-bot[bot]"' in helper
        assert 'pr.get("draft") is not False' in helper


RP_REF = 'release-please--branches--main--components--cua-spaces'


def test_release_please_pull_request_is_exempt_from_the_sign_off():
    ok = run_local_ci(head_ref=RP_REF, pr_labels='autorelease: pending')
    assert ok.returncode == 0 and ok.source == []
    # Branch prefix, label and a branch of this repository are all required.
    for kwargs in ({'head_ref': RP_REF, 'pr_labels': 'other'},
                   {'head_ref': 'feat/x', 'pr_labels': 'autorelease: pending'},
                   {'head_ref': RP_REF, 'pr_labels': 'autorelease: pending', 'head_repo': 'fork/repo'}):
        assert run_local_ci(**kwargs).returncode == 1, kwargs


def test_branch_of_this_repo_needs_a_local_ci_status():
    missing = run_local_ci()
    assert missing.returncode == 1
    assert 'Run bin/ci --quick --signoff on this head commit.' in missing.stdout
    assert 'bin/ci --signoff' not in missing.stdout
    assert missing.source == ['statuses', 'statuses', 'parents']  # no polling or history fetch
    assert run_local_ci(state='failure').returncode == 1
    assert run_local_ci(state='success').returncode == 0
    assert run_local_ci(state='failure\nsuccess').returncode == 1
    assert run_local_ci(state='success\nfailure').returncode == 0


def test_only_an_unsigned_pure_merge_with_both_green_results_inherits(tmp_path):
    helper = tmp_path / '.github/scripts/ci_gate_main_merge.py'
    helper.parent.mkdir(parents=True)
    helper.write_text(f'print("{PARENT_SHA}")\n')
    green = {'base': tmp_path, 'parents': 2, 'quick_state': 'success', 'parent_state': 'success'}
    ok = run_local_ci(**green)
    assert ok.returncode == 0 and 'pure main merge' in ok.stdout, ok.stderr
    assert ok.source == ['statuses', 'statuses', 'parents', 'parent', 'quick-run', 'statuses']
    for count in (1, 3, ''):
        assert run_local_ci(**{**green, 'parents': count}).returncode == 1
    for state in ('pending', 'failure', 'error'):
        explicit = run_local_ci(state=state, **green)
        assert explicit.returncode == 1 and set(explicit.source) == {'statuses'}
        assert run_local_ci(late_state=state, **green).returncode == 1
    for state in ('', 'failure', 'pending'):
        for field in ('parent_state', 'quick_state'):
            assert run_local_ci(**{**green, field: state}).returncode == 1
    for src in ('raise SystemExit(1)', 'print("not-a-commit")', ''):
        helper.write_text(src)
        assert run_local_ci(**green).returncode == 1
    assert run_local_ci(late_state='success', **green).returncode == 0


def test_automated_driver_bound_branch_uses_quick_run_sign_off():
    missing = run_local_ci(pr=driver_bound_pr())
    assert missing.returncode == 1 and missing.kind == 'driver-bound', missing.stderr
    assert 'no successful run on this head commit of the automated driver-bound pull request' in missing.stdout
    assert 'first-time contributor' not in missing.stdout
    assert set(missing.source) == {'quick-run'}
    assert run_local_ci(pr=driver_bound_pr(), state='failure').returncode == 1
    ok = run_local_ci(pr=driver_bound_pr(), state='success')
    assert ok.returncode == 0 and ok.kind == 'driver-bound'
    # In the merge queue the queue ref names the pull request instead of the event's head commit.
    queued = run_local_ci(pr=driver_bound_pr(), state='success', pr_head_sha='',
                          queue_ref='refs/heads/gh-readonly-queue/main/pr-7-0123abcd')
    assert queued.returncode == 0 and queued.kind == 'driver-bound', queued.stderr


def needs_local_ci(**kwargs):
    # STATE answers whichever sign-off the gate asks for; empty, so a missing one fails.
    done = run_local_ci(**kwargs)
    assert done.returncode == 1 and done.kind == 'local', (done.stdout, done.stderr)
    assert done.source in (['statuses', 'statuses'], ['statuses', 'statuses', 'parents'])
    assert 'Run bin/ci --quick --signoff on this head commit.' in done.stdout
    return done


@pytest.mark.parametrize('ref', ['automation/cua-sandbox-driver-bound-2', 'automation/other',
                                 'feat/automation/cua-sandbox-driver-bound'])
def test_lookalike_driver_bound_branches_need_the_local_ci_status(ref):
    needs_local_ci(pr=driver_bound_pr(head_ref=ref))


def test_a_driver_bound_title_on_a_normal_branch_needs_the_local_ci_status():
    needs_local_ci(pr=pr_payload(title='fix(cua-sandbox): accept cua-driver 0.77'))
    needs_local_ci(pr=driver_bound_pr(head_ref='feat/x'))


def test_spaces_driver_bundle_still_needs_local_ci():
    pr = pr_payload(head_ref='chore/spaces-bundle-cua-driver', login='cua-release-bot[bot]',
                    user_type='Bot', changed_files=1, title='fix(spaces-macos): bundle Cua Driver 1.2.3 in Cua Spaces')
    needs_local_ci(pr=pr, files=[{'filename': 'apps/cua-spaces-macos/cua-driver.release.json', 'status': 'modified'}])


@pytest.mark.parametrize('login, user_type', [('someone', 'User'), ('cua-agents[bot]', 'Bot'), ('', 'Bot')])
def test_a_driver_bound_branch_opened_by_anyone_else_needs_the_local_ci_status(login, user_type):
    needs_local_ci(pr=driver_bound_pr(login=login, user_type=user_type))


@pytest.mark.parametrize('changes', [{'base_ref': 'release/x'}, {'draft': True}, {'state': 'closed'},
                                     {'sha': 'f' * 40}])
def test_a_driver_bound_pull_request_off_main_draft_closed_or_moved_needs_the_local_ci_status(changes):
    needs_local_ci(pr=driver_bound_pr(**changes))


@pytest.mark.parametrize('extra, replace_last', [
    ({'filename': 'bin/ci', 'status': 'modified'}, False),
    ({'filename': '.github/workflows/ci-quick.yml', 'status': 'modified'}, False),
    ({'filename': 'libs/python/cua-sandbox/cua_sandbox/x.py', 'status': 'modified'}, False),
    ({'filename': 'uv.lock', 'status': 'modified'}, False),
    ({'status': 'renamed', 'previous_filename': 'bin/ci'}, True),
])
def test_a_driver_bound_pull_request_with_other_files_needs_the_local_ci_status(extra, replace_last):
    base = driver_bound_files()
    if replace_last:
        files = base[:-1] + [{'filename': base[-1]['filename'], **extra}]
    else:
        files = base + [extra]
    needs_local_ci(pr=driver_bound_pr(changed_files=len(files)), files=files)


def test_a_driver_bound_file_list_that_is_empty_short_or_miscounted_needs_the_local_ci_status():
    base = driver_bound_files()
    needs_local_ci(pr=driver_bound_pr(changed_files=0), files=[])
    needs_local_ci(pr=driver_bound_pr(changed_files=len(base) - 1), files=base[1:])  # no pyproject
    needs_local_ci(pr=driver_bound_pr(changed_files=len(base) + 1))
    full_page = [{'filename': f'f{i}', 'status': 'modified'} for i in range(100)]
    needs_local_ci(pr=driver_bound_pr(changed_files=100), files=full_page)


def test_a_driver_bound_pull_request_with_a_wrong_queue_ref_needs_the_local_ci_status():
    needs_local_ci(pr=driver_bound_pr(), pr_head_sha='',
                   queue_ref='refs/heads/gh-readonly-queue/release/pr-7-0123abcd')
    needs_local_ci(pr=driver_bound_pr(), pr_head_sha='',
                   queue_ref='refs/heads/gh-readonly-queue/main/pr-7-0123abcd/x')


def test_a_driver_bound_check_that_errors_needs_the_local_ci_status(tmp_path):
    needs_local_ci(pr=driver_bound_pr(), files_fail=True)
    # A base commit without the helper (before it existed, or a broken checkout).
    needs_local_ci(pr=driver_bound_pr(), base=tmp_path)


def test_automated_post_publish_installer_branch_uses_quick_run_sign_off():
    missing = run_local_ci(pr=post_publish_installer_pr(), files=post_publish_installer_files())
    assert missing.returncode == 1 and missing.kind == 'post-publish-installer', missing.stderr
    assert 'no successful run on this head commit of the automated post-publish installer pull request' in missing.stdout
    assert 'first-time contributor' not in missing.stdout
    assert set(missing.source) == {'quick-run'}
    assert run_local_ci(pr=post_publish_installer_pr(), files=post_publish_installer_files(), state='failure').returncode == 1
    ok = run_local_ci(pr=post_publish_installer_pr(), files=post_publish_installer_files(), state='success')
    assert ok.returncode == 0 and ok.kind == 'post-publish-installer'
    queued = run_local_ci(pr=post_publish_installer_pr(), files=post_publish_installer_files(), state='success',
                          pr_head_sha='', queue_ref='refs/heads/gh-readonly-queue/main/pr-7-0123abcd')
    assert queued.returncode == 0 and queued.kind == 'post-publish-installer', queued.stderr


def test_tampered_or_errored_post_publish_installer_pull_request_needs_local_ci(tmp_path):
    files = post_publish_installer_files()
    needs_local_ci(pr=post_publish_installer_pr(head_ref='post-publish-installer-abc-1'), files=files)
    needs_local_ci(pr=post_publish_installer_pr(login='someone', user_type='User'), files=files)
    needs_local_ci(pr=post_publish_installer_pr(draft=True), files=files)
    needs_local_ci(pr=post_publish_installer_pr(changed_files=4),
                   files=files + [{'filename': 'bin/ci', 'status': 'modified'}])
    needs_local_ci(pr=post_publish_installer_pr(changed_files=2), files=files[:-1])
    needs_local_ci(pr=post_publish_installer_pr(), files=files, files_fail=True)
    needs_local_ci(pr=post_publish_installer_pr(), files=files, base=tmp_path)


def test_automated_spaces_bundle_cua_branch_uses_quick_run_sign_off():
    files = spaces_bundle_cua_files()
    missing = run_local_ci(pr=spaces_bundle_cua_pr(), files=files)
    assert missing.returncode == 1 and missing.kind == 'spaces-bundle-cua', missing.stderr
    assert 'no successful run on this head commit of the automated Cua Spaces bundled cua pull request' in missing.stdout
    assert 'first-time contributor' not in missing.stdout
    assert set(missing.source) == {'quick-run'}
    assert run_local_ci(pr=spaces_bundle_cua_pr(), files=files, state='failure').returncode == 1
    ok = run_local_ci(pr=spaces_bundle_cua_pr(), files=files, state='success')
    assert ok.returncode == 0 and ok.kind == 'spaces-bundle-cua'
    queued = run_local_ci(pr=spaces_bundle_cua_pr(), files=files, state='success',
                          pr_head_sha='', queue_ref='refs/heads/gh-readonly-queue/main/pr-7-0123abcd')
    assert queued.returncode == 0 and queued.kind == 'spaces-bundle-cua', queued.stderr


def test_tampered_or_errored_spaces_bundle_cua_pull_request_needs_local_ci(tmp_path):
    files = spaces_bundle_cua_files()
    needs_local_ci(pr=spaces_bundle_cua_pr(head_ref='chore/cua-spaces-bundle-cua-driver'), files=files)
    needs_local_ci(pr=spaces_bundle_cua_pr(head_ref='chore/cua-spaces-bundle-cua-01.2.3'), files=files)
    needs_local_ci(pr=spaces_bundle_cua_pr(login='someone', user_type='User'), files=files)
    needs_local_ci(pr=spaces_bundle_cua_pr(draft=True), files=files)
    needs_local_ci(pr=spaces_bundle_cua_pr(changed_files=2),
                   files=files + [{'filename': 'bin/ci', 'status': 'modified'}])
    needs_local_ci(pr=spaces_bundle_cua_pr(changed_files=0), files=[])
    needs_local_ci(pr=spaces_bundle_cua_pr(), files=[{'filename': files[0]['filename'], 'status': 'added'}])
    needs_local_ci(pr=spaces_bundle_cua_pr(), files=[{'filename': files[0]['filename'], 'status': 'modified',
                                                      'previous_filename': 'bin/ci'}])
    needs_local_ci(pr=spaces_bundle_cua_pr(), files=files, files_fail=True)
    needs_local_ci(pr=spaces_bundle_cua_pr(), files=files, base=tmp_path)


@pytest.mark.parametrize('bench', ['osworld', 'web'])
def test_automated_bench_image_catalog_branch_uses_quick_run_sign_off(bench):
    files = bench_image_catalog_files(bench)
    missing = run_local_ci(pr=bench_image_catalog_pr(bench), files=files)
    assert missing.returncode == 1 and missing.kind == 'bench-image-catalog', missing.stderr
    assert 'no successful run on this head commit of the automated benchmark image catalog pull request' in missing.stdout
    assert 'first-time contributor' not in missing.stdout
    assert set(missing.source) == {'quick-run'}
    assert run_local_ci(pr=bench_image_catalog_pr(bench), files=files, state='failure').returncode == 1
    ok = run_local_ci(pr=bench_image_catalog_pr(bench), files=files, state='success')
    assert ok.returncode == 0 and ok.kind == 'bench-image-catalog'
    lock_only = [{'filename': f'libs/images/bench/{bench}/lock.json', 'status': 'modified'}]
    sub = run_local_ci(pr=bench_image_catalog_pr(bench, changed_files=1), files=lock_only, state='success')
    assert sub.returncode == 0 and sub.kind == 'bench-image-catalog'
    queued = run_local_ci(pr=bench_image_catalog_pr(bench), files=files, state='success',
                          pr_head_sha='', queue_ref='refs/heads/gh-readonly-queue/main/pr-7-0123abcd')
    assert queued.returncode == 0 and queued.kind == 'bench-image-catalog', queued.stderr


def test_tampered_or_errored_bench_image_catalog_pull_request_needs_local_ci(tmp_path):
    files = bench_image_catalog_files('osworld')
    needs_local_ci(pr=bench_image_catalog_pr(head_ref='images/bench-android-catalog'), files=files)
    needs_local_ci(pr=bench_image_catalog_pr(head_ref='images/bench-osworld-catalog-20261224-1234567'), files=files)
    needs_local_ci(pr=bench_image_catalog_pr(head_ref='chore/bench-osworld-catalog-20261224-1234567'), files=files)
    needs_local_ci(pr=bench_image_catalog_pr(login='someone', user_type='User'), files=files)
    needs_local_ci(pr=bench_image_catalog_pr(draft=True), files=files)
    # Cross-bench lockfile mutation must be refused.
    needs_local_ci(pr=bench_image_catalog_pr('osworld'), files=bench_image_catalog_files('web'))
    needs_local_ci(pr=bench_image_catalog_pr('web'), files=bench_image_catalog_files('osworld'))
    needs_local_ci(pr=bench_image_catalog_pr('osworld', changed_files=4),
                   files=files + [{'filename': 'libs/images/bench/web/lock.json', 'status': 'modified'}])
    # Missing required lockfile must be refused.
    needs_local_ci(pr=bench_image_catalog_pr('osworld', changed_files=2),
                   files=[files[0], files[2]])
    needs_local_ci(pr=bench_image_catalog_pr(changed_files=4),
                   files=files + [{'filename': 'bin/ci', 'status': 'modified'}])
    needs_local_ci(pr=bench_image_catalog_pr(), files=files, files_fail=True)
    needs_local_ci(pr=bench_image_catalog_pr(), files=files, base=tmp_path)


@pytest.mark.parametrize('head_ref', [
    DRIVER_BOUND_REF, POST_PUBLISH_INSTALLER_REF, SPACES_BUNDLE_CUA_REF,
    BENCH_IMAGE_CATALOG_REF, 'test/repo', 'feat/x',
])
def test_a_fork_or_deleted_fork_never_takes_the_same_repository_path(head_ref):
    for head_repo in ('someone/fork', None, ''):
        done = run_local_ci(pr=driver_bound_pr(head_repo=head_repo, head_ref=head_ref), state='success')
        assert done.returncode == 0 and done.kind == 'fork', (head_repo, done.stdout, done.stderr)
        assert set(done.source) == {'quick-run'}


QUICK_STATE_JQ = re.findall(r"--jq '(\[\.workflow_runs\[\]\][^']*)'", (WORKFLOWS / 'ci-gate.yml').read_text())


def quick_state(*runs):
    """The sign-off state the gate reads from CI: Quick runs (status, conclusion, created_at), by real jq."""
    payload = {'workflow_runs': [{'status': s, 'conclusion': c, 'created_at': t} for s, c, t in runs]}
    return subprocess.run(['jq', '-r', QUICK_STATE_JQ[0]], input=json.dumps(payload),
                          capture_output=True, text=True, check=True, timeout=10).stdout.strip()


def test_the_quick_run_state_filter_reads_the_newest_completed_run():
    # The fail-fast step and the wait step read the run with the same filter.
    assert len(QUICK_STATE_JQ) == 2 and QUICK_STATE_JQ[0] == QUICK_STATE_JQ[1]
    t1, t2 = '2026-12-18T10:00:00Z', '2026-12-18T11:00:00Z'
    assert quick_state() == ''
    assert quick_state(('completed', 'success', t1)) == 'success'
    assert quick_state(('completed', 'failure', t1)) == 'failure'
    assert quick_state(('in_progress', None, t1)) == ''
    assert quick_state(('queued', None, t1)) == ''
    assert quick_state(('completed', 'cancelled', t1)) == ''  # waits for the run that replaced it
    # Only a success signs off: a skipped or neutral run checked nothing.
    assert quick_state(('completed', 'skipped', t1)) == 'failure'
    assert quick_state(('completed', 'neutral', t1)) == 'failure'
    assert quick_state(('completed', 'timed_out', t1)) == 'failure'
    # The newest run decides, in whatever order the API lists them.
    assert quick_state(('completed', 'failure', t1), ('completed', 'success', t2)) == 'success'
    assert quick_state(('completed', 'success', t2), ('completed', 'failure', t1)) == 'success'
    assert quick_state(('completed', 'success', t1), ('completed', 'failure', t2)) == 'failure'
    assert quick_state(('completed', 'success', t1), ('in_progress', None, t2)) == ''


def test_fork_needs_a_successful_quick_run_in_github_actions():
    missing = run_local_ci(head_repo='someone/fork')
    assert missing.returncode == 1
    assert 'no successful run on this head commit' in missing.stdout
    assert set(missing.source) == {'quick-run'}  # never the local-ci status, which only our Macs set
    assert run_local_ci(head_repo='someone/fork', state='failure').returncode == 1
    assert run_local_ci(head_repo='someone/fork', state='success').returncode == 0


def test_sign_off_is_report_only_until_the_switch_is_on():
    for head_repo in ('test/repo', 'someone/fork'):
        for state in ('', 'failure'):
            done = run_local_ci(head_repo=head_repo, state=state, require='')
            assert done.returncode == 0, done.stdout
            assert '::warning' in done.stdout
        assert run_local_ci(head_repo=head_repo, state='success', require='').returncode == 0


def test_the_quick_workflow_a_fork_relies_on_is_safe_to_run_on_its_code():
    wf = yaml.safe_load((WORKFLOWS / 'ci-quick.yml').read_text())
    triggers = wf.get(True) or wf.get('on')
    assert 'pull_request' in triggers  # runs on fork PRs, GitHub-hosted
    assert 'pull_request_target' not in triggers
    assert wf['permissions'] == {'contents': 'read'}
    text = (WORKFLOWS / 'ci-quick.yml').read_text()
    assert 'secrets.' not in text
    assert 'self-hosted' not in text


def test_quick_stage_runs_once_per_commit():
    jobs = yaml.safe_load((WORKFLOWS / 'ci-quick.yml').read_text())['jobs']
    standalone = "contains(github.workflow_ref, '/.github/workflows/ci-quick.yml@')"
    assert '!' + standalone in jobs['scope']['if']
    assert jobs['quick']['if'] == (
        standalone + " && (github.event_name == 'pull_request' || "
        "(github.event_name == 'merge_group' && vars.CI_QUEUE_RUNS == 'true'))")
    assert 'ci-quick-pass' not in str(jobs)
    check, = [s for s in jobs['quick']['steps'] if s.get('name') == 'bin/ci --quick']
    assert 'if' not in check and check['env']['CUA_CI_REQUIRE_TOOLS'] == '1'
    assert check['run'] == 'python3 bin/ci --quick --no-install'
    assert 'scripts/images/install-crane.sh' in str(jobs['quick']['steps'])


@pytest.mark.parametrize('change', [
    'ok', 'missing', 'failure', 'skipped', 'neutral', 'cancelled', 'queued', 'other-event',
    'other-sha', 'no-job', 'skipped-job', 'api', 'queue-skipped', 'queue-ok', 'queue-failure',
])
def test_quick_is_required_even_with_a_local_signoff(change):
    gate = STEPS['Require standalone Quick']
    assert gate['env']['PR_SHA'] == '${{ steps.signoff.outputs.sha }}'
    assert gate['env']['QUEUE_RUNS'] == '${{ vars.CI_QUEUE_RUNS }}'
    run = dict(id=21, run_attempt=3, created_at=T1, status='completed', event='pull_request',
               head_sha=HEAD_SHA, conclusion='success')
    if change in {'failure', 'skipped', 'neutral', 'cancelled'}:
        run['conclusion'] = change
    if change == 'queued':
        run.update(status='queued', conclusion=None)
    if change == 'other-event':
        run['event'] = 'push'
    if change == 'other-sha':
        run['head_sha'] = 'b' * 40
    older = dict(run, id=20, created_at=T0, status='completed', conclusion='success')
    queue = dict(run, event='merge_group', head_sha='queue', id=30,
                 conclusion='failure' if change == 'queue-failure' else 'success')
    stub = """
gh() {
  echo "$2" >&2
  case "$2" in
    *head_sha=queue*event=merge_group*) echo "$QUEUE" ;;
    *head_sha="$PR_SHA"*event=pull_request*) echo "$RUNS" ;;
    */21/attempts/3/jobs*|*/30/attempts/3/jobs*) echo "$JOBS" ;;
    *) return 1 ;;
  esac
}
"""
    jobs = [{'name': 'scope', 'conclusion': 'success'}]
    if change != 'no-job':
        jobs.append({'name': 'quick', 'conclusion': 'skipped' if change == 'skipped-job' else 'success'})
    env = dict(os.environ, GITHUB_REPOSITORY='test/repo', PR_SHA=HEAD_SHA, QUEUE_SHA='queue',
               QUEUE_RUNS='true' if change in {'queue-ok', 'queue-failure'} else '',
               RUNS='bad' if change == 'api' else json.dumps({'workflow_runs': [] if change == 'missing' else [run, older]}),
               QUEUE=json.dumps({'workflow_runs': [queue]}), JOBS=json.dumps({'jobs': jobs}))
    done = subprocess.run(['bash', '-e', '-c', stub + gate['run']], capture_output=True, text=True, env=env)
    assert (done.returncode == 0) == (change in {'ok', 'queue-skipped', 'queue-ok'}), done.stderr
    assert ('event=merge_group' in done.stderr) == (change in {'queue-ok', 'queue-failure'})


# Merge queue runs (CUA-3856): the listing for the queue commit answers QROWS, the pull request head ROWS.
QUEUE_DONE = '1\t12\tbuild\tsuccess\tcompleted\t\tbuild.yml'
QUEUE_MOCK = MOCK.replace("""    *'head_sha='*)""", """    *'head_sha=queue'*)
      if [[ -n "$LATE_QROWS" && $SECONDS -ge 45 ]]; then printf '%s' "$LATE_QROWS"
      else printf '%s' "$QROWS"; fi ;;
    *'head_sha='*)""") + """
git() {
  [[ "$*" == "-C head grep -l "* ]] || exit 1
  printf '%s\\n' "$WORKFLOWS"
}
"""


def run_queue_gate(rows, qrows, jobs='test\tsuccess', check_runs='', late_qrows='',
                   workflows='build.yml', ignore_re='', queue_ref='refs/heads/gh-readonly-queue/main/pr-7-abc'):
    return subprocess.run(
        ['bash', '-e', '-c', QUEUE_MOCK + SCRIPT[SCRIPT.index('sha=$PR_SHA'):]],
        env={**os.environ, 'PR_SHA': '', 'QUEUE_REF': queue_ref, 'IGNORE_RE': ignore_re,
             'QUEUE_SHA': 'queue', 'GITHUB_REPOSITORY': 'test/repo',
             'GITHUB_RUN_ID': '99', 'ROWS': rows, 'QROWS': qrows, 'JOBS': jobs, 'OLDER_JOBS': jobs,
             'WORKFLOWS': workflows, 'LATE_QROWS': late_qrows,
             'ROWS_DIR': '', 'MAX_SLEEPS': '6', 'MAX_SECONDS': str(10**9), 'CHECK_RUNS': check_runs},
        capture_output=True, text=True, timeout=10,
    )


def test_merge_queue_inventory_matches_every_unconditional_trigger():
    # The shell reads the checked-out tree as data. Keep its small inventory
    # extractor equivalent to the YAML parser, including newly added workflows.
    pattern = re.search(r"git -C head grep -l '([^']+)'", SCRIPT)[1]
    inventory = set()
    expected = set()
    for path in WORKFLOWS.glob('*.y*ml'):
        body = path.read_text()
        if re.search(pattern, body, re.M):
            inventory.add(path.name)
        events = yaml.safe_load(body)[True]
        if events == 'merge_group' or (isinstance(events, (dict, list)) and 'merge_group' in events):
            if isinstance(events, dict):
                assert events['merge_group'] is None, path.name
            expected.add(path.name)
    assert inventory == expected
    assert {'ci-gate.yml', 'ci-quick.yml', 'e2e-cua-driver-release-gate.yml',
            'ci-release-metadata.yml', 'ci-contributor-attribution.yml'} <= inventory
    head = STEPS["Check out the pull request's manifests"]['with']
    assert '/.github/workflows/' in head['sparse-checkout']
    assert 'github.event_name == \'merge_group\'' in head['sparse-checkout']


def test_merge_queue_requires_floor_and_two_identical_polls():
    result = run_queue_gate(DONE, QUEUE_DONE)
    assert result.returncode == 0, result.stderr
    assert sleeps_of(result) == [30, 10]


def test_merge_queue_waits_for_a_late_failure_even_after_stable_polls():
    late = QUEUE_DONE + '\n2\t22\tLint\tfailure\tcompleted\t\tlint.yml'
    result = run_queue_gate(DONE, QUEUE_DONE, late_qrows=late, workflows='build.yml\nlint.yml')
    assert result.returncode == 1, result.stderr
    assert sleeps_of(result) == [30, 10, 10, 10]
    assert 'Lint (merge queue): fail' in result.stdout


def test_merge_queue_counts_skipped_arrivals_but_never_ignores_a_missing_run():
    workflows = 'ci-gate.yml\ncla.yml\nbuild.yml\nci-quick.yml\nignored.yml'
    skipped = QUEUE_DONE + '\n2\t21\tQuick\tskipped\tcompleted\t\tci-quick.yml'
    result = run_queue_gate(DONE, skipped, workflows=workflows, ignore_re='^ignored[.]yml$')
    assert result.returncode == 0, result.stderr
    assert sleeps_of(result) == [30, 10]
    assert 'Quick (merge queue): skipped' in result.stdout
    waiting = run_queue_gate(DONE, skipped, workflows=workflows)
    assert waiting.returncode == 124
    assert 'Waiting for queue runs: ignored.yml' in waiting.stderr


def test_skipped_arrival_does_not_replace_a_cancelled_queue_run():
    queue = ('1\t12\tbuild\tcancelled\tcompleted\t2026-12-01T15:25:49Z\tbuild.yml\n'
             '1\t13\tbuild\tskipped\tcompleted\t2026-12-01T15:25:50Z\tbuild.yml')
    result = run_queue_gate(DONE, queue)
    assert result.returncode == 1
    assert 'build (merge queue): fail' in result.stdout


def test_merge_queue_judges_the_queue_run_in_addition_to_the_pull_request_run():
    pr = '1\t11\tbuild\tsuccess\tcompleted\n2\t21\tlint\tsuccess\tcompleted'
    queue = QUEUE_DONE.replace('success', 'failure')
    failing = run_queue_gate(pr, queue, jobs='test\tfailure')
    assert failing.returncode == 1 and 'build (merge queue): fail' in failing.stdout
    # `lint` has no queue run, so its pull request result still counts.
    assert 'lint:' in failing.stdout


def test_a_green_queue_run_never_hides_a_failing_pull_request_run():
    # The queue run of `build` passed, but the pull request run of the same workflow failed: both count.
    pr = '1\t11\tbuild\tfailure\tcompleted'
    queue = QUEUE_DONE
    completed = run_queue_gate(pr, queue, jobs='test\tfailure')
    assert completed.returncode == 1, completed.stdout
    assert 'build: fail' in completed.stdout


def test_merge_queue_passes_on_green_queue_runs():
    completed = run_queue_gate(DONE, QUEUE_DONE)
    assert completed.returncode == 0, completed.stderr
    assert 'build: pass' in completed.stdout
    assert 'build (merge queue): pass' in completed.stdout


def test_pr_rows_cannot_stand_in_for_an_absent_queue_run():
    completed = run_queue_gate(QUEUE_DONE, '')
    assert completed.returncode == 124
    assert 'build: pass' not in completed.stdout
    assert 'Waiting for queue runs: build.yml' in completed.stderr


# Fail fast (10 Nov 2026): a job that already failed in a run that is still going fails the gate at once.
# The check-runs listing answers CHECK_RUNS as "<run id>\t<job id>\t<job name>" rows (the jq is mocked away).
STILL_GOING = '1\t11\tbuild\tsuccess\tcompleted\n2\t21\tmacOS\t\tin_progress'


def test_gate_fails_at_once_on_a_failed_job_in_a_run_that_is_still_going():
    completed = run_gate(STILL_GOING, check_runs='21\t501\tapp core + FFI mirror gate', max_sleeps=100)
    assert completed.returncode == 1, completed.stderr
    assert 'macOS: fail (job app core + FFI mirror gate failed' in completed.stdout
    # The first poll after the minimum window decides; no waiting for the macOS run to finish.
    assert sleeps_of(completed) == [MIN_WINDOW]


def test_merge_queue_gate_fails_at_once_on_the_pull_request_runs_failed_job():
    # #7136: no queue run, so the queue entry is judged by the pull request's own runs; one of them
    # had a failed job and a 180-minute job still running. The entry must leave the queue now.
    completed = run_queue_gate(STILL_GOING, '', check_runs='21\t501\tapp core + FFI mirror gate')
    assert completed.returncode == 1, completed.stderr
    assert 'macOS: fail' in completed.stdout


@pytest.mark.parametrize('check_runs', [
    '',                                  # nothing failed yet
    '11\t401\tlint',                    # a completed run: judged by the full verdict, not here
    '77\t701\tunrelated',               # a run the gate does not wait on (another scope, an older run)
])
def test_gate_keeps_waiting_without_a_failed_job_in_a_run_it_waits_on(check_runs):
    completed = run_gate(STILL_GOING, check_runs=check_runs, max_sleeps=6)
    assert completed.returncode == 124
    assert ': fail' not in completed.stdout


def test_gate_only_reads_the_newest_run_of_a_workflow_that_is_still_going():
    rows = '2\t20\tmacOS\t\tin_progress\n2\t21\tmacOS\t\tin_progress'
    old = run_gate(rows, check_runs='20\t500\tbuild', max_sleeps=6)
    assert old.returncode == 124 and ': fail' not in old.stdout
    new = run_gate(rows, check_runs='21\t501\tbuild', max_sleeps=6)
    assert new.returncode == 1 and 'macOS: fail' in new.stdout


def test_gate_waits_for_the_full_verdict_on_a_quarantined_early_failure(tmp_path):
    stub = tmp_path / 'flaky.py'
    stub.write_text("import sys; sys.stdin.read(); print('all')\n")
    completed = run_gate(STILL_GOING, check_runs='21\t501\tlinux-kvm (concurrent)', max_sleeps=6,
                         extra_env={'FLAKY_PY': str(stub), 'QUARANTINE_FILE': 'q.json'})
    assert completed.returncode == 124
    assert ': fail' not in completed.stdout


def test_fail_fast_reads_check_runs_at_most_once_a_minute():
    completed = run_gate(STILL_GOING, max_sleeps=1000, max_seconds=3600)
    assert completed.returncode == 124
    reads = completed.stderr.count('check-runs')
    assert 50 <= reads <= 61


def test_gate_may_read_check_runs():
    assert GATE['permissions']['checks'] == 'read'
