# leandros-install

Privileged, headless installer backend (std/musl, installed as
`/usr/sbin/leandros-install`, run as root). The GUI runs it through `sudo`.

```
leandros-install list [--json] [--allow-removable]
leandros-install install --target /dev/X --yes [--root-gib N] [--allow-removable]
                         [--no-verify] [--zero-fill] [--json] [--dry-run]
leandros-install install --mode dualboot --target /dev/X --use-free --yes [--root-gib N]
                         [--windows] [--json] [--dry-run]
leandros-install repair-esp [--boot DEV] [--esp DEV] [--ignore-windows]
leandros-install check-windows --target /dev/X [--json]
leandros-install mkhome --out FILE --size SIZE [--uuid HEX] [--time EPOCH] [--full]
```

`install` refuses (exit 1, no override) when the target is the boot disk
(the disk holding this boot's `root=PARTUUID=`), holds a mounted partition,
is too small (about 19 GiB), is read-only (non-NVMe), or is removable without
`--allow-removable`; and when the caller is not root (`--dry-run` excepted).
Without `--yes` it writes nothing.

Layout written (GPT, fresh random GUIDs): p1 ESP 512 MiB FAT32 "LEANDROS",
p2 root (max(16 GiB, f2fs size + 1 GiB), a block copy of the live root with
zero blocks skipped and a SHA-256 verify), p3 log 64 MiB at the end, p4 home
(the rest, fresh seeded `leandros-home`). Every `*.conf` on the ESP gets
`root=PARTUUID=<p2>`, loses `usbms.*`; NVMe targets gain `nvme.rw=1`. `/` is
remounted read-only during the root copy and restored on exit or signal.
NVMe writes: `install::enable_nvme_write` (BLKROSET 0; the kernel side comes
from the nvmerw lane, TODO there).

## Dual-boot, free space only (`--mode dualboot --use-free`)

Installs next to an existing OS (v1a). It adds partitions only in unallocated
space and never writes an existing partition except the files below on the
shared ESP. The disk must have a valid GPT (primary = backup, pure protective
MBR, 512-byte sectors), exactly one ESP in the systemd-boot layout
(`/loader/entries`), and a gap of at least 19 GiB (boot 512 MiB + root >= 16 GiB
+ home >= 2 GiB + log 64 MiB). Gate results are `gate` events (design B section
6: G1 stick, G2 disk, G5 size, G6 ESP, G7 backup space, G8 AC power; the Linux
filesystem gates G3/G4/G9-G12 report `na`); any `fail` aborts before any write.

Written, in order (every write goes through a `BLKWRWIN` window held open for
the whole run: the GPT areas and the gap, then only the ESP for the last step):

1. `backup` to the stick's `/home/dualboot-backup/bk-<epoch>/`: first and last
   MiB of the disk, `gpt.txt`, the full ESP image (`esp.img`), `RESTORE.txt`,
   `SHA256SUMS`; files are fsynced, then `sync()` (the stick may run
   `f2fs.fsync=lazy`, under which fsync returns early but `sync()` does not),
   then read back and compared.
2. `gpt`: four entries are added in the largest gap (disk GUID, ESP and Linux
   entries untouched): p<n> boot 512 MiB (type `0E02ED9A...`), root, home, log
   (64 MiB at the end of the gap), all with attribute bit 63 and 1 MiB aligned.
3. `boot`: the stick's ESP tree on a private FAT32 boot partition ("LEANDROSBT"),
   every `*.conf` rewritten to `root=PARTUUID=<root>` plus
   `blk.rw=PARTUUID=<root>,PARTUUID=<home>,PARTUUID=<log>,PARTUUID=<boot>` (not
   `nvme.rw=1`), and the `leandros/owner` marker.
4. `log`, `home` (fresh volume), `root` (block copy, zero blocks written where
   the target is not already zero), `verify`.
5. `esp`: `/EFI/leandros/BOOT<ARCH>.EFI` (Limine), `/EFI/leandros/limine.conf`
   (`protocol: efi`, `path: guid(<boot>):/EFI/BOOT/BOOT<ARCH>.EFI`),
   `/loader/entries/leandros.conf` (`sort-key zz-leandros`: Linux stays the
   default) and `/EFI/leandros/.leandros-owned`, read back from the medium.

### Next to Windows

Make the free space in Windows (Disk Management, "Shrink Volume"), then install into it with `--use-free`.
When only the space is missing, `list` (`dualboot_reason`) and gate `G5` say which Windows volume has it and how much to
enter there; 20 GiB stay free for Windows. A volume that is hibernated, dirty or encrypted gets no such advice.
LeandrOS never writes an NTFS volume, a file of Windows or a firmware variable.

A system that is hibernated is refused, not warned about, and no option accepts it: it comes back with what it had read of
the disk, the partition table and the EFI partition among it, and writes from that. Shutting it down properly is one
command in that system. Besides `W1` for Windows, gate `H1` refuses when a partition of the disk has the mark of a
hibernated Linux (`S1SUSPEND`, `S2SUSPEND`, `ULSUSPEND`, `LINHIB0001`). A swap file and swap inside LVM or LUKS cannot be
seen; the dirty bit that such a Linux leaves on a mounted EFI partition fails gate `G6`. A GPT whose partitions overlap or
reach outside the disk fails `G2`.

Gate `W1` runs in every dual-boot mode, also next to a Linux that shares the disk with Windows, and refuses when a
Windows partition is hibernated (Fast Startup, the default "Shut down", counts), marked dirty, encrypted with
BitLocker, part of a dynamic disk or of Storage Spaces, or cannot be read (`src/ntfs.rs` reads the volume, read only).
It is `na` on a disk without Windows volumes. When the disk's ESP holds Windows' boot manager, that Windows may be on
another disk: all disks are then checked the same way, and the gate also refuses when one cannot be read or none has a volume with an
installed Windows (`Windows` and `Program Files` in its root directory; a clean data volume does not count).
`repair-esp` runs the same gate (`check-windows`) for the disk of the ESP before it writes; `--ignore-windows` skips it,
for a Windows that is gone or whose disk is not connected. Shut that Windows down with `shutdown /s /t 0` first.
Before it writes it saves the whole ESP to `/var/backups/esp/<partition>-<time>.img` and prints the path; without that copy
nothing is written. Old copies are not removed.
The gate names every Windows it looked at (disk, partition, volume name, size), and every volume that stops it with the
reason. An old Windows can satisfy it while the disk of the one in use is not connected: compare the names.

Before a whole disk is erased one line says what is on it: the kind of table, the partitions, their file systems and sizes.
Gate `W2` follows. When the ESP of the disk starts a Windows that is on another disk (or on one that is not connected),
that Windows would not start any more: the gate names it and fails. It also fails when it cannot tell: the disk has an MBR
(a Windows that starts through the BIOS keeps its boot partition there), NTFS or BitLocker without a partition table, or it
cannot be read. `--erase-windows-boot` accepts that; at a terminal the installer asks, and the GUI, which does a dry run in
this mode too, shows a check box.
`shrink` has no such gate: it changes only a Linux ext4 file system and not the partition table. A Windows volume (NTFS or
BitLocker) is refused by `shrink`, `shrink --recover` and `--after-shrink`: only Windows makes its own volume smaller.

An ESP without `/loader/entries` but with Windows' boot manager is accepted only with `--windows`: there is no boot
menu to add LeandrOS to, so no `/loader/entries/leandros.conf` is written, Windows stays the default, and the run
ends with an `info` event that says how to add a firmware entry from Windows (`bcdedit`). Secure Boot must be off
(gate `SB`). The GUI offers `--windows` when G6 is
the only gate that failed and its message names the flag, and shows the last `info` line (the `bcdedit` commands). Test: suite
`dbwindows` (a made-up Windows disk in QEMU: install and reinstall). Not run on a real Windows disk yet: do `--dry-run` first.

Gate `SB` runs in every mode, before a whole disk is erased too. It reads the variable `SecureBoot` where the kernel shows
the firmware's variables (LeandrOS does not yet). Otherwise the boot loader of the running system decides, which is the one
an installation gets: when it is unsigned and has started, the firmware does not check signatures. Only a Secure Boot that
is on refuses; what cannot be told is `na`, not known. On a computer with Secure Boot on, the LeandrOS stick itself does not
start: turn it off in the firmware setup first (F2, F10, Esc or Del after power-on), and note the BitLocker recovery key of a Windows before that.

`--dry-run` evaluates all gates and prints the `plan` (`old_gpt`, `new_gpt`,
`esp_files`, `cmdline_rw`, `backup_dir`) and the rewritten `limine.conf`; it
writes nothing. `list --json` disks gain `gaps` (`[{start, sectors}]`),
`dualboot` and `dualboot_reason`. Events: `gate` (`id`, `name`, `status`
`pass|fail|na`, `msg`); `plan` has `"mode":"dualboot"`; `step` names are
`backup`, `gpt`, `boot`, `log`, `home`, `root`, `verify`, `esp` in that order;
`done` also carries `boot_partuuid`, `backup_dir`. Test:
`scripts/dualboot-free-test.sh aarch64`.

## `--json`: one object per stdout line (the GUI contract)

All lines carry `"ev"`. Errors go to stdout as an `error` event in JSON mode
(and the exit status is 1); in text mode they go to stderr.

| ev | fields |
|---|---|
| `disk` (`list`) | `name`, `dev`, `size` (bytes), `model` (may be empty), `bus` (`nvme`/`virtio`/`sd`/`mmc`), `removable`, `ro`, `boot`, `eligible`, `reason` (empty when eligible; `boot disk`, `has mounted partitions`, `too small`, `read-only`, `removable`), `parts`: `[{n, kind, size}]` |
| `plan` | `target`, `bus`, `size`, `root_partuuid`, `*_start`/`*_sectors` for `esp`, `root`, `home`, `log` (512-byte sectors), `f2fs_bytes`, `nvme_rw` |
| `conf` (`--dry-run`) | `old`, `new` text of the boot ESP limine.conf |
| `step` | `name` (`gpt`, `log`, `home`, `root`, `verify`, `identity`, with setup flags `personalize`, then `esp`), `pct` 0-100. Emitted in that order. While `root` runs, `/` is read-only. |
| `info` | `msg` |
| `done` | `target`, `root_partuuid`, `disk_guid`, `root_sha256` (`{"ev":"done","dry_run":true}` for a dry run) |
| `error` | `msg` |

Source layout: `plan.rs` (disks, eligibility, layout), `gpt.rs`, `esp.rs`
(FAT32 + conf rewrite), `copy.rs` (root block copy), `mkhome.rs` (home head),
`identity.rs` (host keys, machine id and logs of the copy), `install.rs` (the flow). `dev.rs`, `disks.rs`, `conf.rs` are espctl's, included
by path. Acceptance test: `scripts/installer-test.sh aarch64 virtio`.

## Account, time zone and keyboard (`setup`)

Any install mode (`--dry-run` included) takes these flags; without them no account or setting changes (the image account
`leandro` keeps its password, root keeps its password, no `personalize` step):

```
--user NAME  --full-name TEXT  --password-hash-file F | --password-stdin
--timezone ZONE  --keymap LAYOUT[:VARIANT]  --lock-root | --keep-root-password  --autologin
```

Everything is validated (`lib/instsetup`) before any disk write. `--user` needs a password source (a `$6$` crypt
string in a 0600 file owned by root or the sudo caller, or one plaintext line on stdin; never argv). With an account
change root is locked (`!` prefix) unless `--keep-root-password`. After the root copy and its verification the target
root is mounted rw, the identity of the running system is removed from it (every install, step `identity`), `passwd group shadow subuid subgid`, `timezone localtime vconsole.conf`, the X11 keyboard conf and
the COSMIC `xkb_config` default are rewritten atomically, and it is unmounted (`{"ev":"step","name":"personalize"}`;
`done` gains `"personalized":true`). A fresh `/home` carries `/home/<user>` (`mkhome --user`). `--reinstall --keep-home`
refuses a `--user` that differs from the existing account. `--autologin` only edits `greetd.conf` (`[initial_session]`).

Events: `{"ev":"setup","user","uid","full_name","timezone","keymap","console_keymap","lock_root","autologin","password":bool}`
(plan phase, never the hash). Subcommands: `validate-setup [flags]` (no root, emits `setup` or `error`),
`inspect --target /dev/X` (`{"ev":"existing","user","full_name","timezone","keymap"}` from the disk's LeandrOS root,
mounted read-only), `live-apply [--timezone Z] [--console-keymap K]` (live root `/etc/timezone`, `/etc/localtime`, `loadkmap`).

## Partition types

LeandrOS partitions use their own type GUIDs and carry GPT attribute bit 63
(no-auto) so Linux gpt-auto never mounts them. The legacy types
(0FC63DAF root, 933AC7E1 home, 042B7470 log) are still recognised by the
kernel (`drivers/src/partscan.rs`) and espctl, so older sticks keep booting.

| role | type GUID |
|------|-----------|
| root | `3F2D991B-D385-4FFF-9CF1-A0DB03062DE5` |
| home | `F936DEE1-99D9-4BBC-8D2A-B7447DB9F650` |
| log  | `3EC8FA02-816A-4D04-8718-64C3771C5187` |
| boot | `0E02ED9A-FEEE-4CAB-A22F-C861AD7DE307` |

Never use XBOOTLDR (`BC13C2FF`) or 933AC7E1 for LeandrOS partitions.

## GPT editor and `gaps`

`gpt::Gpt` reads an existing table (512 or 4096-byte sectors, entry geometry
from the header), and `shrink`, `add`, `set_attrs` change only the named
fields; every other entry byte and header field is kept. `write` writes the
backup entries+header first, then the primary, then re-reads and verifies both
CRCs. `leandros-install gaps --dev X [--sector-size N]` lists the entries and
unallocated 1 MiB-aligned ranges of at least 1 MiB. `mkhome` explicitly zeroes
all f2fs metadata blocks `[0, main_blkaddr)` before writing the head.

## Shrinking a Linux ext4 partition (dual-boot session A)

```
leandros-install shrink --part /dev/Xp2 --to SIZE [--dry-run] --yes [--json]
leandros-install shrink --recover [--part DEV] [--dir D] --yes [--json]
leandros-install shrink-status [--dir D] [--mark-verified] [--json]
```

`shrink` resizes the ext4 filesystem only; the GPT is untouched (the GUI
boots Linux once to check it, then installs into the freed space). It backs up
the superblock/metadata (`e2image`), rehearses the resize on a sparse clone,
hashes files that live above the new end, runs `e2fsck -fy -z` and
`resize2fs -z -p` with e2undo files on the stick, and rolls back from the undo
files on any failure. `--recover` replays the undo files after a crash.

`list --json` disks carry an optional object for the largest unmounted
ext2/3/4 Linux partition:
`"shrink":{"part":"/dev/nvme0n1p2","cur_bytes":N,"min_bytes":N}` (`min_bytes`
is an estimate: used space plus 5 percent; the real gate is S8).

With `--json`, `shrink` emits, one object per line:

- `{"ev":"gate","id":"S0".."S10","name":..,"status":"pass"|"fail","msg":..}`
  (S1-S6 superblock, S7 swap, S0 mounted, S8 target size >= minimum + 2 GiB,
  S9 stick space, S10 fsck). A failed gate is followed by `{"ev":"error"}`
  and exit status 1.
- `{"ev":"shrink_info",...}` sizes, `{"ev":"step","name":"backup|rehearse|hash|fsck|resize|verify","pct":0..100}`,
  `{"ev":"hash_progress","phase":"pre|verify|rollback","files_done":N,"files_total":M,"bytes":B}` (every 250 files and every 64 MiB hashed, so long hashes show motion). Files are hashed in batches of 1000 with one `debugfs -f` run per batch (sizes from a batched `stat`), streaming through SHA-256; `LEANDROS_TEST=1 LEANDROS_HASH_CROSSCHECK=1` also re-hashes each file with the old one-`debugfs`-per-file method and fails on any difference.
- The installer restores the read-only state of an NVMe disk it made writable (BLKROSET 1) when the process ends, on success, error or early exit.
- `{"ev":"done","part":..,"new_bytes":..,"old_bytes":..,"state":"boot_linux"}`
  (`--dry-run` adds `"dry_run":true`; `--recover` emits `"recovered":true`).

`shrink-status --json` emits `{"ev":"shrink_status","state":S,...}` with `S`
one of `none`, `interrupted` (run `shrink --recover`), `boot_linux` (shrunk,
boot Linux to verify), `ready_b` (verified; the install may proceed).
`--mark-verified` moves `boot_linux` to `ready_b`.

## Finishing after the shrink (dual-boot session B)

```
leandros-install install --mode dualboot --target /dev/X --after-shrink [--dry-run] --yes [--json]
```

Runs the free-space install (`--use-free`, same code path) after cutting p2's
GPT entry back to the shrunk filesystem. Gate `B1` (shrink session) requires:

- a finished session A on this disk, and Linux booted since. Detection: session A
  records the ext4 superblock's last-mount time and mount count when it
  finishes; `shrink-status` reports `ready_b` once either differs and the
  filesystem is clean again (state valid, no errors). The manual override is
  `shrink-status --mark-verified` ("Linux booted fine" in the GUI);
- the ext4 superblock clean (S1-S6) and blocks x block size equal to session A's
  `new_blocks` x `block_size`;
- the partition not mounted.

New p2 end = `start + ceil(fs_bytes / sector) - 1`, rounded up so that the next
sector is 1 MiB aligned (the freed space stays aligned); never below the
filesystem end (asserted). Start, GUID, name and attributes are untouched. A p2
that already ends there (an interrupted session B) is accepted and the install
resumes. Writes go through BLKWRWIN limited to the GPT areas and the freed gap:
first the shrunk table alone (backup entries+header, then primary, verified),
then the full table with the four LeandrOS partitions. `--dry-run` prints
`{"ev":"shrink_gpt",...}` (old/new p2 end) and the combined `plan` (`old_gpt`
is the table on disk, `new_gpt` the final one). On success the session phase
becomes `b_done` (`shrink-status` reports `none`). `list --json` disks carry
`"finish":"ready_b"|"boot_linux"|""` for the GUI.

## Reinstall into the existing LeandrOS partitions

`leandros-install install --mode dualboot --target /dev/X --reinstall [--keep-home|--wipe-home] [--dry-run] --yes --json`

Rewrites an existing dual-boot LeandrOS set in place. The GPT is never written (PARTUUIDs and
sizes are kept), nothing else on the disk is touched, and home is kept unless `--wipe-home`.

Gates (all must pass, otherwise nothing is written):

- R1 not the boot stick; R2 valid GPT, no partition of the target mounted
- R3 exactly one ESP and exactly one each of the LeandrOS boot / root / home / log type GUIDs, each with attribute bit 63
- R4 `EFI/leandros/.leandros-owned` on the ESP and `leandros/owner` on the boot partition both name the boot partition's PARTUUID
- R5 root partition holds the running root volume; R6 ESP FAT32/clean/systemd-boot; R7 backup space; R8 AC power

Actions: boot partition reformatted and rewritten (cmdline `root=PARTUUID=` and `blk.rw=` rebuilt from
the existing PARTUUIDs), log zeroed, root block-copied from the running stick and verified, ESP:
only the four marker-owned files (`/EFI/leandros/*`, `/loader/entries/leandros.conf`). The
`BLKWRWIN` window covers boot, root, log (and home with `--wipe-home`); the ESP gets its own window
last, then the window is closed.

The block copy carries the stick's f2fs checkpoint. The installed system's f2fs mount raises
`next_free_nid` above the highest live NAT entry (kernel, lane f2fsnid), so a stale hint can never
reuse a live nid; `scripts/dualboot-reinstall-test.sh` asserts `cp.next_free_nid > max live nid` on the
installed volume. `list --json` reports `"reinstall":true` for disks with a complete GPT set; the
GUI offers "Reinstall LeandrOS (keep home)" for them (`--self-test-reinstall`).
