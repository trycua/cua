"""ci_gate_spaces_bundle_cua.py: when ci-gate may sign off the Cua Spaces bundled cua PR with CI: Quick.

Only the pull request release-spaces-bundle-cua.yml opens to update
apps/cua-spaces-macos/BUNDLED_CUA_VERSION qualifies, and only when every check holds.
Anything else, and any error, is `local` (the strict local-ci sign-off).
Offline: the GitHub API is a fake.
"""
import copy
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / '.github/scripts'))
import ci_gate_spaces_bundle_cua as gate  # noqa: E402

REPO = 'trycua/cua'
NUMBER = 10412
SHA = 'a' * 40
QUEUE = f'refs/heads/gh-readonly-queue/main/pr-{NUMBER}-' + 'b' * 40
BRANCH = 'chore/cua-spaces-bundle-cua-0.35.6'
MARKER = 'apps/cua-spaces-macos/BUNDLED_CUA_VERSION'


def pull_request(**changes):
    pr = {
        'number': NUMBER,
        'state': 'open',
        'draft': False,
        'changed_files': 1,
        'title': 'fix(spaces-macos): bundle cua 0.35.6 in Cua Spaces',
        'user': {'login': 'cua-release-bot[bot]', 'type': 'Bot'},
        'head': {'ref': BRANCH, 'sha': SHA, 'repo': {'full_name': REPO}},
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


ALL_FILES = modified(MARKER)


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
    return gate.decide(
        pull_request() if pr is None else pr,
        fetch or fake_api(),
        repository=REPO,
        number=NUMBER,
        head_sha=head_sha,
        queue_ref=queue_ref,
    )


def test_the_automated_spaces_bundle_cua_pull_request_qualifies():
    assert decide() == ('spaces-bundle-cua', 'automated Cua Spaces bundled cua version pull request')
    assert decide(head_sha='', queue_ref=QUEUE)[0] == 'spaces-bundle-cua'
    for version in ('0.0.0', '0.35.6', '1.2.3', '10.20.30'):
        ref = f'chore/cua-spaces-bundle-cua-{version}'
        assert decide(pull_request(**{'head.ref': ref}))[0] == 'spaces-bundle-cua'


def test_the_allowlist_and_branch_match_the_workflow():
    workflow = (ROOT / '.github/workflows/release-spaces-bundle-cua.yml').read_text()
    assert 'chore/cua-spaces-bundle-cua-$VERSION' in workflow
    assert MARKER in workflow
    assert gate.ALLOWED == frozenset({MARKER})
    assert (ROOT / MARKER).is_file()


@pytest.mark.parametrize('ref', [
    'chore/cua-spaces-bundle-cua-01.2.3',
    'chore/cua-spaces-bundle-cua-1.02.3',
    'chore/cua-spaces-bundle-cua-1.2.03',
    'chore/cua-spaces-bundle-cua-v0.35.6',
    'chore/cua-spaces-bundle-cua-0.35',
    'chore/cua-spaces-bundle-cua-0.35.6.1',
    'chore/cua-spaces-bundle-cua-0.35.6-rc.1',
    'chore/cua-spaces-bundle-cua-0.35.6+build.1',
    'chore/cua-spaces-bundle-cua-0.35.6\n',
    'chore/cua-spaces-bundle-cua-driver',
    'chore/spaces-bundle-cua-driver',
    'feat/chore/cua-spaces-bundle-cua-0.35.6',
    'CHORE/cua-spaces-bundle-cua-0.35.6',
    '',
    None,
])
def test_lookalike_branches_are_refused(ref):
    assert decide(pull_request(**{'head.ref': ref}))[0] == 'local'


def test_a_bundle_title_on_another_branch_is_refused():
    pr = pull_request(**{
        'head.ref': 'feat/x',
        'title': 'fix(spaces-macos): bundle cua 0.35.6 in Cua Spaces',
    })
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
    {'base': None},
    {'head': None},
    {'draft': True},
    {'draft': None},
    {'state': 'closed'},
    {'number': NUMBER + 1},
    {'number': True},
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
    pr = pull_request(**{'head.repo': repo, 'head.ref': REPO})
    assert decide(pr)[0] == 'local'


@pytest.mark.parametrize('files, changed', [
    (ALL_FILES + modified('apps/cua-spaces-macos/cua-driver.release.json'), 2),
    (ALL_FILES + modified('apps/cua-spaces-macos/VERSION'), 2),
    (ALL_FILES + modified('.github/workflows/ci-quick.yml'), 2),
    (ALL_FILES + modified('bin/ci'), 2),
    (ALL_FILES + modified('.github/scripts/ci_gate_spaces_bundle_cua.py'), 2),
    (modified('apps/cua-spaces-macos/cua-driver.release.json'), 1),
    ([], 0),
    ([{'filename': MARKER, 'status': 'renamed', 'previous_filename': 'bin/ci'}], 1),
    ([{'filename': MARKER, 'status': 'copied', 'previous_filename': 'bin/ci'}], 1),
    ([{'filename': MARKER, 'status': 'modified', 'previous_filename': 'bin/ci'}], 1),
    ([{'filename': MARKER, 'status': 'modified', 'previous_filename': MARKER}], 1),
    ([{'filename': MARKER, 'status': 'modified', 'previous_filename': None}], 1),
    ([{'filename': MARKER, 'status': 'added'}], 1),
    ([{'filename': MARKER, 'status': 'removed'}], 1),
    ([{'filename': MARKER}], 1),
    ([{'status': 'modified'}], 1),
    ([{'filename': ['unhashable'], 'status': 'modified'}], 1),
    ([MARKER], 1),
    (ALL_FILES + ALL_FILES, 2),  # repeated entry
    (ALL_FILES, 2),  # truncated listing missed a file
    (ALL_FILES, 0),
    (ALL_FILES, None),
    (ALL_FILES, '1'),
    (ALL_FILES, True),
])
def test_anything_other_than_the_exact_marker_file_is_refused(files, changed):
    verdict, why = decide(pull_request(changed_files=changed), fake_api(files))
    assert verdict == 'local', why


def test_truncated_multi_page_listing_is_refused():
    page1 = modified(*(f'f{i}' for i in range(100)))
    verdict, why = decide(pull_request(changed_files=101), fake_api(pages=[page1, []]))
    assert verdict == 'local' and 'read 100 files' in why


def test_a_listing_too_long_to_read_is_refused_after_three_pages():
    calls = []
    many = modified(*(f'f{i}' for i in range(300)))
    verdict, why = decide(pull_request(changed_files=300), fake_api(many, calls=calls))
    assert verdict == 'local' and '300 files or more' in why
    assert len(calls) == 3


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
    code = gate.main(
        ['--repository', REPO, '--pr', str(NUMBER), '--pr-json', str(pr_json), '--head-sha', SHA, *extra],
        fetch=fetch or fake_api(),
    )
    out = capsys.readouterr()
    return code, out.out.strip(), out.err


def test_main_prints_the_verdict_and_never_fails(tmp_path, capsys):
    code, out, err = run_main(tmp_path, capsys, pull_request())
    assert (code, out) == (0, 'spaces-bundle-cua')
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
