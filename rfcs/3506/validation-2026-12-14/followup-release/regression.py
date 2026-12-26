import sys,os,json,time
sys.path.insert(0,'/followup')
import gate_support as g
out=sys.argv[1]
def rows(name):
    return [json.loads(s) for s in open(out+'/'+name+'.jsonl')]
def emit(**kw): print(json.dumps(dict(time_ns=time.monotonic_ns(),**kw)),flush=True)
def text(name):
    changes=[r['text'] for r in rows(name) if r['event']=='text_changed']
    return changes[-1] if changes else ''
drv=g.Client('cua-driver 4242'); probe=g.Client('release-probe')
for case,code,move in [('same_focus_a',30,False),('moved_a',30,True),('moved_shift',42,True)]:
    g.activate('A'); time.sleep(.1)
    start={n:len(rows(n)) for n in ['A','B']}; before={n:text(n) for n in start}
    arm=g.arm('A'); emit(case=case,event='armed',arm=arm,before=before)
    drv.key(code,True); time.sleep(.1)
    assert any(r['event']=='press' and r['code']==code+8 for r in rows('A')[start['A']:]), 'press not observed A'
    if move: g.activate('B')
    focus={n:json.loads(str(g.helper.GetFocus(g.win(n)['uuid']))) for n in start}
    assert focus['B' if move else 'A']['keyboard'], focus
    emit(case=case,event='before_release',focus=focus)
    drv.key(code,False); time.sleep(.15)
    st=g.disarm(arm)
    after_release={n:text(n) for n in start}
    # Independent non-gated client verifies effective modifier state after cleanup.
    if move: probe.tap(48)
    time.sleep(.15)
    evidence={n:rows(n)[start[n]:] for n in start}
    emit(case=case,event='result',gate=st,before=before,after_release=after_release,after_probe={n:text(n) for n in start},receiver=evidence)
