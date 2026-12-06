#!/usr/bin/env python3
"""Regenerate x86_emul_table.txt: llvm-mc encodes each case, the expected decode fields are computed here from the
structured case, independent of the Rust decoder. Run: python3 gen_x86_emul.py > x86_emul_table.txt
Columns: mode|asm|hex|kind|opsz|adsz|lin|reg|rm   ('-' = not applicable)"""
import subprocess, sys, re

def rv(i): return 0x10000 * (i + 1) + 0x100 * i + i
SEGB32 = {'es': 0x500000, 'cs': 0x600000, 'ss': 0x200000, 'ds': 0x100000, 'fs': 0x300000, 'gs': 0x400000}
SEGB64 = {'fs': 0x7000_0000_0000, 'gs': 0x7100_0000_0000}
R64 = ['rax','rcx','rdx','rbx','rsp','rbp','rsi','rdi'] + ['r%d' % i for i in range(8, 16)]
R32 = ['eax','ecx','edx','ebx','esp','ebp','esi','edi'] + ['r%dd' % i for i in range(8, 16)]
R16 = ['ax','cx','dx','bx','sp','bp','si','di'] + ['r%dw' % i for i in range(8, 16)]
R8 = ['al','cl','dl','bl','spl','bpl','sil','dil'] + ['r%db' % i for i in range(8, 16)]
R8LEG = ['al','cl','dl','bl','ah','ch','dh','bh']
def regname(n, sz, rex=True):
    return {8: R64, 4: R32, 2: R16, 1: (R8 if rex else R8LEG)}[sz][n]
PTR = {1: 'byte', 2: 'word', 4: 'dword', 8: 'qword'}

class Mem:
    def __init__(s, base=None, index=None, scale=1, disp=0, seg=None, adsz=8, rip=False):
        s.base, s.index, s.scale, s.disp, s.seg, s.adsz, s.rip = base, index, scale, disp, seg, adsz, rip
    def asm(s):
        names = {8: R64, 4: R32, 2: R16}[s.adsz]
        parts = []
        if s.rip: parts.append('rip')
        if s.base is not None: parts.append(names[s.base])
        if s.index is not None: parts.append(names[s.index] if s.adsz == 2 else '%s*%d' % (names[s.index], s.scale))
        e = ' + '.join(parts) if parts else ''
        if s.disp or not parts:
            e += (' + ' if parts else '') + ('%d' % s.disp if s.disp >= 0 else '%d' % s.disp)
        e = e.replace('+ -', '- ')
        return ('%s:' % s.seg if s.seg else '') + '[' + e + ']'
    def lin(s, mode, nextrip):
        m = {8: 2**64 - 1, 4: 0xffffffff, 2: 0xffff}[s.adsz]
        ea = s.disp
        if s.rip: ea += nextrip
        if s.base is not None: ea += rv(s.base)
        if s.index is not None: ea += rv(s.index) * s.scale
        ea &= m
        if mode == 'long':
            return (SEGB64.get(s.seg, 0) + ea) & (2**64 - 1)
        seg = s.seg
        if seg is None:
            seg = 'ss' if s.base in ((4, 5) if s.adsz == 4 else (5,)) and not (s.adsz == 2 and s.base not in (5,)) else 'ds'
            if s.adsz == 2 and s.base == 5: seg = 'ss'
            if s.adsz == 2 and s.base != 5: seg = 'ds'
        return (SEGB32[seg] + ea) & 0xffffffff

cases = []  # (mode, asm, kind, opsz, adsz, mem|None, reg, rm)
def add(mode, asm, kind, opsz, adsz, mem=None, reg=None, rm=None):
    cases.append((mode, asm, kind, opsz, adsz, mem, reg, rm))

def movrm(mode, sz, mem, reg, store, adsz, rexreg=True):
    r = regname(reg, sz, rexreg)
    if store: a = 'mov %s ptr %s, %s' % (PTR[sz], mem.asm(), r)
    else: a = 'mov %s, %s ptr %s' % (r, PTR[sz], mem.asm())
    add(mode, a, 'MovRm:' + ('store' if store else 'load'), sz, adsz, mem, reg)

# ---- long mode memory operand forms
L = 'long'
mems64 = [Mem(0), Mem(8), Mem(4), Mem(12), Mem(5, disp=8), Mem(13, disp=-4), Mem(0, 3, 4, 0x10), Mem(9, 10, 8, -0x100),
          Mem(None, 2, 8, 0x1000), Mem(None, None, 1, 0x12345678), Mem(rip=True, disp=0x1234), Mem(rip=True, disp=-8),
          Mem(0, disp=0x7fffffff), Mem(15, 14, 2, 0x44), Mem(4, 5, 1, 0), Mem(0, seg='fs'), Mem(None, 1, 2, 0x20, seg='gs'),
          Mem(0, adsz=4), Mem(9, 10, 2, -8, adsz=4)]
