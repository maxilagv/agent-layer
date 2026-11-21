#!/usr/bin/env python3
"""Explicit Linux x86_64 preparation. No global installs or model calls.
The compiled CLI supplies locked npm manifests on stdin. Output is a JSON
configuration proposal; the CLI saves it in the selected operator profile.
"""
import pathlib,sys,json,subprocess,os,shutil,urllib.request,hashlib,tarfile,gzip,platform

def run(argv,env=None):
    subprocess.run([str(v) for v in argv],check=True,env=env,stdout=sys.stderr,stderr=sys.stderr)

def archive(url,destination,digest,algorithm='sha256'):
    marker=destination/'.verified-archive'
    if marker.exists() and marker.read_text()==digest:return
    target=destination.parent/(destination.name+'.download')
    with urllib.request.urlopen(url,timeout=120) as source,target.open('wb') as out:
        shutil.copyfileobj(source,out)
    if hashlib.new(algorithm,target.read_bytes()).hexdigest()!=digest:
        target.unlink();raise RuntimeError('tool archive checksum mismatch')
    destination.mkdir(parents=True,exist_ok=True)
    with tarfile.open(target) as tar:
        # Refuse special files and paths outside the installation.
        for member in tar.getmembers():
            resolved=(destination/member.name).resolve()
            if not resolved.is_relative_to(destination.resolve()) or member.isdev():raise RuntimeError('unsafe archive member')
            if member.issym() or member.islnk():
                link=(resolved.parent/member.linkname).resolve() if member.issym() else (destination/member.linkname).resolve()
                if not link.is_relative_to(destination.resolve()):raise RuntimeError('unsafe archive link')
        tar.extractall(destination,filter='data')
    target.unlink()
    marker.write_text(digest)

