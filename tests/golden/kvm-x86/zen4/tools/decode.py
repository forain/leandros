import re,sys,struct,collections
caps={}
for l in open('/usr/include/linux/kvm.h'):
    pass
# cap numbers from the header (resolve via a tiny C program output)
import subprocess
src='#include <stdio.h>\n#include <linux/kvm.h>\nint main(){\n'+''.join('printf("%s %d\\n","'+m+'",'+m+');' for m in sorted(set(re.findall(r'#define (KVM_CAP_\w+)',open('/usr/include/linux/kvm.h').read()))))+'return 0;}'
open('c.c','w').write(src); subprocess.run(['gcc','-o','c','c.c'],check=True)
for l in subprocess.run(['./c'],capture_output=True,text=True).stdout.splitlines():
    n,v=l.split(); caps.setdefault(int(v),n)
def u(b,o,f): return struct.unpack_from(f,b,o)[0]
def dec(name,b,arg):
    try:
        if name=='KVM_CHECK_EXTENSION': return caps.get(int(arg,16),'cap#'+arg)
        if name=='KVM_ENABLE_CAP':
            c,fl=struct.unpack_from('<II',b,0); a=struct.unpack_from('<4Q',b,8)
            return f"{caps.get(c,c)} flags={fl} args={[hex(x) for x in a if x] or [0]}"
        if name in('KVM_SET_USER_MEMORY_REGION','KVM_SET_USER_MEMORY_REGION2'):
            s,f,g,sz=struct.unpack_from('<IIQQ',b,0); return f"slot={s&0xffff} as={s>>16} flags={f:#x} gpa={g:#x} size={sz:#x} hva=<hva>"
        if name in('KVM_SET_CPUID2','KVM_GET_CPUID2'):
            n=u(b,0,'<I'); out=[f"nent={n}"]
            for i in range(n):
                f_,ix,fl,_,a,bb,c,d=struct.unpack_from('<8I',b,8+i*40); out.append(f"  {f_:08x} idx={ix:#x} fl={fl:#x} eax={a:08x} ebx={bb:08x} ecx={c:08x} edx={d:08x}")
            return '\n'.join(out)
        if name in('KVM_SET_MSRS','KVM_GET_MSRS'):
            n=u(b,0,'<I'); return 'nmsrs=%d '%n+' '.join(f"{struct.unpack_from('<I',b,8+i*16)[0]:#x}={struct.unpack_from('<Q',b,16+i*16)[0]:#x}" for i in range(n))
        if name=='KVM_SET_MP_STATE': return 'mp_state=%d'%u(b,0,'<I')
        if name=='KVM_SET_REGS':
            r=struct.unpack('<18Q',b[:144]); nm='rax rbx rcx rdx rsi rdi rsp rbp r8 r9 r10 r11 r12 r13 r14 r15 rip rflags'.split(); return ' '.join(f"{k}={v:#x}" for k,v in zip(nm,r) if v)
        if name=='KVM_SET_XCRS':
            n=u(b,0,'<I'); return ' '.join(f"xcr{struct.unpack_from('<I',b,8+i*16)[0]}={struct.unpack_from('<Q',b,16+i*16)[0]:#x}" for i in range(n))
        if name=='KVM_IOEVENTFD':
            dm,ad,ln,fd,fl=struct.unpack_from('<QQIiI',b,0); return f"addr={ad:#x} len={ln} datamatch={dm:#x} fd=<fd> flags={fl:#x}"
        if name=='KVM_IRQFD':
            fd,gsi,fl,rf=struct.unpack_from('<IIII',b,0); return f"gsi={gsi} flags={fl:#x} resample={'yes' if fl&2 else 'no'}"
        if name=='KVM_SET_GSI_ROUTING':
            n=u(b,0,'<I'); c=collections.Counter()
            for i in range(n):
                gsi,ty,fl=struct.unpack_from('<III',b,8+i*48); c[ty]+=1
            return f"nr={n} by_type(1=irqchip,2=msi)={dict(c)}"
        if name=='KVM_SIGNAL_MSI':
            lo,hi,d,fl,dev=struct.unpack_from('<IIIII',b,0); return f"addr={hi:#x}{lo:08x} data={d:#x} flags={fl:#x}"
        if name in('KVM_GET_MSR_INDEX_LIST','KVM_GET_MSR_FEATURE_INDEX_LIST'): return f"nmsrs={u(b,0,'<I')}"
        if name=='KVM_REGISTER_COALESCED_MMIO' or name=='KVM_UNREGISTER_COALESCED_MMIO':
            a,s,p=struct.unpack_from('<QIi',b,0); return f"addr={a:#x} size={s} pio={p}"
        if name in('KVM_GET_DIRTY_LOG','KVM_CLEAR_DIRTY_LOG'):
            s,p=struct.unpack_from('<II',b,0); return f"slot={s&0xffff} as={s>>16}"+(" first_page=%d num_pages=%d"%struct.unpack_from('<QI',b,8) if name=='KVM_CLEAR_DIRTY_LOG' else '')
        if name=='KVM_CREATE_PIT2': return 'flags=%#x'%u(b,0,'<I')
        if name=='KVM_IRQ_LINE_STATUS' or name=='KVM_IRQ_LINE': return 'irq=%d level=%d'%struct.unpack_from('<II',b,0)
    except Exception as e: return f"<decode error {e}>"
    return None
