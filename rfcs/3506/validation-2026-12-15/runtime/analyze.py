"""Read raw evidence; classify against recovery contract, not script exit alone."""
import collections,hashlib,json,subprocess
from pathlib import Path
R=Path(__file__).resolve().parent
SHA='f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632'
def load(p):return json.loads(p.read_text())
def lines(p):return [json.loads(x) for x in p.read_text().splitlines()]
def summarize(p):
 d=load(p/'result.json'); w=lines(p/'wire.jsonl'); ev=lines(p/'receiver.jsonl'); mode=d['mode']; rev=p.name.split('-')[0]
 calls=d['calls']; first=calls[0]; sends=[x for x in w if x['kind']=='physical_send' and x['params']['name'] in ('type_text','type_text_chars')]
 out=dict(run=p.name,mode=mode,payload=d['payload'],physical_mutations=len(sends),wire_connections=sum(x['kind']=='binary_verified' for x in w),first_exception=first.get('exception'),first_code=first.get('result',{}).get('structuredContent',{}).get('code'),first_caller_return_ns=first['return_ns'],state_at_return=first['state_at_return'],settled_ns=first['settled_ns'],state_after_settlement=first['state_after_settlement'],result_file=str((p/'result.json').relative_to(R)),calls=[{'label':x['label'],'exception':x.get('exception'),'code':x.get('result',{}).get('structuredContent',{}).get('code')} for x in calls])
 for target in ('A','B'):
  ts=[x['t'] for x in ev if x['target']==target]; assert ts==sorted(ts)
 assert all(x['sha256']==SHA for x in w if x['kind']=='binary_verified')
 assert load(p/'exit.json')['returncode']==0 and d['observation_assertions_passed']
 out['key_events']=dict(collections.Counter(x['kind'] for x in ev if x['kind'].startswith('key-')))
 out['key_targets']=dict(collections.Counter(x['target'] for x in ev if x['kind'].startswith('key-')))
 out['receiver_completion_ns']=next((x['t'] for x in ev if x['kind']=='changed' and x.get('text')==d['payload']),None)
 out['fault_initiation_ns']=next((x['t'] for x in w if x['kind']=='response_suppressed'),None)
 if mode in ('timeout','terminate','nofault'):
  assert len(sends)==2 and sends[0]['phase']=='initial-user-submission' and sends[1]['phase']=='deliberate-user-resubmission'
  assert all(s['params']['arguments']['delivery_mode']=='foreground' for s in sends)
  assert all(s['params']['arguments']['pid'] and s['params']['arguments']['window_id'] for s in sends)
  assert d['automatic_mutation_replays']==0
  assert first['state_after_settlement']['A']['text']==d['payload'] and first['state_after_settlement']['B']['text']==''
  fresh=next(x for x in calls if x['label']=='fresh-state-after-loss')
  out['subsequent_read_success']='result' in fresh and fresh['result'].get('isError') is not True
  out['classification']='FAIL' if mode=='terminate' and rev=='base' else 'PASS'
  if mode=='timeout': assert out['first_code']=='timeout_outcome_unknown' and out['subsequent_read_success']
  if mode=='terminate' and rev=='head': assert out['first_code']=='transport_outcome_unknown' and out['subsequent_read_success']
  if mode=='terminate' and rev=='base': assert out['first_exception']['type']=='MCPError' and not out['subsequent_read_success']
  out['receiver_completed_before_caller_return']=out['receiver_completion_ns']<=first['return_ns']
  assert out['receiver_completion_ns']<=first['settled_ns'] and first['return_ns']<first['settled_ns']
  if mode!='nofault': assert out['receiver_completion_ns']<=out['fault_initiation_ns']<=first['return_ns']
 elif mode=='recovery-failure':
  assert len(sends)==1
  out['classification']='FAIL' if rev=='head' else 'INCONCLUSIVE'
  out['reason']='head surfaces setup RuntimeError, not structured mutation uncertainty' if rev=='head' else 'baseline does not attempt recovery; injected recovery failure is not reached'
 elif mode=='read-repeated':
  out['suppressed_reads']=sum(x['kind']=='response_suppressed' for x in w)
  out['classification']='PASS' if rev=='head' else 'INCONCLUSIVE'
  if rev=='head': assert out['suppressed_reads']==2 and out['wire_connections']==2 and first['exception']['type']=='MCPError'
 elif mode=='read-terminate':out['classification']='PASS' if rev=='head' else 'FAIL'
 elif mode=='unrelated-error':
  out['classification']='PASS'; assert d['connections_before_error']==d['connections_after_error']==1
 return out
if __name__=='__main__':
 primary=sorted((R/'rawlogs').glob('*-primary')); assert len(primary)==36
 for rev,file in [('base','BASELINE_RESULTS.json'),('head','PATCHED_RESULTS.json')]:
  rows=[summarize(p) for p in primary if p.name.startswith(rev+'-')]; assert len(rows)==18
  assert collections.Counter((x['mode'],x['payload']) for x in rows)=={(m,t):3 for m in ('timeout','terminate','nofault') for t in ('a','wxy')}
  (R/file).write_text(json.dumps(rows,indent=2)+'\n')
 additional=[summarize(p) for p in sorted((R/'rawlogs').glob('*-additional'))]; assert len(additional)==8
 (R/'ADDITIONAL_RESULTS.json').write_text(json.dumps(additional,indent=2)+'\n')
 print(json.dumps(dict(primary=36,primary_classifications=dict(collections.Counter(x['classification'] for p in primary for x in [summarize(p)])),additional=8,additional_classifications=dict(collections.Counter(x['classification'] for x in additional))),indent=2))
