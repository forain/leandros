import re,sys,collections
f=sys.argv[1]; name=sys.argv[2]
ex=collections.Counter(); npf=collections.Counter(); npfreg=collections.Counter(); io=collections.Counter(); mm=collections.Counter(); ms=collections.Counter(); cpuid=collections.Counter(); ins=collections.Counter(); insmode=collections.Counter()
t0=t1=None; vc=collections.Counter(); n=0
pend={}
for l in open(f):
    m=re.search(r' (\d+\.\d+): (kvm_\w+): (.*)',l)
    if not m: continue
    ts=float(m.group(1)); ev=m.group(2); r=m.group(3)
    if ev=='kvm_exit':
        mm_=re.match(r'vcpu (\d+) reason (\S+).*?info1 (0x\w+) info2 (0x\w+)',r)
        v,reason,i1,i2=mm_.groups(); ex[reason]+=1; n+=1; vc[v]+=1
        t0=ts if t0 is None else t0; t1=ts
        if reason=='npf':
            g=int(i2,16); npf[g&~0xfff]+=1
            if 0xfee00000<=g<0xfee01000: npfreg['lapic 0xfee00000 +%#x'%(g&0xfff)]+=1
            elif 0xfec00000<=g<0xfec01000: npfreg['ioapic 0xfec00000 +%#x'%(g&0xfff)]+=1
            elif g<0x100000000 and g>=0xc0000000 and g < 0xfe000000 : npfreg['pci/mmio-hole %#x'%(g&~0xfffff)]+=1
            elif g>=0x380000000000: npfreg['pci 64-bit bar window (0x3800_0000_0000+) %#x'%(g&~0xfffff)]+=1
            else: npfreg['other %#x (page)'%(g&~0xfff) if g>0x100000 else 'low RAM/VGA %#x'%(g&~0xfff)]+=1
    elif ev=='kvm_pio':
        m2=re.match(r'pio_(read|write) at (0x\w+) size (\d+)',r); io[(m2.group(2),m2.group(1),m2.group(3))]+=1
    elif ev=='kvm_mmio':
        m2=re.match(r'mmio ([\w-]+) len (\d+) gpa (0x\w+)',r); g=int(m2.group(3),16)
        key=('lapic %#x'%(g&0xfff) if 0xfee00000<=g<0xfee01000 else 'ioapic %#x'%(g&0xfff) if 0xfec00000<=g<0xfec01000 else 'hpet %#x'%(g-0xfed00000) if 0xfed00000<=g<0xfed00400 else 'pflash/other %#x'%(g&~0xfff) if g<0x100000000 else 'pci-bar %#x'%(g&~0xfff))
        mm[(key,m2.group(1),m2.group(2))]+=1
    elif ev=='kvm_msr':
        m2=re.match(r'msr_(read|write) (\w+) = ',r); ms[(m2.group(1),m2.group(2))]+=1
    elif ev=='kvm_cpuid':
        m2=re.match(r'func (\w+) idx (\w+)',r); cpuid[(m2.group(1),m2.group(2))]+=1
    elif ev=='kvm_emulate_insn':
        m2=re.match(r'\d+:[0-9a-f]+:([0-9a-f ]+?)\s*\((\S+)\)',r)
        if m2: ins[m2.group(1).strip()]+=1; insmode[m2.group(2)]+=1
dur=(t1-t0) if t0 else 0
o=open(name,'w')
def P(*a): print(*a,file=o)
P(f"# kvm_exit histogram, guest = farm command line ({sys.argv[3]}), one guest (4 vCPU), {dur:.1f} s of traced boot to login + idle")
P(f"# total exits {n}  ({n/dur:.0f}/s whole guest, {n/dur/4:.0f}/s/vCPU); exits per vCPU: {dict(sorted(vc.items()))}")
P("# reason  count  share")
for k,v in ex.most_common(): P(f"{k:22s} {v:8d} {100*v/n:6.2f}%")
P("\n# NPF (reason npf, info2 = faulting GPA) by region")
for k,v in npfreg.most_common(40): P(f"{v:8d} {k}")
P("\n# NPF top 4 KiB GPA pages")
for k,v in npf.most_common(25): P(f"{v:8d} {k:#x}")
P("\n# kvm_mmio (userspace-bound MMIO exits + emulated MMIO that went to QEMU): region, dir, len")
for k,v in mm.most_common(40): P(f"{v:8d} {k[0]} {k[1]} len={k[2]}")
P("\n# kvm_pio (port, dir, size)")
for k,v in io.most_common(40): P(f"{v:8d} {k[0]} {k[1]} size={k[2]}")
P("\n# kvm_msr (MSR accesses that reached the KVM MSR path)")
for k,v in ms.most_common(40): P(f"{v:8d} {k[0]} {k[1]}")
P("\n# kvm_cpuid leaves queried by the guest (count)")
for k,v in cpuid.most_common(30): P(f"{v:8d} func {k[0]} idx {k[1]}")
P("\n# kvm_emulate_insn: instruction bytes the in-kernel emulator was asked to run (MMIO/emulated path); modes: %s"%dict(insmode))
for k,v in ins.most_common(60): P(f"{v:8d} {k}")