for mm in mems64:
    for sz in (1, 2, 4, 8):
        for store in (True, False):
            movrm(L, sz, mm, 3 if sz > 1 else 6, store, mm.adsz)
    movrm(L, 4, mm, 12, True, mm.adsz)
    movrm(L, 1, mm, 5, True, mm.adsz)      # bpl (REX)
    for sz in (1, 2, 4, 8):
        a = 'mov %s ptr %s, %d' % (PTR[sz], mm.asm(), -2 if sz == 8 else 0x5a)
        add(L, a, 'MovImm', sz, mm.adsz, mm)
    add(L, 'mov dword ptr %s, 0x12345678' % mm.asm(), 'MovImm', 4, mm.adsz, mm)
    add(L, 'mov qword ptr %s, -0x12345678' % mm.asm(), 'MovImm', 8, mm.adsz, mm)
    add(L, 'mov word ptr %s, 0x1234' % mm.asm(), 'MovImm', 2, mm.adsz, mm)
    for dst, sz in ((1, 4), (2, 8), (3, 2)):
        pass
    add(L, 'movzx eax, byte ptr %s' % mm.asm(), 'Movzx', 4, mm.adsz, mm, 0)
    add(L, 'movzx r9, word ptr %s' % mm.asm(), 'Movzx', 8, mm.adsz, mm, 9)
    add(L, 'movzx cx, byte ptr %s' % mm.asm(), 'Movzx', 2, mm.adsz, mm, 1)
    add(L, 'movsx r10d, byte ptr %s' % mm.asm(), 'Movsx', 4, mm.adsz, mm, 10)
    add(L, 'movsx rbx, word ptr %s' % mm.asm(), 'Movsx', 8, mm.adsz, mm, 3)
    add(L, 'movsx dx, byte ptr %s' % mm.asm(), 'Movsx', 2, mm.adsz, mm, 2)
    add(L, 'movsxd rax, dword ptr %s' % mm.asm(), 'Movsxd', 8, mm.adsz, mm, 0)
    add(L, 'movsxd r11, dword ptr %s' % mm.asm(), 'Movsxd', 8, mm.adsz, mm, 11)
# register forms
# mod=11 forms. A register-to-register MOV has two encodings (88/89 reg->r/m and 8A/8B r/m->reg) and llvm-mc picks
# one depending on its version, so both are emitted as explicit bytes ('=HEX label'), never left to the assembler.
def rawmov(sz, dst, src, store):
    reg, rm = (src, dst) if store else (dst, src)
    op = (0x88 if store else 0x8a) + (1 if sz > 1 else 0)
    rex = 0x40 | (8 if sz == 8 else 0) | (4 if reg >= 8 else 0) | (1 if rm >= 8 else 0)
    need = rex != 0x40 or (sz == 1 and (dst >= 4 or src >= 4))
    h = ('66' if sz == 2 else '') + ('%02x' % rex if need else '') + '%02x%02x' % (op, 0xc0 | (reg & 7) << 3 | (rm & 7))
    kind = 'MovRm:store' if store else 'MovRm:load'
    add(L, '=%s mov %s, %s (%02x form)' % (h, regname(dst, sz), regname(src, sz), op), kind, sz, 8, None, reg, rm)
for sz in (1, 2, 4, 8):
    for dst, src in ((1, 10), (9, 2), (3, 5)):
        rawmov(sz, dst, src, True)
        rawmov(sz, dst, src, False)
add(L, 'movzx eax, bl', 'Movzx', 4, 8, None, 0, 3)
add(L, 'movzx rax, r9w', 'Movzx', 8, 8, None, 0, 9)
add(L, 'movsx rax, sil', 'Movsx', 8, 8, None, 0, 6)
add(L, 'movsxd rdx, ecx', 'Movsxd', 8, 8, None, 2, 1)
add(L, 'mov byte ptr [rax], 0x12', 'MovImm', 1, 8, Mem(0))
add(L, 'mov r9d, 0x12345678', 'SKIP', 4, 8)   # B8+: outside the set, must be Unsupported
# moffs
for sz, nm in ((1, 'al'), (2, 'ax'), (4, 'eax'), (8, 'rax')):
    add(L, 'movabs %s, ds:0x112233445566' % nm, 'MovMoffs:load', sz, 8, Mem(None, None, 1, 0x112233445566, adsz=8))
    add(L, 'movabs ds:0x112233445566, %s' % nm, 'MovMoffs:store', sz, 8, Mem(None, None, 1, 0x112233445566, adsz=8))
    add(L, 'movabs %s, fs:0x1122334455' % nm, 'MovMoffs:load', sz, 8, Mem(None, None, 1, 0x1122334455, seg='fs', adsz=8))
