#!/usr/bin/env python3
"""Prepare or explicitly execute repeated live evaluation; default makes no model calls."""
import argparse,json,pathlib,subprocess,sys
ROOT=pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0,str(ROOT/'scripts'))
from source_fingerprint import fingerprint

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--execute',action='store_true');p.add_argument('--home',type=pathlib.Path)
    p.add_argument('--openai-model');p.add_argument('--anthropic-model');p.add_argument('--budget-usd',type=float)
    p.add_argument('--output',type=pathlib.Path,default=ROOT/'target/verification/coding-campaign')
    a=p.parse_args()
    if a.execute and (not a.home or not a.openai_model or not a.anthropic_model or not a.budget_usd or a.budget_usd<=0):p.error('execute requires home, both configured model aliases, and a positive total budget')
    runs=[{'name':f'{provider}-{n}','model':model} for provider,model in [('openai',a.openai_model),('anthropic',a.anthropic_model)] for n in [1,2]]
    runs.append({'name':'cross-provider','model':a.openai_model,'switch_model':a.anthropic_model})
    report={**fingerprint(ROOT),'status':'not_run','human_review':'pending','paid_model_calls':0,'runs':runs}
    a.output.mkdir(parents=True,exist_ok=True)
    if a.execute:
        # Six stages in total; total maximum task budgets equal the explicit cap.
        for item in runs:
            stages=2 if 'switch_model' in item else 1
            command=[sys.executable,str(ROOT/'tests/coding_acceptance.py'),'--live','--home',str(a.home.resolve()),'--model',item['model'],'--budget-usd',str(a.budget_usd*stages/6),'--output',str((a.output/item['name']).resolve())]
            if stages==2:command+=['--switch-model',item['switch_model']]
            r=subprocess.run(command,timeout=2700)
            item['exit_code']=r.returncode
            evidence=a.output/item['name']/'report.json'
            item['automated_passed']=r.returncode==0 and evidence.exists() and json.loads(evidence.read_text()).get('passed') is True
        report['status']='automated_passed' if all(r['automated_passed'] for r in runs) else 'failed'
        report['paid_model_calls']='see per-run runtime ledgers'
    report['source_changed']=fingerprint(ROOT)['source_sha256']!=report['source_sha256']
    (a.output/'report.json').write_text(json.dumps(report,indent=2)+'\n')
    print(json.dumps(report));return 1 if report['status']=='failed' else 0
if __name__=='__main__':sys.exit(main())
