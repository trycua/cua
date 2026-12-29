"""ci_gate_driver_bound.py: when ci-gate may sign off the automated driver-bound PR with CI: Quick.

Only the pull request release-please.yml opens to raise cua-sandbox's cua-driver bound
qualifies, and only when every check holds. Anything else, and any error, is `local`
(the strict local-ci sign-off). Offline: the GitHub API is a fake.
"""
import copy
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / '.github/scripts'))
import ci_gate_driver_bound as gate  # noqa: E402
import sync_cua_sandbox_driver_bound as sync  # noqa: E402

REPO = 'trycua/cua'
NUMBER = 9749
SHA = 'a' * 40
QUEUE = f'refs/heads/gh-readonly-queue/main/pr-{NUMBER}-' + 'b' * 40


def pull_request(**changes):
    pr = {
        'number': NUMBER,
        'state': 'open',
        'draft': False,
        'changed_files': len(sync.FILES),
        'title': 'fix(cua-sandbox): accept cua-driver 0.77',
        'user': {'login': 'cua-release-bot[bot]', 'type': 'Bot'},
        'head': {'ref': 'automation/cua-sandbox-driver-bound', 'sha': SHA, 'repo': {'full_name': REPO}},
        'base': {'ref': 'main', 'sha': 'c' * 40, 'repo': {'full_name': REPO}},
    }
    for path, value in changes.items():
        *parents, leaf = path.split('.')
        node = pr
        for key in parents:
            node = node[key]
        node[leaf] = value
    return pr


def modified(*names):
    return [{'filename': name, 'status': 'modified'} for name in names]


ALL_FILES = modified(*sync.FILES)


def fake_api(files=ALL_FILES, pages=None, calls=None):
    """Serve the files listing in pages of 100, as the API does."""
    def fetch(path):
        if calls is not None:
            calls.append(path)
        assert path.startswith(f'repos/{REPO}/pulls/{NUMBER}/files?per_page=100&page='), path
        if pages is not None:
            return pages[int(path.rsplit('=', 1)[1]) - 1]
        page = int(path.rsplit('=', 1)[1])
        return copy.deepcopy(files[(page - 1) * 100:page * 100])
    return fetch


def decide(pr=None, fetch=None, head_sha=SHA, queue_ref=''):
    return gate.decide(pull_request() if pr is None else pr, fetch or fake_api(),
                       repository=REPO, number=NUMBER, head_sha=head_sha, queue_ref=queue_ref)


def test_the_automated_driver_bound_pull_request_qualifies():
    assert decide() == ('driver-bound', 'automated cua-sandbox driver-bound pull request')
    assert decide(head_sha='', queue_ref=QUEUE)[0] == 'driver-bound'
    # A smaller bump that touched only some of the owned files, the pyproject among them.
    some = modified(sync.PYPROJECT, sync.FILES[-1])
    assert decide(pull_request(changed_files=2), fake_api(some))[0] == 'driver-bound'


def test_the_allowlist_is_the_sync_scripts_file_list():
    # The helper reads the list from the sync script itself, so the two cannot drift.
    assert gate.ALLOWED == frozenset(sync.FILES)
    assert gate.REQUIRED == sync.PYPROJECT in gate.ALLOWED
    assert len(sync.FILES) == len(set(sync.FILES)) == 7
    assert gate.BRANCH in (ROOT / '.github/workflows/release-please.yml').read_text()


@pytest.mark.parametrize('ref', [
    'automation/cua-sandbox-driver-bound-2',
    'automation/other',
    'feat/automation/cua-sandbox-driver-bound',
    'automation/cua-sandbox-driver-bound/x',
    'Automation/cua-sandbox-driver-bound',
    '',
    None,
])
def test_lookalike_branches_are_refused(ref):
    assert decide(pull_request(**{'head.ref': ref}))[0] == 'local'


def test_a_driver_bound_title_on_another_branch_is_refused():
    pr = pull_request(**{'head.ref': 'feat/x', 'title': 'fix(cua-sandbox): accept cua-driver 0.77'})
    assert decide(pr)[0] == 'local'


@pytest.mark.parametrize('user', [
    {'login': 'someone', 'type': 'User'},
    {'login': 'cua-agents[bot]', 'type': 'Bot'},
    {'login': 'cua-release-bot', 'type': 'User'},
    {'login': 'cua-release-bot[bot]', 'type': 'User'},
    {'login': '', 'type': 'Bot'},
    {},
    None,
])
def test_any_other_opener_is_refused(user):
    assert decide(pull_request(user=user))[0] == 'local'


@pytest.mark.parametrize('changes', [
    {'base.ref': 'release/1.0'},
    {'base.ref': None},
    {'base.repo': {'full_name': 'someone/fork'}},
    {'draft': True},
    {'draft': None},
    {'state': 'closed'},
    {'number': NUMBER + 1},
])
def test_wrong_base_draft_or_closed_is_refused(changes):
    assert decide(pull_request(**changes))[0] == 'local'


@pytest.mark.parametrize('repo', [
    None,
    {},
    {'full_name': ''},
    {'full_name': 'someone/cua'},
    {'full_name': 'trycua/cua-fork'},
])
def test_a_fork_or_missing_head_repository_never_matches(repo):
    assert decide(pull_request(**{'head.repo': repo}))[0] == 'local'
    # A deleted fork: no head repository, and a branch name that looks like this repository.
    pr = pull_request(**{'head.repo': repo, 'head.ref': REPO})
    assert decide(pr)[0] == 'local'


