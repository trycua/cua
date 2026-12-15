"""Read-only validation of selected historical evidence, not fresh runtime execution."""
import ast
import collections
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
sys.dont_write_bytecode = True
R = Path(__file__).resolve().parent
sys.path.insert(0, str(R / 'runtime'))
from analyze import summarize


def load(p):
    return json.loads(p.read_text())


def main():
    manifest = {}
    for line in (R / 'EVIDENCE_MANIFEST.sha256').read_text().splitlines():
        h, n = line.split('  ', 1)
        p = R / n
        assert not p.is_symlink() and p.is_file() and '..' not in Path(n).parts
        assert hashlib.sha256(p.read_bytes()).hexdigest() == h, n
        assert n not in manifest
        manifest[n] = h
    actual = {str(p.relative_to(R)) for p in R.rglob('*') if p.is_file()}
    assert actual == set(manifest) | {'EVIDENCE_MANIFEST.sha256'}
    provenance = load(R / 'PROVENANCE.json')
    assert provenance['original_manifest_entries'] == 1984
    for row in provenance['selected']:
        assert manifest[row['published']] == row['published_sha256']
        assert re.fullmatch('[0-9a-f]{64}', row['original_sha256'])
    rows = []
    for rev, expected, passes in [('base', 'BASELINE_RESULTS.json', 12), ('head', 'PATCHED_RESULTS.json', 18)]:
        runs = sorted((R / 'runtime/rawlogs').glob(rev + '-*-primary'))
        observed = [summarize(p) for p in runs]
        # summarize builds paths relative to runtime, exactly as the retained original summaries.
        assert observed == load(R / expected)
        assert len(observed) == 18
        assert sum(x['classification'] == 'PASS' for x in observed) == passes
        assert collections.Counter((x['mode'], x['payload']) for x in observed) == {
            (mode, text): 3 for mode in ('timeout', 'terminate', 'nofault') for text in ('a', 'wxy')}
        rows.extend(observed)
    extra = [summarize(p) for p in sorted((R / 'runtime/rawlogs').glob('*-additional'))]
    assert extra == load(R / 'runtime/ADDITIONAL_RESULTS.json') and len(extra) == 8
    assert collections.Counter(x['classification'] for x in extra) == {'PASS': 4, 'FAIL': 2, 'INCONCLUSIVE': 2}
    assert sum(x['physical_mutations'] for x in rows) == 72
    assert sum(x['physical_mutations'] for x in extra) == 2
    controls = [x for x in rows if x['mode'] == 'nofault']
    late = [(x['receiver_completion_ns'] - x['first_caller_return_ns']) / 1e6 for x in controls
            if x['receiver_completion_ns'] > x['first_caller_return_ns']]
    assert len(controls) == 12 and len(late) == 6
    assert round(min(late), 2) == 53.44 and round(max(late), 2) == 64.51
    versions = [load(p) for p in (R / 'runtime/rawlogs').glob('*-primary/versions.json')]
    assert len(versions) == 36 and all(v == versions[0] for v in versions)
    key_events = 0
    routes = set()
    for p in (R / 'runtime/rawlogs').glob('*'):
        for line in (p / 'receiver.jsonl').read_text().splitlines():
            event = json.loads(line)
            if event['kind'].startswith('key-'):
                assert 'modifiers' in event
                key_events += 1
        for line in (p / 'wire.jsonl').read_text().splitlines():
            event = json.loads(line)
            # Full physical sends and tool outcomes retained, schema responses intentionally omitted.
            if event['kind'] == 'driver_response':
                assert event.get('params', {}).get('name')
                def walk(value):
                    if isinstance(value, dict):
                        for k, v in value.items():
                            if k == 'route' and isinstance(v, str): routes.add(v)
                            walk(v)
                    elif isinstance(value, list):
                        for v in value: walk(v)
                walk(event)
    assert key_events > 0
    source = load(R / 'source-review/RESULTS.json')
    for run, total, passed in [('upstream-added-base', 15, 4), ('upstream-added-head', 15, 15),
                               ('independent-base', 25, 7), ('independent-head', 25, 22)]:
        report = load(R / 'source-review/runs' / run / 'results.json')
        cases = source[run]['cases']
        assert len(cases) == total and sum(x['status'] == 'PASS' for x in cases) == passed
        actual_cases = {(x['nodeid'], 'PASS' if x['outcome'] == 'passed' else 'FAIL') for x in report['tests']}
        assert actual_cases == {(x['id'], x['status']) for x in cases}
        assert report['summary']['passed'] == passed
    links = 0
    for p in R.rglob('*'):
        if not p.is_file(): continue
        text = p.read_text()
        assert not re.search(r'/(?:home/(?!sandbox(?:/|\b))|Users/)|gh[pousr]_[A-Za-z0-9]{20,}|-----BEGIN [A-Z ]+PRIVATE KEY', text), str(p)
        assert all(not line.endswith((' ', '\t')) for line in text.splitlines()), str(p)
        if p.suffix == '.json': json.loads(text)
        if p.suffix == '.jsonl':
            for line in text.splitlines(): json.loads(line)
        if p.suffix == '.py': ast.parse(text, filename=str(p))
        if p.suffix == '.sh': subprocess.run(['bash', '-n', str(p)], check=True)
        if p.name in {'README.md', 'REPRODUCTION_GUIDE.md'}:
            for link in re.findall(r'\]\(([^)]+)\)', text):
                if '://' not in link and not link.startswith('#'):
                    assert (p.parent / link.split('#')[0]).exists(), link
                    links += 1
    print(json.dumps({'status': 'PASS retained evidence only', 'manifest_entries': len(manifest),
                      'selected_originals': len(provenance['selected']), 'primary': len(rows), 'additional': len(extra),
                      'physical_mutations_selected': 74, 'late_controls': len(late),
                      'late_ms': [min(late), max(late)], 'key_events': key_events,
                      'routes': sorted(routes), 'relative_links': links}, indent=2))


if __name__ == '__main__':
    main()
