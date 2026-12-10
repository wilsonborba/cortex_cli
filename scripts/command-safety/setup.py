#!/usr/bin/env python3
"""Explicit optional artifact/runtime installation. Never sees command data."""
import argparse,hashlib,json,os,shutil,subprocess,sys,urllib.request,venv
from pathlib import Path
from worker import MANIFEST,HERE,cache_default,directory,sha,available_memory_mib

def download(cache):
    total=sum(f['size'] for name,m in MANIFEST['models'].items() for f in m['files'] if not ((directory(cache,name)/f['name']).is_file() and (directory(cache,name)/f['name']).stat().st_size==f['size'] and sha(directory(cache,name)/f['name'])==f['sha256']))
    cache.mkdir(parents=True,exist_ok=True)
    if shutil.disk_usage(cache).free<total+512*1024**2:raise RuntimeError('Insufficient disk headroom')
    for name,m in MANIFEST['models'].items():
        d=directory(cache,name);d.mkdir(parents=True,exist_ok=True)
        for f in m['files']:
            target=d/f['name']
            if target.exists() and target.stat().st_size==f['size'] and sha(target)==f['sha256']:continue
            url=f"https://huggingface.co/{m['model_id']}/resolve/{m['revision']}/{f['remote_path']}"
            temp=target.with_suffix(target.suffix+'.part');h=hashlib.sha256();size=0
            try:
                with urllib.request.urlopen(url,timeout=60) as r,temp.open('wb') as out:
                    while block:=r.read(1024*1024):
                        size+=len(block)
                        if size>f['size']:raise RuntimeError('Artifact size mismatch')
                        out.write(block);h.update(block)
                if size!=f['size'] or h.hexdigest()!=f['sha256']:raise RuntimeError('Artifact checksum mismatch')
                os.replace(temp,target)
            finally:temp.unlink(missing_ok=True)

def main():
    p=argparse.ArgumentParser();p.add_argument('--cache-dir',type=Path,default=cache_default());p.add_argument('--download-models',action='store_true');p.add_argument('--install-runtime',action='store_true');a=p.parse_args()
    if not a.download_models and not a.install_runtime:
        print(json.dumps({'changed':False,'model_bytes':sum(f['size'] for m in MANIFEST['models'].values() for f in m['files']),'opt_in_required':True}));return
    if a.install_runtime:
        if sys.version_info<(3,12):raise RuntimeError('Optional runtime needs Python3.12+; base CLI remains usable')
        d=a.cache_dir/'runtime';venv.EnvBuilder(with_pip=True).create(d)
        python=d/('Scripts/python.exe' if os.name=='nt' else 'bin/python')
        # CPU wheels only. Installation is isolated from system/baseCLI Python.
        subprocess.run([str(python),'-m','pip','--isolated','install','--only-binary=:all:','--index-url','https://download.pytorch.org/whl/cpu','torch=='+MANIFEST['runtime']['torch_cpu']],check=True)
        subprocess.run([str(python),'-m','pip','--isolated','install','--only-binary=:all:','--index-url','https://pypi.org/simple',*MANIFEST['runtime']['requirements']],check=True)
    if a.download_models:download(a.cache_dir)
    print(json.dumps({'installed_requested_optional_artifacts':True,'command_data_transmitted':False,'system_python_modified':False}))

if __name__=='__main__':
    try:main()
    except Exception:
        print(json.dumps({'status':'unavailable','reason':'optional_setup_failed'}),file=sys.stderr);sys.exit(1)
