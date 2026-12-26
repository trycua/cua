import json,pathlib,hashlib
root=pathlib.Path(__file__).parent
results=[]
for n in range(1,6):
    run=root/f'run-{n}'
    data=[json.loads(s) for s in (run/'results.jsonl').read_text().splitlines()]
    assert len(data)==9
    for row in data:
        if row['event']!='result': continue
        case=row['case']; ev=row['receiver']
        code=50 if case=='moved_shift' else 38
        releases={w:[e for e in ev[w] if e['event']=='release' and e['code']==code] for w in ev}
        assert row['gate']=={'passed':1,'dropped':0}
        if case=='same_focus_a':
            assert len(releases['A'])==1 and not releases['B']
            assert row['after_release']=={'A':'a','B':''}
        else:
            assert len(releases['B'])==1 and not releases['A']
            assert not [e for e in ev['B'] if e['event']=='press' and e['code']==code]
            assert row['after_release']['B']==row['before']['B']
            assert row['after_probe']['B']==row['before']['B']+'b'
            probe=next(e for e in ev['B'] if e['event']=='press')
            assert probe['modifiers']==0
        results.append(dict(run=n,case=case,gate=row['gate'],release_windows=[w for w in releases if releases[w]],before=row['before'],after_release=row['after_release'],after_probe=row['after_probe'],release_modifiers={w:[e['modifiers'] for e in releases[w]] for w in releases},verified=True))
assert len(results)==15
summary=dict(repetitions=5,cases_per_repetition=3,verified_cases=len(results),cross_window_releases=sum(r['release_windows']==['B'] for r in results),rows=results)
(root/'summary.json').write_text(json.dumps(summary,indent=2)+'\n')
print(json.dumps(summary,indent=2))
manifest=[]
for p in sorted(root.rglob('*')):
    if p.is_file() and p.name!='SHA256SUMS.txt':
        manifest.append(hashlib.sha256(p.read_bytes()).hexdigest()+'  '+str(p.relative_to(root)))
(root/'SHA256SUMS.txt').write_text('\n'.join(manifest)+'\n')
