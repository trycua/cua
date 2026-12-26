"""Real stdio MCP proxy: forward actual Driver, suppress one mutation response.
JSON-RPC ids correlate transport messages only; no native operation dedup is implied.
"""
import hashlib, json, os, subprocess, sys, threading, time
from pathlib import Path
OUT=Path('/out'); BIN=Path('/driver/cua-driver')
EXPECTED='f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632'
LOCK=threading.Lock()
def log(kind, **kw):
    with LOCK, (OUT/'wire.jsonl').open('a') as f:
        f.write(json.dumps(dict(t=time.monotonic_ns(), proxy_pid=os.getpid(), kind=kind, **kw))+'\n')
sha=hashlib.sha256(BIN.read_bytes()).hexdigest()
assert sha==EXPECTED, sha
log('binary_verified', sha256=sha, environment={k:os.environ.get(k) for k in ('LIBEI_SOCKET','DBUS_SESSION_BUS_ADDRESS','WAYLAND_DISPLAY','XDG_RUNTIME_DIR','CUA_DRIVER_RS_ENABLE_WAYLAND','XDG_CURRENT_DESKTOP')})
if (OUT/'fail-next-spawn').exists():
    log('recreation_failure_injected'); sys.exit(71)
p=subprocess.Popen([str(BIN),'mcp'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=sys.stderr,text=True,bufsize=1)
pending={}
def inbound():
    try:
        for line in sys.stdin:
            msg=json.loads(line)
            phase=None
            if msg.get('method')=='tools/call':
                phase=(OUT/'phase').read_text() if (OUT/'phase').exists() else 'startup'
                pending[msg.get('id')]=msg.get('params',{})
            p.stdin.write(line); p.stdin.flush()
            if phase is not None:
                log('physical_send', phase=phase, id=msg.get('id'), params=msg.get('params'))
    finally:
        p.terminate()
threading.Thread(target=inbound,daemon=True).start()
try:
    for line in p.stdout:
        msg=json.loads(line)
        params=pending.pop(msg.get('id'),{})
        log('driver_response', id=msg.get('id'), params=params, response=msg)
        if (OUT/'arm.json').exists() and params.get('name')==json.loads((OUT/'arm.json').read_text()).get('tool','type_text'):
            arm=json.loads((OUT/'arm.json').read_text())
            if arm.get('remaining',1)>1:
                arm['remaining']-=1; (OUT/'arm.json').write_text(json.dumps(arm))
            else: (OUT/'arm.json').unlink()
            # Receiver state is independent of Driver/MCP's returned success.
            state={}
            for _ in range(100):
                state=json.loads((OUT/(arm['target']+'.state.json')).read_text())
                if state['text']==arm['expected']: break
                time.sleep(.02)
            confirmed=state.get('text')==arm['expected']
            if arm.get('fail_recovery'): (OUT/'fail-next-spawn').write_text('injected')
            log('response_suppressed', id=msg.get('id'), params=params, mode=arm['mode'], independently_confirmed=confirmed, receiver=state, driver_response=msg)
            assert confirmed, state
            if arm['mode']=='terminate':
                p.kill(); p.wait(); os._exit(0)
            continue
        sys.stdout.write(line); sys.stdout.flush()
finally:
    p.terminate()
    try: p.wait(timeout=3)
    except subprocess.TimeoutExpired: p.kill(); p.wait()
