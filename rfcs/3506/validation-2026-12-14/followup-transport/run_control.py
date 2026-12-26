#!/usr/bin/env python3
"""Launch a dedicated disposable networkless container; keep all writes in this directory."""
import hashlib, json, os, subprocess, sys
from pathlib import Path
ROOT=Path(os.environ['REPRO_ROOT']).resolve()
HERE=Path(__file__).resolve().parent
BINARY=ROOT/'releases/latest/unpacked/cua-driver'
assert hashlib.sha256(BINARY.read_bytes()).hexdigest()=='f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632'
assert subprocess.check_output(['git','-C',str(ROOT/'hermes-agent'),'rev-parse','HEAD'],text=True).strip()=='2d3650fb62ff8a76ae5e222f5ebae809c18e299f'
name, mode, payload=sys.argv[1:]
assert name and all(c.isalnum() or c in "-_" for c in name), "unsafe run name"
assert mode in ("timeout", "terminate", "nofault") and payload in ("a", "wxy")
out=HERE/name
out.mkdir(exist_ok=False)
for script in ('client_test.py','proxy.py','receiver.py','session.sh','run.py'):
    (out/('snapshot-'+script)).write_bytes((HERE/script).read_bytes())
deps=Path(os.environ['DEPENDENCY_SITE_PACKAGES']).resolve()
cmd=['podman','run','--rm','--name','cua-followup-transport-'+name,'--network','none','--read-only','--tmpfs','/tmp:rw,size=512m','--tmpfs','/root:rw,size=64m','--tmpfs','/usr/lib/x86_64-linux-gnu/qt6/plugins/kwin/effects/plugins:rw,size=64m',
'-v',f'{ROOT}/worktree/libs/cua-driver/kwin-target-helper:/helper:ro','-v',f'{ROOT}/hermes-agent:/hermes:ro','-v',f'{BINARY}:/driver/cua-driver:ro','-v',f'{HERE}:/test:ro','-v',f'{out}:/out:rw','-v',f'{deps}:/deps:ro',
'-e','PYTHONPATH=/hermes:/deps','-e','PYTHONDONTWRITEBYTECODE=1','-e','HERMES_HOME=/out/hermes-home','-e','HERMES_DISABLE_LAZY_INSTALLS=1','-e','LANG=C.UTF-8',
'localhost/cua-kwin-target-helper-test-driverlib:latest','dbus-run-session','--','bash','/test/session.sh',mode,payload]
cmd[cmd.index('-e') : cmd.index('-e')] = ['-v',f'{HERE}/control-client.py:/test/client_test.py:ro']
(out/'snapshot-control-client.py').write_bytes((HERE/'control-client.py').read_bytes())
(out/'command.json').write_text(json.dumps(cmd,indent=2)+'\n')
with (out/'container.stdout').open('w') as stdout, (out/'container.stderr').open('w') as stderr:
    p=subprocess.run(cmd,stdout=stdout,stderr=stderr,timeout=180)
print(json.dumps(dict(run=name,returncode=p.returncode,path=str(out))))
sys.exit(p.returncode)