tidmap={}
def run(path,out,maxsetup=None):
    lines=open(path).read().splitlines(); res=[]; hist=collections.Counter(); phase='setup'
    prev=None;rep=0;runl=collections.OrderedDict();runl=collections.Counter()
    def emit(s):
        nonlocal prev,rep
        if s==prev: rep+=1; return
        if prev is not None: res.append(prev+(f"   (x{rep+1})" if rep else ''))
        prev=s; rep=0
    runtot=''
    for l in lines:
        m=re.match(r'(\d+) fd=(\d+) (\S+)(.*)',l)
        if not m:
            if 'KVM_RUN_TOTAL' in l: runtot=l.split()[-1]
            continue
        tid,fd,name,rest=m.groups()
        t=tidmap.setdefault(tid,'T%d'%len(tidmap))
        if name=='KVM_RUN':
            if phase=='setup': phase='run'; emit(f"-- first KVM_RUN on thread {t} (setup phase ends; later per-thread first-runs not repeated)")
            continue
        if phase=='run': hist[name]+=1; 
        a=re.search(r' arg=(0x[0-9a-f]+)',rest); i=re.search(r' in=([0-9a-f]+)',rest); r=re.search(r' ret=(-?\d+)',rest); e=re.search(r' errno=(\d+)',rest); o=re.search(r' out=([0-9a-f]+)',rest)
        b=bytes.fromhex(i.group(1)) if i else b''
        d=dec(name,b,a.group(1) if a else '0') if (i or name=='KVM_CHECK_EXTENSION') else None
        s=f"{t} fd{fd} {name}"
        if d is not None: s+=' '+d
        elif i: s+=' in['+str(len(b))+']='+(i.group(1)[:96]+('...' if len(i.group(1))>96 else ''))
        elif a and a.group(1)!='0x0': s+=' arg='+a.group(1) if name not in('KVM_SET_TSS_ADDR','KVM_SET_IDENTITY_MAP_ADDR','KVM_SET_TSC_KHZ','KVM_CREATE_VCPU') else ' arg='+a.group(1)
        s+=f" -> {r.group(1) if r else '?'}"+(f" errno={e.group(1)}" if e else '')
        if o and name in('KVM_GET_SUPPORTED_CPUID','KVM_GET_EMULATED_CPUID','KVM_GET_CPUID2'):
            s+=' [out nent=%d]'%struct.unpack_from('<I',bytes.fromhex(o.group(1)),0)[0]
        elif o and name in('KVM_GET_MSR_INDEX_LIST','KVM_GET_MSR_FEATURE_INDEX_LIST'):
            s+=' [out nmsrs=%d]'%struct.unpack_from('<I',bytes.fromhex(o.group(1)),0)[0]
        if phase=='run': runl[re.sub(r'^T\d+ ','',s)]+=1
        else: emit(s)
    if prev is not None: res.append(prev+(f"   (x{rep+1})" if rep else ''))
    with open(out,'w') as f:
        f.write(f"# setup phase: every KVM ioctl up to the first KVM_RUN (consecutive identical lines folded)\n")
        f.write('\n'.join(res)+'\n')
        f.write(f"\n# run phase (after first KVM_RUN): ioctl histogram, KVM_RUN total {runtot}\n")
        for k,v in hist.most_common(): f.write(f"{v:8d} {k}\n")
        f.write("\n# run phase: distinct calls of ioctls issued <= 300 times (count, call; thread ids removed)\n")
        n=0
        for k,v in runl.items():
            nm=k.split()[1]
            if hist[nm]<=300 and n<500: f.write(f"{v:6d} {k}\n"); n+=1
if __name__=='__main__': run(sys.argv[1],sys.argv[2])
