#!/usr/bin/env python3
"""Run local continuity/coding qualification. Never makes paid model requests."""
import datetime,json,os,pathlib,re,shutil,subprocess,sys,time
from source_fingerprint import fingerprint
ROOT=pathlib.Path(__file__).resolve().parents[1]

def main():
    env=dict(os.environ)
    env['PATH']=str(pathlib.Path.home()/'.cargo/bin')+os.pathsep+env.get('PATH','')
    env['LAYERAGENT_BROWSER_HELPER']=str(ROOT/'target/debug/layeragent')
    output=ROOT/'target/verification/continuity';output.mkdir(parents=True,exist_ok=True)
    checks=[
      ('format',['cargo','fmt','--all','--','--check']),
      ('clippy',['cargo','clippy','--workspace','--all-targets','--locked','--','-D','warnings']),
      ('workspace_tests',['cargo','test','--workspace','--locked']),
      ('build',['cargo','build','-p','layeragent-cli','--locked']),
      ('native',['python3','scripts/run_native_tests.py','--user-service']),
      ('system_smoke',['python3','tests/system_smoke.py']),
      ('authentication_smoke',['python3','tests/auth_smoke.py']),
      ('recovery_smoke',['python3','tests/recovery_smoke.py']),
      ('mcp_smoke',['python3','tests/mcp_smoke.py']),
      ('mcp_oauth_smoke',['python3','tests/mcp_oauth_smoke.py']),
      ('chromium',['cargo','test','-p','layeragent-browser','--test','live','--locked','--','--ignored','--nocapture']),
      ('postgresql',['python3','tests/remote_smoke.py','--queue-only']),
      ('five_native_language_servers',['systemd-run','--user','--wait','--pipe','--collect','--property=Delegate=memory pids cpu','--property=DelegateSubgroup=supervisor','--working-directory='+str(ROOT),'python3','tests/code_native.py','--home',str(ROOT/'target/code-qualification/profile')]),
      ('frontend_build',['npm','--prefix','frontend','run','build']),
      ('frontend_tests',['npm','--prefix','frontend','test']),
      ('application_acceptance',['python3','tests/coding_acceptance.py']),
      ('repository_acceptance',['python3','tests/coding_repository.py']),
      ('campaign_preparation',['python3','tests/coding_campaign.py']),
      ('dependencies',['python3','scripts/check_dependencies.py'])]
    report={**fingerprint(ROOT),'utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'platform':'linux-x86_64','paid_model_calls':0,'checks':[]}
    for name,command in checks:
        started=time.monotonic();log=output/(name+'.log')
        print('START '+name,flush=True)
        try:
            with log.open('w') as stream:
                result=subprocess.run(command,cwd=ROOT,env=env,stdout=stream,stderr=subprocess.STDOUT,timeout=900)
            status='passed' if result.returncode==0 else 'failed';code=result.returncode
        except (OSError,subprocess.TimeoutExpired):status='blocked';code=None
        entry={'name':name,'status':status,'exit_code':code,'seconds':round(time.monotonic()-started,2),'log':str(log.relative_to(ROOT))}
        if name in {'workspace_tests','native','chromium'} and log.exists():
            totals=re.findall(r'test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored',log.read_text())
            entry['tests']={key:sum(int(row[i]) for row in totals) for i,key in enumerate(['passed','failed','ignored'])}
        report['checks'].append(entry);print(name+': '+status,flush=True)
    report['checks'] += [
        {'name':'live_openai_anthropic_campaign','status':'skipped','reason':'Paid inference was not enabled for this implementation campaign; default runner only prepares the matrix.'},
        {'name':'human_application_and_diff_review','status':'pending','reason':'Requires a human to inspect the behavior, screenshot, diff and runtime evidence.'}]
    report['source_changed']=fingerprint(ROOT)['source_sha256']!=report['source_sha256']
    report['automated_passed']=all(c['status']=='passed' for c in report['checks'][:-2]) and not report['source_changed']
    report['production_qualified']=False
    (ROOT/'docs/continuity-verification.json').write_text(json.dumps(report,indent=2)+'\n')
    print(json.dumps({'automated_passed':report['automated_passed'],'source_changed':report['source_changed'],'report':'docs/continuity-verification.json'}))
    return 0 if report['automated_passed'] else 1
if __name__=='__main__':sys.exit(main())
