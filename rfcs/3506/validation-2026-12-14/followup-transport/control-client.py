"""Pinned Hermes client integration; real SDK/lifecycle/bridge/recovery, no LLM loop."""
import json, os, sys, time, traceback, socket
from pathlib import Path
OUT=Path('/out')
def save(name, data): (OUT/name).write_text(json.dumps(data,indent=2)+'\n')
# Assert isolation before importing Hermes modules. No host config/gateway mounted.
assert not Path('/REDACTED_HOME/.hermes/config.yaml').exists()
assert not Path('/REDACTED_HOME/.hermes/auth.json').exists()
assert not Path('/REDACTED_HOME/.hermes/.env').exists()
assert os.environ.get('HERMES_DISABLE_LAZY_INSTALLS')=='1'
assert not any(k.endswith(('API_KEY','ACCESS_TOKEN')) for k in os.environ)
try:
    socket.create_connection(('1.1.1.1',443),timeout=.2)
except OSError: network_blocked=True
else: raise AssertionError('outbound available')
assert OUT.resolve()==Path('/out')
assert not os.access('/hermes/tools/computer_use/cua_backend_session.py',os.W_OK)
save('preflight.json',dict(credentials_hidden=True,network_blocked=network_blocked,source_readonly=True,home=os.environ['HOME'],gateway_not_mounted=True))
from tools.computer_use import cua_backend as cb
from tools.computer_use.cua_backend_session import _AsyncBridge, _CuaDriverSession
from tools.computer_use import cua_backend_driver as driver
import importlib.metadata
import tools.computer_use.cua_backend_session as session_module
save('versions.json',dict(python=sys.version, mcp=importlib.metadata.version('mcp'), anyio=importlib.metadata.version('anyio'), session_source=session_module.__file__, facade_source=cb.__file__))
# Only configuration/invocation seams changed. No recovery, MCP, result, call, or bridge mocks.
driver.resolve_cua_driver_cmd=lambda: '/driver/cua-driver'
cb.sandbox_mcp_invocation=lambda: (('/usr/bin/python3',['/test/proxy.py']),dict(os.environ))
backend=cb.CuaDriverBackend(permission_mode='standard')
b=backend._bridge; s=backend._session
client=backend
mode=sys.argv[1]; payload=sys.argv[2]
def state(): return {k:json.loads((OUT/(k+'.state.json')).read_text()) for k in ('A','B')}
def wire(): return [json.loads(x) for x in (OUT/'wire.jsonl').read_text().splitlines()]
def mutation_sends(): return [x for x in wire() if x['kind']=='physical_send' and x['params']['name'] in ('type_text','type_text_chars')]
result: dict = {'mode':mode,'payload':payload,'client_scope':'actual CuaDriverBackend.call_tool + _CuaDriverSession + actual MCP SDK + actual Driver + container KWin + GTK entry; not LLM-agent loop; matched no-fault control'}
try:
    # Skip only PM acquisition/_prepare_runtime: pinned dependencies are already mounted read-only.
    backend._open_transport(); backend._declare_session()
    windows=client.call_tool('list_windows',{},timeout=10)
    save('initial-windows.json',windows)
    sc=windows['structuredContent']; wins=sc['windows']
    a=next(w for w in wins if w['title']=='Transport-A')
    args=dict(pid=a['pid'],window_id=a['window_id'],text=payload,delivery_mode='foreground')
    (OUT/'phase').write_text('initial-user-submission')
    # No arm file: same actual proxy forwards every genuine response.
    before=time.monotonic()
    try: result['first_result']=client.call_tool('type_text',args,timeout=2)
    except Exception as e:
        result['first_exception']=dict(type=type(e).__name__,module=type(e).__module__,message=str(e))
    result['elapsed_first_seconds']=time.monotonic()-before
    time.sleep(.4)
    result['state_after_loss']=state(); result['mutation_sends_after_loss']=len(mutation_sends())
    assert result['state_after_loss']['A']['text']==payload
    assert result['state_after_loss']['B']['text']==''
    assert len(mutation_sends())==1
    (OUT/'phase').write_text('fresh-state-after-loss')
    try: result['fresh_state']=client.call_tool('list_windows',{},timeout=10)
    except Exception as e:
        result['fresh_state_exception']=dict(type=type(e).__name__,message=str(e))
        # Deliberate caller recovery, explicitly NOT automatic Hermes reconnect.
        (OUT/'phase').write_text('deliberate-caller-stop-start')
        s.stop(); s.start()
        result['explicit_reconnect_fresh_state']=client.call_tool('list_windows',{},timeout=10)
    result['generation_after_fresh_state']=s._transport_generation
    result['mutation_sends_after_reconnect']=len(mutation_sends())
    assert len(mutation_sends())==1
    (OUT/'phase').write_text('deliberate-user-resubmission')
    result['deliberate_resubmission']=client.call_tool('type_text',args,timeout=10)
    time.sleep(.4)
    result['final_state']=state()
    result['mutation_sends_total']=len(mutation_sends())
    result['automatic_mutation_replays']=len([x for x in mutation_sends() if x['phase']!='deliberate-user-resubmission'])-1
    assert len(mutation_sends())==2
    assert result['final_state']['A']['text']==payload*2
    assert result['final_state']['B']['text']==''
    result['assertions_passed']=True
except Exception:
    result['harness_failure']=traceback.format_exc(); result['assertions_passed']=False
finally:
    s.stop(); b.stop()
    result['wire_connections']=len([x for x in wire() if x['kind']=='binary_verified'])
    save('result.json',result)
print(json.dumps(result,indent=2))
assert result['assertions_passed']