def main():
    if platform.system()!='Linux' or platform.machine()!='x86_64':raise RuntimeError('managed tools currently require Linux x86_64')
    request=json.load(sys.stdin)
    home=pathlib.Path(request['home']).resolve();home.mkdir(parents=True,exist_ok=True,mode=0o700)
    node=shutil.which('node');npm=shutil.which('npm')
    if not node or not npm:raise RuntimeError('Node >=22 and npm are required for explicit setup')
    version=subprocess.check_output([node,'--version'],text=True).strip()
    if int(version.lstrip('v').split('.')[0])<22:raise RuntimeError('Node >=22 required')
    (home/'bin').mkdir(exist_ok=True)
    if pathlib.Path(node).resolve()!=home/'bin/node':shutil.copy2(node,home/'bin/node')
    js=home/'js';js.mkdir(exist_ok=True)
    (js/'package.json').write_text(request['package']);(js/'package-lock.json').write_text(request['lock'])
    run([npm,'ci','--ignore-scripts','--no-audit','--prefix',js])
    ra=home/'bin/rust-analyzer'
    url='https://github.com/rust-lang/rust-analyzer/releases/download/2026-11-09/rust-analyzer-x86_64-unknown-linux-gnu.gz'
    data=urllib.request.urlopen(url,timeout=120).read()
    if hashlib.sha256(data).hexdigest()!='8c039b25cb338b3970c731646677a4c9d4e9dd7a92c9ab9ae459c71467fbf4a9':raise RuntimeError('rust-analyzer checksum mismatch')
    ra.write_bytes(gzip.decompress(data));ra.chmod(0o700)
    archive('https://download.eclipse.org/jdtls/snapshots/jdt-language-server-1.64.0-202611121920.tar.gz',home/'jdtls','7a6351a39ab105396ca3a8e3e5b40101f95d9b56aa7c7b8225065fa9448b077b')
    archive('https://builds.dotnet.microsoft.com/dotnet/Sdk/10.0.404/dotnet-sdk-10.0.404-linux-x64.tar.gz',home/'dotnet','577d0eb17fec33d029104c5c63a1ab0accc3e28776274abef2218dbac5af18d2109b5406d26b31d76f5c245215e3ba0926a94c20246c672c41847c9e1eb1dc50','sha512')
    env=dict(os.environ,DOTNET_ROOT=str(home/'dotnet'),DOTNET_CLI_HOME=str(home/'dotnet-home'),DOTNET_CLI_TELEMETRY_OPTOUT='1',DOTNET_NOLOGO='1')
    if not (home/'csharp/csharp-ls').exists():
        feed=home/'nuget-pinned';feed.mkdir(exist_ok=True)
        package=feed/'csharp-ls.0.28.0.nupkg'
        with urllib.request.urlopen('https://api.nuget.org/v3-flatcontainer/csharp-ls/0.28.0/csharp-ls.0.28.0.nupkg',timeout=120) as source:
            data=source.read(100*1024*1024)
        if hashlib.sha256(data).hexdigest()!='8f815e4f22674106a8244beba07e4b4b062e31528e404aa8489312effb8c0e0c':raise RuntimeError('csharp-ls checksum mismatch')
        package.write_bytes(data)
        from xml.sax.saxutils import escape
        config=feed/'NuGet.Config'
        config.write_text('<configuration><packageSources><clear/><add key="pinned" value="'+escape(str(feed),{'"':'&quot;'})+'"/></packageSources></configuration>')
        run([home/'dotnet/dotnet','tool','install','csharp-ls','--version','0.28.0','--configfile',config,'--tool-path',home/'csharp'],env)
    roots=[str(home)]
    def server(command,options=None):return {'command':[str(x) for x in command],'read_roots':roots,'initialization_options':options or {}}
    archive('https://github.com/adoptium/temurin25-binaries/releases/download/jdk-25.0.5%2B8/OpenJDK25U-jdk_x64_linux_hotspot_25.0.5_8.tar.gz',home/'jdk','68982529869257d0ee6b824ec5aa270ff8b118bb438670da0b97ebdab178d7fb')
    java=next((home/'jdk').glob('*/bin/java'))
    launcher=next((home/'jdtls/plugins').glob('org.eclipse.equinox.launcher_*.jar'))
    rust_command=[ra]
    rustup=pathlib.Path.home()/'.rustup/toolchains'
    if rustup.exists():
        installed=sorted(rustup.glob('*/bin/rustc'))
        if installed:
            sdk=installed[-1].parent.parent
            rust_command=['/usr/bin/env',f'PATH={sdk}/bin:/usr/bin:/bin',ra]
    result={
      'typescript':server([home/'bin/node',js/'node_modules/typescript-language-server/lib/cli.mjs','--stdio'],{'disableAutomaticTypingAcquisition':True,'tsserver':{'useSyntaxServer':'never'}}),
      'python':server([home/'bin/node',js/'node_modules/pyright/dist/pyright-langserver.js','--stdio']),
      'rust':server(rust_command,{'cargo':{'buildScripts':{'enable':False}},'procMacro':{'enable':False}}),
      'java':server([java,f'-Dosgi.sharedConfiguration.area={home}/jdtls/config_linux','-Dosgi.sharedConfiguration.area.readOnly=true','-Dosgi.configuration.cascaded=true','-Declipse.application=org.eclipse.jdt.ls.core.id1','-Declipse.product=org.eclipse.jdt.ls.core.product','-Dosgi.bundles.defaultStartLevel=4','-jar',launcher,'-configuration','/tmp/layeragent-jdt-config','-data','/tmp/layeragent-jdtls']),
      'csharp':server(['/usr/bin/env',f'DOTNET_ROOT={home}/dotnet',f'PATH={home}/dotnet:/usr/bin:/bin','DOTNET_CLI_TELEMETRY_OPTOUT=1',home/'csharp/csharp-ls'])}
    result['csharp']['read_roots']=[str(home/'dotnet'),str(home/'csharp')]
    if len(rust_command)>1:result['rust']['read_roots']=roots+[str(sdk)]
    (home/'installation.json').write_text(json.dumps({'node':version,'code_servers':result},indent=2))
    print(json.dumps(result))
if __name__=='__main__':main()