# strings
for pfx in ('', 'rep '):
    for sz, sfx in ((1, 'b'), (2, 'w'), (4, 'd'), (8, 'q')):
        add(L, '%smovs%s' % (pfx, sfx) if sfx != 'd' else '%smovsd dword ptr es:[rdi], dword ptr [rsi]' % pfx, 'Movs', sz, 8)
        add(L, '%sstos%s' % (pfx, sfx) if sfx != 'd' else '%sstosd dword ptr es:[rdi], eax' % pfx, 'Stos', sz, 8)
    for sz, sfx in ((1, 'b'), (2, 'w'), (4, 'd')):
        add(L, '%sins%s' % (pfx, sfx), 'Ins', sz, 8)
        add(L, '%souts%s' % (pfx, sfx), 'Outs', sz, 8)
add(L, 'rep movs byte ptr es:[edi], byte ptr [esi]', 'Movs', 1, 4)
add(L, 'rep stos dword ptr es:[edi], eax', 'Stos', 4, 4)
add(L, 'rep movs byte ptr es:[rdi], byte ptr gs:[rsi]', 'Movs', 1, 8)
add(L, 'rep outs dx, dword ptr fs:[rsi]', 'Outs', 4, 8)
add(L, 'rep stos word ptr es:[rdi], ax', 'Stos', 2, 8)
# ---- 32-bit protected mode
P = 'prot32'
mems32 = [Mem(0, adsz=4), Mem(5, disp=8, adsz=4), Mem(4, adsz=4), Mem(4, disp=0x10, adsz=4), Mem(0, 3, 4, 0x10, adsz=4),
          Mem(5, 1, 2, -4, adsz=4), Mem(None, 2, 8, 0x1000, adsz=4), Mem(None, None, 1, 0x12345678, adsz=4),
          Mem(3, disp=0x7f, adsz=4), Mem(0, seg='fs', adsz=4), Mem(5, disp=4, seg='ds', adsz=4), Mem(5, seg='gs', adsz=4),
          Mem(3, 6, 1, 0, seg='es', adsz=4),
          Mem(3, 6, adsz=2), Mem(5, 7, adsz=2, disp=4), Mem(5, adsz=2, disp=8),  # (no absolute [disp16]: llvm-mc assembles it as disp32)
          Mem(3, adsz=2, disp=0x100), Mem(7, adsz=2), Mem(5, 6, adsz=2)]
for mm in mems32:
    for sz in (1, 2, 4):
        for store in (True, False):
            movrm(P, sz, mm, 1, store, mm.adsz, False)
        add(P, 'mov %s ptr %s, %d' % (PTR[sz], mm.asm(), 0x41), 'MovImm', sz, mm.adsz, mm)
    add(P, 'movzx eax, byte ptr %s' % mm.asm(), 'Movzx', 4, mm.adsz, mm, 0)
    add(P, 'movsx ecx, word ptr %s' % mm.asm(), 'Movsx', 4, mm.adsz, mm, 1)
    add(P, 'movzx ax, byte ptr %s' % mm.asm(), 'Movzx', 2, mm.adsz, mm, 0)
    add(P, 'mov byte ptr %s, ah' % mm.asm(), 'MovRm:store', 1, mm.adsz, mm, 4)
for sz, nm in ((1, 'al'), (2, 'ax'), (4, 'eax')):
    add(P, 'mov %s, %s ptr ds:0x1000' % (nm, PTR[sz]), 'MovMoffs:load', sz, 4, Mem(None, None, 1, 0x1000, adsz=4))
    add(P, 'mov %s ptr ds:0x1000, %s' % (PTR[sz], nm), 'MovMoffs:store', sz, 4, Mem(None, None, 1, 0x1000, adsz=4))
add(P, 'mov byte ptr [eax], bh', 'MovRm:store', 1, 4, Mem(0, adsz=4), 7)
for pfx in ('', 'rep '):
    for sz, sfx in ((1, 'b'), (2, 'w'), (4, 'd')):
        add(P, '%smovs%s' % (pfx, sfx) if sfx != 'd' else '%smovsd dword ptr es:[edi], dword ptr [esi]' % pfx, 'Movs', sz, 4)
        add(P, '%sstos%s' % (pfx, sfx) if sfx != 'd' else '%sstosd dword ptr es:[edi], eax' % pfx, 'Stos', sz, 4)
        add(P, '%sins%s' % (pfx, sfx), 'Ins', sz, 4)
        add(P, '%souts%s' % (pfx, sfx), 'Outs', sz, 4)
