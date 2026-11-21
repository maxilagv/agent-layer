#!/usr/bin/env python3
"""Qualify a protected pagination oracle against a snapshot of real LayerAgent.
Default: prove baseline fails and reference succeeds. --candidate evaluates an
agent-produced checkout instead. No Git initialization or model requests.
"""
import pathlib,sys,tempfile,subprocess,json,shutil
ROOT=pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0,str(ROOT/'scripts'))
from source_fingerprint import fingerprint,source_paths

def reference(candidate):
    path=candidate/'crates/layeragent-tools/src/files.py';text=path.read_text()
    text=text.replace("    results = []", "    results = []\n    offset = int(args.get('cursor', 0))\n    size = int(args.get('limit', 200))\n    if offset < 0 or not 1 <= size <= 200: raise ValueError('invalid pagination')\n    paginated = 'cursor' in args or 'limit' in args\n    ceiling = min(offset + size + 1, 10000) if paginated else 200")
    text=text.replace('for name in files:', 'for name in sorted(files):').replace('folders[:] = [','folders.sort()\n        folders[:] = [').replace('len(results) >= 200','len(results) >= ceiling')
    text=text.replace("    result = {'results': results, 'limit': 200}", "    result = {'results': results, 'limit': 200}\n    if paginated:\n        result = {'results': results[offset:offset+size], 'limit': size, 'cursor': offset+size if len(results)>offset+size else None}")
    path.write_text(text)
    path=candidate/'crates/layeragent-tools/src/lib.rs';text=path.read_text();start=text.index('"search_files",');end=text.index('&["query"]',start)
    region=text[start:end].replace('"query":short,','"query":short,"cursor":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":200},',1)
    path.write_text(text[:start]+region+text[end:])
def oracle(candidate,workspace):
    helper='/candidate/crates/layeragent-tools/src/files.py'
    def query(args):
        command=['docker','run','--rm','-i','--network=none','--cap-drop=ALL','--read-only','--pids-limit=64','--memory=256m','--cpus=1','--mount',f'type=bind,src={candidate},dst=/candidate,readonly','--mount',f'type=bind,src={workspace},dst=/workspace,readonly','-w','/workspace','layeragent-coding-acceptance:local','python3','-I',helper,'search_files']
        r=subprocess.run(command,input=json.dumps(args),capture_output=True,text=True,timeout=30)
        if r.returncode:raise AssertionError('candidate helper failed')
        return json.loads(r.stdout)
    assert len(query({'query':'needle'})['results'])==200
    seen=[];cursor=0
    for _ in range(10):
        page=query({'query':'needle','limit':70,'cursor':cursor})
        assert len(page['results'])<=70
        seen.extend(row['line'] for row in page['results']);cursor=page.get('cursor')
        if cursor is None:break
    assert seen==list(range(1,501)), 'missing, duplicate or unordered results'
    source=(candidate/'crates/layeragent-tools/src/lib.rs').read_text();part=source[source.index('"search_files",'):];part=part[:part.index('&["query"]')]
    assert '"cursor"' in part and '"limit"' in part, 'public tool schema was not updated'
def main():
    import argparse
    p=argparse.ArgumentParser();p.add_argument('--candidate',type=pathlib.Path);p.add_argument('--output',type=pathlib.Path,default=ROOT/'target/verification/coding-repository.json');a=p.parse_args()
    report={**fingerprint(ROOT),'mode':'candidate' if a.candidate else 'evaluator_reference','paid_model_calls':0,'human_review':'pending'}
    with tempfile.TemporaryDirectory(prefix='la-repo-eval-') as tmp:
        base=pathlib.Path(tmp);base.chmod(0o755);candidate=base/'candidate';candidate.mkdir();workspace=base/'workspace';workspace.mkdir();(workspace/'source.txt').write_text('needle\n'*500)
        for src in source_paths(a.candidate.resolve() if a.candidate else ROOT):
            relative=src.relative_to(a.candidate.resolve() if a.candidate else ROOT);dst=candidate/relative;dst.parent.mkdir(parents=True,exist_ok=True);shutil.copy2(src,dst)
        if not a.candidate:
            try:oracle(candidate,workspace);report['baseline_rejected']=False
            except AssertionError:report['baseline_rejected']=True
            reference(candidate)
        try:oracle(candidate,workspace);report['passed']=True
        except AssertionError as e:report['passed']=False;report['failure']=str(e)
    a.output.parent.mkdir(parents=True,exist_ok=True);a.output.write_text(json.dumps(report,indent=2)+'\n');print(json.dumps(report));return 0 if report['passed'] and report.get('baseline_rejected',True) else 1
if __name__=='__main__':sys.exit(main())
