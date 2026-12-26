"""Actual pinned generic backend/session/SDK; only process selection seams set."""
import importlib.metadata, json, os, socket, sys, time, traceback
from pathlib import Path
OUT=Path('/out')
def save(n,d): (OUT/n).write_text(json.dumps(d,indent=2)+'\n')
def state(): return {k:json.loads((OUT/(k+'.state.json')).read_text()) for k in ('A','B')}
def wire(): return [json.loads(x) for x in (OUT/'wire.jsonl').read_text().splitlines()] if (OUT/'wire.jsonl').exists() else []
def sends(): return [x for x in wire() if x['kind']=='physical_send' and x['params']['name'] in ('type_text','type_text_chars')]
def exc(e): return dict(type=type(e).__name__,module=type(e).__module__,message=str(e))
assert os.environ['HERMES_DISABLE_LAZY_INSTALLS']=='1'
assert not any(k.endswith(('API_KEY','ACCESS_TOKEN')) for k in os.environ)
try: socket.create_connection(('1.1.1.1',443),timeout=.2)
except OSError: network_blocked=True
else: raise AssertionError('outbound available')
assert not os.access('/hermes/tools/computer_use/cua_backend_session.py',os.W_OK)
save('preflight.json',dict(network_blocked=network_blocked,source_readonly=True,environment=dict(os.environ)))
from tools.computer_use import cua_backend as cb
from tools.computer_use import cua_backend_driver as driver
save('versions.json',dict(python=sys.version,packages={d.metadata['Name']:d.version for d in importlib.metadata.distributions(path=['/deps'])}))
driver.resolve_cua_driver_cmd=lambda: '/driver/cua-driver'
driver._resolve_mcp_invocation=lambda cmd: ('/usr/bin/python3',['/test/proxy.py'])
cb.cua_driver_child_env=lambda:dict(os.environ)
backend=cb.CuaDriverBackend(permission_mode='standard'); s=backend._session; b=backend._bridge
mode,payload=sys.argv[1:]
result=dict(mode=mode,payload=payload,settlement_seconds=.4,scope='Actual generic CuaDriverBackend.call_tool/session/bridge/MCP/Driver/KWin/GTK, not full agent loop')
def call(label,name,args,timeout=10):
    (OUT/'phase').write_text(label)
    rec=dict(label=label,tool=name,args=args,start_ns=time.monotonic_ns())
    try: rec['result']=backend.call_tool(name,args,timeout=timeout)
    except Exception as e: rec['exception']=exc(e)
    rec['return_ns']=time.monotonic_ns(); rec['state_at_return']=state()
    time.sleep(.4); rec['settled_ns']=time.monotonic_ns(); rec['state_after_settlement']=state()
    result.setdefault('calls',[]).append(rec)
    save('result.partial.json',result)
    return rec
try:
    # Skip PM acquisition/start readiness only: actual session lifecycle owns real SDK contexts.
    s.start(); backend.call_tool('start_session',{'session':backend._session_id})
    windows=backend.call_tool('list_windows',{},timeout=10); save('initial-windows.json',windows)
    a=next(w for w in windows['structuredContent']['windows'] if w['title']=='Transport-A')
    args=dict(pid=a['pid'],window_id=a['window_id'],text=payload,delivery_mode='foreground')
    if mode=='unrelated-error':
        before_connections=len([x for x in wire() if x['kind']=='binary_verified'])
        call('unrelated-protocol-error','__validation_nonexistent_tool__',{})
        call('read-after-unrelated-error','list_windows',{})
        result['connections_before_error']=before_connections
        result['connections_after_error']=len([x for x in wire() if x['kind']=='binary_verified'])
        assert result['connections_after_error']==before_connections
        result['mutation_sends_total']=len(sends()); assert not sends()
    elif mode.startswith('read-'):
        arm=dict(mode='terminate',tool='list_windows',target='A',expected='',remaining=2 if mode=='read-repeated' else 1)
        save('arm.json',arm)
        call('interrupted-replay-safe-read','list_windows',{})
        result['mutation_sends_total']=len(sends()); assert not sends()
    else:
        if mode!='nofault': save('arm.json',dict(mode='terminate' if mode=='recovery-failure' else mode,target='A',expected=payload,fail_recovery=mode=='recovery-failure'))
        first=call('initial-user-submission','type_text',args,timeout=2)
        assert first['state_after_settlement']['A']['text']==payload
        assert first['state_after_settlement']['B']['text']==''
        assert len(sends())==1
        result['mutation_sends_before_read']=len(sends())
        if mode!='recovery-failure':
            fresh=call('fresh-state-after-loss','list_windows',{})
            if 'exception' in fresh:
                (OUT/'phase').write_text('deliberate-caller-stop-start'); s.stop(); s.start()
                call('explicit-reconnect-fresh-read','list_windows',{})
            assert len(sends())==1
            manual=call('deliberate-user-resubmission','type_text',args)
            assert manual['state_after_settlement']['A']['text']==payload*2
            assert manual['state_after_settlement']['B']['text']==''
            assert len(sends())==2
        result['mutation_sends_total']=len(sends())
        result['automatic_mutation_replays']=len([x for x in sends() if x['phase']!='deliberate-user-resubmission'])-1
        assert result['automatic_mutation_replays']==0
    result['generation_final']=s._transport_generation
    result['observation_assertions_passed']=True
except Exception:
    result['harness_failure']=traceback.format_exc(); result['observation_assertions_passed']=False
finally:
    s.stop(); b.stop(); result['finished_ns']=time.monotonic_ns(); save('result.json',result)
print(json.dumps(result,indent=2)); assert result['observation_assertions_passed']
