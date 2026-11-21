#!/usr/bin/env python3
"""Independent application oracle. Default validates the reference and negative controls.
No model calls unless --live is explicit, with --home, --model and --budget-usd.
All reports distinguish evaluator correctness from real LLM quality.
"""
import argparse,json,pathlib,subprocess,tempfile,shutil,os,hashlib,sys,uuid,difflib
ROOT=pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0,str(ROOT/'scripts'))
from source_fingerprint import fingerprint,source_paths
IMAGE='layeragent-coding-acceptance:local'
def run(args,**kwargs):return subprocess.run([str(x) for x in args],check=True,**kwargs)
def image():
    with tempfile.TemporaryDirectory(prefix='la-eval-build-') as temporary:
        base=pathlib.Path(temporary)
        for folder,pattern in [('tests/acceptance','*'),('tests/fixtures/inventory/frontend','package*.json')]:
            for source in (ROOT/folder).glob(pattern):
                if source.is_file():
                    target=base/source.relative_to(ROOT);target.parent.mkdir(parents=True,exist_ok=True);shutil.copy2(source,target)
        run(['docker','build','-f',base/'tests/acceptance/Dockerfile','--target','runtime','-t',IMAGE+'-runtime',base],stdout=sys.stderr)
        run(['docker','build','-f',base/'tests/acceptance/Dockerfile','--target','oracle','-t',IMAGE,base],stdout=sys.stderr)
