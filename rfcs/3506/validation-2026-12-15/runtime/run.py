"""Immutable image, networkless readonly sources, independent fresh container per trial."""
import hashlib,json,subprocess,sys
from pathlib import Path
R=Path(__file__).resolve().parent
PIN={'base':'4c286ae7a0dcb86e70a7ad8c23c0f05c89e33ec3','head':'c917a87fe6d8b11ef2678f9c83775747990e0d3d'}
SHA='f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632'
IMAGE='sha256:cc3ae74c8c4ee51050faf4842899bafee7533baf3ce64e83e97fb24843062b0d'
def run(rev,mode,payload,rep,attempt='primary'):
    name=f'{rev}-{mode}-{payload}-{rep}-{attempt}'
    out=R/'rawlogs'/name
    assert rev in PIN and mode in {'timeout','terminate','nofault','recovery-failure','read-terminate','read-repeated','unrelated-error'}
    assert payload in {'a','wxy'} and rep > 0
    assert attempt and all(c.isalnum() or c in '-_' for c in attempt)
    assert hashlib.sha256((R/'inputs/cua-driver').read_bytes()).hexdigest()==SHA
    assert subprocess.check_output(['git','-C',str(R/'inputs'/rev),'rev-parse','HEAD'],text=True).strip()==PIN[rev]
    assert subprocess.check_output(['git','-C',str(R/'inputs'/rev),'status','--porcelain'],text=True)==''
    helper=R/'inputs/cua'
    assert subprocess.check_output(['git','-C',str(helper),'rev-parse','HEAD'],text=True).strip()=='35a52b1cc816f6b4f227ada223587ea7f91a4c53'
    assert subprocess.check_output(['git','-C',str(helper),'status','--porcelain'],text=True)==''
    out.mkdir(parents=True,exist_ok=False)
    for script in ['client.py','proxy.py','receiver.py','session.sh','run.py']:
        (out/('snapshot-'+script)).write_bytes((R/script).read_bytes())
    cmd=['podman','run','--rm','--name','cua-108222-'+name,'--network','none','--read-only','--tmpfs','/tmp:rw,size=512m','--tmpfs','/root:rw,size=64m','--tmpfs','/usr/lib/x86_64-linux-gnu/qt6/plugins/kwin/effects/plugins:rw,size=64m']
    for source,target,perm in [(R/'inputs/cua/libs/cua-driver/kwin-target-helper','/helper','ro'),(R/'inputs'/rev,'/hermes','ro'),(R/'inputs/cua-driver','/driver/cua-driver','ro'),(R,'/test','ro'),(out,'/out','rw'),(R/'deps','/deps','ro')]:
        cmd+=['-v',f'{source}:{target}:{perm}']
    for k,v in {'PYTHONPATH':'/hermes:/deps','PYTHONDONTWRITEBYTECODE':'1','HERMES_HOME':'/out/hermes-home','HERMES_DISABLE_LAZY_INSTALLS':'1','LANG':'C.UTF-8'}.items():cmd+=['-e',f'{k}={v}']
    cmd += [IMAGE,'dbus-run-session','--','bash','/test/session.sh',mode,payload]
    (out/'command.json').write_text(json.dumps(cmd,indent=2)+'\n')
    (out/'pins.json').write_text(json.dumps(dict(hermes=PIN[rev],helper='35a52b1cc816f6b4f227ada223587ea7f91a4c53',driver_sha256=SHA,image=IMAGE),indent=2)+'\n')
    with (out/'container.stdout').open('w') as so,(out/'container.stderr').open('w') as se:
        try: rc=subprocess.run(cmd,stdout=so,stderr=se,timeout=180).returncode
        except subprocess.TimeoutExpired:
            rc=124; subprocess.run(['podman','rm','-f','cua-108222-'+name],capture_output=True)
    (out/'exit.json').write_text(json.dumps(dict(returncode=rc))+'\n')
    print(json.dumps(dict(run=name,returncode=rc)),flush=True)
    return rc
if __name__=='__main__':sys.exit(run(sys.argv[1],sys.argv[2],sys.argv[3],int(sys.argv[4]),sys.argv[5] if len(sys.argv)>5 else 'primary'))
