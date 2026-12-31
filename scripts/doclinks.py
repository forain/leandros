#!/usr/bin/env python3
"""doclinks.py [tree]: checks every relative link and #anchor in README.md and docs/, and every docs/...md path named elsewhere in the tree."""
import os,re,subprocess,sys
T=os.path.abspath(sys.argv[1] if len(sys.argv)>1 else '.')
files=subprocess.run(['git','-C',T,'ls-files','-co','--exclude-standard'],capture_output=True,text=True).stdout.split('\n')
files=[f for f in files if f and os.path.isfile(f'{T}/{f}')]
md=[f for f in files if f=='README.md' or f.startswith('docs/') and f.endswith('.md')]
def body(f):
    s=open(f'{T}/{f}',encoding='utf8',errors='replace').read()
    return re.sub(r'^(```|~~~).*?^\1[^\n]*$','',s,flags=re.M|re.S)
def slug(h):
    h=re.sub(r'\[([^\]]*)\]\([^)]*\)',r'\1',h.strip()); h=re.sub(r'[`*]','',h).lower()
    return re.sub(r'[^\w\- ]','',h).replace(' ','-')
A={}
def anchors(f):
    if f not in A:
        s=set(); n={}
        for h in re.findall(r'^#{1,6}\s+(.+?)\s*#*$',body(f),flags=re.M):
            k=slug(h); c=n.get(k,0); n[k]=c+1; s.add(k if not c else f'{k}-{c}')
        s|=set(re.findall(r'(?:id|name)="([^"]+)"',body(f))); A[f]=s
    return A[f]
bad=0; linked=set()
for f in md:
    for l in re.findall(r'\]\(\s*<?([^)\s>]+)',re.sub(r'`[^`\n]*`','',body(f))):
        if re.match(r'[a-z]+:',l): continue
        p,_,a=l.partition('#'); t=os.path.normpath(os.path.join(os.path.dirname(f),p)) if p else f
        if not os.path.exists(f'{T}/{t}'): print(f'{f}: missing {l}'); bad+=1; continue
        linked.add(t)
        if a and t.endswith('.md') and os.path.isfile(f'{T}/{t}') and a not in anchors(t): print(f'{f}: no anchor {l}'); bad+=1
for f in md:
    if f not in linked and f not in('README.md','docs/README.md'): print(f'{f}: no page links here'); bad+=1
r=subprocess.run(['git','-C',T,'grep','-InoE',r'docs/[A-Za-z0-9_/-]+\.md','--',':!docs',':!README.md',':!artifacts'],capture_output=True,text=True).stdout
for x in r.splitlines():
    f,n,p=x.split(':',2)
    if not os.path.exists(f'{T}/{p}') : print(f'{f}:{n}: names missing {p}'); bad+=1
print(f'{len(md)} pages, {bad} faults'); sys.exit(bad>0)
