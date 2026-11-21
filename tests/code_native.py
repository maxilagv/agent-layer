#!/usr/bin/env python3
"""Qualify real language servers under native confinement; never calls an LLM."""
import argparse,json,pathlib,subprocess,tempfile,sys,os
ROOT=pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0,str(ROOT/'scripts'))
from source_fingerprint import fingerprint
SAMPLES={
 'typescript':('stock.ts', 'import {reserve} from "./private";\nconst answer = reserve(2);\n', 'private.ts', 'export function reserve(q: number): number { return q; }\n'),
 'python':('stock.py', 'from private import reserve\nanswer = reserve(2)\n', 'private.py', 'def reserve(q: int) -> int:\n    return q\n'),
 'rust':('src/main.rs', 'mod private;\nfn main() { let _n = private::reserve(2); }\n', 'src/private.rs', 'pub fn reserve(q: i32) -> i32 { q }\n'),
 'java':('Stock.java', 'class Stock {\nint n = PrivateApi.reserve(2); }\n', 'PrivateApi.java', 'class PrivateApi { static int reserve(int q) { return q; } }\n'),
 'csharp':('Stock.cs', 'class Stock {\nint n = PrivateApi.reserve(2); }\n', 'PrivateApi.cs', 'class PrivateApi { public static int reserve(int q) { return q; } }\n')}
def main():
 p=argparse.ArgumentParser();p.add_argument('--home',type=pathlib.Path,required=True);p.add_argument('--output',type=pathlib.Path,default=ROOT/'target/verification/code-native.json');a=p.parse_args()
 report={**fingerprint(ROOT),'paid_model_calls':0,'checks':[]}
 with tempfile.TemporaryDirectory(prefix='la-code-native-') as temp:
  for language,(name,source,dependency,contract) in SAMPLES.items():
   workspace=pathlib.Path(temp)/language;workspace.mkdir();path=workspace/name;path.parent.mkdir(exist_ok=True);path.write_text(source)
   (workspace/dependency).write_text(contract)
   if language=='rust':(workspace/'Cargo.lock').write_text('version = 4\n\n[[package]]\nname = "private-stock"\nversion = "0.1.0"\n')
   if language=='rust':(workspace/'Cargo.toml').write_text('[package]\nname="private-stock"\nversion="0.1.0"\nedition="2021"\n')
   if language=='csharp':(workspace/'Stock.csproj').write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>')
   if language=='csharp':
    sdk=a.home.resolve()/'code-tools/dotnet'
    empty=workspace/'empty-feed';empty.mkdir()
    env={'PATH':'/usr/bin:/bin','HOME':str(workspace),'DOTNET_ROOT':str(sdk),'DOTNET_CLI_HOME':str(workspace/'.dotnet'),'DOTNET_CLI_TELEMETRY_OPTOUT':'1','DOTNET_NOLOGO':'1'}
    subprocess.run([str(sdk/'dotnet'),'restore',str(workspace/'Stock.csproj'),'--source',str(empty)],env=env,check=True,stdout=subprocess.DEVNULL,stderr=subprocess.PIPE,timeout=60)
   if language=='typescript':(workspace/'tsconfig.json').write_text('{"compilerOptions":{"strict":true},"include":["*.ts"]}')
   line=source.splitlines()[-1];arguments={'path':name,'line':len(source.splitlines()),'column':line.index('reserve')+1,'operation':'definition'}
   command=[str(ROOT/'target/debug/layeragent'),'--home',str(a.home.resolve()),'code','query','references',str(workspace),'--arguments',json.dumps(arguments)]
   r=subprocess.run(command,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,timeout=90)
   try:result=json.loads(r.stdout)
   except ValueError:result={'status':'error','error':r.stderr[:2500]}
   locations=result.get('result') or []
   if isinstance(locations,dict):locations=[locations]
   passed=r.returncode==0 and result.get('status')=='ready' and any(location.get('uri',location.get('targetUri','')).endswith('/'+dependency) for location in locations)
   report['checks'].append({'language':language,'passed':passed,'result':result});print(language,passed,flush=True)
 report['passed']=all(c['passed'] for c in report['checks']);a.output.parent.mkdir(parents=True,exist_ok=True);a.output.write_text(json.dumps(report,indent=2)+'\n')
 return 0 if report['passed'] else 1
if __name__=='__main__':sys.exit(main())
