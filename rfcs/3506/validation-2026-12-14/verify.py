"""Read-only validation of sanitized retained evidence; no desktop input."""
import ast
import collections
import hashlib
import json
from pathlib import Path

base = Path(__file__).resolve().parent
manifest = json.loads((base / 'PROVENANCE.json').read_text())
for item in manifest['files']:
    path = base / item['published']
    assert path.is_file() and not path.is_symlink(), path
    assert hashlib.sha256(path.read_bytes()).hexdigest() == item['published_sha256'], path
for path in base.rglob('*'):
    if not path.is_file():
        continue
    text = path.read_text()
    assert ('/home/' + 'net' + 'bos') not in text, path
    if path.suffix == '.json':
        json.loads(text)
    elif path.suffix == '.jsonl':
        for line in text.splitlines():
            json.loads(line)
    elif path.suffix == '.py':
        ast.parse(text, filename=str(path))

release = base / 'followup-release'
count = collections.Counter()
for n in range(1, 6):
    rows = [json.loads(s) for s in (release / f'run-{n}/results.jsonl').read_text().splitlines()]
    results = [r for r in rows if r['event'] == 'result']
    assert len(results) == 3
    for row in results:
        case = row['case']
        count[case] += 1
        code = 50 if case == 'moved_shift' else 38
        events = row['receiver']
        releases = {w: [e for e in events[w] if e['event'] == 'release' and e['code'] == code] for w in events}
        assert row['gate'] == {'passed': 1, 'dropped': 0}
        if case == 'same_focus_a':
            assert len(releases['A']) == 1 and not releases['B']
            assert row['after_release'] == {'A': 'a', 'B': ''}
        else:
            assert len(releases['B']) == 1 and not releases['A']
            assert not [e for e in events['B'] if e['event'] == 'press' and e['code'] == code]
            assert row['after_release']['B'] == row['before']['B']
            assert row['after_probe']['B'] == row['before']['B'] + 'b'
            assert next(e for e in events['B'] if e['event'] == 'press')['modifiers'] == 0
assert count == {'same_focus_a': 5, 'moved_a': 5, 'moved_shift': 5}, count

transport = base / 'followup-transport'
cells = collections.Counter()
for run in sorted(transport.glob('backend-*')):
    result = json.loads((run / 'result.json').read_text())
    wire = [json.loads(s) for s in (run / 'wire.jsonl').read_text().splitlines()]
    sends = [e for e in wire if e['kind'] == 'physical_send' and e['params']['name'] == 'type_text']
    assert len(sends) == 2 and {e['phase'] for e in sends} == {'initial-user-submission', 'deliberate-user-resubmission'}
    suppressed = [e for e in wire if e['kind'] == 'response_suppressed']
    assert len(suppressed) == (0 if result['mode'] == 'nofault' else 1)
    assert all(e['independently_confirmed'] and e['receiver']['text'] == result['payload'] for e in suppressed)
    receiver = [json.loads(s) for s in (run / 'receiver.jsonl').read_text().splitlines()]
    edits = [e for e in receiver if e['kind'] == 'changed' and e['text']]
    assert len(edits) == len(result['payload']) * 2 and all(e['target'] == 'A' for e in edits)
    assert all(e['sha256'] == 'f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632' for e in wire if e['kind'] == 'binary_verified')
    cells[(result['mode'], result['payload'])] += 1
    assert result['assertions_passed'] and result['automatic_mutation_replays'] == 0
    assert result['mutation_sends_after_loss'] == result['mutation_sends_after_reconnect'] == 1
    assert result['mutation_sends_total'] == 2
    assert result['final_state']['A']['text'] == result['payload'] * 2
    assert result['final_state']['B']['text'] == ''
    if result['mode'] == 'timeout':
        assert result['first_result']['structuredContent']['code'] == 'timeout_outcome_unknown'
    elif result['mode'] == 'terminate':
        assert result['first_exception']['type'] == result['fresh_state_exception']['type'] == 'MCPError'
    else:
        assert result['generation_after_fresh_state'] == 1
assert cells == {(m, p): 3 for m in ('timeout', 'terminate', 'nofault') for p in ('a', 'wxy')}, cells
print(json.dumps({'selected_source_files': len(manifest['files']), 'release_cases': dict(count), 'transport_cells': {f'{m}/{p}': n for (m, p), n in sorted(cells.items())}, 'status': 'PASS'}, indent=2))