@pytest.mark.parametrize('files, changed', [
    (ALL_FILES + modified('libs/python/cua-sandbox/cua_sandbox/__init__.py'), len(ALL_FILES) + 1),
    (ALL_FILES + modified('libs/cua-driver/rust/src/main.rs'), len(ALL_FILES) + 1),
    (ALL_FILES + modified('.github/workflows/ci-quick.yml'), len(ALL_FILES) + 1),
    (ALL_FILES + modified('bin/ci'), len(ALL_FILES) + 1),
    (ALL_FILES + modified('.github/scripts/ci_gate_driver_bound.py'), len(ALL_FILES) + 1),
    (modified(*sync.FILES[1:]), len(ALL_FILES) - 1),  # no pyproject
    ([], 0),
    (ALL_FILES[:-1] + [{'filename': sync.FILES[-1], 'status': 'renamed', 'previous_filename': 'bin/ci'}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [{'filename': sync.FILES[-1], 'status': 'modified', 'previous_filename': 'bin/ci'}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [{'filename': sync.FILES[-1], 'status': 'modified', 'previous_filename': None}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [{'filename': sync.FILES[-1], 'status': 'added'}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [{'filename': sync.FILES[-1], 'status': 'removed'}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [{'filename': sync.FILES[-1]}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [{'status': 'modified'}], len(ALL_FILES)),
    (ALL_FILES[:-1] + [sync.FILES[-1]], len(ALL_FILES)),
    (ALL_FILES[:-1] + ALL_FILES[:1], len(ALL_FILES)),  # a repeated entry hiding a missing one
    (ALL_FILES, len(ALL_FILES) + 1),  # the listing missed a file
    (ALL_FILES, len(ALL_FILES) - 1),
    (ALL_FILES, None),
    (ALL_FILES, str(len(ALL_FILES))),
    (ALL_FILES, True),
])
def test_anything_beyond_the_owned_files_is_refused(files, changed):
    verdict, why = decide(pull_request(changed_files=changed), fake_api(files))
    assert verdict == 'local', why


def test_a_listing_too_long_to_read_is_refused_after_three_pages():
    calls = []
    many = modified(*(f'f{i}' for i in range(300)))
    verdict, why = decide(pull_request(changed_files=300), fake_api(many, calls=calls))
    assert verdict == 'local' and '300 files or more' in why
    assert len(calls) == 3
    calls.clear()
    verdict, _ = decide(pull_request(changed_files=250), fake_api(many[:250], calls=calls))
    assert verdict == 'local' and len(calls) == 3


def test_a_listing_that_is_not_a_list_is_refused():
    assert decide(fetch=fake_api(pages=[{'message': 'Not Found'}]))[0] == 'local'


@pytest.mark.parametrize('head_sha', ['b' * 40, '', 'A' * 40, SHA[:10]])
def test_a_head_that_moved_from_the_gated_commit_is_refused(head_sha):
    assert decide(head_sha=head_sha)[0] == 'local'


@pytest.mark.parametrize('queue_ref', [
    f'refs/heads/gh-readonly-queue/main/pr-{NUMBER + 1}-' + 'b' * 40,
    f'refs/heads/gh-readonly-queue/release/pr-{NUMBER}-' + 'b' * 40,
    f'refs/heads/gh-readonly-queue/main/pr-{NUMBER}-',
    f'refs/heads/gh-readonly-queue/main/pr-{NUMBER}-XYZ',
    f'refs/heads/x/gh-readonly-queue/main/pr-{NUMBER}-' + 'b' * 40,
    f'refs/heads/gh-readonly-queue/main/pr-{NUMBER}-' + 'b' * 40 + '/x',
])
def test_a_queue_ref_that_does_not_name_this_pull_request_is_refused(queue_ref):
    assert decide(head_sha='', queue_ref=queue_ref)[0] == 'local'


def test_an_api_error_is_refused():
    def broken(path):
        raise gate.Refused('gh api failed')

    def crashing(path):
        raise RuntimeError('boom')
    assert decide(fetch=broken)[0] == 'local'
    verdict, why = decide(fetch=crashing)
    assert verdict == 'local' and 'RuntimeError' in why
    assert decide(pr=['not', 'an', 'object'])[0] == 'local'
    assert decide(pr={})[0] == 'local'


def run_main(tmp_path, capsys, payload, fetch=None, extra=()):
    pr_json = tmp_path / 'pr.json'
    pr_json.write_text(payload if isinstance(payload, str) else json.dumps(payload))
    code = gate.main(['--repository', REPO, '--pr', str(NUMBER), '--pr-json', str(pr_json),
                      '--head-sha', SHA, *extra], fetch=fetch or fake_api())
    out = capsys.readouterr()
    return code, out.out.strip(), out.err


def test_main_prints_the_verdict_and_never_fails(tmp_path, capsys):
    code, out, err = run_main(tmp_path, capsys, pull_request())
    assert (code, out) == (0, 'driver-bound')
    code, out, err = run_main(tmp_path, capsys, pull_request(user={'login': 'someone', 'type': 'User'}))
    assert (code, out) == (0, 'local') and 'opened by' in err
    code, out, err = run_main(tmp_path, capsys, '{not json')
    assert (code, out) == (0, 'local') and 'cannot read' in err
    missing = tmp_path / 'missing.json'
    code = gate.main(['--repository', REPO, '--pr', str(NUMBER), '--pr-json', str(missing)], fetch=fake_api())
    assert (code, capsys.readouterr().out.strip()) == (0, 'local')


def test_the_gh_fetch_fails_closed(monkeypatch):
    class Done:
        returncode, stdout, stderr = 1, '', 'HTTP 502'
    monkeypatch.setattr(gate.subprocess, 'run', lambda *a, **k: Done())
    monkeypatch.setattr(gate.time, 'sleep', lambda s: None)
    with pytest.raises(gate.Refused):
        gate.gh_fetch('repos/x/y/pulls/1/files')
    assert decide(fetch=gate.gh_fetch)[0] == 'local'