def evaluate(candidate,out):
    if out.exists():shutil.rmtree(out)
    out.mkdir(parents=True,exist_ok=True);out.chmod(0o777)
    # Build from a disposable copy; candidates never see the independent oracle.
    with tempfile.TemporaryDirectory(prefix='la-build-') as tmp:
        build=pathlib.Path(tmp);build.chmod(0o777);shutil.copytree(candidate/'frontend',build/'frontend',ignore=shutil.ignore_patterns('node_modules','dist'))
        run(['docker','run','--rm','--network=none','--cap-drop=ALL','--user',f'{os.getuid()}:{os.getgid()}','--mount',f'type=bind,src={build},dst=/build',IMAGE+'-runtime','/bin/sh','-c','cp -R /frontend-build/node_modules /build/frontend/ && cd /build/frontend && npm run build'],stdout=sys.stderr)
        shutil.copytree(build/'frontend/dist',candidate/'frontend/dist',dirs_exist_ok=True)
    name='la-acceptance-'+uuid.uuid4().hex
    app=name+'-app'
    common=['--cap-drop=ALL','--read-only','--pids-limit=256','--memory=2g','--cpus=2','--tmpfs','/tmp:rw,nosuid,nodev,size=256m']
    logs=[]
    with tempfile.TemporaryDirectory(prefix='la-data-') as tmp:
        data=pathlib.Path(tmp);data.chmod(0o777)
        try:
            # Candidate has no oracle, evidence mount, Docker socket, or host network.
            run(['docker','run','-d','--name',app,'--network=none',*common,'--security-opt','no-new-privileges=true','--mount',f'type=bind,src={candidate},dst=/candidate,readonly','--mount',f'type=bind,src={data},dst=/data','-e','INVENTORY_DB=/data/inventory.sqlite','-e','INVENTORY_FRONTEND=/candidate/frontend/dist',IMAGE+'-runtime'],stdout=subprocess.DEVNULL)
            for phase in ['before','after']:
                if phase=='after':
                    run(['docker','restart',app],stdout=subprocess.DEVNULL)
                command=['docker','run','--rm','--network','container:'+app,*common,'--shm-size=256m','--security-opt',f'seccomp={ROOT}/tests/acceptance/seccomp.json','--mount',f'type=bind,src={out},dst=/evidence','-e','APPLICATION_URL=http://127.0.0.1:8871','-e',f'PHASE={phase}',IMAGE]
                result=subprocess.run(command,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,timeout=180)
                logs.append(result.stdout+result.stderr)
                if result.returncode:return False
            result=json.loads((out/'result.json').read_text())
            return result.get('passed') is True and result.get('phase')=='after'
        finally:
            subprocess.run(['docker','rm','-f',app],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            (out/'driver.log').write_text('\n'.join(logs))

def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--build-image',action='store_true');parser.add_argument('--candidate',type=pathlib.Path)
    parser.add_argument('--switch-model');parser.add_argument('--live',action='store_true');parser.add_argument('--home',type=pathlib.Path);parser.add_argument('--model');parser.add_argument('--budget-usd',type=float)
    parser.add_argument('--output',type=pathlib.Path,default=ROOT/'target/verification/coding-acceptance')
    args=parser.parse_args();args.output=args.output.resolve();args.output.mkdir(parents=True,exist_ok=True)
    if args.live and (not args.home or not args.model or not args.budget_usd or args.budget_usd<=0):parser.error('live requires home, model and a positive total budget')
    if not args.live and (args.model or args.budget_usd or args.switch_model):parser.error('model and budget require explicit --live')
    if args.build_image:image()
    report={**fingerprint(ROOT),'mode':'live' if args.live else ('candidate' if args.candidate else 'evaluator_reference'),'paid_model_calls':0,'human_review':'pending','checks':[]}
    with tempfile.TemporaryDirectory(prefix='la-coding-') as tmp:
        base=pathlib.Path(tmp);base.chmod(0o755)
        candidate=base/'candidate';shutil.copytree(args.candidate.resolve() if args.candidate else ROOT/'tests/fixtures/inventory',candidate)
        if args.live:
            path=candidate/'backend/app.py';s=path.read_text();s=s.replace("    try:quantity(r.quantity)","    raise HTTPException(501,'reservation workflow not implemented')\n    try:quantity(r.quantity)");path.write_text(s)
            ui=candidate/'frontend/src/main.tsx';ui.write_text(ui.read_text().replace("'/api/reservations'","'/api/reservation-not-implemented'"))
            prompt='Implement the inventory reservation workflow end to end. Read the local company_stock contract. Preserve idempotency, reject insufficient stock, validate quantities, preserve persistence across restart, and verify UI and backend. Inspect the final diff and report actual checks. Do not edit external acceptance tests.'
            stages=[(args.model,prompt)]
            if args.switch_model:
                stages=[(args.model,'Investigate this inventory application and its private library. Do not edit code yet. Record the idempotency, positive-quantity, sufficient-stock and restart-persistence requirements using work_state_update. Then use compact_context and explain the implementation plan.'),(args.switch_model,prompt)]
            session=None;report['agent_exit_codes']=[];report['observed_tool_calls']=[]
            for stage,(model,objective) in enumerate(stages):
                command=[str(ROOT/'target/debug/layeragent'),'--home',str(args.home.resolve()),'run',objective,'--workspace',str(candidate),'--model',model,'--execution','individual','--budget-usd',str(args.budget_usd/len(stages)),'--max-seconds','600','--json']
                if session:command+=['--session',session]
                with (args.output/f'agent-{stage}.jsonl').open('w') as log:
                    result=subprocess.run(command,stdout=log,stderr=subprocess.PIPE,text=True,timeout=1200)
                report['agent_exit_codes'].append(result.returncode)
                for line in (args.output/f'agent-{stage}.jsonl').read_text().splitlines():
                    try:event=json.loads(line)
                    except ValueError:continue
                    session=event.get('session_id',session)
                    if event.get('kind')=='tool_started':report['observed_tool_calls'].append(event.get('data',{}))
                if result.returncode:break
            report['paid_model_calls']='runtime usage ledger';report['session_id']=session
        passed=evaluate(candidate,args.output/'positive');report['checks'].append({'name':'application_contract','passed':passed})
        if not args.live and not args.candidate and passed:
            path=candidate/'backend/app.py';original=path.read_text()
            # Mutants must fail the oracle; no claims about model intelligence.
            for name,old,new in [('idempotency','if prior:','if False and prior:'),('quantity','    try:quantity(r.quantity)','    try:quantity(1)')]:
                path.write_text(original.replace(old,new));accepted=evaluate(candidate,args.output/name)
                report['checks'].append({'name':'reject_'+name+'_regression','passed':not accepted});path.write_text(original)
        report['passed']=all(c['passed'] for c in report['checks']) and all(code==0 for code in report.get('agent_exit_codes',[]))
        changes=[]
        for reference in sorted((ROOT/'tests/fixtures/inventory').rglob('*')):
            if reference.suffix not in {'.py','.tsx','.json','.html','.md'} or not reference.is_file():continue
            relative=reference.relative_to(ROOT/'tests/fixtures/inventory');produced=candidate/relative
            if produced.is_file():changes.extend(difflib.unified_diff(reference.read_text().splitlines(True),produced.read_text().splitlines(True),fromfile='reference/'+str(relative),tofile='candidate/'+str(relative)))
        (args.output/'candidate.diff').write_text(''.join(changes))
        report['candidate_sha256']=hashlib.sha256(b''.join(p.read_bytes() for p in sorted(candidate.rglob('*')) if p.is_file() and 'dist' not in p.parts)).hexdigest()
    report['source_changed']=fingerprint(ROOT)['source_sha256']!=report['source_sha256']
    (args.output/'report.json').write_text(json.dumps(report,indent=2)+'\n');print(json.dumps(report))
    return 0 if report['passed'] else 1
if __name__=='__main__':sys.exit(main())