add(P, 'rep movs byte ptr es:[di], byte ptr [si]', 'Movs', 1, 2)
# ---- 16-bit (real / prot16)
R = 'real'
mems16 = [Mem(3, 6, adsz=2), Mem(3, 7, adsz=2, disp=4), Mem(5, 6, adsz=2, disp=0x100), Mem(5, 7, adsz=2), Mem(6, adsz=2),
          Mem(7, adsz=2), Mem(5, adsz=2, disp=8), Mem(3, adsz=2, disp=-2), Mem(None, None, 1, 0x1234, adsz=2),
          Mem(3, 6, adsz=2, seg='es'), Mem(5, adsz=2, disp=2, seg='ds'),
          Mem(0, adsz=4), Mem(3, 1, 4, 0x10, adsz=4), Mem(4, disp=8, adsz=4), Mem(5, disp=4, adsz=4)]  # (no absolute 32-bit [disp32] in .code16: llvm-mc truncates it to 16 bits)
for mm in mems16:
    for sz in (1, 2, 4):
        for store in (True, False):
            movrm(R, sz, mm, 2, store, mm.adsz, False)
        add(R, 'mov %s ptr %s, %d' % (PTR[sz], mm.asm(), 0x41), 'MovImm', sz, mm.adsz, mm)
    add(R, 'movzx ax, byte ptr %s' % mm.asm(), 'Movzx', 2, mm.adsz, mm, 0)
    add(R, 'movsx eax, word ptr %s' % mm.asm(), 'Movsx', 4, mm.adsz, mm, 0)
for sz, nm in ((1, 'al'), (2, 'ax'), (4, 'eax')):
    add(R, 'mov %s, %s ptr ds:0x1234' % (nm, PTR[sz]), 'MovMoffs:load', sz, 2, Mem(None, None, 1, 0x1234, adsz=2))
    add(R, 'mov %s ptr ds:0x1234, %s' % (PTR[sz], nm), 'MovMoffs:store', sz, 2, Mem(None, None, 1, 0x1234, adsz=2))
for pfx in ('', 'rep '):
    for sz, sfx in ((1, 'b'), (2, 'w'), (4, 'd')):
        add(R, '%smovs%s' % (pfx, sfx) if sfx != 'd' else '%smovsd dword ptr es:[di], dword ptr [si]' % pfx, 'Movs', sz, 2)
        add(R, '%sstos%s' % (pfx, sfx) if sfx != 'd' else '%sstosd dword ptr es:[di], eax' % pfx, 'Stos', sz, 2)
        add(R, '%sins%s' % (pfx, sfx), 'Ins', sz, 2)
        add(R, '%souts%s' % (pfx, sfx), 'Outs', sz, 2)
add(R, 'rep movs byte ptr es:[edi], byte ptr [esi]', 'Movs', 1, 4)

HDR = {'long': ('x86_64', ''), 'prot32': ('i386', ''), 'real': ('i386', '.code16\n')}
def encode(mode, asms):
    tri, pre = HDR[mode]
    src = pre + '\n'.join(asms) + '\n'
    out = subprocess.run(['llvm-mc', '-triple=' + tri, '-x86-asm-syntax=intel', '-output-asm-variant=1', '-show-encoding'],
                         input=src, capture_output=True, text=True)
    if out.returncode:
        sys.stderr.write(out.stderr); sys.exit(1)
    encs = re.findall(r'encoding: \[([^\]]*)\]', out.stdout)
    assert len(encs) == len(asms), (mode, len(encs), len(asms), out.stdout[:500])
    return [''.join(x.strip()[2:] for x in e.split(',')) for e in encs]
def encode_all(mode, asms):
    enc = encode(mode, [a for a in asms if not a.startswith('=')])
    it = iter(enc)
    return [a[1:].split()[0] if a.startswith('=') else next(it) for a in asms]

print('# generated by gen_x86_emul.py from llvm-mc -show-encoding; mode|asm|hex|kind|opsz|adsz|lin|reg|rm')
RIP = 0x40_0000
for mode in ('long', 'prot32', 'real'):
    cs = [c for c in cases if c[0] == mode]
    hexes = encode_all(mode, [c[1] for c in cs])
    for c, h in zip(cs, hexes):
        _, asm, kind, opsz, adsz, mem, reg, rm = c
        lin = '-'
        if mem is not None:
            lin = '%#x' % mem.lin(mode, RIP + len(h) // 2)
        print('|'.join([mode, asm[1:].split(' ', 1)[1] if asm.startswith('=') else asm, h, kind, str(opsz), str(adsz), lin, '-' if reg is None else str(reg), '-' if rm is None else str(rm)]))
