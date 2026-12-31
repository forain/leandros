# K3: dynamic binaries in the ELF loader

> **Record.** Built as designed. Images have been demand-paged since. What the loader does now is in [Processes](../kernel/processes.md); this page keeps the reasons.

The task was to run position-independent and dynamically linked musl programs: `ET_DYN` images, `PT_INTERP`, and the auxiliary vector that musl's dynamic linker needs.

## The kernel applies no relocations

musl relocates itself, in both cases (checked in musl 1.2.5: `crt/rcrt1.c`, `ldso/dlstart.c`, `ldso/dynlink.c`):

- **Static PIE** (`ET_DYN` without `PT_INTERP`). The start code finds `_DYNAMIC` relative to the program counter, computes its own load base from `AT_PHDR` when `AT_BASE` is 0, and applies its relative relocations.
- **Dynamic program** (`PT_INTERP`). The kernel maps the interpreter and jumps to it. The interpreter relocates itself from `AT_BASE`, finds the main program through `AT_PHDR`, `AT_PHNUM` and `AT_PHENT`, loads the libraries and jumps to `AT_ENTRY`.

So the kernel's whole job is to map the segments at a bias, write a correct auxiliary vector and jump to the right entry. A relocation processor in the kernel was not needed and was left out on purpose.

## What the auxiliary vector must hold

| Tag | Value | Needed because |
|---|---|---|
| `AT_PHDR`, `AT_PHENT`, `AT_PHNUM` | the main program's headers, with the bias | the linker finds the program by them, never by opening the file again |
| `AT_ENTRY` | the main program's entry, with the bias | the linker jumps there |
| `AT_BASE` | the interpreter's base; 0 without one | the interpreter relocates itself by it; 0 is what Linux gives a static PIE |
| `AT_PAGESZ` | 4096 | must not be 0 |
| `AT_UID`, `AT_EUID`, `AT_GID`, `AT_EGID`, `AT_SECURE` | the credentials | without them musl takes the program for set-id and strips its environment |
| `AT_RANDOM` | 16 random bytes | the stack protector |
| `AT_HWCAP`, `AT_EXECFN` | | optional for musl |

`AT_CLKTCK` is not written: musl's `sysconf(_SC_CLK_TCK)` is the constant 100 and never reads it. The vector as it is today is listed in [ipc.md](../kernel/ipc.md#auxv-service-discovery).

## Where images go

| Constant | Value | Reason |
|---|---|---|
| `MAIN_DYN_BASE` | 2 MiB | the place of an `ET_EXEC` image, so a PIE's first segment is off the null page and the heap follows the image as before |
| `INTERP_BASE` | 768 MiB | free room below the start of `mmap` (1 GiB), far above any realistic heap that grows up from the image |

The cases:

```
ET_EXEC, no PT_INTERP   bias 0; entry = e_entry; AT_BASE = 0
ET_EXEC with PT_INTERP  bias 0; interpreter at INTERP_BASE; entry = interpreter's
ET_DYN,  no PT_INTERP   bias MAIN_DYN_BASE; entry = bias + e_entry; AT_BASE = 0
ET_DYN  with PT_INTERP  bias MAIN_DYN_BASE; interpreter at INTERP_BASE; entry = interpreter's
```

With bias 0 every `bias + x` is `x`, so static `ET_EXEC` programs took exactly the old path: the change could not break them.

## The real work was in the address space, not the loader

The dynamic linker maps a library as one reservation and then places each segment over it with `mmap(MAP_FIXED)`, and it makes the relocated data read-only with `mprotect` on a part of a mapping. Both need a VMA to be split in two. At the time `AddressSpace` could not do that: a hole punched into the middle of a mapping lost its tail, and `mprotect` on a part changed the recorded protection of the whole mapping, so that a later fault mapped writable data read-only. Splitting a VMA at a boundary, used by `munmap`, `mmap(MAP_FIXED)` and `mprotect`, was the part with the risk, and it is what [memory.md](../kernel/memory.md) describes today.

`mprotect` to writable and executable stays refused (W^X). Only libraries with text relocations ask for it, and position-independent libraries have none.
