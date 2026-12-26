"""ci_gate_bench_image_catalog.py: when ci-gate may sign off a bench image catalog PR with CI: Quick.

Only the pull request cd-bench-images.yml opens after promoting an osworld or web benchmark
image qualifies, and only when every check holds. Anything else, and any error, is `local`
(the strict local-ci sign-off). Offline: the GitHub API is a fake.
"""
import copy
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / '.github/scripts'))
import ci_gate_bench_image_catalog as gate  # noqa: E402

REPO = 'trycua/cua'
NUMBER = 10414
SHA = 'a' * 40
QUEUE = f'refs/heads/gh-readonly-queue/main/pr-{NUMBER}-' + 'b' * 40
OSWORLD_BRANCH = 'chore/bench-osworld-catalog-20261224-1234567'
WEB_BRANCH = 'chore/bench-web-catalog-20261224-abcdef0'
SANDBOX_IMAGES = 'libs/images/sandbox-images.json'
BENCH_IMAGES_PY = 'libs/cua-bench/cua_bench/images.py'
OSWORLD_LOCK = 'libs/images/bench/osworld/lock.json'
WEB_LOCK = 'libs/images/bench/web/lock.json'


def pull_request(bench='osworld', **changes):
    branch = OSWORLD_BRANCH if bench == 'osworld' else WEB_BRANCH
    pr = {
        'number': NUMBER,
        'state': 'open',
        'draft': False,
        'changed_files': 3,
        'title': f'chore(images): catalog bench-{bench} 20261224-1234567',
        'user': {'login': 'cua-release-bot[bot]', 'type': 'Bot'},
        'head': {'ref': branch, 'sha': SHA, 'repo': {'full_name': REPO}},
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


OSWORLD_FILES = modified(SANDBOX_IMAGES, OSWORLD_LOCK, BENCH_IMAGES_PY)
WEB_FILES = modified(SANDBOX_IMAGES, WEB_LOCK, BENCH_IMAGES_PY)


def fake_api(files=OSWORLD_FILES, pages=None, calls=None):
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


@pytest.mark.parametrize('bench, branch, lock', [
    ('osworld', OSWORLD_BRANCH, OSWORLD_LOCK),
    ('web', WEB_BRANCH, WEB_LOCK),
])
def test_the_automated_bench_image_catalog_pull_request_qualifies(bench, branch, lock):
    full = modified(SANDBOX_IMAGES, lock, BENCH_IMAGES_PY)
    assert decide(pull_request(bench=bench, **{'head.ref': branch}), fake_api(full)) == (
        'bench-image-catalog',
        f'automated bench-{bench} image catalog pull request',
    )
    assert decide(
        pull_request(bench=bench, **{'head.ref': branch}),
        fake_api(full),
        head_sha='',
        queue_ref=QUEUE,
    )[0] == 'bench-image-catalog'
    # Any non-empty subset containing the matching bench lock.json qualifies.
    for subset in (
        (lock,),
        (lock, SANDBOX_IMAGES),
        (lock, BENCH_IMAGES_PY),
    ):
        files = modified(*subset)
        assert decide(pull_request(bench=bench, changed_files=len(files)), fake_api(files))[0] == 'bench-image-catalog'


def test_cross_bench_lockfile_is_refused():
    # bench=osworld touching web/lock.json (alone or alongside osworld/lock.json) must fail.
    for files in (
        WEB_FILES,
        modified(WEB_LOCK),
        modified(OSWORLD_LOCK, WEB_LOCK),
        OSWORLD_FILES + modified(WEB_LOCK),
    ):
        assert decide(pull_request(bench='osworld', changed_files=len(files)), fake_api(files))[0] == 'local', files
    # bench=web touching osworld/lock.json must fail.
    for files in (
        OSWORLD_FILES,
        modified(OSWORLD_LOCK),
        modified(WEB_LOCK, OSWORLD_LOCK),
        WEB_FILES + modified(OSWORLD_LOCK),
    ):
        assert decide(pull_request(bench='web', changed_files=len(files)), fake_api(files))[0] == 'local', files


def test_the_allowlist_and_branch_match_the_workflow():
    workflow = (ROOT / '.github/workflows/cd-bench-images.yml').read_text()
    assert 'branch="chore/bench-$BENCH-catalog-$STAMP"' in workflow
    assert 'options: [web, osworld]' in workflow
    assert 'files=(libs/images/sandbox-images.json "$lock" libs/cua-bench/cua_bench/images.py)' in workflow
    for path in (SANDBOX_IMAGES, BENCH_IMAGES_PY, OSWORLD_LOCK, WEB_LOCK):
        assert (ROOT / path).is_file(), path


@pytest.mark.parametrize('ref', [
    'chore/bench-android-catalog-20261224-1234567',
    'chore/bench-osworld-catalog-2026122-1234567',
    'chore/bench-osworld-catalog-202612240-1234567',
    'chore/bench-osworld-catalog-20261224-123456',
    'chore/bench-osworld-catalog-20261224-12345678',
    'chore/bench-osworld-catalog-20261224-123456g',
    'chore/bench-osworld-catalog-20261224-ABCDEF0',
    'chore/bench-osworld-catalog-20261224-1234567-extra',
    'chore/bench-osworld-catalog-20261224-1234567/x',
    'chore/bench-osworld-catalog-20261224-1234567\n',
    'chore/bench-osworld-catalog-\u0662\u0660\u0662\u0666\u0661\u0662\u0662\u0664-1234567',
    'feat/chore/bench-osworld-catalog-20261224-1234567',
    'CHORE/bench-osworld-catalog-20261224-1234567',
    '',
    None,
])
def test_lookalike_branches_are_refused(ref):
    assert decide(pull_request(**{'head.ref': ref}))[0] == 'local'


def test_a_catalog_title_on_another_branch_is_refused():
    pr = pull_request(**{
        'head.ref': 'feat/x',
        'title': 'chore(images): catalog bench-osworld 20261224-1234567',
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
    (OSWORLD_FILES + modified('libs/cua-bench/cua_bench/__init__.py'), 4),
    (OSWORLD_FILES + modified('libs/images/bench/osworld/bench.json'), 4),
    (OSWORLD_FILES + modified('.github/workflows/ci-quick.yml'), 4),
    (OSWORLD_FILES + modified('bin/ci'), 4),
    (OSWORLD_FILES + modified('.github/scripts/ci_gate_bench_image_catalog.py'), 4),
    # Missing required lock.json.
    (modified(SANDBOX_IMAGES), 1),
    (modified(BENCH_IMAGES_PY), 1),
    (modified(SANDBOX_IMAGES, BENCH_IMAGES_PY), 2),
    ([], 0),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'renamed', 'previous_filename': 'bin/ci'}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'copied', 'previous_filename': 'bin/ci'}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'modified', 'previous_filename': 'bin/ci'}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'modified', 'previous_filename': SANDBOX_IMAGES}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'modified', 'previous_filename': None}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'added'}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY, 'status': 'removed'}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': BENCH_IMAGES_PY}], 3),
    (OSWORLD_FILES[:-1] + [{'status': 'modified'}], 3),
    (OSWORLD_FILES[:-1] + [{'filename': ['unhashable'], 'status': 'modified'}], 3),
    (OSWORLD_FILES[:-1] + [BENCH_IMAGES_PY], 3),
    (OSWORLD_FILES[:-1] + OSWORLD_FILES[:1], 3),  # repeated entry
    (OSWORLD_FILES, 4),  # truncated listing missed a file
    (OSWORLD_FILES, 2),
    (OSWORLD_FILES, None),
    (OSWORLD_FILES, '3'),
    (OSWORLD_FILES, True),
])
def test_anything_beyond_the_owned_files_is_refused(files, changed):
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
    assert (code, out) == (0, 'bench-image-catalog')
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
