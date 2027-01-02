#!/usr/bin/env python3
"""runtests.py <arch> <tag> [options] [cmd ...] -- boot, serial root login, run
each command, report each one's exit status reliably.

Every command goes through driver.serial_run: a nonce sentinel plus a status
file in the guest, so interleaved kernel console lines cannot turn a finished
run into `RC=?` (see the comment above serial_run in driver.py).

Options:
  --gpu none|virgl|venus   boot device (default none; RUNTESTS_VIRGL=1 = virgl)
  --virgl / --venus        same as --gpu virgl / --gpu venus
  --cmdline "ARGS"         boot a copy of the image with this kernel command line
                           (scripts/set-image-cmdline.sh; suite i915crtc2 = two-CRTC stub pipe; suite i915fake implies
                           "i915.fake=2 i915.kms=1 i915.ccs=1"; suite amdfake implies "amdgpu.fake=1")
  --suite NAME             add a named list of commands (repeatable):
                             regress  the 13 regression suites + vfstest + nettest + udptest + pcachetest + procmax + syscalltest + uaccesstest + proctest + chroottest + netctltest + bttest + sudotest + nmtest --quick (mock) + blueztest (org.bluez shim) + evherdtest + pollnarrowtest + listentagtest + vfstagtest + nettag2test + kparkstest + sshsmoke
                                      + wifisimtest (last: it reboots into its own VM)
                             wifisim  host:wifisimtest.py alone (simulated Wi-Fi self-test boot)
                             bluetooth btd on a scripted controller (bttest), the org.bluez shim, bthid's counts, uinput
                             serialxfer host:serialxfertest.py alone (serial push + kexec, scripts/pi-serial-*)
                             psklog   host:psklogtest.py alone (a cmdline wifi.psk= never reaches serial/klog/root or non-root /proc/cmdline)
                             nitrox86 host:nitrotest.py alone (x86_64 without PIT/HPET/i8042/display, EC2 Nitro-like)
                             nitrolevel host:nitrolevel.py alone (nitrox86 + KVM CPUID level capped below 0x15: TSC from kvmclock, clockdrift < 0.1 %)
                             pcibridge host:pcibridgetest.py alone (root port -> PCI bridge -> virtio-rng, own boot)
                             mcfgseg  host:mcfgsegtest.py alone (x86_64 pxb-pcie expander: MCFG records logged, rng on bus 0x41 enumerated)
                             usbisoch host:usbisochtest.py alone (xHCI isoch OUT: 2 s 1 kHz sine to usb-audio, WAV checked)
                             blkbatch host:blkbatchtest.py alone (ktest=blkbatch: merged + batched writes on a scratch NVMe, verified)
                             blkfua   host:blkfuatest.py (ktest=blkfua x2: raw_write_flags FUA/PREFLUSH order, crash cut, fault injection, owned write fence token; scratch NVMe and virtio-blk; BLKDISCARD on both, FITRIM under writes, loop discard)
                             heldcpu  host:heldcputest.py alone (a disk request that takes 2 s does not stop the tasks queued on that CPU)
                             vmmove   host:vmmovetest.py alone (the VM's state is saved and started in a second QEMU: no clock reading goes back)
                             blkslow  host:blkslowtest.py alone (3 s late virtio-blk request survives; page-in EIO = SIGBUS)
                             s3gs     host:s3gstest.py alone (x86_64, nosmp pm.s3=1: a program's GS base over pm_test=core and a real S3)
                             ptrace   exectest ptrace off + host:ptracetest.py (ptrace(2): own boots with yama.ptrace_scope=0..3; refusals, strace's stops, gdb's breakpoints, steps and register writes)
                             landlock landlocktest (off) + host:landlocktest.py (Landlock ABI 1: own boot with landlock=on, on tmpfs and on the root file system)
                             blksteal host:blkstealtest.py alone (late device-lock holder: no [WDOG] on running CPUs)
                             blkmany  host:blkmanytest.py alone (12 extra virtio-blk disks: all in /dev, all mount)
                             blkflush host:blkflushtest.py + usbflushtest.py (usb-storage FUA/fsync; virtio-blk cache=writeback + nvme VWC=1: F_FLUSH / Flush+FUA used, fsync claim survives a SIGKILL x3; UNMAP on usb-storage)
                             sdcard   host:sdcardtest.py (aarch64; the kernel with the SD card driver, built in and as module, on an emulated Pi 4: mounts from loop devices, fstrim and the mount option discard; opt-in)
                             blkpgreg host:blkpgregtest.py alone (runtime GPT + BLKRRPART/BLKPG: new partition mounts, EBUSY, delete -> ENXIO)
                             xfsro    host:xfsrotest.py alone (XFS read-only server, gate G1: factory images xs/xr/xsp mounted ro, tree vs the Linux oracle manifest, write fence)
                             fatmod   host:fatmodtest.py (private FAT_FS=m build: fat.ko autoload by type vfat/exfat, EBUSY, reload x3, 200x race, blacklist, fatro and fatrw under =m)
                             fatrw    host:fatrwtest.py alone (vfat/exfat read-write with fat.rw=1: file operations, full volume, remount, power cut, fsck.fat / fsck.exfat on the host)
                            sharedmnt host:sharedmnttest.py (fs.sharedmnt=1: one vfat/exfat volume at several mount points; EBUSY without it)
                             udisks   host:udiskstest.py alone (udevd + udisks2 + gvfs without a desktop: a USB stick is listed, mounted by the login user, pulled; start with a failing udevd)
                             fatro    host:fatrotest.py alone (read-only vfat/exfat, images from fatimg.py: every file by sha256, mount options, names, statfs, damaged images, 200x mount)
                             f2fsmod  host:f2fsmodtest.py (private F2FS_FS=m build: the root and a second volume on f2fs.ko, unload x3 in the initrd, refused while mounted, f2fstest, power cut + fsck)
                             ext4mod  host:ext4modtest.py (private EXT4_FS=m build: ext4.ko autoload by type ext4/ext3/ext2, EBUSY, reload x3, 200x race, blacklist, ext4ro under =m)
                             ext4rw   host:ext4rwtest.py alone (ext4 read-write with ext4.rw=1: file operations, 3000 names, ACL, full volume, remount, power cut; e2fsck -fn in the guest and on the host)
                             ext4ro   host:ext4rotest.py alone (read-only ext4/ext3/ext2 on volumes the guest makes with mke2fs: every file by sha256, hashed directories, xattrs/ACL, dirty log vs e2fsck, options, refusals, damage, 200x mount)
                             xfsrwmnt host:xfsrwmnt.py alone (XFS read-write mount, xfs.rw=1: gate, owned write fence, setattr, fsync reaches the log, umount leaves a clean log; xfs.rw=0 images bit-identical; xfs_repair -n + Linux loop mount of the image FILES)
                             xfsrwdata host:xfsrwdata.py alone (XFS file data with xfs.rw_data=1, a killed VM, recovery on the disk with xfs.rw_recover=1, clones with xfs.rw_reflink=1; Linux and xfs_repair check the images)
                             xfsrecov host:xfsrecov.py alone (XFS ro mount of DIRTY logs: in-memory replay, tree vs the Linux-recovered oracle, image hashes unchanged, write fence)
                             rpi5check host:rpi5checktest.py (cargo check of the --features rpi5 kernel)
                             hdmiaud   host:hdmiaudtest.py (cargo test of drivers/hdmi-audio-tests, host only)
                             wifimod  host:wifimodtest.py (private CONFIG_WIFI_STACK=m build: softdep load, self-test radio + netctl attach, permanent)
                             kmodsuite host:kmodsuitetest.py (private =m build; real kmodctl load/unload of virtio_net, nvme, iwlwifi, brcmf, ena, r8169, sdhci)
                             fsabi    host:fsabitest.py (private =m build; hellofs file-system module: load, mount, serve files, EBUSY while mounted, device sector read, unload/reload x3)
                             fusemod  host:fusemodtest.py (private FUSE_FS=m build: fuse.ko autoload via char 10:229 and mount, EBUSY mounted/open, fusemini daemon, whole fusetest, reload x3, 100x mount/umount/rmmod race, blacklist)
                             fsmod    host:fsmodtest.py (private XFS_FS=m build: xfs.ko autoload, EBUSY mounted/fd/mmap/detached, reload x3, blacklist, 200x mount/rmmod race, xfsro + xfsrecov under =m)
                             mt7921sim host:mt7921simtest.py (private CONFIG_MT7921=m build, mt7921.sim=1: /proc/net/wifi chip/rev/fw/MAC line, clean shutdown, re-probe; x86_64, aarch64 build only)
                             nvmod    host:nvmodtest.py alone (CONFIG_NVIDIA=m variant: kmodctl load nvidia = ENODEV without a GPU; with -device edu + nvrm.testdev Live, unload/reload x3, no leak; skipped without libnvrm.a)
                             kmodbuild host:kmodbuildtest.py (every loadable module builds and links against the kernel export table)
                             failevid  host:failevidtest.py (failing suites leave <out>/fail/<NN>-<name>/ evidence)
                             kerneltag host:kerneltagtest.py (the build tag is written after the link: every kernel file, uname -v, banner; one boot)
                             fastbuild host:fastbuildtest.py (host only: a second build compiles nothing and takes seconds; every kind of kernel input compiles the kernel again, nothing else does)
                             fastbuildfull host:fastbuildtest.py --full (the same with every program and the root image; build machines only)
                             twofolder host:twofoldertest.py (host only: leandros-install built from two folders is the same file)
                             stepaudit host:stepaudittest.py (Linux build machines: every build step under strace reads only what it declared as input)
                             regress2  second run beside regress: host:suitetest.py <suite> for the suites with a cmdline, RAM or devices of their own, timing suites
                             (runtests.py --where says for every suite which run has it: regress, alonenight, one with other kernel settings, or nobody's and why)
                             harness   host:harnesstest.py (line-buffering, auto -D on host tracing, quoted-command survival)
                             nvmeebs  host:nvmeebstest.py alone (Amazon EBS NVMe quirks via nvme.quirks=amzn: by-id links, writable root, 300 s stall cap)
                             stdev    host:stdevtest.py alone (two cloned f2fs mounts: distinct st_dev, cp -a works)
                             vkwl     host:vkwltest.py alone (x86_64 --venus: Vulkan swapchain on a Wayland surface into cosmic-comp, frame callbacks counted)
                             kvmqemuv2 host:kvmqemutest.py on a gic-version=2 outer machine (GICv2 vGIC, nested -M virt,gic-version=2)
                             kvmqemux86 host:kvmqemux86test.py alone (x86_64, CONFIG_KVM=y, nested SVM, network: apk QEMU `-accel kvm`, kernel-irqchip=split and =on (it boots with kvm.irqchip=on), boots an Alpine kernel in the guest)
                             kvmqemu  host:kvmqemutest.py alone (aarch64 TCG, CONFIG_KVM=y, network: apk QEMU `-accel kvm` boots an Alpine kernel in the guest)
                             kexecel2 host:kexecel2test.py alone (aarch64 TCG virtualization=on: EL2 stub kexec chains non-KVM<->KVM, incl. a Limine E2H-drop first boot (case L); needs BUILD_KVM_SIBLING=1 build)
                             el2boot  /bin/true + "[el] running at EL1" on a non-KVM kernel (aarch64 TCG, virtualization=on, Limine entry E2H=1 MMU on)
                             kvmvhe   host:kvmvhetest.py alone (aarch64 TCG, needs a CONFIG_KVM=y kernel: virtualization=on, Limine + direct, "[el] running at EL2 (VHE)")
                             kvmmte   kvmtest excmte and mteslots (aarch64 TCG, CONFIG_KVM=y kernel: virt,virtualization=on,mte=on + -cpu max: KVM_CAP_ARM_MTE guest tags, tag check fault, TCO)
                             kvmx86   kvmtest all on x86_64 (CONFIG_KVM=y, AMD SVM: nested `-cpu host,+svm` or TCG `-cpu max`; own VMM, userspace irqchip)
                             kvmx86opt the same with kvm.irqchip, kvm.tsc_scaling, kvm.smm and kvm.large_pages on; what cannot be tested fails (AMD host only)
                             kvmgen   host:kvmgentest.py alone (CONFIG_KVM=m kernel, farm: --kcfg kvmmod): the kvm module's hooks called from inside another module: no call of the module refused
                             kvmgate  meta: kvm + kvmv2 + kvmmte + kvmvhe, each in its own runtests process (they set process-wide env), up to
                                      --shards at once; needs a CONFIG_KVM=y build (farm: fleet run <sha> --kcfg kvm)
                                      --list boots nothing; not applicable (skip) off aarch64 and with KVM as a module
                             kexecsteal host:kexecstealtest.py alone (x86_64 KVM: pv steal/kvmclock records disarmed across a 3-hop kexec chain)
                             kexectryboot host:kexectrybootest.py alone (a kexec'd kernel ignores an inherited leandros.tryboot=1; --reuse-cmdline drops it)
                             kexecacpi host:kexecacpitest.py alone (x86_64: ACPI tables in Reserved RAM > 2 GiB after kexec, own boot)
                             autologin (host:autologintest.py: greetd autologin off by default, on for a renamed account, logout returns to the greeter) | audio-session|ffaudio|video|clickmove|ccterm|bttest|udevhot|gpuev|minimize|notifpanel|seatdesk|lockscreen|coreutils  host:virglsessiontest.py <name> (virgl COSMIC session suites, own boot; coreutils = brush guest; `virgl` = the first four)
                             busdact  busd activation contract, no portal (slow service waited for, exit -> Spawn.ChildExited, never claims -> TimedOut at 120 s); ~2.5 min
                             lockbus  the buses behind the lock screen: whose signals the fprint relay acts on and its limits, unlock calls refused to a sandboxed caller, services keep their names; a fingerprint login on the system bus (stand-in service); no GPU, seconds
                             portalshot host:portalshottest.py alone (live COSMIC session: portal Screenshot returns response 0 and a non-empty PNG)
                             portalloop host:portallooptest.py alone (live COSMIC session: the portal is started again and again, dump on a hang; by hand)
                             stoplock host:stoplocktest.py alone (reboot / power-off / kexec / panic / kernel fault while a stopped CPU holds the GPU, console and heap locks)
                             keptlog  host:stoplocktest.py --only keptlog alone (klog.keep=1: panic and shutdown text in the next boot after a reset)
                             resetlog host:stoplocktest.py --only resetlog alone (ramlog=: the last lines of a shutdown in the next boot)
                             irqpanic host:irqpanictest.py alone (ktest=irqpanic lockdep=strict: panic from IRQ context reaches the console; opt-in)
                             sleepstress host:sleepstresstest.py alone (ktest=sleepstress: timed sleepers never stall; opt-in)
                             ksyncsleep host:ksyncsleeptest.py alone (ktest=ksyncsleep: IRQ-driven waits made under a spin::Mutex complete; opt-in)
                             mkwrite  host:mkwritetest.py alone (ktest=mkwrite: the sleeping page_mkwrite protocol of shared file mappings; opt-in)
                             lockdep  host:lockdeptest.py alone (ktest=lockdep lockdep=1: the lock order checker finds its planted faults; opt-in)
                             lateflush host:lateflushtest.py alone (ktest=lateflush: pages behind a late TLB flush are collected before memory is refused; opt-in)
                             homewake host:homewaketest.py alone (ktest=homewake: a task woken on its own busy CPU waits a slice, not its whole lead; opt-in)
                             pctrunc  host:pctrunctest.py alone (ktest=pctrunc: page-cache truncate against fills in flight and stale sizes; opt-in)
                             kstackguard host:kstackguardtest.py alone (ktest=kstackguard: guarded kernel stacks; opt-in)
                             vheap    host:vheaptest.py alone (ktest=vheap: heap blocks made of scattered pages; opt-in)
                             kvalow   host:kvalowtest.py alone (ktest=kvalow: kva page tables under memory pressure with an unmap parked; opt-in)
                             gpulock  host:gpulocktest.py alone (ktest=gpulock: a console print under the virtio-gpu lock returns, also from another module; opt-in)
                             vmatable host:vmatabletest.py alone (ktest=vmatable: the VMA table and its index against a page model; opt-in)
                             tlbpark  host:tlbparktest.py alone (ktest=tlbpark: kernel stacks behind a late TLB flush stay visible and bounded; opt-in)
                             tlbirepeat host:tlbirepeattest.py alone (ktest=tlbirepeat, aarch64: unmap tests with the repeated TLBI + DSB forced on; opt-in)
                             execroot /bin/killmt 5 exec_root (page tables a CPU has loaded while execve changes the address space)
                             a64root0 fork, exec, ptrace, futex, memory and wakeup tests with a64.zeroroot=0 (aarch64: a return to user space writes the user root if its frame names another; 1 is the default)
                             a64asid  the same with a64.asid=1 (aarch64: user pages not global, dispatch flushes one ASID)
                             userroot host:userroottest.py 0, 1 and asid, a64root0, a64asid, /bin/killmt 5 exec_root (ktest=userroot, aarch64: which user root a CPU holds)
                             kmodload host:kmodloadtest.py alone (ktest=kmodload: the module loader: sections, W^X, threads, refused images, failed init; opt-in)
                             kmodflush host:kmodflushtest.py alone (ktest=kmodflush: module window unmap from a process root flushes every CPU; opt-in)
                             tlback   host:tlbacktest.py alone (ktest=tlback: the TLB-flush ack runs with IRQs masked; opt-in)
                             kstackrace host:kstackracetest.py alone (ktest=kstackrace: concurrent kstack allocs into fresh 2 MiB regions; opt-in)
                             stackoverflow host:stackoverflowtest.py alone (ktest=stackoverflow: deliberate overflow must print the guard report; opt-in)
                             ktestwq  host:workqueuetest.py and, on x86_64, host:msrcalltest.py (ktest=workqueue, ktest=msrcall, a boot each; by hand)
                             epollracerep twenty times /bin/epolltest race in one boot (by hand)
                             epolloncerep twenty times /bin/epolltest once in one boot (by hand)
                             sockacceptrep ten times /bin/sockrace -c accept in one boot (by hand)
                             corerep  five times /bin/proctest core in one boot (by hand)
                             kmodkapi host:kmodkapitest.py alone (kernel ktest=kmodkapi module-API self test)
                             ahci     host:ahcitest.py and host:s3guesttest.py ... ahci (SATA disks behind AHCI: data, root with kexec, polled, errors, timeouts, failed flush, changed disc, S3; --kcfg ahci or ahcimod)
                             ps2led   host:ps2ledtest.py alone (x86_64: lock LEDs of a PS/2 keyboard)
                             ahciinst host:ahciinsttest.py alone (scripts/installer-test.sh onto a SATA disk; --kcfg ahci or ahcimod, by hand, slow)
                             instsetup host:instsetuptest.py alone (installer-setup-test.sh on nvme: --user/--timezone/--keymap/--lock-root install, opt-in, slow)
                             piinstall host:piinstalltest.py alone (leandros-install the way of a Raspberry Pi 5: from a stick laid out for the board to an empty USB disk, whose root is then started; aarch64 only, slow)
                             rawwrite host:rawwritetest.py alone (raw block-node write MB/s floors, aligned + unaligned head/tail, extra virtio-blk + NVMe disk, data exact)
                             dbreinstall host:dbreinstalltest.py alone (dualboot-reinstall-test.sh: --mode dualboot --reinstall on the 60 GiB fixture, opt-in, slow; x86_64 only, needs the fixture)
                             dbwindows host:dbwindowstest.py alone (dualboot-windows-test.sh: --mode dualboot --windows next to a made-up Windows disk, opt-in, slow)
                             guiwalk  host:ports/leandros-installer/test/guiwalk.py alone (installer GUI setup pages, GPU session, opt-in)
                             instgui  /bin/leandros-installer --self-test-setup alone (the pages' logic and the exact arguments for the backend, no display)
                             cmdline  host:cmdlinetest.py alone (>1500-byte kernel command line: the last knob reaches /proc/cmdline; over-long line warns)
                             rootstrict host:rootstricttest.py alone (named root= on a USB stick never falls back to vdb; rootwait, root.fail=reboot, hot-add, two sticks)
                             textroot host:textroottest.py alone (the root of the text-only Raspberry Pi 5 card in QEMU: login, first password, every library, services, apk)
                             rootpick host:rootpicktest.py alone (extra modern virtio disk ahead: root still found by LABEL)
                             net-e2e  netctltest + nmtest (mock, full and --ro) + host:nmrealtest.py
                                      (the NM shim on the real /dev/netctl + wifi_sim stack, own boot)
                                      + host:netroamtest.py (Wi-Fi roaming between two subnets, own boot) + host:netflaptest.py
                                      + host:netidletest.py (idle net-daemon passes < 10/s)
                                      + host:inloadtest.py (hostfwd connects under bulk load and an unpumped held serial)
                                      + host:udppeertest.py (udptest peer: fragments, ICMP errors, IGMP, broadcast)
                             netroam  host:netroamtest.py alone
                             ec2init  host:ec2inittest.py alone (ec2init vs a fake IMDSv2 behind a slirp guestfwd)
                             a64its   host:a64itstest.py alone (aarch64 GICv3 ITS: virtio-net + NVMe on MSI-X LPIs, /proc/interrupts, gic.its=0 fallback)
                             nichop   host:udppeertest.py --nichop alone (answers of a published port leave by the NIC they came in on)
                             udppeer  host:udppeertest.py alone (udptest peer vs a raw-frame host peer on a 2nd NIC)
                             v6inject host:v6injecttest.py alone (host-injected RA MTU option + DAD claims on a 2nd NIC)
                             svc      runit service tree: sshd under runsvdir restarts within 6 s of SIGKILL, a crash-looping service is rate-limited; dnsmasq, chronyd and tailscaled are off after a boot and start and stop through sv
                             sysbus   system D-Bus (dbus-daemon under runit): dbus-send round-trips, activation as a non-root user, policy denials
                             ssh      host:sshsmoke.py (the guest sshd from the host's ssh client)
                             sshfull  host:sshsmoke.py --full (keys, sftp/scp, git over ssh/https)
                             straysweep host:straysweeptest.py (greetd exit spares detached ssh jobs; implies --virgl: greetd needs a GL renderer)
                             oldgreetd host:oldgreetdtest.py (a session of a greetd that writes no login id keeps its keyboard when somebody logs in over ssh; needs a boot without a greeter)
                             memguard host:memguardtest.py (the memory guard kills the largest program of a remote login; implies --virgl)
                             pkauth   leandros-sysbus pk-auth-test alone (the password question of package changes)
                             pktest   leandros-sysbus pk-test alone (PackageKit facade: install/remove htop over the network)
                             net      /bin/nettest alone
                             unixsock /bin/scmtest and /bin/scmtest bind (AF_UNIX state checks)
                             peercred /bin/scmtest and /bin/scmtest cred (SO_PEERCRED, getsockopt lengths)
                             udp      /bin/udptest alone
                             tcpresv  /bin/tcpresv alone (large TCP send/recv, peek, close/RST stress)
                             vfs      /bin/vfstest alone (flock, POSIX + OFD byte-range locks, renames, perms)
                             pollnarrow host:pollnarrowtest.py alone
                             listentag host:listentagtest.py alone
                             vfstag   host:vfstagtest.py alone
                             nettag2  host:nettag2test.py alone
                             kparks   host:kparkstest.py alone
                             podpasta host:podpastatest.py alone (rootless podman on pasta: echo, host wget, -p port-forward, dns, churn, no leaks)
                             podsmoke host:podsmoketest.py alone (root podman run --rm alpine echo hi; skips without the alpine image)
                             podovl   host:podovltest.py alone (podman --storage-driver overlay, root and rootless: native mount, writes, commit, no leaks)
                             podovlsuite host:podovlsuitetest.py alone (podsmoke, podpause, podbridge and podpasta with overlay as podman's default storage)
                             libfuse  host:libfusetest.py (fuse-overlayfs of the image)
                             sshfs    host:libfusetest.py sshfs (installs sshfs from the package server: needs the network)
                             podbridge host:podbridgetest.py alone (root podman default bridge: echo, host/bridge wget, dns, 20x churn, no leaks)
                             podpause host:podpausetest.py alone (podman pause/unpause freezes and resumes a container)
                             drm      /bin/drmsmoke
                             gpugl    /bin/gpuprobe gl (boots with virgl where the host has a GPU renderer, else "not applicable")
                             fsspeed  /bin/ec2bench speed on /tmp and /home (file-system rows of a `fleet perf` speed test)
                             selfhostpre the start of the in-guest builds and tests: an Alpine chroot with gcc, aarch64 QEMU with split-wx (network)
                           no commands and no --suite = regress
  --list                   print the expanded command list (one per line, after --only/--skip) and exit; boots nothing
  --only FILE              keep only the commands listed in FILE (one exact command per line, `#` comments ok), after suite expansion
  --skip FILE              drop the commands listed in FILE (same format). Suite environment (cmdline knobs) stays that of the
                           named suites, so a regress split into --only/--skip halves runs every command exactly once
  --repeat N               boot N times, run the whole list each time
  A command `host:<script> [args]` runs that script of this directory on the
  host instead of in the guest (FAIL lines and exit status as for guest ones).
  --timeout S              per-command timeout in seconds, before scaling
                           (default 300)
  --mode M                 driver.py start mode (uefi, uefi-tcg, ...)
  --keep                   leave QEMU running after the last boot
  --shards K               split the command list over K concurrent runs (longest first, by the
                           durations recorded in $RUNTESTS_DURATIONS, default
                           ~/.cache/leandros/runtests-durations-<arch>.json), each with its own VM, run id
                           (<id>-s<N>) and reflink copy of the images, then merge: the same `=== ` lines and
                           the same summary (every command still runs, overall PASS only if every shard passes)

Waits scale with the accelerator (driver.wait_scale: x3 on TCG, x1 on HVF/KVM;
LEANDROS_WAIT_SCALE overrides).

Output: $FFSESSION_OUT (default /tmp/ffsession)/tests-<tag>/
  run-<i>/results.txt (every command's output), run-<i>/serial.log (what the
  driver read), run-<i>/serial-full.log (everything, from QEMU's logfile),
  summary.json. One line per command on stdout:
  `=== <cmd>: RC=<n> [<status>, <secs>s] fails=<k>`, then a summary.
  A failed command is retried once at once (RUNTESTS_RETRY_FAILED=N, default 1, 0 = off). A pass on retry is a
  FLAKE: the line reads `RC=0 [ok, <s>s] fails=0 flake=1/2`, the verdict stays PASS, and a row is appended to the
  ledger RUNTESTS_FLAKE_LEDGER (default /data/bq-logs/flake-ledger.tsv: date, suite, arch, ref, tries).
  A failed attempt leaves no fail/ evidence of its own: a pass on retry leaves only the ledger row; if the last attempt
  fails too, its single fail/<NN>-<name>/ dir holds attempts-tail.txt (the earlier attempts' last 60 lines).
  Commands in NO_RETRY (fpostest, sockrace, f2fsdiotest) are never retried: one failed attempt is the verdict.
  RUNTESTS_FORCE_FAIL_ONCE=<regex> (tests only) fails the first attempt of matching commands.
Exit status 0 iff every command returned 0 with a known status.
LEANDROS_RUN_ID defaults to "runtests" (scopes driver.py's sockets/logs).
"""
import ast
import collections
import contextlib
import ctypes
import functools
import json
import platform
import os
import re
import shutil
import glob
import signal
import subprocess
import sys
import tempfile
import time

os.environ.setdefault("LEANDROS_RUN_ID", "runtests")
# The disks are copies that end with the run. A guest's fsync waited for the host's disk before: on test machines with an
# SD card one flush took up to 60 s and more while other jobs wrote there, and logins, boots and timing checks failed.
os.environ.setdefault("LEANDROS_DISK_CACHE", "unsafe")
def pick_hostfwd_port(salt=""):
    """A host port for an auto-picked hostfwd rule. Below the ephemeral range
    (32768+, where outgoing connections and other QEMU forwards land), starting
    at a slot/run-specific offset so concurrent runs rarely probe the same port,
    and bind-checked on 127.0.0.1."""
    import hashlib
    import socket as _s
    key = f"{os.path.realpath(os.environ.get('REPO', os.getcwd()))}|{os.environ.get('LEANDROS_RUN_ID', '')}|{salt}"
    base = int.from_bytes(hashlib.sha256(key.encode()).digest()[:4], "big") % 12000
    for i in range(12000):
        port = 20000 + (base + i) % 12000
        sk = _s.socket()
        try:
            sk.bind(("127.0.0.1", port))
            return port
        except OSError:
            pass
        finally:
            sk.close()
    raise RuntimeError("no free hostfwd port")


AUTO_HOSTFWD = ("LEANDROS_HOSTFWD", "PODBRIDGE_HOSTFWD_PORT", "RUNTESTS_AUTO_HOSTFWD")


def set_auto_hostfwd(salt=""):
    hp = pick_hostfwd_port(salt)
    os.environ["PODBRIDGE_HOSTFWD_PORT"] = str(hp)
    os.environ["LEANDROS_HOSTFWD"] = f"tcp:127.0.0.1:{hp}-:18081"
    os.environ["RUNTESTS_AUTO_HOSTFWD"] = "1"


def forward_for(cmds):
    """podbridgetest publish_ext reaches the guest through a port of the host, which is fixed when the VM starts: one unique per
    run (a fixed one made concurrent runs collide). By the commands themselves: a suite or a list in a file names them too."""
    if any(c.startswith(("host:podbridgetest.py", "host:podovlsuitetest.py")) for c in cmds) and "LEANDROS_HOSTFWD" not in os.environ:
        set_auto_hostfwd()


HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = os.path.join(HERE, "driver.py")
sys.path.insert(0, HERE)
os.chdir(REPO)
import driver  # noqa: E402
import imgclone  # noqa: E402
import suitetest  # noqa: E402


def alone(suite):
    """The host test that runs `suite` in a VM of its own. Which script says whether only one architecture has it."""
    return "host:" + {"x86_64": "suitex86.py", "aarch64": "suitea64.py"}.get(suitetest.ONLY.get(suite), "suitetest.py") + " " + suite

LONGLINE_CHECK = (
    "__n=0; "
    + "".join(f"__n=$((__n+1)); test {i} = {i} && : pad-pad-pad-pad-pad-pad; " for i in range(80))
    + "echo \"longline: $__n steps: PASS\"; test $__n = 80"
)

# lane ffreq: libavcodec family present on both arches (.62 on x86_64; .63 on aarch64, Firefox loads it); on aarch64 it is the rpi-ffmpeg9-libs APK (leandros repo)
# (FFmpeg 9.1 + V4L2 Request HEVC hwaccel): the ffmpeg CLI loads it, has the hevc_v4l2request hwaccel (device type drm) and the hevc/sand pieces, and decodes.
FFREQ_CHECK = (
    "__f=0; t() { eval \"$2\" >/dev/null 2>&1 && echo \"ffreq: $1: PASS\" || { echo \"ffreq: $1: FAIL\"; __f=1; }; }; "
    "if [ \"$(uname -m)\" = aarch64 ]; then "
    "t libs 'test -e /usr/lib/libavcodec.so.63 && test -e /usr/lib/libavutil.so.61 && test -e /usr/lib/libswresample.so.7'; "
    "else t libs 'test -e /usr/lib/libavcodec.so.62 && test -e /usr/lib/libavutil.so.60 && test -e /usr/lib/libswresample.so.6'; fi; "
    "t apk_repo 'grep -qx https://forain.github.io/leandros-apk/edge/leandros /etc/apk/repositories && test -s /etc/apk/keys/leandros-apk-20261201.rsa.pub'; "
    "if [ \"$(uname -m)\" = aarch64 ]; then "
    "t apkdb_libs 'grep -qx P:rpi-ffmpeg9-libs /lib/apk/db/installed && grep -qx P:rpi-ffmpeg9-tools /lib/apk/db/installed'; "
    "t ffmpeg_version '/usr/bin/ffmpeg -hide_banner -version | grep -q \"^ffmpeg version\"'; "
    "t hwaccel_drm '/usr/bin/ffmpeg -hide_banner -hwaccels | grep -qx drm'; "
    "t hevc_v4l2request 'grep -q hevc_v4l2request /usr/lib/libavcodec.so.63'; "
    "t hevc_v4l2m2m '/usr/bin/ffmpeg -hide_banner -decoders | grep -q hevc_v4l2m2m'; "
    "t hevc_decoder '/usr/bin/ffmpeg -hide_banner -decoders | grep -q \" hevc \"'; "
    "t sand_unsand '/usr/bin/ffmpeg -hide_banner -filters | grep -q unsand'; "
    "t sw_decode '/usr/bin/ffmpeg -nostdin -v error -i /usr/share/sounds/leandros/clip-mpeg4-vorbis.mkv -f null -'; "
    "fi; test $__f = 0"
)

# The first minutes of the two long jobs that run inside LeandrOS (docs/development/selfhost.md and farmvm.md), in an
# ordinary guest: the Alpine build chroot of the self-host build is made and its gcc compiles a program; the packaged
# aarch64 QEMU, with the tools of qemuhost-shard.sh, is refused its write-and-execute code buffer (W^X) and starts with
# the two mappings of split-wx. Needs the network (apk). `timeout` ending a QEMU that has nothing to boot is status 124.
_SHP_T = ("__f=0; t() { __o=$(eval \"$2\" 2>&1) && echo \"selfhostpre: $1: PASS\" || "
          "{ echo \"selfhostpre: $1: FAIL: $(echo $__o | tail -c 600)\"; __f=1; }; }; ")
_SHP_QEMU = "timeout 30 qemu-system-aarch64 -M virt -cpu max -display none -monitor none -serial none -nic none"
SELFHOSTPRE_CHECKS = [
    _SHP_T + "k=/var/tmp/sk; "
    "t chroot 'alpine-sysroot $k busybox curl tar xz gcc musl-dev ca-certificates'; "
    "t mounts 'mkdir -p $k/proc $k/dev $k/tmp && mount -t proc proc $k/proc && mount --bind /dev $k/dev'; "
    "t self_exe 'chroot $k /bin/busybox readlink /proc/self/exe'; "
    "printf 'int main(void) { return 0; }\\n' > $k/tmp/a.c; "
    "t gcc 'chroot $k /usr/bin/env -i PATH=/usr/bin:/bin /bin/sh -c \"gcc -o /tmp/a /tmp/a.c && /tmp/a\"'; "
    "t cpus 'test $(nproc) -ge 1'; "
    "umount $k/dev; umount $k/proc; rm -rf $k; test $__f = 0",
    _SHP_T + "apk update >/dev/null 2>&1; "
    # apk reports files that leandros-base already ships and installs the rest: the tools are what counts
    "apk add bash coreutils flock procps-ng zstd python3 rsync tar qemu-system-aarch64 qemu-img git mtools "
    "qemu-hw-display-virtio-gpu qemu-hw-display-virtio-gpu-pci qemu-hw-usb-host 2>&1 | tail -n 3; "
    "t tools 'for c in python3 qemu-system-aarch64 flock timeout pgrep zstd bash rsync tar git mcopy; do command -v $c || exit 1; done'; "
    "t python 'python3 -c \"import json, subprocess\"'; "
    "t wx_refused 'o=$(" + _SHP_QEMU + " -accel tcg 2>&1); r=$?; echo \"$r $o\"; test $r != 124 && echo \"$o\" | grep -qi mprotect'; "
    "t split_wx '" + _SHP_QEMU + " -accel tcg,split-wx=on; r=$?; echo $r; test $r = 124'; "
    "test $__f = 0",
]

# lane apke2fs: e2fsprogs-leandros (APK from the leandros repo: Alpine e2fsprogs + undo-durable/guard/e2undo-crash patches) is the e2fsprogs in the image
E2FS_CHECK = (
    "__f=0; t() { __o=$(eval \"$2\" 2>&1) && echo \"e2fs: $1: PASS\" || { echo \"e2fs: $1: FAIL: $(echo $__o | tail -c 300)\"; __f=1; }; }; "
    "t apkdb 'for p in e2fsprogs-leandros e2fsprogs-leandros-libs e2fsprogs-leandros-extra; do grep -qx P:$p /lib/apk/db/installed || exit 1; done; ! grep -qx P:e2fsprogs /lib/apk/db/installed'; "
    "t bin_names 'for n in mke2fs mkfs.ext4 e2fsck fsck.ext4 resize2fs dumpe2fs e2undo; do command -v $n || exit 1; done'; "
    "t patched_undo 'grep -q E2UNDO_CRASH /usr/sbin/e2undo'; "
    "rm -f /tmp/e2.img /tmp/e2.undo; "
    "t mkfs 'dd if=/dev/zero of=/tmp/e2.img bs=1M count=64 && mkfs.ext4 -q -F /tmp/e2.img'; "
    "__b=$(dumpe2fs -h /tmp/e2.img 2>/dev/null | grep '^Block count'); "
    "t fsck 'e2fsck -fn /tmp/e2.img'; "
    "t resize_undo 'resize2fs -z /tmp/e2.undo /tmp/e2.img 40M'; "
    "t fsck_shrunk 'e2fsck -fn /tmp/e2.img'; "
    "t e2undo_run 'e2undo /tmp/e2.undo /tmp/e2.img'; "
    "t fsck_restored 'e2fsck -fn /tmp/e2.img'; "
    "t size_restored 'dumpe2fs -h /tmp/e2.img 2>/dev/null | grep -qx \"$__b\"'; "
    "rm -f /tmp/e2.img /tmp/e2.undo; test $__f = 0"
)

# lane cosmicapkfix: the apk-based COSMIC set. icons: every Icon= of a packaged .desktop resolves through an indexed theme;
# machine-id: created by the dbus service at boot, same copy under /var/lib/dbus; upgrade: `apk upgrade --simulate` against the
# live repos leaves our packages alone; reinstall: every package owning a path the image keeps as its own (_ours_win in
# mkfs-f2fs-populated.py) can be reinstalled (apk fix --reinstall) without "trying to overwrite ... owned by leandros-base";
# audit: `apk audit` does not report hard links, files with capabilities and unix_chkpwd of the image as changed;
# pam_reinstall: an upgrade of linux-pam-leandros leaves unix_chkpwd setuid root (nothing to check without that package);
# setup: Initial Setup does not autostart, the geoclue user exists. Needs network (apk).
# The image has no sed, awk, cmp or getent: only brush built-ins, grep, tr, head, tail and cat here.
_CA_TESTS = (
    ("icons", r"""dirs=; for x in /usr/share/icons/*/index.theme; do th=${x%/index.theme}; for k in Directories ScaledDirectories; do l=$(grep -m 1 "^$k=" $x | tr -d '\r'); for sd in $(echo "${l#*=}" | tr , ' '); do [ -d $th/$sd ] && dirs="$dirs $th/$sd"; done; done; done; n=0; c=0; for d in /usr/share/applications/*.desktop; do grep -q '^NoDisplay=true' $d && continue; i=$(grep -m 1 '^Icon=' $d); i=${i#Icon=}; [ -n "$i" ] || continue; c=$((c+1)); case $i in /*) [ -e $i ] || { echo MISS $i; n=1; }; continue;; esac; f=0; for sd in $dirs /usr/share/pixmaps; do for e in svg png xpm; do [ -e $sd/$i.$e ] && { f=1; break 2; }; done; done; [ $f = 1 ] || { echo MISS $i; n=1; }; done; echo "$c icons checked"; test $n = 0 && test $c -ge 10"""),
    ("machine_id", r"""m=$(cat /etc/machine-id); echo "$m" | grep -Eq '^[0-9a-f]{32}$' && [ "$m" = "$(cat /var/lib/dbus/machine-id)" ]"""),
    ("hicolor_index", r"""test -s /usr/share/icons/hicolor/index.theme"""),
    ("upgrade_sim", r"""apk update >/dev/null 2>&1; o=$(apk upgrade --simulate 2>&1); echo "$o" | tail -n 3; ! echo "$o" | grep -E '(Upgrading|Installing|Replacing|Purging) (xdg-desktop-portal-leandros|mesa-leandros|cosmic-[a-z-]+-leandros|e2fsprogs-leandros|linux-pam-leandros|gvfs-leandros|rpi-ffmpeg|libfprint-validity)'"""),
    ("audit", r"""o=$(apk audit 2>&1); r=$?; echo "$o" | tail -n 3; test $r = 0 && ! echo "$o" | grep -E '^[A-Za-z+-]+ (usr/share/zoneinfo/|(usr/)?bin/new[ug]idmap|usr/sbin/unix_chkpwd)'"""),
    ("pam_reinstall", r"""if apk info -e linux-pam-leandros >/dev/null; then apk fix --reinstall linux-pam-leandros && [ -u /usr/sbin/unix_chkpwd ] && [ -O /usr/sbin/unix_chkpwd ]; else echo "linux-pam-leandros is not in this image"; fi"""),
    ("portal_version", r"""grep -A1 '^P:xdg-desktop-portal-leandros$' /lib/apk/db/installed | grep -q '^V:1.22.1-'"""),
    ("reinstall", r"""n=0; for p in cosmic-session xdg-desktop-portal-leandros dbus cosmic-panel cosmic-initial-setup at-spi2-core iso-codes; do o=$(apk fix --reinstall $p 2>&1); r=$?; if [ $r != 0 ] || ! echo "$o" | grep -q "Reinstalling $p " || echo "$o" | grep -q 'trying to overwrite'; then echo "$p rc=$r: $(echo "$o" | grep -E '^(ERROR|WARNING)'; echo "$o" | tail -n 3)"; n=1; fi; done; [ $n = 0 ] || echo "marked broken: $(awk '/^P:/ {p = substr($0, 3)} /^f:.*[fs]/ {print p}' /lib/apk/db/installed)"; test $n = 0"""),
    ("setup", r"""grep -q '^geoclue:' /etc/passwd && grep -q '^geoclue:' /etc/group"""),
    # the default wallpaper of each of the three settings names an installed picture (the first data directory that has the
    # component's v1 counts, as for cosmic-config)
    ("wallpaper", r"""for c in CosmicBackground CosmicBackground.Dark CosmicBackground.Light; do f=; for d in /usr/local/share /usr/share; do [ -d $d/cosmic/com.system76.$c/v1 ] && { f=$d/cosmic/com.system76.$c/v1/all; break; }; done; p=$(grep -o 'Path("[^"]*")' "$f"); p=${p#*\"}; p=${p%\"*}; [ -f "$p" ] || { echo "$c: $f names '$p', which is not there"; exit 1; }; done"""),
    ("initial_setup_closed", r"""grep -q '^Hidden=true' /etc/xdg/autostart/com.system76.CosmicInitialSetup.desktop"""),
)
import shlex as _shlex
COSMICAPK_CHECK = ("__f=0; t() { __o=$(eval \"$2\" 2>&1) && echo \"cosmicapk: $1: PASS\" || { echo \"cosmicapk: $1: FAIL: $(echo $__o | tail -c 2000)\"; __f=1; }; }; "
                   + " ".join(f"t {n} {_shlex.quote(c)};" for n, c in _CA_TESTS) + " test $__f = 0")

# Frosted glass (blur) of COSMIC: off by default on the Raspberry Pi 5 (renderer path v3d), on on every other machine, and the
# user's own value wins on both. Sources the real /bin/gpu-env with a given renderer path, then looks a key up as cosmic-config
# does: the user's file, else the FIRST data directory that has <component>/v2 (and only that one). `whole`: the Pi's copy has
# every key of the package. `upgrade`: the package's files still say true, the next boot makes the copy again.
_FR_TESTS = (
    ("other_on", "for r in virgl zink iris software; do env_ $r; all true || exit 1; done; case $XDG_DATA_DIRS in *leandros-cosmic*) exit 1;; esac"),
    ("pi_off", "env_ v3d; all false"),
    ("pi_nested", "env_ v3d; o=$XDG_DATA_DIRS; . /bin/gpu-env; [ \"$XDG_DATA_DIRS\" = \"$o\" ] && all false"),
    ("pi_user_on", "env_ v3d; user true; . /bin/gpu-env; all true"),
    ("other_user_off", "env_ virgl; user false; all false"),
    ("whole", "for c in $C; do n=0; for f in /usr/share/cosmic/$c/v2/*; do n=$((n+1)); k=${f##*/}; "
              "case $k in frosted_windows|frosted_panel|frosted_applets|frosted_system_interface) continue;; esac; "
              "[ \"$(cat $f)\" = \"$(cat $D/cosmic/$c/v2/$k)\" ] || { echo $c $k; exit 1; }; done; [ $n -gt 20 ] || exit 1; done"),
    ("upgrade", "for c in $C; do for k in $K; do [ \"$(cat /usr/share/cosmic/$c/v2/frosted_$k)\" = true ] || exit 1; done; done; "
                "rm -rf $D; env_ v3d; all false"),
    ("readable", "[ \"$(stat -c '%u %a' $D/cosmic/com.system76.CosmicTheme.Dark/v2)\" = '0 755' ] && [ -z \"$(ls -d $D.* 2>/dev/null)\" ]"),
)
FROSTED_CHECK = (
    "__f=0; D=/run/leandros-cosmic; H=/tmp/frosted.$$; K='windows panel applets system_interface'; "
    "C='com.system76.CosmicTheme.Dark com.system76.CosmicTheme.Light com.system76.CosmicTheme.Dark.Builder com.system76.CosmicTheme.Light.Builder'; "
    "had=0; [ -d $D ] && had=1; "
    "env_() { XDG_DATA_DIRS=/usr/local/share:/usr/share; LEANDROS_RENDERER_DECIDED=1; LEANDROS_RENDERER_PATH=$1; . /bin/gpu-env; }; "
    "user() { for c in $C; do mkdir -p $H/cosmic/$c/v2; for k in $K; do echo $1 > $H/cosmic/$c/v2/frosted_$k; done; done; }; "
    "look() { if [ -e $H/cosmic/$1/v2/$2 ]; then cat $H/cosmic/$1/v2/$2; return; fi; "
    "for d in $(echo $XDG_DATA_DIRS | tr : ' '); do if [ -d $d/cosmic/$1/v2 ]; then cat $d/cosmic/$1/v2/$2; return; fi; done; }; "
    "all() { for c in $C; do for k in $K; do v=$(look $c frosted_$k); [ \"$v\" = $1 ] || { echo \"$c frosted_$k='$v', not $1\"; return 1; }; done; done; }; "
    "t() { rm -rf $H; __o=$(eval \"$2\" 2>&1) && echo \"frosted: $1: PASS\" || { echo \"frosted: $1: FAIL: $(echo $__o | tail -c 300)\"; __f=1; }; }; "
    + " ".join(f"t {n} {_shlex.quote(c)};" for n, c in _FR_TESTS) + " rm -rf $H; [ $had = 1 ] || rm -rf $D; test $__f = 0")

# lane svc: runit (runsvdir started by init) supervises /etc/service. sshd is up under it; SIGKILL on its supervised pid
# brings a new one within SVC_N seconds; a service that exits at once is restarted at most about once a second
# (runsv's own pause), not in a tight loop. The throw-away services live in /etc/service/svctest-* and are removed again.
SVC_CHECK = (
    "__f=0; D=/etc/service; t() { eval \"$2\" >/dev/null 2>&1 && echo \"svc: $1: PASS\" || { echo \"svc: $1: FAIL\"; __f=1; }; }; "
    "wup() { __i=0; while [ $__i -lt $2 ]; do sv status $D/$1 2>/dev/null | grep -q '^run:' && return 0; sleep 1; __i=$((__i+1)); done; return 1; }; "
    "t runsvdir 'grep -lx runsvdir /proc/[0-9]*/comm'; "
    "t sshd_up 'wup sshd 20'; "
    "old=$(cat $D/sshd/supervise/pid 2>/dev/null); "
    "t sshd_pid 'test -n \"$old\" && test -d /proc/$old'; "
    "kill -9 $old 2>/dev/null; __r=0; __i=0; new=; "
    "while [ $__i -lt 6 ]; do sleep 1; __i=$((__i+1)); new=$(cat $D/sshd/supervise/pid 2>/dev/null); "
    "if [ -n \"$new\" ] && [ \"$new\" != \"$old\" ] && [ -d /proc/$new ]; then __r=1; break; fi; done; "
    "t sshd_restart_within_6s 'test $__r = 1'; echo \"svc: sshd restarted after ${__i}s (pid $old -> $new)\"; "
    "t sshd_listening 'wup sshd 5'; "
    # Daemons that init hands over to runit: up, and started once (not by init as well).
    "t utmpd_up 'wup utmpd 10'; t utmpd_once 'test $(grep -lx utmpd /proc/[0-9]*/comm | wc -l) = 1'; "
    "t bthid_up 'grep -qwE \"bt=0|bthid=0\" /proc/cmdline || wup bthid 10'; "
    "t netctl_watch_up 'test ! -e /dev/netctl || wup netctl-watch 10'; "
    "rm -rf $D/svctest-flap; rm -f $D/svctest-flap/starts; mkdir -p $D/svctest-flap; "
    "printf '#!/bin/sh\\necho x >> /etc/service/svctest-flap/starts\\nexit 1\\n' > $D/svctest-flap/run; chmod 755 $D/svctest-flap/run; "
    "__i=0; while [ $__i -lt 12 ] && [ ! -s $D/svctest-flap/starts ]; do sleep 1; __i=$((__i+1)); done; "
    "t flap_started 'test -s $D/svctest-flap/starts'; sleep 10; n=$(wc -l < $D/svctest-flap/starts 2>/dev/null); echo \"svc: crash loop: $n starts in ~10 s\"; "
    "t flap_restarted 'test ${n:-0} -ge 3'; t flap_rate_limited 'test ${n:-0} -le 14'; "
    "sv force-exit $D/svctest-flap >/dev/null 2>&1; rm -rf $D/svctest-flap $D/svctest-flap/starts; "
    "test $__f = 0"
)
# dnsmasq, chrony and tailscale are in every image and off: after a boot no process, no port, nothing written, resolv.conf not
# theirs. Then each starts and stops through sv, with a configuration that reaches nobody: chronyd without a time source (the
# clock stays), dnsmasq on 127.0.0.1:5354, tailscaled without a login. Run it before anything else has started them.
_NETSVC = (("chronyd", "chronyc -n tracking"),
           ("dnsmasq", "grep -q ' 0100007F:14EA ' /proc/net/udp"),
           ("tailscaled", "tailscale status --json | grep -q NeedsLogin"))
NETSVC_CHECK = (
    "__f=0; D=/etc/service; t() { eval \"$2\" >/dev/null 2>&1 && echo \"netsvc: $1: PASS\" || { echo \"netsvc: $1: FAIL\"; __f=1; }; }; "
    "w() { __i=0; while [ $__i -lt 30 ]; do eval \"$1\" >/dev/null 2>&1 && return 0; sleep 1; __i=$((__i+1)); done; return 1; }; "
    "on() { grep -qx $1 /proc/[0-9]*/comm; }; "
    "t runsvdir \"w 'sv status $D/sshd | grep -q ^run:'\"; "
    + "".join(f"t {s}_installed 'test -x /usr/sbin/{s}'; t {s}_down_file 'test -f $D/{s}/down'; "
              f"t {s}_off 'sv status $D/{s} | grep -q ^down: && ! on {s}'; " for s, _ in _NETSVC) +
    # 53, 67, 123 and 41641 in hex, as a local port. No grep -h here: the image's grep hands it to rg, where it means help.
    "pl() { cat /proc/net/udp /proc/net/udp6 /proc/net/tcp /proc/net/tcp6 | grep -E '^ *[0-9]+: [0-9A-F]+:(0035|0043|007B|A0E9) '; }; "
    "t no_port '! pl'; "
    # on a failure: the lines (the tenth field is the socket's number) and who holds which socket
    "L=$(pl); [ -z \"$L\" ] || { echo \"$L\"; for p in /proc/[0-9]*; do for f in $p/fd/*; do l=$(readlink $f); "
    "case $l in socket:*) echo \"$(cat $p/comm) ${p#/proc/} $l\";; esac; done; done 2>/dev/null; }; "
    "t nothing_written 'test -z \"$(ls -A /var/lib/chrony /var/lib/tailscale | grep -v :)\" && ! test -e /run/tailscale && ! test -e /run/chrony'; "
    "t resolv_not_theirs '! grep -qiE \"tailscale|resolvconf|dnsmasq|chrony\" /etc/resolv.conf'; "
    "cat /etc/resolv.conf > /tmp/netsvc.resolv; cp -p /etc/chrony/chrony.conf /tmp/netsvc.chrony; "
    "printf 'port 0\\ncmdport 0\\ndriftfile /var/lib/chrony/chrony.drift\\n' > /etc/chrony/chrony.conf; "
    "printf 'port=5354\\nlisten-address=127.0.0.1\\nbind-interfaces\\nno-resolv\\n' > /etc/dnsmasq.d/svctest.conf; "
    + "".join(f"sv up $D/{s}; t {s}_starts \"w 'on {s}'\"; t {s}_answers {_shlex.quote('w ' + _shlex.quote(c))}; "
              f"sv -w 30 down $D/{s}; t {s}_stops 'sv status $D/{s} | grep -q ^down: && ! on {s}'; " for s, c in _NETSVC) +
    # the image has no cmp
    "R=$(cat /tmp/netsvc.resolv); t resolv_unchanged '[ -n \"$R\" ] && [ \"$(cat /etc/resolv.conf)\" = \"$R\" ]'; "
    "[ \"$(cat /etc/resolv.conf)\" = \"$R\" ] || { echo resolv before:; echo \"$R\"; echo resolv after:; cat /etc/resolv.conf; }; "
    "cat /tmp/netsvc.chrony > /etc/chrony/chrony.conf; rm -rf /etc/dnsmasq.d/svctest.conf /tmp/netsvc.resolv /tmp/netsvc.chrony "
    "/var/lib/tailscale/* /var/lib/chrony/* /run/tailscale /run/chrony; "
    "test $__f = 0"
)

# lane fp-bus: the system D-Bus (Alpine dbus-daemon under runit, /run/dbus/system_bus_socket): dbus-send round-trips,
# activation of a service as a non-root user through the setuid launch helper, and the policy denials.
# The checks live in the image (/bin/systembus-test, ports/dbus/system-pkg/test/systembus-test).
SYSBUS_CHECK = "/bin/sh /usr/share/leandros-tests/sysbus/systembus-test"

SYSFS_CHECK = (
    "__f=0; "
    "t() { eval \"$2\" >/dev/null 2>&1 && echo \"sysfs: $1: PASS\" || { echo \"sysfs: $1: FAIL\"; __f=1; }; }; "
    "t drm_class_card0 'test -L /sys/class/drm/card0 && grep -q DEVNAME=dri/card0 /sys/class/drm/card0/uevent'; "
    "t drm_class_render 'test -L /sys/class/drm/renderD128 && grep -q MINOR=128 /sys/class/drm/renderD128/uevent'; "
    "t drm_class_list 'ls /sys/class/drm | grep -q card0'; "
    "t drm_dev_char 'grep -q MAJOR=226 /sys/dev/char/226:0/uevent && test -d /sys/dev/char/226:0/device/drm'; "
    # A platform GPU (Pi 5 v3d) has no PCI vendor/device files, as on Linux: it carries OF_* uevent keys instead.
    "t drm_device_vendor 'if grep -q ^DRIVER=v3d /sys/class/drm/card0/device/uevent; then grep -q ^OF_COMPATIBLE_0=brcm,2712-v3d /sys/class/drm/card0/device/uevent && ! test -e /sys/class/drm/card0/device/vendor; else grep -q 0x /sys/class/drm/card0/device/vendor && grep -q 0x /sys/class/drm/card0/device/device; fi'; "
    "t drm_subsystem 'test -L /sys/dev/char/226:0/device/subsystem'; "
    "t drm_conn_status 'grep -qx connected /sys/class/drm/card0-HDMI-A-1/status && grep -qx enabled /sys/class/drm/card0-HDMI-A-1/enabled && grep -qx On /sys/class/drm/card0-HDMI-A-1/dpms'; "
    "t drm_conn_modes 'test -s /sys/class/drm/card0-HDMI-A-1/modes && grep -q x /sys/class/drm/card0-HDMI-A-1/modes && test -e /sys/class/drm/card0-HDMI-A-1/edid'; "
    "t drm_conn_edid '! grep -q ^DRIVER=virtio-pci /sys/class/drm/card0/device/uevent || { test -s /sys/class/drm/card0-HDMI-A-1/edid && test \"$(od -An -tx1 -N8 /sys/class/drm/card0-HDMI-A-1/edid | tr -d \" \\n\")\" = 00ffffffffffff00; }'; "
    "t drm_conn_driver 'grep -q ^DRIVER=virtio-pci /sys/class/drm/card0/device/uevent || grep -q ^DRIVER=i915 /sys/class/drm/card0/device/uevent || grep -q ^DRIVER=v3d /sys/class/drm/card0/device/uevent'; "
    "t sys_drm_list 'ls /sys/class/drm | grep -qx card0 && ls /sys/class/drm | grep -qx renderD128 && ls /sys/class/drm | grep -q ^card0-'; "
    "t sys_char_list 'ls /sys/dev/char | grep -qx 226:0 && ls /sys/dev/char | grep -qx 226:128 && ls /sys/dev/char | grep -q ^13:'; "
    "t sys_drm_walk 'p=$(realpath /sys/dev/char/226:0/device) && if grep -q ^DRIVER=v3d $p/uevent; then case $p in /sys/devices/platform/*) ;; *) exit 1;; esac && grep -q ^OF_FULLNAME= $p/uevent && readlink /sys/dev/char/226:0/device/subsystem | grep -q /bus/platform; else grep -q ^PCI_SLOT_NAME= $p/uevent && grep -q ^PCI_ID= $p/uevent && test -s $p/vendor && test -s $p/device && test -s $p/subsystem_vendor && test -s $p/subsystem_device && readlink /sys/dev/char/226:0/device/subsystem | grep -q /bus/; fi'; "
    "t drm_char_is_link 'test -L /sys/dev/char/226:0 && test -L /sys/dev/char/226:128 && readlink /sys/dev/char/226:0 | grep -q ^../../devices/'; "
    "t drm_char_realpath 'realpath /sys/dev/char/226:0 | grep -Eq \"^/sys/devices/(pci[0-9a-f:]+/[0-9a-f:.]+|platform/.+)/drm/card0$\" && realpath /sys/dev/char/226:128 | grep -q /drm/renderD128$'; "
    "t drm_class_is_link 'readlink /sys/class/drm/card0 | grep -q ^../../devices/ && readlink /sys/class/drm/renderD128 | grep -q /drm/renderD128$ && test \"$(realpath /sys/class/drm/card0)\" = \"$(realpath /sys/dev/char/226:0)\"'; "
    "t drm_card_links 'c=$(realpath /sys/dev/char/226:0) && test -L $c/device && test -L $c/subsystem && test \"$(readlink $c/subsystem | grep -c class/drm)\" = 1 && test \"$(realpath $c/subsystem)\" = /sys/class/drm && test \"$(realpath $c/device)\" = \"$(realpath /sys/dev/char/226:0/device)\" && grep -qx 226:0 $c/dev'; "
    "t drm_parent_dev 'p=$(realpath /sys/dev/char/226:0/device) && case $p in /sys/devices/*) ;; *) exit 1;; esac && test -d $p/drm/card0 && test -d $p/drm/renderD128 && ls $p/drm | grep -qx card0 && ls $p/drm | grep -qx renderD128 && test -L $p/subsystem && readlink $p/subsystem | grep -Eq \"bus/(pci|platform)$\"'; "
    "t drm_conn_under_card 'c=$(realpath /sys/dev/char/226:0) && grep -qx connected $c/card0-HDMI-A-1/status && test -d $c/card0-HDMI-A-1 && grep -q x $c/card0-HDMI-A-1/modes'; "
    "t drm_conn_class_link 'test -L /sys/class/drm/card0-HDMI-A-1 && readlink /sys/class/drm/card0-HDMI-A-1 | grep -Eq \"^../../devices/.*/drm/card0/card0-HDMI-A-1$\" && test \"$(realpath /sys/class/drm/card0-HDMI-A-1)\" = \"$(realpath /sys/dev/char/226:0)/card0-HDMI-A-1\"'; "
    "t drm_card_lists_conn 'c=$(realpath /sys/dev/char/226:0) && ls $c | grep -qx card0-HDMI-A-1 && ls $c | grep -qx uevent && ls $c | grep -qx device && ls /sys/dev/char/226:0/ | grep -qx card0-HDMI-A-1'; "
    "t drm_class_card_conn 'ls /sys/class/drm/card0/ | grep -qx card0-HDMI-A-1 && grep -qx connected /sys/class/drm/card0/card0-HDMI-A-1/status && test -d /sys/class/drm/card0/card0-HDMI-A-1 && test -s /sys/class/drm/card0/card0-HDMI-A-1/modes && grep -qx 226:0 /sys/class/drm/card0/dev'; "
    "t drm_class_list_lnk 'ls -l /sys/class/drm | grep \"^l.* card0-HDMI-A-1 ->\" && ls -l /sys/class/drm | grep -q \"^l.* card0 ->\"'; "
    "t sys_input_links 'test -L /sys/class/input/event0/device && test -L /sys/class/input/event0/subsystem && test -L /sys/class/input/input0/subsystem && test -L /sys/dev/char/13:64 && test \"$(readlink /sys/class/input/event0/subsystem)\" = ../../../class/input && test \"$(readlink /sys/class/input/event0/device)\" = ../input0 && test -d /sys/class/input/event0/subsystem && grep -q Keyboard /sys/dev/char/13:64/device/name && ls -F /sys/class/input/event0 | grep -q device@ && ls -F /sys/dev/char | grep -q ^13:64@'; "
    "t input_class 'test -d /sys/class/input/event0 && test -d /sys/class/input/event1 && test -d /sys/class/input/input0'; "
    "t input_uevent 'grep -q DEVNAME=input/event1 /sys/class/input/event1/uevent && grep -q MAJOR=13 /sys/class/input/event0/uevent'; "
    "t input_name 'grep -q Keyboard /sys/class/input/event0/device/name && grep -q Tablet /sys/class/input/event1/device/name'; "
    "t input_caps 'test -s /sys/class/input/event0/device/capabilities/ev && test -s /sys/class/input/event1/device/capabilities/abs'; "
    "t input_dev_char 'test -d /sys/dev/char/13:65/device/id && grep -q 13:65 /sys/class/input/event1/dev'; "
    "t input_caps_eviocgbit 'grep -qx 3 /sys/class/input/event1/device/capabilities/abs && grep -q 0627 /sys/class/input/event1/device/id/vendor'; "
    "t input_props_ff_match 'n=0; for d in /dev/input/event*; do e=${d##*/}; x=$(/bin/evtest2 sysprop $d) || return 1; "
    "p=$(cat /sys/class/input/$e/device/properties); f=$(cat /sys/class/input/$e/device/capabilities/ff); "
    "[ \"$x\" = \"$(printf \"PROPS %s\\nFF %s\" \"$p\" \"$f\")\" ] || return 1; n=$((n+1)); done; [ $n -ge 2 ]'; "
    "test $__f = 0"
)

# The synthetic /sys tree (fscore::synth, lane kernfs): skeleton directories, real symlinks and their
# targets, stat/readdir/readlink/read agreement, stable inode numbers, mount type and read-only-ness.
SYSTREE_CHECK = (
    "__f=0; "
    "t() { eval \"$2\" >/dev/null 2>&1 && echo \"systree: $1: PASS\" || { echo \"systree: $1: FAIL\"; __f=1; }; }; "
    "t mounted 'grep -q \" /sys sysfs \" /proc/mounts || grep -q \" /sys \" /proc/self/mountinfo'; "
    "t skeleton 'for d in bus bus/pci/devices class class/drm class/input class/block dev/char dev/block devices firmware fs/cgroup; do test -d /sys/$d || exit 1; done'; "
    "t block_link 'test -L /sys/block && test \"$(readlink /sys/block)\" = class/block && test -d /sys/block'; "
    "t pci_dev_link 'if test -d /sys/bus/pci/devices; then n=$(ls /sys/bus/pci/devices | head -1); test -z \"$n\" || test -e /sys/bus/pci/devices/$n; fi'; "
    "t drm_node_is_drm 'for m in 0 128; do test -d /sys/dev/char/226:$m/device/drm || exit 1; done'; "
    "t drm_subsystem_target 'test \"$(basename $(readlink /sys/dev/char/226:0/device/subsystem))\" != \"\"'; "
    "t lstat_kinds 'test -L /sys/class/drm/card0 && test -d /sys/class/drm && test -f /sys/class/drm/card0/uevent && ! test -L /sys/class/drm/card0/uevent'; "
    "t readdir_link_kind 'ls -F /sys/class/drm | grep -q ^card0@'; "
    "t readdir_dir_kind 'ls -F $(realpath /sys/dev/char/226:0/device) | grep -q ^drm/'; "
    "t inode_stable 'a=$(stat -c %i /sys/class/drm/card0/uevent) && b=$(stat -c %i /sys/dev/char/226:0/uevent) && test \"$a\" = \"$b\" && test \"$(stat -c %i /sys/class/drm/card0/uevent)\" = \"$a\"'; "
    "t read_offsets 'test \"$(dd if=/sys/class/drm/card0/uevent bs=1 skip=3 count=5 2>/dev/null)\" = \"$(head -c 8 /sys/class/drm/card0/uevent | tail -c 5)\"'; "
    "t ro_writes '! (echo x > /sys/class/drm/card0/uevent)'; "
    "t no_create '! touch /sys/class/drm/newfile && ! mkdir /sys/class/drm/newdir && ! rm /sys/class/drm/card0'; "
    "t block_dev_list 'ls /sys/class/block | grep -q .  && r=0; for d in /sys/class/block/*; do test -f $d/dev || r=1; done; test $r = 0'; "
    "t input_name_is_text 'n=$(ls -d /sys/class/input/event*/device/name | head -1); test -z \"$n\" || test $(tr -d \"\\000\" < $n | wc -c) = $(wc -c < $n)'; "
    "t proc_input_devices 'test -z \"$(ls -d /sys/class/input/event* 2>/dev/null)\" || { grep -q \"^N: Name=.*[^ ]\" /proc/bus/input/devices && grep -q \"^H: Handlers=.*event\" /proc/bus/input/devices && grep -q \"^B: EV=[0-9a-f]\" /proc/bus/input/devices; }'; "
    "t proc_bus_list 'ls /proc | grep -qx bus && test \"$(ls /proc/bus/input)\" = devices'; "
    "t ctxt_switches 'test $(grep ^voluntary_ctxt_switches: /proc/1/status | tr -dc 0-9) -gt 0 && grep -q ^nonvoluntary_ctxt_switches: /proc/1/status'; "
    "t times_not_1970 'for f in /dev /dev/null /dev/tty0 /proc/1 /proc/1/status /proc/1/fd /proc/bus/input/devices /sys/class/input; do test $(stat -c %Y $f) -gt 1000000000 || exit 1; done'; "
    "t fd_link_time 'test $(stat -c %Y /proc/self/fd/0) -gt 1000000000 && for f in /proc/$$/fd/*; do test $(stat -c %Y $f) -gt 1000000000 || exit 1; done'; "
    "t input_hotplug_dir 'test -d /sys/class/input && ls /sys/class/input | grep -q event'; "
    "t kernel_uevent_seqnum 'grep -Eq \"^[0-9]+$\" /sys/kernel/uevent_seqnum'; "
    "t module_dir 'test -d /sys/module && r=0; for m in /sys/module/*; do test \"$m\" = \"/sys/module/*\" || { test -d $m/parameters || r=1; test -f $m/initstate || test -z \"$(ls $m | grep -v ^parameters$)\" || r=1; }; done; test $r = 0'; "
    "t kernel_security_dir 'test -d /sys/kernel/security'; "
    "t f2fs_dir 'test -d /sys/fs/f2fs && d=$(ls /sys/fs/f2fs | head -1) && test -n \"$d\" && grep -Eq \"^[0-9]+$\" /sys/fs/f2fs/$d/free_segments && test \"$(cat /sys/fs/f2fs/$d/valid_blocks)\" -gt 0 && test -f /sys/fs/f2fs/$d/features && test -f /sys/fs/f2fs/$d/main_blkaddr'; "
    "t f2fs_ro '! (echo 1 > /sys/fs/f2fs/$(ls /sys/fs/f2fs | head -1)/free_segments)'; "
    "test $__f = 0"
)

# cosmic-config's per-key atomic write (mkdir + create + write + fsync + rename
# + fsync(dir) x2 + rmdir) as a non-root user on /home: a lone serial fsync
# caller must not wait the delayed group-commit window (lane cfgwrite; it was
# 90-200 ms per key, 11.5 s for cosmic-panel's 100 keys after boot).
CFGWRITE_CHECK = (
    "dly() { while read k v; do [ \"$k\" = fsync_delayed ] && echo $v; done < /proc/f2fsstat; }; "
    "a=$(dly); out=$(/bin/sudo -u leandro /bin/fsbench cfgwrite /home/leandro/.cfgchk 30); rc=$?; b=$(dly); "
    "/bin/sudo -u leandro /bin/rm -rf /home/leandro/.cfgchk; "
    "ew=0; while read k v; do [ \"$k\" = cp_ewma_us ] && ew=$v; done < /proc/f2fsstat; "
    "pk=${out#*per_key_us=}; pk=${pk%% *}; echo \"cfgwrite: per_key_us=$pk delayed=$a..$b cp_ewma_us=$ew rc=$rc\"; "
    "[ $rc = 0 ] && [ -n \"$b\" ] && [ $((b - a)) -le 3 ] && [ \"$pk\" -lt 150000 ] && [ \"$ew\" -lt 1500000 ] "
    "&& echo 'cfgwrite: PASS' || { echo 'cfgwrite: FAIL'; false; }"
)

# `sync FILE` is fsync(FILE), not sync(): on f2fs it must not take a checkpoint
# (/proc/f2fsstat cp_total), bare `sync` must; an unopenable file exits 1 and the
# others are still synced (lane syncfile).
SYNCFILE_CHECK = (
    "__f=0; cpt() { while read k v; do [ \"$k\" = cp_total ] && echo $v; done < /proc/f2fsstat; }; "
    "t() { eval \"$2\" >/dev/null 2>&1 && echo \"syncfile: $1: PASS\" || { echo \"syncfile: $1: FAIL\"; __f=1; }; }; "
    "echo data > /home/.syncf1; echo data > /home/.syncf2; "
    "ok=0; for i in 1 2 3 4 5; do sync; sleep 1; echo x >> /home/.syncf1; a=$(cpt); sync /home/.syncf1 /home/.syncf2; b=$(cpt); "
    "[ -n \"$a\" ] && [ \"$a\" = \"$b\" ] && { ok=1; break; }; done; "
    "t file_no_checkpoint '[ $ok = 1 ]'; "
    "t data_no_checkpoint 'sync -d /home/.syncf1 && [ \"$(cpt)\" = \"$b\" ]'; "
    "t fs_ok 'sync -f /home/.syncf1'; "
    "sync /home/.nosuch /home/.syncf1; rc=$?; "
    "t missing_rc1 '[ $rc = 1 ]'; "
    "echo more >> /home/.syncf1; sync; c=$(cpt); "
    "t bare_checkpoint '[ \"$c\" -gt \"$b\" ]'; "
    "rm -f /home/.syncf1 /home/.syncf2; "
    "test $__f = 0"
)

# Serial input throughput (lane conrx): a ~4.5 KB command line typed as ONE
# unpaced burst, never staged through a guest file (driver.serial_run raw=True),
# right after /bin/uinputtest as in the original failure. x86_64 left the
# 16550 FIFO off, so QEMU handed over one byte per host main-loop pass and the
# 100 Hz tick drain got ~1-3 bytes per tick: a 3-4 KB typed line took tens of
# seconds to arrive, the harness saw no echo, retyped it behind the queued
# copy, and the suite timed out minutes later with the guest idle. The gate is
# the end-to-end rate: bytes typed / seconds until the command finished.
RAWLINE_CMD = (
    "__n=0; "
    + "".join(f"__n=$((__n+1)); test {i} = {i} && : raw-raw-raw-raw; " for i in range(85))
    + "echo \"rawline: $__n steps\"; grep ^timerstat /proc/stat; test $__n = 85"
)
RAWLINE_CHECK = "rawline:" + RAWLINE_CMD

# The bthid that init started meets a btd (on bttest's scripted controller) and writes its counts, for root only.
BTHID_STATS_CHECK = (
    "/bin/sh -c 'F=/run/bluetooth/bthid.stats; O=/tmp/bthidstats.out; rm -f $F; "
    "{ __i=0; while [ ! -s $F ] && [ $__i -lt 40 ]; do sleep 1; __i=$((__i+1)); done; /bin/bthid stats >$O 2>&1; stat -c %a $F >>$O; } "
    "| /bin/bttest serve /run/bluetooth/btd.sock /tmp/bthidstats.keys; "
    "cat $O; grep -q \"^bthid counts\" $O && grep -qx 600 $O; __r=$?; rm -f $O /tmp/bthidstats.keys; exit $__r'"
)
BLUEZ_CHECK = "/bin/sh /usr/bin/dbus-run-session -- /usr/libexec/leandros-sysbus bluez-test"
# busctl prints the contents of a reply, not its signature alone.
BUSCTL_CHECK = ("/bin/sh /usr/bin/dbus-run-session -- /bin/sh -c '/usr/bin/busctl --user call org.freedesktop.DBus /org/freedesktop/DBus "
                "org.freedesktop.DBus NameHasOwner s org.freedesktop.DBus | grep -x \"b true\"'")
# Minimum end-to-end serial input rate (bytes/s) on KVM/HVF; divided by
# wait_scale on TCG. Fixed x86_64/KVM measures ~1 KB/s and up; the unfixed one
# well under 400 B/s.
RAWLINE_MIN_BPS = float(os.environ.get("LEANDROS_RAWLINE_MIN_BPS", "600"))


def rawline_run(c, timeout, arch):
    cmd = c[len("rawline:"):]
    r = driver.serial_run(cmd, timeout=timeout, arch=arch, raw=True)
    secs = max(r["secs"], 0.001)
    rate = len(cmd) / secs
    need = RAWLINE_MIN_BPS / driver.wait_scale(arch)
    good = (r["rc"] == 0 and r["status"] in ("ok", "rc-file") and r.get("echo_ok")
            and rate >= need and "rawline: 85 steps" in r["output"])
    r["output"] += (f"\nrawline_rate: {len(cmd)} B in {secs:.1f} s = {rate:.0f} B/s "
                    f"(need >= {need:.0f}), echo_ok={r.get('echo_ok')}: {'PASS' if good else 'FAIL'}")
    if not good:
        r["rc"] = r["rc"] if r["rc"] not in (0, None) else 1
    return r


def rounds(n, *cmds):
    """`cmds` n times, for a repeat suite of host: commands. The farm runs equal commands of a job once, so each gets its round as
    an argument, which the scripts ignore."""
    return [f"{c} round{i}" for i in range(n) for c in cmds]


# Long suites split into parts that run as separate commands (lane slowsplit), so a merge-queue shard
# never waits on one 20-minute suite. Every case runs exactly once across the parts of a suite
# (sshsmoke: PHASES x --sections of sshsmoke.py; trialwatch: setup + --cases; f2fsckpt: count + cut per pattern; harnesstest
# checks it for the others).
# The third value is the part's share of the unsplit command's recorded duration (SPLIT_SEED, below),
# measured on aarch64 TCG (first run after the split; later runs use each part's own record).
# privsep_count (sshsmoke) leaves the guest without sshd on some trees: its part stays the LAST ssh part.
SSHP = "host:sshsmoke.py --phases "
SPLIT_PARTS = [
    ("host:sshsmoke.py", [
        (SSHP + "quick,options,forwarding,accounts_extra,sshdcfg --sections match,forward", 0.145),
        (SSHP + "sshdcfg --sections certs,matchhost,principals", 0.196),
        (SSHP + "sshdcfg --sections revoked,env,rehash", 0.133),
        (SSHP + "sshdcfg --sections access", 0.1),
        (SSHP + "sshdcfg2,privsep_isolation,privsep_hooks,privsep_grace --sections dflag,apc", 0.175),
        (SSHP + "sshdcfg2 --sections stream", 0.177),
        (SSHP + "privsep_stalled_monitor,privsep_highfd,privsep_perf,privsep_bulk,privsep_crash,privsep_count", 0.123)]),
    ("host:trialwatchtest.py", [
        ("host:trialwatchtest.py --cases blip", 0.29),
        ("host:trialwatchtest.py --cases loss", 0.76),
        ("host:trialwatchtest.py --cases promote", 0.18)]),
    ("host:f2fsckpttest.py", [
        ("host:f2fsckpttest.py --count-only", 0.12),
        ("host:f2fsckpttest.py --cut-mode plain", 0.46),
        ("host:f2fsckpttest.py --cut-mode cfg", 0.46),
        ("host:f2fsckpttest.py --cpfsync", 0.2),
        ("host:f2fsckpttest.py --cpfsync --cpfail 1", 0.1),
        ("host:f2fsckpttest.py --cpfsync --cpfail 2", 0.1),
        ("host:f2fsckpttest.py --cpseq", 0.1),
        ("host:f2fsckpttest.py --rfnid", 0.03)]),
    # The shares of these are estimates (boots and fixed waits of the cases) until the parts have been run.
    ("host:stoplocktest.py", [
        ("host:stoplocktest.py --only gpu,all,cross,resetlog", 0.12),
        ("host:stoplocktest.py --only keptlog", 0.2),
        ("host:stoplocktest.py --only fiq", 0.05),  # by itself: a skip of its own where there is no GICv3
        ("host:stoplocktest.py --only panic", 0.2),
        ("host:stoplocktest.py --only fault", 0.22),
        ("host:stoplocktest.py --only nested", 0.21),
        ("host:stoplocktest.py --only restart", 0.24)]),
    ("host:espresettest.py", [
        ("host:espresettest.py --only fault", 0.6),
        ("host:espresettest.py --only hang", 0.6)]),
    ("host:usbunplugtest.py", [
        ("host:usbunplugtest.py unplug,notready,leak,hid,readers", 0.55),
        ("host:usbunplugtest.py fastreplug,hub,sysfsinput", 0.42),
        ("host:usbunplugtest.py emptyhot", 0.08)]),  # by itself: a skip of its own where QEMU has no virgl
    ("host:hostcratetest.py", [
        ("host:hostcratetest.py --part 1/2", 0.55),
        ("host:hostcratetest.py --part 2/2", 0.55)]),
]
PARTS = {old: [c for c, _ in parts] for old, parts in SPLIT_PARTS}

# lane alonesuites 2026-12-19: tests that had no suite in the queue's regress run; each passed alone on x86_64.
# One entry per line, alphabetical (merge-conflict hygiene). Not here on purpose: timing/perf (wakelat, starve, memfdbench, rawwrite,
# usbisoch load-flaky), own kernel cmdline (taskmax, oomtest, nitro*, vrr, drm*, i915*, amdfake, cdev, x86exit), private =m builds (wifimod,
# mt7921sim, nvmod, kexecblk), GPU/KVM/fixture/Pi-only suites, and failing ones.
ALONENEW = [
                "/bin/leakns 16",
                "/bin/loshardtest 4",
                "/bin/memfstest",
                "/bin/procdirfdtest",
                "/bin/taskmaxtest devpts",   # suite taskmax has all cases; threads and procs need its 16 GB guest
                "/bin/taskmaxtest limits",
                "/bin/taskmaxtest loops",
                "/bin/taskmaxtest mounts",
                "/bin/taskmaxtest ptys",
                "/bin/tcpstream 0",
                "/bin/tcpstream 4",
                "/bin/vdectest",
                "host:blkbatchtest.py",
                "host:blkfuatest.py --dev nvme",
                "host:blkfuatest.py --dev virtio",
                "host:blkmanytest.py",
                "host:blkpgregtest.py",
                "host:blkslowtest.py",
                "host:ptracetest.py",
                "host:landlocktest.py",
                "host:blkzctest.py",
                "host:droptest.py",
                "host:ec2inittest.py",
                "host:irqctxtest.py",
                "host:irqpanictest.py",
                "host:heldcputest.py",
                "host:kexecacpitest.py",
                "host:kexecfdttest.py",
                "host:kexectrybootest.py",
                *PARTS["host:stoplocktest.py"],
                "host:cadtest.py",
                "host:kstackguardtest.py",
                "host:kmodflushtest.py",
                "host:kmodloadtest.py",
                "host:kstackracetest.py",
                "host:vmatabletest.py",
                "host:tlbparktest.py",
                "host:tlbacktest.py",
                "host:kmodkapitest.py",
                "host:kvalowtest.py",
                "host:vheaptest.py",
                "host:ksyncsleeptest.py",
                "host:ksynctest.py",
                "host:linkmontest.py",
                "host:macvlannictest.py",
                "host:bigmaptest.py",
                "host:mcfgsegtest.py",
                "host:mkwritetest.py",
                "host:pctrunctest.py",
                "host:lateflushtest.py",
                "host:homewaketest.py",
                "host:netidletest.py",
                "host:netmetrictest.py",
                "host:nettxtest.py --shape eth0:20000:20000:64:256:2",
                "host:nettxtest.py --tx --shape eth0:20000:20000:64:256:2",
                "host:nvmeebstest.py",
                "host:nvmefaulttest.py",
                "host:pcibridgetest.py",
                "host:pinmemtest.py",
                "host:pinracetest.py",
                "host:psklogtest.py",
                "host:rootpicktest.py",
                "host:rpi5checktest.py",
                "host:fastbuildtest.py",
                "host:twofoldertest.py",
                "host:sleepstresstest.py",
                "host:stackoverflowtest.py",
                "host:stdevtest.py",
                "host:udppeertest.py",
                "host:udppeertest.py --nichop",
                "host:xfsnofailtest.py",
                "host:xfsrotest.py",
                "host:xfsrwmnt.py",
                "host:xfsrwdata.py",
                "host:fatrotest.py",
                "host:fatrwtest.py",
                "host:sharedmnttest.py",
                "host:fatmodtest.py",
                "host:ext4rotest.py",
                "host:ext4rwtest.py",
                "host:ext4modtest.py",
                "host:v6injecttest.py",
]

OVLLOOP = ("( while [ ! -e /tmp/.ovlstop ]; do sync; sleep 0.2; done ) & bad=0; i=0; while [ $i -lt 8 ]; do i=$((i+1)); "
           "/bin/ovltest > /tmp/.ovlout 2>&1 || { bad=$((bad+1)); grep 'FAIL\\|work_clean:' /tmp/.ovlout; }; done; "
           "touch /tmp/.ovlstop; wait; rm -f /tmp/.ovlstop /tmp/.ovlout; echo \"ovlloop: $bad of $i passes failed\"; [ $bad = 0 ]")
# (each < 60 s on aarch64 TCG)
OVLLOOPS = [": pass set %d; " % i + OVLLOOP for i in range(5)]

# f2fs with the mount option `lxcp`: after a crash `fsck.f2fs` and Linux read the volume as it is, before LeandrOS recovered it
# (through linuxtool: native tools and a Linux VM for the mount).
LXCP = [
                "host:f2fscrashtest.py --linux --lxcp --iters 6",
                "host:f2fscrashtest.py --linux --lxcp --iters 4 --full",
                "host:f2fscrashtest.py --linux --lxcp --iters 4 --mkfs lxext",
                "host:f2fscrashtest.py --linux --lxcp --iters 4 --mkfs lx2g",
                "host:f2fscrashtest.py --linux --lxcp --iters 4 --mkfs lxdir",
                "host:f2fscrashtest.py --linux --lxcp --iters 4 --beside",
                "host:f2fscrashtest.py --linux --lxcp --iters 2 --loop",
]

# Not in regress, for a nightly run: what is slow, and at the end (NIGHT_FIRST) what is fast but has no recorded pass on both
# architectures yet.
NIGHT_SLOW = [
                "host:autologintest.py",
                "host:f2fscrashtest.py",
                "host:f2fscrashtest.py --loop --iters 2",  # fsync of a loop device reaches its file
                "host:f2fsogentest.py",
                "host:f2fsorphantest.py",
                "host:f2fsrfdroptest.py",
                "host:f2fsscantest.py",
                "host:f2fsumdltest.py",  # 6 rounds of 40 s and a boot: about 5 min, limit 15
                "host:kexecstealtest.py",
                "host:netroamtest.py",
                "host:nvmeqtest.py queued serial polled nodbbuf timeout",
                "host:nvmeqtest.py fewkick",
                "host:nvmeqtest.py irqaff",  # by itself: a skip of its own where the guest has no MSI-X
                "host:pagecache-crashtest.py",
                "host:suitetest.py f2fslxcp",
                *LXCP,
                "host:udiskstest.py",  # two boots, not timed yet: limit 30 min
                "host:xfsrecov.py",
                "host:rootstricttest.py",  # up to 1 h
                "host:podbridgetest.py",  # 300-600 s
                "host:podovltest.py",
                "host:podovlsuitetest.py",
                "host:podpastatest.py",
                "host:podpausetest.py",
                *OVLLOOPS,  # 5 x 55 s
                "/bin/f2fstest stress /home 60 8",
                "/bin/killmt 2000 cgroup",
                "host:f2fscrashtest.py --beside --iters 4",
                "host:f2fscrashtest.py --linux --iters 6",
                "host:f2fscrashtest.py --linux --iters 4 --mkfs lxext",
                "host:f2fscrashtest.py --linux --iters 4 --mkfs lx2g",
                "host:f2fscrashtest.py --linux --iters 4 --mkfs lxdir",
                "host:f2fsdamagetest.py",
                "host:f2fsfulltest.py --large",
                "host:f2fsnesttest.py",
                "host:f2fsumlazytest.py",
                *[f"host:f2fsownertest.py --{x}" for x in ("healthy", "ro", "refuse", "repair", "crash")],
                "host:pagecache-crashtest.py --failinj 2",
                "host:pagecache-crashtest.py --failinj 3",
                "host:sshsmoke.py --full",
                "host:inloadtest.py",
                "host:wifimodtest.py",  # these three build a kernel of their own
                "host:mt7921simtest.py",
                "host:nvmodtest.py",
                "host:fastbuildtest.py --full",
                "host:stepaudittest.py",
                "host:usbunplugtest.py many",
                "host:usbisochtest.py",  # its stream needs the host's CPUs in time, see EXCLUSIVE_HOST
]

# The second run beside regress: suites that need a kernel command line, RAM or devices of their own (regress has one VM
# with one command line), timing suites, and programs that were in no suite. Not here: taskmax, whose guest has 16 GB.
MNT_CHECK = "grep -q tmpfs /proc/filesystems && grep -q xfs /proc/filesystems && grep -q nodev /proc/filesystems && grep -qw ext2 /proc/filesystems && ! grep -qw nosuchfs /proc/filesystems"
SHARES = ("offsets", "pipes", "ptys", "ports", "epoll", "locks", "socks", "tmpfs")
REGRESS2 = [
                "/bin/uptrtest",
                "/bin/idletest",
                "/bin/racetest",
                "/bin/memfdbench",
                "host:rawwritetest.py",
                "host:suitetest.py oomtest",
                alone("nitrox86"),
                alone("nitrolevel"),
                "host:suitetest.py cdev",
                "host:suitetest.py vrr",
                "host:suitetest.py drmfmts",
                "host:suitetest.py amdfake",
                "host:suitetest.py i915fake",
                "host:suitetest.py i915fence",
                "host:suitetest.py i915infence",
                "host:suitetest.py i915crtc2",
                "host:suitetest.py i915multi",
                "host:suitetest.py i915hotplug",
                "host:suitetest.py x86exit",
                "host:suitetest.py x86exit --cmdline x86.sysret=0",
                "host:suitetest.py wakelat",
                "host:suitetest.py starve",
]

# Fast, but without a recorded pass on both architectures: a merge must not be what finds their faults. One that has passed on
# both moves to regress (FULL_OWN, FULL_GUEST or FULL_HOST).
NIGHT_FIRST = [
                *[alone(x) for x in (
                    "aio", "uring", "cpuidlepoll", "cpuidleteo", "el2boot", "farun", "forkrestart", "fuseoom", "keysel", "memfdmemfs", "memfsall", "memlimits", "oomfail",
                    "oomfloor", "oomtables", "smbus", "tasktabinj", "tmplazy", "onecopy1", "onecopy2", "userret", "uvc", "a64root0", "a64asid")],
                "/bin/cgtest cpu", "/bin/exectest ptrace off", "/bin/i801test", "/bin/inotifytest force", "/bin/mmapfixrace brk",
                "/bin/mnttest sysfsmount", "/bin/mnttest sysfshotplug",
                "/bin/pthreadtest killunwind", "/bin/fusetest killunwind", "cat /proc/leandros_killunwind",
                FFREQ_CHECK, NETSVC_CHECK, SVC_CHECK, E2FS_CHECK, FROSTED_CHECK, SYSTREE_CHECK,
                "host:batlowtest.py", "host:f2fsmagtest.py", "host:hdmiaudtest.py", "host:libfusetest.py", "host:pinsservedtest.py", "host:s3gstest.py", "host:serialxfertest.py", "host:tlbirepeattest.py", "host:vmmovetest.py",
                "host:userroottest.py 0", "host:userroottest.py 1", "host:userroottest.py asid", "/bin/killmt 5 exec_root",
                "host:virglsessiontest.py coreutils",
]

# Part of regress. FULL_OWN: suites that need boot options, RAM or devices of their own, each in its own VM; oldgreetd, because the
# kernel remembers a graphical session (vttest begins some) and has another rule for input devices from then on.
FULL_OWN = [alone(x) for x in (
    "drm", "memcg", "oldgreetd", "oomkfail", "oomkheap", "oomklocked", "oomklog", "oomknofail", "oomkscatter", "oomkslow", "pidwrap", "sleepclocks", "socknomem", "sysfs")]
FULL_GUEST = [
                "/bin/ptytest", "/usr/libexec/leandros-sysbus seat-test", SYSBUS_CHECK, COSMICAPK_CHECK, MNT_CHECK, "/bin/mountopt",
                "/bin/mnttest nsrun", "/bin/landlocktest", "/bin/sigtest faultvma", "/bin/scmtest udpmax",
                "/bin/epolltest costbench", "/bin/epolltest pollbench", "/bin/pthreadtest churn 500", "/bin/pthreadtest killwait",
                "/bin/syscalltest --sysret-edge", "/bin/syscalltest --null-bench 200000 5", "/bin/smpwaketest", "/bin/kexectest", "/bin/suspendtest",
                *[f"/bin/oomtest shares {x}" for x in SHARES],
                "/bin/sh /usr/bin/dbus-run-session -- /bin/nmtest --spawn", "/bin/sh /usr/bin/dbus-run-session -- /bin/nmtest --spawn --ro",
]
FULL_HOST = [
                "host:ttyhanguptest.py", "host:blkeventtest.py", "host:nmrealtest.py", "host:ps2ledtest.py",
                "host:netflaptest.py",
]

# An overlay workdir whose directory got a recycled inode number (lane ovlwork): the `work` directory the mount makes
# must be visible (a negative dentry of the number's previous owner hid it) and counted in st_nlink. `sync` commits a
# checkpoint, after which f2fs hands the freed numbers out again.
OVLREUSE = ("B=/home/.ovlreuse; hid=0; nl=0; i=0; while [ $i -lt 40 ]; do i=$((i+1)); mkdir -p $B/L $B/U $B/W $B/M; "
            "mount -t overlay ovl -o lowerdir=$B/L,upperdir=$B/U,workdir=$B/W $B/M || { echo mount failed; hid=99; break; }; "
            "ls -d $B/W/work >/dev/null 2>&1 || hid=$((hid+1)); [ \"$(stat -c %h $B/W)\" = 3 ] || nl=$((nl+1)); "
            "umount $B/M; rm -rf $B 2>/dev/null; [ -d $B ] && { echo 2 > /proc/sys/vm/drop_caches; ls $B/W; rm -rf $B; }; sync; done; "
            "echo \"ovlreuse: hidden=$hid nlink=$nl of $i\"; [ $hid = 0 ] && [ $nl = 0 ]")
# New objects on an overlay have the modes and ACLs they have on the plain file system, below a directory with a default ACL with
# a named entry (a), without one (b), and with none. /home: layers are f2fs itself; /tmp: layers go through the VFS (`VfsFs`).
# The image has find and diff only in busybox. Each listing has at least 100 lines (4 umasks, 4 directories, 6 objects), so two empty
# ones do not pass for equal. (The shell has one umask for all of its subshells.)
OVLMODE = ("find() { /bin/busybox.static find \"$@\"; }; diff() { /bin/busybox.static diff \"$@\"; }; "
           "bad=0; for B in /home/.ovlmode /tmp/.ovlmode; do umount $B/M 2>/dev/null; rm -rf $B; mkdir -p $B/L/low $B/U $B/W $B/M $B/P/low; "
           "mount -t overlay ovl -o lowerdir=$B/L,upperdir=$B/U,workdir=$B/W $B/M || bad=99; "
           "for d in $B/P $B/M; do umask 022; mkdir $d/a $d/b; D=system.posix_acl_default; F=ffffffff; "
           "/bin/xattr -W $D 0200000001000700${F}020007000700000004000500${F}10000700${F}20000000$F $d/a || bad=$((bad+1)); "
           "/bin/xattr -W $D 0200000001000700${F}04000700${F}20000500$F $d/b || bad=$((bad+1)); "
           "for m in 000 022 027 077; do for w in . low a b; do ( umask $m; cd $d/$w && : > f$m && mkdir d$m && mkfifo p$m && ln -s x l$m && mkdir -m 1777 s$m && : > d$m/f ) || bad=$((bad+1)); done; done; umask 022; "
           "( cd $d && find . | sort | while read n; do stat -c '%n %a %F' $n; [ -L $n ] || for x in access default; do /bin/xattr -X system.posix_acl_$x $n 2>/dev/null; done; done ) > $d.txt; "
           "n=$(wc -l < $d.txt); [ \"$n\" -ge 100 ] || { echo \"ovlmode: $d: only $n lines\"; bad=$((bad+1)); }; done; "
           "diff $B/P.txt $B/M.txt || bad=$((bad+1)); "
           "v=\"$(stat -c %a $B/M/f022) $(stat -c %a $B/M/low/d077) $(stat -c %a $B/M/a/f077) $(stat -c %a $B/M/b/f077)\"; [ \"$v\" = '644 700 660 664' ] || { echo \"modes: $v\"; bad=$((bad+1)); }; "
           "echo \"ovlmode: $B: $n lines, bad=$bad\"; umount $B/M || bad=$((bad+1)); rm -rf $B; done; [ $bad = 0 ]")

ALONENIGHT = NIGHT_SLOW + REGRESS2 + NIGHT_FIRST + [OVLMODE]

# What the kernel does without vfs.mnttree= (FIRST_TREE in servers/vfs/src/mnt.rs; harnesstest.py compares the two).
MNTTREE_DEFAULT = 0
# The same for memfd.memfs= (MEMFD_ON in servers/memfs/src/lib.rs).
MEMFD_MEMFS_DEFAULT = 0

# What makes, replaces, traces and ends address spaces on several CPUs, for the suites that change how aarch64 switches user roots.
A64_ROOT_CMDS = ["/bin/killmt 5 exec_root", "/bin/forktest", "/bin/exectest", "/bin/exectest ptrace off", "/bin/futextest", "/bin/memtest", "/bin/tlbreuse 15",
                 "/bin/membartest", "/bin/smpwaketest", "/bin/pthreadtest", "/bin/killmt 40 proclife"]

SUITES = {
    "regress2": REGRESS2,
    # Need a host GPU: gpuq with --virgl or --venus, venustest with --venus. The programs v3dmmutest and hevcstatelesstest
    # need a Raspberry Pi 5 (docs/graphics), so no suite here has them.
    "gpuq": ["/bin/gpuqtest"],
    "venustest": ["/bin/venustest"],
    "alonefast": ALONENEW,  # = the alonesuites commands inside regress
    "alonenew": ALONENEW + NIGHT_SLOW,
    "alonenight": ALONENIGHT,
    # What else would be only in a collection: FleetCI's scheduled runs of main take the suites one by one (maintests.py).
    "uptr": ["/bin/uptrtest"],
    "idle": ["/bin/idletest"],
    "race": ["/bin/racetest"],
    "nosysret": ["host:suitetest.py x86exit --cmdline x86.sysret=0"],
    "pinsserved": ["host:pinsservedtest.py"],
    "memfsalone": ["host:suitetest.py memfsall"],  # by itself it has only commands of regress, and looks covered
    "ffreq": [FFREQ_CHECK],
    "svc": [NETSVC_CHECK, SVC_CHECK],
    "sysbus": [SYSBUS_CHECK],
    "e2fs": [E2FS_CHECK],
    "cosmicapk": [COSMICAPK_CHECK],
    "frosted": [FROSTED_CHECK],
    "priv": ["/bin/privtest", "/bin/permtest"],
    "memtest5": ["/bin/memtest"] * 5,
    "userlimit": ["/bin/memtest userlimit"],  # no mapping call reaches the end of the user address range (also in plain memtest)
    "memtest25": ["/bin/memtest"] * 25,
    "farun": ["/bin/memtest farun", "/bin/memtest", "/bin/exectest"],  # memfd.memfs=1 (set below): file fault-around installed as one run
    "forkrestart": ["/bin/memtest forkrestart"],  # mm.failinj=1 (set below): fork begins every copy anew three times while others take and fill free pages (also in plain memtest)
    "tmpgrow": ["/bin/memtest tmpgrow"],  # private and shared maps of tmpfs files and memfds grown by mremap (also in memtest)
    "execsync": ["/bin/memtest execsync"],  # code written before mprotect(PROT_EXEC), an executable mmap, a page copied on write and then made executable, or written over after its mprotect, runs as written (also in plain memtest); can fail only on real aarch64 caches (KVM/HVF or a board), never under TCG
    "jitmove": ["/bin/memtest jitmove"],  # a program that changes CPU between cache maintenance and its barrier runs its new code (also in plain memtest); aarch64 only, can fail only on real caches (KVM/HVF or a board), never under TCG
    "tmplazy": ["/bin/memtest tmplazy", "/bin/exectest"],  # mm.tmplazy=1 (set below): private tmpfs maps alias the file on demand
    "bigmap": ["host:bigmaptest.py"],  # memtest bigmap in its own 768M guest: private tmpfs maps on fully fragmented memory, per-page copy path required (also in regress)
    "timertest5": ["/bin/timertest"] * 5,
    "schedstress3": ["/bin/schedstress short"] * 3,
    "devmem": ["/bin/devmemtest"],
    # /dev/i2c-N against the test adapter: boot with i2c.stub=1 (otherwise the test prints SKIP).
    "smbus": ["/bin/i2ctest"],
    # The real i801 host (QEMU q35 ICH9, SPD EEPROMs when -m is set): /bin/i801test skips without it.
    "smbus801": ["/bin/i801test"],
    # device open by (type, major, minor) through the cdev table (lane cdevtab); implies cdev.selftest=1.
    "cdev": ["/bin/cdevtest"],
    # lane jobrepro: terminal job control alone (also part of regress).
    "job": ["/bin/jobtest"],
    # Console/VT writes and the syscall ABI, alone (lane kbound2 console write lock).
    # `early` before vttest, whose graphical sessions end the state it is about; oldgreetd is a suite of its own for that reason.
    "vt": ["/bin/vttest early", "/bin/vttest", "/usr/libexec/leandros-sysbus seat-test", "/bin/ptytest",
           "host:ttyhanguptest.py"],
    "syscall": ["/bin/syscalltest"],
    "seccomp": ["/bin/seccomptest"],
    "userret": ["/bin/syscalltest --user-return"],  # work due at the return to user mode; boots with sched.rt=1
    "aio": ["/bin/abitest aio"],  # Linux AIO; boots with aio=1
    "uring": ["/bin/abitest uring"],  # io_uring; boots with io_uring=1
    "abi": ["/bin/abitest"],  # calls with an option number: the answer for one this kernel does not have
    "membarrier": ["/bin/membartest"],  # membarrier(2): query, registration, store-buffer test
    "waitreap": ["/bin/sigchldtest", "/bin/waittest", "/bin/jobtest", "/bin/pthreadtest churn 500"],
    # lane futexpoll: futex + poll lost-wake guard alone.
    "futex": ["/bin/futextest"],
    "outdir": ["/bin/exectest outdir"],  # paths below a directory outside the mount tree of the caller
    "mvmount": ["/bin/exectest mvmount"],  # rename of a directory with mounts below it
    "forktest": ["/bin/forktest"],  # lane tlbfix: fork/exit alone (shootdown ack path)
    # lane x86exit: sysretq syscall exit (x86_64; fine on aarch64 too, the sysret-edge case is x86-only). Run once with
    # and once with `--cmdline x86.sysret=0` to compare; "x86exitnull" is the getppid ns bench alone.
    "x86exit": ["/bin/syscalltest --sysret-edge", "/bin/syscalltest --null-bench 200000 5", "/bin/sigtest", "/bin/sigtest2",
                "/bin/forktest", "/bin/exectest", "/bin/pthreadtest", "/bin/futextest", "/bin/smpwaketest",
                "/bin/kexectest", "/bin/suspendtest"],
    # The clocks after a sleep of the machine: a freeze-only cycle whose hold time counts as sleep.
    "sleepclocks": ["/bin/suspendtest --clocks", "/bin/timertest", "/bin/vdsotest"],
    "x86exitnull": ["/bin/syscalltest --null-bench 200000 5"],
    # MAP_FIXED / MREMAP_FIXED over >8 MiB vs a sibling thread's mmap (lane mmapfixrace).
    "mmapfixrace": ["/bin/mmapfixrace", "/bin/mmapfixrace brk"],
    # The NFS 4.2 client against a server inside the test (loopback TCP). Needs a --kconfig nfs build: other images do not have the
    # program, and both commands are skipped there (KERNEL_ONLY_CMDS).
    # Then against Linux's own server, in a small VM beside this one.
    "nfs": ["/bin/nfstest", "host:nfsservertest.py"],
    # lane tlbreuse: use-after-unmap / reused-frame detector for TLB shootdown. Negative controls: --cmdline mm.pendcheck=2 or 4
    # (the run then passes only when the bug is detected; self-skips on kernels without the knob).
    "tlbreuse": ["/bin/tlbreuse 15"],
    # lane faultvma: an unhandled user fault's kill line names pid/comm/VMA (dmesg).
    "faultvma": ["/bin/sigtest faultvma"],
    "ostree": ["/bin/f2fstest ostree /home/ostreetest 1 2 1500"],
    "orphanreuse": ["/bin/f2fstest orphanreuse /home/orphanreuse"],
    # lane odirect: O_DIRECT on f2fs /home (alignment, holes, coherency, EFAULT, fork, statx DIOALIGN).
    "odirect": ["/bin/f2fstest odirect /home", "/bin/f2fstest odwrite /home"],
    # lane f2fsbusy: f2fs plain umount is EBUSY with an open fd / live mapping / cwd inside; dirty mmap data survives umount+remount.
    "umountbusy": ["/bin/f2fstest umountbusy /home"],
    "umountbusyrep": ["/bin/exectest"] + ["/bin/f2fstest umountbusy /home"] * 30,  # is /home ever busy without a user? Opt-in.
    # card remount-ro-writable-mapping-busy: remount read-only is EBUSY with a file mapped shared and writable; f2fs_ro=force makes later stores SIGBUS.
    "romap": ["/bin/f2fstest romap /home"],
    # a process with two threads is killed while it mounts f2fs: the volume can be mounted again at once.
    "mountkill": ["/bin/f2fstest mountkill /home"],
    # lane fsquick: 8 processes open/close/stat/create/unlink on f2fs /home for 60 s, watchdog on a hang.
    "f2fsstress": ["/bin/f2fstest stress /home 60 8"],
    # The root and home volume with checkpoints in Linux's own form (boot option f2fs.lxcp=1, set in main()).
    # (the kernel log has the command lines, too: a pattern must not match itself)
    "f2fslxcp": ["""test "$(dmesg | grep -c "[c]heckpoints in Linux's form (lxcp)")" -ge 2 && test "$(dmesg | grep -c '[l]xcp ignored')$(dmesg | grep -c '[(]lxcp off)')" = 00""",
                 "/bin/f2fstest mmaporphan /root", "/bin/f2fstest trunc_cold /home", "/bin/f2fstest ostree /home/ostreetest 1 2 1500",
                 "/bin/f2fstest orphanreuse /home/orphanreuse", "/bin/f2fstest odirect /home", "/bin/f2fstest umountbusy /home",
                 "/bin/f2fstest romap /home", "/bin/f2fstest mountkill /home", "/bin/f2fstest stress /home 60 8"],
    "regress": ["/bin/vttest early", "/bin/vttest", *FULL_GUEST, *FULL_HOST, *FULL_OWN, "host:failevidtest.py", "host:oomsplittest.py", "host:speedcontroltest.py", "host:cosmiccachetest.py", "/bin/sigtest", "/bin/sigtest2", "/bin/memtest", "/bin/scmtest", "/bin/scmtest bind", "/bin/scmtest cred", "/bin/fusetest",
                "/bin/polltest", "/bin/fdmaxtest", "/bin/mqtest", "/bin/sysvtest", "/bin/pipebw", "/bin/forktest", "/bin/shmtest", "/bin/exectest", "/bin/exectest outdir", "/bin/exectest mvmount", "/bin/execdev", "/bin/memfdtest", "/bin/conmontest", "/bin/exitracetest", "/bin/pthreadtest", "/bin/futextest", "/bin/mmapfixrace", "/bin/tlbreuse 15",
                "/bin/epolltest", "/bin/wakepolltest", "/bin/strtest", "/bin/floattest", "/bin/uinputtest", RAWLINE_CHECK, SYSFS_CHECK, "/bin/mnttest sysfsbind",
                # Unlinked file held only by a mapping is reclaimed (lane f2fsfu).
                "/bin/f2fstest mmaporphan /root",
                # Truncate of a file with cold node blocks: one fetch round (lane f2fshang).
                "/bin/f2fstest trunc_cold /home",
                # ostree-pull-shaped churn on f2fs /home (lane homenotdir)
                "/bin/f2fstest ostree /home/ostreetest 1 2 1500",
                "/bin/f2fstest orphanreuse /home/orphanreuse",
                "/bin/f2fstest odirect /home", "/bin/f2fstest odwrite /home",
                "/bin/f2fstest umountbusy /home",
                "/bin/f2fstest romap /home",
                "/bin/f2fstest mountkill /home",
                SYNCFILE_CHECK, CFGWRITE_CHECK, LONGLINE_CHECK,
                # Privilege checks (credentials, set-id strip, fsuid, rlimits, mounts); was in no suite until lane privfix.
                "/bin/privtest",
                # Permission rules on f2fs /home and tmpfs: open, names, times, ACLs, pipes and FIFOs; was in no suite.
                "/bin/permtest",
                # Nested epoll sets on the ready list: LT/ET/ONESHOT/close/dup
                # cases, and probes per call of a cosmic-comp-shaped set.
                "/bin/epolltest cost",
                "/bin/epolltest abi",
                # /proc/epollstat per-instance attribution (lane epattr).
                "/bin/epolltest stat",
                "/bin/epolltest churn 20",
                # + a non-leader thread forking in a loop (lane tforkhang).
                "/bin/epolltest churn 20 tfork",
                # Nested-epoll lost-wakeup stress, panel shape (lane nestep).
                "/bin/epolltest nest",
                # A descriptor that becomes ready while it is added to an instance another thread is parked on.
                "/bin/epolltest race",
                # No edge of an EPOLLET registration is lost: timers, signals, pidfds, datagram room, shutdown, the kernel log.
                "/bin/epolltest edge",
                # One open file used by several threads and processes at once: every
                # byte, record and directory entry exactly once (lane fpos).
                "mkdir -p /home/fpos && /bin/fpostest /home/fpos", "mkdir -p /tmp/fpos && /bin/fpostest /tmp/fpos",
                "mkdir -p /home/fposo/l /home/fposo/u /home/fposo/w /home/fposo/m && mount -t overlay overlay -o lowerdir=/home/fposo/l,upperdir=/home/fposo/u,workdir=/home/fposo/w /home/fposo/m && { /bin/fpostest /home/fposo/m && /bin/fpostest -l /home/fposo/m; r=$?; umount /home/fposo/m; test $r = 0; }",
                "mkdir -p /home/fpos /tmp/fpos && /bin/fpostest -l /home/fpos /tmp/fpos",
                # A socket closed by one thread while another is inside a call on it (lane sockgen).
                "/bin/sockrace",
                # A loop device's file taken away or changed in use, and opens of a loop device being removed.
                "mkdir -p /home/fposL /tmp/fposL && /bin/fpostest -L /home/fposL /tmp/fposL", "mkdir -p /home/fposM /tmp/fposM && /bin/fpostest -M /home/fposM /tmp/fposM",
                # 5000 spawn/join + 2500 detached threads: VMAs/VmSize/RSS stay flat (lane threadleak).
                "/bin/pthreadtest churn 5000",
                # kmscube on the v3d UAPI stub (lane kmscube2, openbugs L11.8):
                # sync-file fence export + ADDFB2 of a v3d BO. The override is
                # needed only in QEMU, where Mesa names the driver from the
                # virtio-gpu PCI id before DRM_IOCTL_VERSION. Always disarmed.
                # aarch64 only: the x86_64 megadriver has no v3d.
                "if [ \"$(uname -m)\" = aarch64 ]; then drmsmoke --arm-v3d && MESA_LOADER_DRIVER_OVERRIDE=v3d kmscube -c 30; __k=$?; drmsmoke --disarm-v3d; test $__k = 0; fi",
                "/bin/timertest", "/bin/clocktest", "/bin/vdsotest", "/bin/jobtest", "/bin/waittest",
                "/bin/sigchldtest", "/bin/vfstest", "/bin/nettest", "/bin/ip6test", "/bin/netlinktest", "/bin/pkttest", "/bin/nfttest", "/bin/udpselftest", "/bin/udptest", "/bin/scmtest ping", "/bin/scmtest mcastns", "/bin/tcpresv", "/bin/pcachetest",
                "/bin/oomtest failsites", "/bin/oomtest sigorder", "/bin/oomtest procseq", "/bin/oomtest ckbuf read", "/bin/oomtest ckbuf queue", "/bin/oomtest ckbuf mounts",
                "/bin/oomtest mntgrow user", "/bin/oomtest mntgrow ns", "/bin/oomtest mntgrow host", "/bin/oomtest mntgrow perm", "/bin/oomtest mntgrow mid", "/bin/oomtest mntgrow caches", "/bin/oomtest mntgrow race", "/bin/oomtest mntgrow names", "/bin/oomtest mntgrow f2fs",
                "/bin/procmax", "/bin/syscalltest", "/bin/abitest", "/bin/membartest", "/bin/uaccesstest", "/bin/proctest", "/bin/elfbsstest /tmp /root", "/bin/chroottest", "/bin/sh -c 'mkdir -p /mnt/ctmp && mount -t tmpfs none /mnt/ctmp; /bin/chroottest -d /mnt/ctmp; r=$?; umount /mnt/ctmp; exit $r'", "/bin/vfstest chrootsb", "/bin/mnttest", "/bin/mnttest reapkill", "/usr/sbin/mbrtool selftest", "/bin/nstest", "/bin/tuntest", "/bin/leandros-installer --self-test-setup", "/bin/brtest", "/bin/cgtest", "/bin/ovltest", OVLREUSE, "/bin/ovlmknodtest", "/bin/idmaptest", "/bin/inotifytest", "/bin/captest", "/bin/devmemtest", "/bin/seccomptest", "/bin/bpftest", "/bin/preadtest", "/bin/netctltest", "/bin/kmodctltest", "/bin/bttest", "/bin/pstest", "/bin/utmptest", "/bin/camtest --probe",
                # A real GLib GFileMonitor (musl, ports/pipewire/gfilemon.c) over inotify on tmpfs + f2fs (lane filemon).
                "/usr/bin/gfilemon /run /root",
                # kexec tool: load + unload only (non-destructive).
                # A blocking pipe write of >PIPE_BUF delivers every byte (lane pipefix).
                "/bin/sh -c '[ \"$(dd if=/dev/zero bs=1M count=2 2>/dev/null | wc -c)\" = 2097152 ]'",
                # A brace group / subshell in a pipeline runs concurrently with its reader: more output than the pipe holds must not deadlock (lane pipehang).
                "/bin/sh -c '[ \"$({ dd if=/dev/zero bs=1M count=1 2>/dev/null; } | wc -c)\" = 1048576 ] && [ \"$( (dd if=/dev/zero bs=1M count=1 2>/dev/null | cat) | wc -c)\" = 1048576 ]'",
                # A function as a pipeline element (own task), a 45 KB builtin echo loop into `while read` (blocking builtins must not starve the runtime: also with LEANDROS_SMP=1), and a builtin loop ended by the reader closing (EPIPE ends the group, status 141) (lane pipehang).
                "/bin/sh -c 'f() { dd if=/dev/zero bs=1M count=1 2>/dev/null; }; [ \"$(f | wc -c)\" = 1048576 ]'",
                "/bin/sh -c '{ i=0; while [ $i -lt 5000 ]; do echo 12345678; i=$((i+1)); done; } | while read l; do :; done; [ $? -eq 0 ]'",
                "/bin/sh -c '[ \"$({ while :; do echo y; done; } | head -1)\" = y ]'",
                # A pipeline element dying of SIGPIPE must not end the shell that runs the pipeline (last element writes to a closed pipe) (lane pipehang).
                "/bin/sh -c 'f=/tmp/ph1.$$; rm -f $f; /bin/sh -c \"true | { sleep 1; while :; do echo y; done; }; echo after >$f\" | true; sleep 3; [ -s $f ]; r=$?; rm -f $f; [ $r -eq 0 ]'",
                # With a PIPE trap a write to a closed pipe is a plain error, the loop goes on (bash: fail1 fail2 fail3) (lane pipehang).
                "/bin/sh -c '[ \"$({ { trap \"\" PIPE; sleep 1; for i in 1 2 3; do echo y || echo fail$i >&2; done; } | true; } 2>&1 | grep -c ^fail)\" = 3 ]'",
                # A list in the background goes on when the shell becomes another program or ends, `exec` in it keeps the process, and `$!` of a loop can be killed.
                "/bin/sh -c 'd=/tmp/.bgx$$; rm -f $d; (sleep 1; echo sub > $d) & exec sh -c \"sleep 4; grep -q sub $d; r=\\$?; rm -f $d; exit \\$r\"'",
                "/bin/sh -c 'd=/tmp/.bgy$$; rm -f $d; sh -c \"{ sleep 1; echo end; } > $d 2>&1 &\"; sleep 4; grep -q end $d; r=$?; rm -f $d; exit $r'",
                "/bin/sh -c '(exec sleep 60) & p=$!; sleep 2; kill $p || exit 1; sleep 1; ! kill -0 $p 2>/dev/null'",
                "/bin/sh -c 'while :; do sleep 0.2; done & p=$!; sleep 1; kill $p && wait; ! kill -0 $p 2>/dev/null'",
                "/bin/sh -c '(sleep 1; exit 3) & wait $!; [ $? -eq 3 ]'",
                # `$!` is known at once although the command cannot start before the FIFO has a writer, and it is the program.
                "/bin/sh -c 'd=/tmp/.bgf$$; mkfifo $d; sh -c \"read x; [ \\$x = \\$\\$ ]\" <$d & p=$!; sleep 3; [ -n \"$p\" ] || exit 1; echo $p >$d; wait $p; r=$?; rm -f $d; exit $r'",
                "/bin/sh -c '/bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd --append=x && /bin/kexec -u'",
                # ripgrep (rg): file match, recursive dir walk, stdin, exit codes 0/1.
                "/bin/sh -c 'rg --version >/dev/null && rg -n root /etc/passwd >/dev/null && rg -l root /etc >/dev/null && echo foo | rg -q foo && { echo foo | rg -q zzz; [ $? -eq 1 ]; }'",
                "/bin/sh -c '[ \"$(echo foo | grep -c foo)\" = 1 ] && grep -n root /etc/passwd >/dev/null && grep -r PATH /etc >/dev/null && echo ab | grep -q \"a\\\\|zz\" && { grep -q x /nonexistent 2>/dev/null; [ $? -eq 2 ]; } && { echo foo | grep -q zzz; [ $? -eq 1 ]; }'",
                "/bin/sh -c 'echo foo | grep -c zzz | grep -qx 0 && echo foo > /tmp/gc1 && echo bar > /tmp/gc2 && { grep -c foo /tmp/gc1 /tmp/gc2 | grep -qx \"/tmp/gc2:0\"; } && { grep -c foo /tmp/gc1 /tmp/gc2 | grep -qx \"/tmp/gc1:1\"; } && { echo foo | grep -v -c foo | grep -qx 0; } && { echo foo | grep -vc zzz | grep -qx 1; } && { echo foo | grep -q foo; } && { echo foo | grep -q zzz; [ $? -eq 1 ]; } && { echo foo | grep -l foo >/dev/null; } && { echo foo | grep -l zzz >/dev/null; [ $? -eq 1 ]; } && { echo foo | grep -c foo /nonexistent >/dev/null 2>&1; [ $? -eq 2 ]; } && rm -f /tmp/gc1 /tmp/gc2'",
                # su + sudo (sudo-rs): identity, groups, env, auth, policy.
                "/bin/sudotest",
                # Scheduler stress (lane percpu): lost wakes, stop/cont, group
                # exit, MT fork/exec, fairness, reaping storm; short mode.
                "/bin/schedstress short",
                # Process lifetime (lane proclife): a killed multithreaded
                # group is waitable only once its fds and memory are gone; a
                # non-leader execve raced by SIGKILL / the leader's
                # exit_group; what the exec'd image inherits.
                "/bin/killmt 40 proclife",
                # The NetworkManager shim (mock backend) through nmrs, the
                # applet's library; --quick skips the 25 s snapshot storm.
                # dbus-run-session is a script: the kernel has no #! binfmt.
                "/bin/sh /usr/bin/dbus-run-session -- /bin/nmtest --spawn --quick",
                # org.bluez shim (COSMIC Bluetooth applet/Settings) over btd on
                # bttest's scripted controller: scan, pair, connect, remove.
                BLUEZ_CHECK, BTHID_STATS_CHECK,
                # xdg-desktop-portal activation (Screenshot/FileChooser, cosmic
                # backend), timedate1, SwitcherooControl and the a11y bus.
                "/bin/sh /usr/bin/dbus-run-session -- /usr/libexec/leandros-sysbus svc-test",
                # busd activation vs the dbus-daemon contract, no portal: a service
                # that claims its name after 40 s is waited for, one that exits
                # unclaimed fails at once (Spawn.ChildExited), one that never claims
                # fails at the 120 s cap with TimedOut, an unknown name is ServiceUnknown.
                "/usr/libexec/leandros-sysbus activation-test", BUSCTL_CHECK,
                # PackageKit facade over apk (cosmic-store backend): activation,
                # resolve/search/install/remove through pkcon's client code,
                # refusal of the helper to anybody but root. Needs network.
                "/bin/sh /usr/bin/dbus-run-session -- /usr/libexec/leandros-sysbus pk-test",
                # The password question of package changes: own users, agent and a stand-in for apk in
                # a mount namespace of its own. No network, no package is changed. Also who may register as
                # the session's password dialog.
                "/usr/libexec/leandros-sysbus pk-auth-test",
                # The fprint relay and login1's unlock calls on private buses, with a
                # stand-in for fprintd and callers in and out of a sandbox. The services keep their names.
                "/usr/libexec/leandros-sysbus lockbus-test",
                # A login by fingerprint on the real system bus: only the service's owner sends its signals,
                # only the bus says that it has left, sudo and su do not take the bus address from their
                # caller, and users without rights cannot take a service's name.
                "/usr/libexec/leandros-sysbus fprint-login-test",
                # Input on one evdev device wakes no waiter on another (QMP
                # tablet motion vs a waiter parked on the keyboard).
                "host:evherdtest.py",
                # EVIOCGKEY reports held buttons/keys, also after a SYN_DROPPED.
                "host:evgkeytest.py",
                # Serial-console bytes reach no event0 reader; the opt-in
                # serial-kbd node gets mapped press+release pairs (L12 #67).
                "host:serialkbdtest.py",
                # Blocked /dev/netctl and console readers park narrow and
                # still wake on a snapshot, a cursor report, a key, a UART byte.
                "host:pollnarrowtest.py",
                # A TCP listener's pollers (EPOLLET, poll, select) park on its
                # own key and every connect reaches them within 20 ms.
                "host:listentagtest.py",
                # Blocked VFS waiters (flock/F_SETLKW, signalfd, inotify,
                # static fds, /dev/pipewire, DRM and evdev reads) park narrow
                # and wake on their event (lock release, signal, flip, input).
                "host:vfstagtest.py",
                # Blocking recv/connect and unbound/ICMP socket pollers park
                # narrow and still wake within 20 ms of the real event.
                "host:nettag2test.py",
                # Console poll/epoll, empty poll/select sets and VT_WAITACTIVE
                # park narrow and wake on input / their deadline / a VT switch.
                "host:kparkstest.py",
                *PARTS["host:sshsmoke.py"],
                # libflatpak appstream refresh from a local ostree remote: pull of appstream2/<arch> + extraction (lane appstream; needs network for apk).
                "host:appstreamtest.py",
                # Network-free Flatpak: local ostree repo (runtime + app), --user install, run through the real bwrap sandbox, uninstall (lane flatrun).
                "host:flatpaktest.py",
                # Link flap/watch (own boot, ~110 s on both arches; lane suiteharness).
                "host:netwatchtest.py",
                # V4L2 compliance of the vdec-test node /dev/video13 (~21 s on both arches; needs vdec.test=1, set below for regress; lane hevccrop).
                "/usr/bin/v4l2-compliance -d /dev/video13",
                # Hung virtio-blk backend: slow-request warning, system alive, completes on resume (~40 s; lane blkhang).
                "host:blkhangtest.py",
                # Virtio-blk I/O error completion (blkdebug inject-error): mapped fault = SIGBUS, read() = EIO, system alive (~22 s; lane blkfaultfix).
                "host:blkfaulttest.py",
                # cargo test of every stand-alone host test crate, which no build compiles (host only, no boot; ~40 s cold).
                "host:hostunittest.py",
                *PARTS["host:hostcratetest.py"],
                "host:hostcratetest.py lib/ext4-core",
                "host:hostcratetest.py lib/xfs-core",
                "host:hostcratetest.py lib/xfs-log",
                "host:hostcratetest.py servers/f2fs",
                # Every loadable module builds, links against the kernel export table and validates (host only, no boot; ~30 s warm; lane i915mod).
                "host:kmodbuildtest.py",
                # Private =m kernel: kmodctl load/unload of virtio_net, nvme (EBUSY while open), iwlwifi/brcmf (+sdhci on aarch64); booted build-id checked (~3 min; lane kmodint).
                # Checkpoint tail under injected memory and write failures, judged by Linux (linuxtool); also suite "f2fstail".
                "host:f2fstailtest.py",
                # f2fs with blocks that cannot be read: every change, file data, the mount and its journal replay (Linux checks); also suite "f2fsreaderr".
                "host:f2fsreaderrtest.py",
                "host:kmodsuitetest.py",
                # File-system module ABI: private =m kernel, hellofs load/mount/serve/EBUSY/device read/unload x3 (lane kfsabi).
                "host:fsabitest.py",
                # xfs as a module (XFS_FS=m): autoload, EBUSY (mounted/fd/mmap/detached), reload x3, blacklist, 200x race, xfsro+xfsrecov (lane xfsmod).
                "host:fsmodtest.py",
                # lazy umount (MNT_DETACH) of f2fs and overlay with an fd / mmap holder, second mount of one device, umount -l vs mount race (lane xfsmodgap).
                "host:lazyfstest.py",
                # FUSE as a module (FUSE_FS=m): autoload, EBUSY, daemon, fusetest, reload x3, 100x race, blacklist (lane fusemod6b).
                "host:fusemodtest.py",
                # overlay as a module (OVERLAY_FS=m): autoload, copy-up, EBUSY while mounted, ovltest, reload x3, race, blacklist (lane ovlmod).
                "host:ovlmodtest.py",
                # Console must not starve serial RX; NVMe MSI-X vectors (<30 s each; lane suitefail).
                "host:uartgaptest.py", "host:conlosstest.py", "host:conlossnoisetest.py", "host:nvmemsixtest.py", "host:nvmedroptest.py", "host:a64itstest.py", "host:zen4boottest.py", "host:reboottest.py", "host:wdttest.py", "host:usbstalltest.py", *PARTS["host:espresettest.py"], "host:a64acpitest.py", "host:cmdlinetest.py", "host:kerneltagtest.py",
                # Out-of-tree host suites that were solo-green 3x x86_64 KVM + aarch64 TCG (lane hostcov 2026-11-22): USB unplug, F2FS checkpoint, power control (~2-5 min each).
                *PARTS["host:usbunplugtest.py"], "host:f2fscptest.py", "host:powerctltest.py",
                # Uevent socket: MSG_CTRUNC and ENOBUFS after an overflow, with a USB keyboard hot-added over QMP (own boot with xhci; was in no suite).
                "host:uevtesttest.py",
                # Input event paths in the running VM (lane regresscov2; ~20 s total).
                "host:evbtntest.py", "host:evclocktest.py", "host:hidkeytest.py",
                # Root `podman run --rm alpine echo hi` (OCI masked /proc paths; lane procbind). Skips without the alpine image.
                "host:podsmoketest.py",
                # A virtio mouse beside keyboard and tablet: its own relative node (own boot).
                "host:virtiomousetest.py",
                # f2fs nid allocator never re-hands a live nid. Own boot: it
                # stops this VM, so it must come after every suite that uses it.
                "host:f2fsnidtest.py",
                # Unknown-outcome checkpoint commit: acked fsyncs survive (own boot, stops this VM).
                "host:f2fscommittest.py",
                "host:blkflushtest.py", "host:blkflushtest.py --dev nvme", "host:usbflushtest.py", "host:usbflushtest.py discard",
                # Atomic small writes: checkpoints per write (plain 1, cosmic-config 2) and power cuts
                # between fsync / rename / dir fsync (lane f2fsckpt3; own boots, stops this VM).
                *PARTS["host:f2fsckpttest.py"], "host:f2fsfulltest.py",
                # Netwatch trial watch end to end through deploy-kernel (lane slowtier 2026-11-22; ~8 min x86_64 KVM, ~16 min aarch64 TCG, scheduled first as the longest shard job).
                *PARTS["host:trialwatchtest.py"],
                # Space reuse on a small f2fs volume: churn writes N x capacity,
                # statfs/ENOSPC and fsck invariants (lane f2fsgc; own boot, stops this VM).
                # A spin-locked caller reading a file (the wifi-brcmf ctl poll) must not stall f2fs
                # under bulk writes on a throttled disk (lane f2fsatomic; own boot, ~4 min).
                "host:f2fsatomictest.py",
                # A late-answering virtio-blk lock holder must not leave other CPUs without timer ticks
                # (lane f2fswatchdog; own boot, ~2.5 min).
                "host:blkstealtest.py",
                "host:f2fsdiotest.py", "host:f2fsdiotest.py --dev nvme",
                "host:f2fsgctest.py",  # default factor 8: the 2026-11-15 statfs/ENOSPC bug only showed at churn round 27
                # Vulkan swapchain on a Wayland surface presented to cosmic-comp (--venus, x86_64 only; own boot, ~3 min).
                "host:vkwltest.py",
                # Wayland frame callbacks while outputs are off (lane regresscov2; own boot, ~1.5 min).
                "host:blanktest.py",
                # A corner radius or padding too large for the surface must not end the client, the panel for one (own boot, ~1.5 min).
                "host:cornertest.py",
                # xdg-desktop-portal Screenshot in a live COSMIC session: response 0 + non-empty PNG (lane portalreg; own boot).
                "host:portalshottest.py",
                # pid-ns zap timeout log + recovery via the pidns.zaptest=1 hook (own boot).
                "host:pidnszaptest.py",
                # Dead local LAPIC tick, 4 boots (fixmask 7/1/2/0), ~4-5 min on x86_64/KVM (lane deadtimer2).
                "host:deadtimertest.py",
                # A real suspend to RAM, woken by the RTC alarm (x86_64; own boot with pm.s3=1 nosmp, ~2 min).
                "host:s3guesttest.py",
                # The same with the root on an NVMe disk: the driver's suspend and resume hooks.
                "host:s3guesttest.py x86_64 s3guest-nvme nvme",
                *ALONENEW,
                # Must stay last: it stops this VM and boots its own (wifi_sim
                # self-test on a second NIC, see wifisimtest.py).
                "host:wifisimtest.py"],
    # nettest finds the gateway in /proc/net/route and the DNS server in
    # /etc/resolv.conf, so it runs unchanged on slirp (10.0.2.x) and on
    # socket_vmnet (192.168.105.x); LEANDROS_NET=user forces slirp. Its DNS
    # cases resolve example.com, so the host needs internet access.
    "busdact": ["/usr/libexec/leandros-sysbus activation-test", BUSCTL_CHECK],
    "lockbus": ["/usr/libexec/leandros-sysbus lockbus-test", "/usr/libexec/leandros-sysbus fprint-login-test"],
    "leakdns": ["/bin/leakns 16", "/bin/sh /usr/bin/dbus-run-session -- /usr/libexec/leandros-sysbus pk-test"],
    "pkauth": ["/usr/libexec/leandros-sysbus pk-auth-test"],
    "pktest": ["/bin/sh /usr/bin/dbus-run-session -- /usr/libexec/leandros-sysbus pk-test"],
    "net": ["/bin/nettest"],
    "ip6": ["/bin/ip6test"],
    "unixsock": ["/bin/scmtest", "/bin/scmtest bind"],
    "peercred": ["/bin/scmtest", "/bin/scmtest cred"],
    "netlink": ["/bin/netlinktest"],
    "nft": ["/bin/nfttest"],
    "tun": ["/bin/tuntest"],
    "bridge": ["/bin/brtest"],
    "packet": ["/bin/pkttest"],
    # socket_vmnet head-of-line guard (L5.13): wedges the shared bridge with a
    # client that never reads, checks driver.py's probe sees it and that it
    # heals. Not in regress: while it runs, every vmnet VM on this Mac is deaf.
    "vmnethealth": ["host:vmnethealth.py --selftest"],
    # Nested epoll sets on the ready list: correctness, then the cost bench
    # (`epolltest costbench` prints µs per call, probes and useless wakes).
    "epollcost": ["/bin/epolltest cost", "/bin/epolltest costbench"],
    # Cross-thread wakes of poll/epoll/futex waiters (eventfd, pipe, AF_UNIX, timerfd) and blocking pipes.
    "wakepoll": ["/bin/wakepolltest"],
    "epolledge": ["/bin/epolltest edge"],  # edge-triggered epoll: no event of any kind of descriptor is missed
    # lane epollabi: epoll_ctl EINVAL/ELOOP/EPOLLEXCLUSIVE rules, and the
    # poll() cost bench (`pollbench`: ns per call, probes per woken call).
    "epollabi": ["/bin/epolltest abi", "/bin/polltest", "/bin/epolltest pollbench"],
    # UDP semantics and the EPOLLET edges of UDP/ICMP/TCP listeners (loopback).
    "udp": ["/bin/udptest", "/bin/scmtest udpmax", "/bin/scmtest ping", "/bin/scmtest mcastns"],
    # Large TCP send/recv reserve/commit: byte-exact streams, close/RST stress, MSG_PEEK (lanes txresv/rxresv).
    "tcpresv": ["/bin/tcpresv"],
    "tcpstream": ["/bin/tcpstream 4"],
    "tcpstream0": ["/bin/tcpstream 0"],
    "loshardtest": ["/bin/loshardtest 4"],
    "vfs": ["/bin/vfstest", "/bin/f2fstest odirect /home", "/bin/f2fstest umountbusy /home"],
    # Wakeup latency of every blocking path (lane wakeup): fork+wait, pipe/socket/poll/epoll RTT,
    # futex, signal, nanosleep, affinity. Fails on tick-quantised (>= ~2 ms) wakes.
    "wakelat": ["/bin/wakelat"],
    # Boot self test of keyed poll wakes: a colliding key wakes nobody, the real one does (own boot: sched.keyselftest=1).
    "keysel": ["/bin/sh -c 'i=0; while [ $i -lt 90 ]; do dmesg | grep -q \"KEYSELFTEST. result=\" && break; sleep 1; i=$((i+1)); done; dmesg | grep KEYSELFTEST; dmesg | grep -q \"KEYSELFTEST. result=PASS\"'"],
    # Scheduler fairness / latency across CPUs (lane starvefix): relative-lag migration must keep CPU hogs fair
    # (schedstress fair), wakes prompt, and no spinner starved.
    "starve": ["/bin/schedstress short fair", "/bin/schedstress short pinstarve", "/bin/schedstress short nicemig", "/bin/schedstress short pullchurn", "/bin/schedstress short pullchurn2", "/bin/schedstress short twowake", "/bin/schedstress short heavylone", "/bin/schedstress short latestart", "/bin/schedstress short cputime", "/bin/schedstress short pingpong", "/bin/wakelat", "/bin/polltest", "/bin/smpwaketest"],
    # Narrow poll parks of blocked /dev/netctl and console readers.
    "pollnarrow": ["host:pollnarrowtest.py"],
    # Narrow poll parks of TCP listeners, and their accept latency.
    "listentag": ["host:listentagtest.py"],
    # Narrow poll parks of blocked VFS waiters, and their wake on a real event.
    "vfstag": ["host:vfstagtest.py"],
    # Narrow parks of blocking socket I/O and of sockets with no object yet.
    "nettag2": ["host:nettag2test.py"],
    # Narrow kernel parks: console poll/epoll, empty poll sets, VT_WAITACTIVE.
    "kparks": ["host:kparkstest.py"],
    # Root `podman run --rm alpine echo hi` (skips without the LEANDROS_IMAGE_ARCHIVE image).
    "podsmoke": ["host:podsmoketest.py"],
    # podman on the native overlay driver, root and rootless (needs LEANDROS_IMAGE_ARCHIVE image).
    "podovl": ["host:podovltest.py"],
    # The four podman tests with overlay as the default storage driver (needs LEANDROS_IMAGE_ARCHIVE image).
    "podovlsuite": ["host:podovlsuitetest.py"],
    # File systems made with libfuse: fuse-overlayfs of the image; sshfs from the package server, a suite of its own because it needs
    # the network.
    "libfuse": ["host:libfusetest.py"],
    "sshfs": ["host:libfusetest.py sshfs"],
    "memfd": ["/bin/memfdtest"],
    "memfdmemfs": ["/bin/memfdtest", "/bin/pcachetest quick", "/bin/scmtest", "/bin/abitest uring"],  # booted with io_uring=1 and the memfd.memfs= that is not the default (set below): memfds, their seals and ring buffers in them where `memfd` does not have them (memfs, or the VMO pool once memfs is the default)
    "memfdbench": ["/bin/memfdbench"],
    "allocbench": ["/bin/memfdbench free", "/bin/allocbench"],  # timing, no gate: what giving freed memory back costs an allocator, and a program with jemalloc
    "tablebench": ["/bin/fdmaxtest tablebench"],  # timing, no gate: fork, unshare and exec with 20 and 10000 descriptors (null, sockets)
    # Root podman on the default bridge network (needs LEANDROS_IMAGE_ARCHIVE image).
    "podbridge": ["host:podbridgetest.py"],
    # podman pause/unpause freeze and resume a container (needs LEANDROS_IMAGE_ARCHIVE image).
    "podpause": ["host:podpausetest.py"],
    # Rootless podman on the default pasta network, as user leandro (needs LEANDROS_IMAGE_ARCHIVE image).
    "podpasta": ["host:podpastatest.py"],
    # /proc/<pid>/comm, prctl names and /bin/ps.
    # /proc on fscore::synth (lane procfs): task/, zombies, "(deleted)", stable inodes, seq reads, plus the pid-dir readers.
    "proc": ["/bin/proctest", "/bin/elfbsstest /tmp /root", "/bin/pstest", "/bin/procdirfdtest"],
    # The readers of /proc with the tests that look at it through another root, namespace or owner.
    "procopt": ["/bin/proctest", "/bin/pstest", "/bin/procdirfdtest", "/bin/chroottest", "/bin/nstest", "/bin/fusetest owner"],
    "procps": ["/bin/pstest"],
    "utmp": ["/bin/utmptest"],
    # /dev/netctl: permission model, event stream, profiles (runs as root).
    "netctl": ["/bin/netctltest"],
    "kmodctl": ["/bin/kmodctltest"],
    "ns": ["/bin/nstest"],
    "procdirfd": ["/bin/procdirfdtest"],
    "pidnszap": ["/bin/nstest --zaptmo"],
    "pidnszaphost": ["host:pidnszaptest.py"],
    "mnt": ["/bin/mnttest", "/bin/mnttest reapkill", MNT_CHECK],
    # mount(8): fstab options, mount -a, /sbin/mount.<type>, exit codes; per-mount flags shown and in force. Faults with a card are SKIP (known fault).
    "mountopt": ["/bin/mountopt"],
    # The same and the mount namespaces with the other value of vfs.mnttree than the kernel's default (a mount tree for init: covered
    # mounts, propagation), so that both stay tested.
    "mnttree": [f"host:suitetest.py {s} --cmdline vfs.mnttree={1 - MNTTREE_DEFAULT}" for s in ("mountopt", "mnt")],
    # FUSE on fscore::serve (lane fuse1): hello daemon + the counting/hostile daemon.
    "fuse": ["/bin/fusetest"],
    "fuseoom": ["/bin/fusetest oom"],  # writes to a FUSE write-back mount while another process holds all memory (1G guest)
    # tmpfs on fscore (lane memfs): generic cases always, the memfs-only ones unless the kernel runs tmpfs.memfs=0 (memfs is the default; --cmdline tmpfs.memfs=0 exercises the pool path).
    "memfs": ["/bin/memfstest"],
    # Everything tmpfs on memfs: memfds and the built-in /tmp, /dev/shm and /run too (own boot: memfd.memfs=1 tmpfs.builtin=all, set below).
    "memfsall": ["/bin/memfstest", "/bin/memfdtest", "/bin/shmtest", "/bin/scmtest", "mkdir -p /tmp/fpos && /bin/fpostest /tmp/fpos", "/bin/mnttest"],
    "nsrun": ["/bin/mnttest nsrun"],
    # An overwrite of a cached page that copies once (own boot: fscore.onecopy=1 or 2, set below): f2fs and a mounted tmpfs.
    **{f"onecopy{n}": [f"grep -q fscore.onecopy={n} /proc/cmdline", "/bin/memfstest", "/bin/pcachetest quick",
                       "mkdir -p /home/fpos && /bin/fpostest /home/fpos",
                       "mkdir -p /home/ow && /bin/ec2bench speed /home/ow overwrite256,overwrite4k,overwrite64k,overwrite4k4",
                       "mkdir -p /run/ow && mount -t tmpfs none /run/ow && { mkdir /run/ow/fpos && /bin/fpostest /run/ow/fpos && /bin/ec2bench speed /run/ow overwrite256,overwrite4k,overwrite64k,overwrite4k4; r=$?; umount /run/ow; test $r = 0; }"]
       for n in (1, 2)},
    "ovl": ["/bin/ovltest", OVLREUSE],
    "ovlreuse": [OVLREUSE],
    "ovlmode": [OVLMODE],
    # 5 x 8 ovltest passes (each < 60 s on aarch64 TCG) while a sibling keeps committing checkpoints (f2fs recycles inode numbers only then).
    "ovlloop": OVLLOOPS,
    "ovlmknod": ["/bin/ovlmknodtest"],
    "bpf": ["/bin/bpftest"],
    "idmap": ["/bin/idmaptest"],
    # inotify (on by default; with --cmdline vfs.inotify=0 only the kill-switch guard runs).
    "inotify": ["/bin/inotifytest"],
    "inotifyforce": ["/bin/inotifytest force"],
    "gfilemon": ["/usr/bin/gfilemon /run /root"],
    "cgroup": ["/bin/cgtest", "/bin/killmt 2000 cgroup"],
    # The cpu controller of cgroup v2: cpu.stat, cpu.max, cpu.weight (measures CPU shares, so not in the default regress).
    "cgcpu": ["/bin/cgtest cpu"],
    # The simulated Wi-Fi (kernel wifi_sim + wifi_mgr) self-test in its own boot.
    "wifisim": ["host:wifisimtest.py"],
    "psklog": ["host:psklogtest.py"],
    # lane piserialxfer: serial-console push (bootstrap + 5.6 MB) and kexec; leaves the VM kexec'd.
    "serialxfer": ["host:serialxfertest.py"],
    # lane kexecfdt: the kexec boot FDT block returns to the map along a gen1..gen4 chain (leaves the VM kexec'd).
    "kexecfdt": ["host:kexecfdttest.py"],
    "kvmvhe": ["host:kvmvhetest.py"],
    # lane el2stub: the EL2 hypervisor stub hands EL2 down kexec chains (aarch64 TCG, virtualization=on; needs BUILD_KVM_SIBLING=1 build; leaves the VM kexec'd).
    "kexecel2": ["host:kexecel2test.py"],
    # kvm-plan step 7a: unmodified QEMU -accel kvm inside the guest (aarch64 TCG, CONFIG_KVM=y, network for apk; opt-in, not in regress)
    "kvmqemu": ["host:kvmqemutest.py"],
    "kvmqemuv2": ["host:kvmqemutest.py"],
    # svm.md lane 13 (M2): unmodified QEMU -accel kvm,kernel-irqchip=split inside the x86_64 guest (nested SVM, network for apk; opt-in)
    "kvmqemux86": ["host:kvmqemux86test.py"],
    "kvmqemumig": ["host:kvmqemutest.py"],  # only the save/restore (migrate to a file and back) nested-guest case
    # lane kmodblk: a kexec'd kernel mounts root with VIRTIO_BLK=m (CONFIG_VIRTIO_BLK=m build only).
    "kexecblk": ["host:kexecblktest.py"],
    # lane kexecacpi: x86_64 ACPI tables in Reserved RAM above 2 GiB survive kexec (own boot, 6G + max-ram-below-4g=3G).
    "kexecacpi": ["host:kexecacpitest.py"],
    # lane trybootkexec: a kexec'd kernel ignores an inherited leandros.tryboot=1 (no deadline reset); kexec --reuse-cmdline drops it (leaves the VM kexec'd).
    "kexectryboot": ["host:kexectrybootest.py"],
    # lane stealtime: pv steal/kvmclock records disarmed across a 3-hop kexec chain (x86_64 KVM; leaves the VM kexec'd).
    "kexecsteal": ["host:kexecstealtest.py"],
    # lane vkwltest: Venus Vulkan swapchain -> cosmic-comp over Wayland, frame callbacks counted (x86_64 only, own boot).
    "vkwl": ["host:vkwltest.py"],
    "vkwlload": ["host:vkwlload.py"],  # vkwl 900 frames + /proc/drm/fence_stats before/after
    # lane dtbres: devices behind PCIe root port -> PCI-PCI bridge (own boot).
    "pcibridge": ["host:pcibridgetest.py"],
    # lane mcfgseg: MCFG records (segment + bus range) kept; device behind a pxb-pcie expander (bus 0x41) enumerated (own boot, x86_64).
    "mcfgseg": ["host:mcfgsegtest.py"],
    # lane nitrox86: x86_64 with no PIT/HPET/i8042/display (EC2 Nitro-like): login on serial, TSC stated, clock true (own boot).
    # lane vdso: vDSO time fast path (image, vs-syscall, threads/CPUs monotonic, settimeofday, fallback, fork/exec, vvar RO).
    "vdsotest": ["/bin/vdsotest"],
    # CPU-time clocks of other threads and processes, CLOCK_TAI, clock_getres, timers on them.
    "clocktest": ["/bin/clocktest"],
    "nitrox86": ["/bin/timertest", "host:nitrotest.py"],
    # lane ec2qemu: as nitrox86 with CPUID leaves 0x15/0x16 hidden (-cpu host,level=0xd): kvmclock must supply the TSC rate.
    "nitrolevel": ["/bin/timertest", "host:nitrolevel.py"],
    # kvm-plan: /dev/kvm API, memslot, MMIO/PSCI/vtimer/WFI exits, kick (aarch64 TCG, virtualization=on; GICv3 / GICv2 machine).
    "kvm": ["/bin/kvmtest all", "/bin/pidwraptest kvmexec"],
    "kvmmte": ["/bin/kvmtest excmte", "/bin/kvmtest mteslots"],  # lane kvmmte: guest MTE (KVM_CAP_ARM_MTE) on TCG `virt,virtualization=on,mte=on` + `-cpu max`
    # lane svmrun: x86_64 /dev/kvm on AMD SVM (own VMM, userspace irqchip); needs CONFIG_KVM=y and an SVM-capable outer CPU
    # (nested: `-cpu host,+svm` under KVM, or TCG `-cpu max`). SKIPs without SVM.
    "kvmx86": ["/bin/kvmtest all"],
    # The options that are off by default, all on: main() gives them to the kernel. The first command fails where something cannot be tested.
    "kvmx86opt": ["/bin/kvmtest -s caps kvmclock tsc tscscale tscdeadline segcheck pic ioapic largepages smm", "/bin/kvmtest all"],
    "kvmgen": ["host:kvmgentest.py"],
    "kvmgate": [],  # meta-suite, see KVMGATE / run_meta (kvmcfgq)
    "kvmv2": ["/bin/kvmtest all"],
    # lane el2drop: a NON-KVM kernel entered at EL2 with E2H=1 + MMU on (Limine + virtualization=on) must boot and drop to EL1.
    "el2boot": ["/bin/true", "/bin/sh -c 'dmesg | grep -q \"running at EL1\"'"],
    "usbisoch": ["host:usbisochtest.py"],
    "blkslow": ["host:blkslowtest.py"],
    "s3gs": ["host:s3gstest.py"],
    "heldcpu": ["host:heldcputest.py"],
    "vmmove": ["host:vmmovetest.py"],
    "ptrace": ["/bin/exectest ptrace off", "host:ptracetest.py"],
    "landlock": ["/bin/landlocktest", "host:landlocktest.py"],
    "blksteal": ["host:blkstealtest.py"],
    # 12 extra virtio-blk data disks all appear in /dev and mount (own boot, openbugs #83).
    "blkmany": ["host:blkmanytest.py"],
    # SATA disks behind AHCI (kernel with CONFIG_AHCI: --kcfg ahci built in, --kcfg ahcimod as module; a skip without).
    "ahci": ["host:ahcitest.py data root poll err timeout slow flush disc", "host:s3guesttest.py x86_64 s3guest-ahci ahci"],
    "ahciinst": ["host:ahciinsttest.py"],  # scripts/installer-test.sh onto a SATA disk
    "nvmeq": ["host:nvmeqtest.py queued serial polled nodbbuf timeout", "host:nvmeqtest.py irqaff", "host:nvmeqtest.py fewkick"],
    "blkfua": ["host:blkfuatest.py --dev nvme", "host:blkfuatest.py --dev virtio"],  # lane xfsw2: raw_write_flags + owned fence
    "blkbatch": ["host:blkbatchtest.py"],  # lane blkbatch: ktest=blkbatch (merged/batched writes on a scratch NVMe)
    "blkzc": ["host:blkzctest.py"],
    "uevtest": ["host:uevtesttest.py"],  # netlink uevents: user senders, MSG_CTRUNC, ENOBUFS; also in regress
    "pinmem": ["host:pinmemtest.py"],  # lane blkzc: ktest=kvmmem (pin_user_page/unpin, eager VMA pins survive unmap)
    "pinrace": ["host:pinracetest.py"],  # lane prefarr2: ktest=pinrace, pin/unpin vs sharers() (array mode)
    "blkpgreg": ["host:blkpgregtest.py"],
    "xfsro": ["host:xfsrotest.py"],
    # lane fatread: read-only vfat and exfat (images from fatimg.py: every file by hash, options, names, statfs, fence, damaged images, 200x mount).
    "fatro": ["host:fatrotest.py"],
    # vfat and exfat mounted read-write (fat.rw=1): file operations, full volume, remount, power cut, fsck on the host.
    "fatrw": ["host:fatrwtest.py"],
    "sharedmnt": ["host:sharedmnttest.py"],
    # lane fatread: vfat and exfat as the loadable module fat.ko (private FAT_FS=m variant): autoload by type, EBUSY, reload x3, 200x race, blacklist, fatro under =m.
    "fatmod": ["host:fatmodtest.py"],
    # read-only ext4, ext3 and ext2 on volumes the guest makes itself (mke2fs, debugfs, e2fsck): content, log replay, refusals, fence, 200x mount.
    "ext4ro": ["host:ext4rotest.py"],
    # ext4 mounted read-write (ext4.rw=1): file operations, big directories, ACLs, full volume, remount, power cut; e2fsck is the judge.
    "ext4rw": ["host:ext4rwtest.py"],
    # the same types as the loadable module ext4.ko (private EXT4_FS=m variant), then ext4ro under =m.
    "ext4mod": ["host:ext4modtest.py"],
    # f2fs as the loadable module f2fs.ko, the root included (private F2FS_FS=m variant): unload x3 in the initrd, refused while mounted, f2fstest, power cut, poweroff.
    "f2fsmod": ["host:f2fsmodtest.py"],
    # lane xfsw7a: read-write mount of a volume that passes the gate (setattr only), fence, umount record, xfs.rw=0 unchanged.
    "xfsrwmnt": ["host:xfsrwmnt.py"],
    # file data (xfs.rw_data=1): fsx, copies, a full volume, many attributes; a killed VM, then recovery on the disk (xfs.rw_recover=1).
    "xfsrwdata": ["host:xfsrwdata.py"],
    # lane xfsnofail: the rw mount's transaction mutex holds run in a nofail scope (pool of 1 MiB); chmod+fsync with order-0 blocks refused, no EIO
    "xfsnofail": ["host:xfsnofailtest.py"],
    # lane colddrop: drop_caches makes f2fs and xfs reads cold (diskstats sectors), keeps fds/mmaps/inotify intact.
    "droptest": ["host:droptest.py"],
    "xfsrecov": ["host:xfsrecov.py"],
    # --features rpi5 kernel compile-check (cargo check, no boot; integ lanes run it).
    "rpi5check": ["host:rpi5checktest.py"],
    # Pi 5 HDMI audio pure logic: cargo test of drivers/hdmi-audio-tests (host only, no boot).
    "hdmiaud": ["host:hdmiaudtest.py"],
    # All stand-alone host test crates (drivers/*-tests, servers/*-tests, ...), hdmi-audio-tests included.
    "hostunit": ["host:hostunittest.py"],
    "hostcrate": [*PARTS["host:hostcratetest.py"], "host:hostcratetest.py lib/ext4-core", "host:hostcratetest.py lib/xfs-core", "host:hostcratetest.py lib/xfs-log", "host:hostcratetest.py servers/f2fs"],  # host tests of the crates of the system
    # every loadable module builds + links against the kernel export table (kapi drift guard, host only).
    "kmodbuild": ["host:kmodbuildtest.py"],
    # lane kmodsuite: private =m variant build; kmodctl load/unload of virtio_net x3, nvme (+EBUSY), iwlwifi/brcmf/ena/r8169/sdhci smoke.
    "kmodsuite": ["host:kmodsuitetest.py"],
    # Every large driver as a module in one kernel (--kcfg bigmod, or the check fails): each is loaded and Live. kvm is only
    # shown: its load needs virtualization in the guest, which the kvm suites of the same run require.
    "bigmod": ["/bin/sh -c 'cat /proc/modules; r=0; for m in virtio_gpu wifi_stack amdgpu; do grep -q \"^$m .* Live \" /proc/modules || { echo MISSING $m; r=1; }; done; exit $r'"],
    # The build with the SD card driver (Pi) on QEMU's raspi4b, emulated: a private kernel, own boot. Not in the default list.
    "sdcard": ["host:sdcardtest.py", "host:sdcardtest.py mod"],
    # lane kfsabi: file-system module ABI end to end (private =m variant, hellofs: load, mount, serve, EBUSY, device read, unload x3).
    "fsabi": ["host:fsabitest.py"],
    # lane xfsmod: xfs as a loadable module (private XFS_FS=m variant): autoload, EBUSY x3 kinds, reload x3, blacklist, 200x mount/rmmod race, xfsro + xfsrecov.
    "fsmod": ["host:fsmodtest.py", "host:lazyfstest.py"],
    # lane fusemod6b: FUSE as a loadable module (private FUSE_FS=m variant): autoload via char alias + mount, EBUSY, fusemini daemon, whole fusetest, reload x3, race, blacklist.
    # lane modW12: CONFIG_WIFI_STACK=m private build; wifi_stack loads by softdep, self-test radio + netctl attach, permanent.
    "wifimod": ["host:wifimodtest.py"],
    "fusemod": ["host:fusemodtest.py"],
    # lane ovlmod: overlay as a loadable module (private OVERLAY_FS=m variant): autoload on mount, copy-up through the module, EBUSY, ovltest, reload x3, race, blacklist.
    "ovlmod": ["host:ovlmodtest.py"],
    # lane fp-usbfs: /dev/bus/usb (USB_DEVIO=m, fleet run --kcfg usbfsmod; =y: usbfsy): storage/kbd via URBs, reset, unplug, module reload.
    "usbfs": ["host:usbfstest.py --only storage,kbd,reset,module,unplug", "host:usbfstest.py --only altset"],  # altset by itself: a skip of its own where QEMU has no usb-redir
    # lane mtup: MT7921 op-mode bring-up against the in-kernel mock (private CONFIG_MT7921=m variant, mt7921.sim=1): /proc/net/wifi line, clean shutdown, re-probe.
    "mt7921sim": ["host:mt7921simtest.py"],
    "nvmod": ["host:nvmodtest.py"],
    "harness": ["host:harnesstest.py"],
    # lane fastbuild: the build tag is patched into the linked kernels (host checks + one boot: uname -v, banner).
    "kerneltag": ["host:kerneltagtest.py"],
    # lane fastbuild: an unchanged tree compiles nothing, each kind of kernel input does (private copy of the tree, no boot, ~8 min).
    "fastbuild": ["host:fastbuildtest.py"],
    "fastbuildfull": ["host:fastbuildtest.py --full"],
    "twofolder": ["host:twofoldertest.py"],
    # a file a build step reads but does not declare would let a stale output through (strace of a build, ~20 min: nightly).
    "stepaudit": ["host:stepaudittest.py"],
    "failevid": ["host:failevidtest.py"],
    "stdev": ["host:stdevtest.py"],
    "f2fsnid": ["host:f2fsnidtest.py"],
    "f2fsatomic": ["host:f2fsatomictest.py"],  # probe stall while f2fs atomic commits run (own boot, ~4 min)
    "f2fscommit": ["host:f2fscommittest.py"],
    "blkflush": ["host:blkflushtest.py", "host:blkflushtest.py --dev nvme", "host:usbflushtest.py", "host:usbflushtest.py discard"],
    "f2fsckpt": PARTS["host:f2fsckpttest.py"],
    "trialwatch": PARTS["host:trialwatchtest.py"],
    "f2fsgc": ["host:f2fsgctest.py"],
    # Blocks freed under a running O_DIRECT read, on a small slow volume where they are used again at once (own boots).
    "f2fsdio": ["host:f2fsdiotest.py", "host:f2fsdiotest.py --dev nvme"],
    "a64acpi": ["host:a64acpitest.py"],
    "blank": ["host:blanktest.py"],
    "corner": ["host:cornertest.py"],
    # lane taskmax: kernel limits sized for a 32-core farm host (5000 threads, 3000 processes, 32 loops, 64 mounts, 64 ptys).
    "taskmax": ["/bin/taskmaxtest"],
    # task-table grow failing half-way: rollback, EAGAIN, then growth again (cmdline tasktab.failgrow=100, set below).
    "tasktabinj": ["/bin/taskmaxtest tasktabinj"],
    # fork, exit and wait must not get slower with the number of processes: medians at 1000 and ~16000 sleepers.
    "forkscale": ["/bin/taskmaxtest forkscale"],
    # lane pidwrap: kernel.pid_max sysctl, pid wrap to 300, no live pid/pgid/sid reuse, EAGAIN when full, clone3 set_tid.
    "pidwrap": ["/bin/pidwraptest"],
    # lane procmem: memory exhaustion in a small guest (fork bomb, mmap hog, thread bomb) must fail with ENOMEM or an OOM kill, never panic.
    "oomtest": ["/bin/oomtest part1", "/bin/oomtest part2", "/bin/oomtest part3", "/bin/oomtest part4"],  # all cases of a plain run; in one command they need more than 300 s on a Pi 5
    "oomtest16": [f"/bin/oomtest part{n} 16G" for n in (1, 2, 3, 4)],  # the same in a guest of 16 GB, as a Raspberry Pi 5 or a PC has; the program ignores the second word, which keeps the results apart
    "oomfloor": ["/bin/oomtest tmpfs_floor_a", "/bin/oomtest tmpfs_floor_b", "/bin/oomtest tmpfs_wait", "/bin/oomtest tmpfs_pwrite", "/bin/oomtest tmpfs_wait_ops"],  # lane bufwait: fast
    "oomtables": ["/bin/oomtest sparse_tables"],  # kernel tables of large mappings count for their process (1G guest)
    "wrbench": ["/bin/oomtest wrbench"],  # lane bufwait perf gate: buffered write MB/s (tmpfs, f2fs), no pressure
    "oomkheap": ["/bin/oomtest kheap_pressure"],  # lane kallocpol: kernel-heap OOM with a hog holding the rest (1G guest, like oomtest)
    "oomkfrag": ["/bin/oomtest kfrag"],  # lane kpanic78k: fragmented memory + kernel heap pressure: socket table growth, big /proc reads, poll, exec, mmap answer data or ENOMEM, no panic  # NAMED ONLY (not in the default oomtest set): the worker still often dies of SIGSEGV when its map passes 340 MiB (87040 pages): the PageVec chunk table then needs more than one contiguous page = card oomaudit-l3-l7 (L6)
    # the position of one open file used by several threads and forked processes at once: f2fs, tmpfs, an overlay, a loop device
    # (with `fleet run --cmdline serve.fastw=0` the writes of a loop device on overlay go to the mount as messages)
    "fpos": ["mkdir -p /home/fpos && /bin/fpostest /home/fpos", "mkdir -p /tmp/fpos && /bin/fpostest /tmp/fpos",
             "mkdir -p /home/fposo/l /home/fposo/u /home/fposo/w /home/fposo/m && mount -t overlay overlay -o lowerdir=/home/fposo/l,upperdir=/home/fposo/u,workdir=/home/fposo/w /home/fposo/m && { /bin/fpostest /home/fposo/m && /bin/fpostest -l /home/fposo/m; r=$?; umount /home/fposo/m; test $r = 0; }",
             "mkdir -p /home/fpos /tmp/fpos && /bin/fpostest -l /home/fpos /tmp/fpos",
             "mkdir -p /home/fposL /tmp/fposL && /bin/fpostest -L /home/fposL /tmp/fposL", "mkdir -p /home/fposM /tmp/fposM && /bin/fpostest -M /home/fposM /tmp/fposM"],
    "sysvipc": ["/bin/sysvtest"],  # System V IPC: segments, semaphores, message queues; also in regress
    # a group kill leaves no wait node on a freed stack and reaps no lock holder; kill -9 of file lock and port waiters
    "killwait": ["/bin/pthreadtest killwait"],
    # a thread killed inside a system call gives back what the call held; switches sched.killunwind on for itself
    "killunwind": ["/bin/pthreadtest killunwind", "/bin/fusetest killunwind", "cat /proc/leandros_killunwind"],
    "killmt": ["/bin/killmt 40 proclife", "/bin/pthreadtest killwait", "/bin/pthreadtest churn 5000", "/bin/futextest", "/bin/sigtest", "/bin/sigtest2"],  # threads killed or exec'd while siblings are inside the kernel
    "sockrace": ["/bin/sockrace"],  # a socket closed by one thread while another is inside a call on it: no other socket is touched
    "socknomem": ["/bin/sockrace -c nomem"],  # sockets closed by close, exit and the collector while the heap refuses 1 KiB and more (kmem.failinj=1, set below)
    "sockclosebench": ["/bin/sockrace -b close"],  # speed test: ns per close of a socket with 0 and 2000 others open, and per socket at the end of a process
    "sockbenchlo": ["/bin/sockrace -b lo"],  # speed test: 1, 4 and 8 loopback connections at a time; compare net.loshard=0 with 4
    "sockbench": ["/bin/sockrace -b"],  # speed test: ns per send+recv, alone, with a second thread, and a round trip between two threads
    "fposbench": ["/bin/fpostest -b /home"],  # speed test: ns per read/write/lseek/dup/close/fork/mmap/pipe on f2fs, alone, with a dup, with a second thread
    "oomsig": ["/bin/oomtest sigorder"],  # signals while no two pages in a row can be allocated (kmem.failinj=1, set below); also in regress
    "oomkfragrep": ["/bin/oomtest kfrag"] * 10,  # ten times in one boot: each round starts with the fragmentation the last one left. Opt-in.
    "oomkscatter": ["/bin/oomtest kscatter"],  # lane memfrag: no contiguous block for the kernel heap: VMA table above 512 KiB, fork, 1000 rounds, every page of a block refused once (kmem.failinj=1, set below)
    "oomkslow": ["/bin/oomtest kslow"],  # lane kallocpol: the allocator slow path fires (waits, kills the hog, succeeds) and stays out of atomic contexts (kmem.failinj=1, set below)
    "oomknofail": ["/bin/oomtest knofail"],  # lane nofailmm: the nofail scope: pool used / empty / refill fails / atomic context, and the same probes with scopes off must fail (kmem.failinj=1, set below)
    "procseq": ["/bin/oomtest procseq"],  # lane procbuf: /proc files made in page-sized pieces: same text for any read size, long tables whole, ENOMEM not panic (kmem.failinj=1, set below); also in regress
    "ckbuf": ["/bin/oomtest ckbuf read", "/bin/oomtest ckbuf queue", "/bin/oomtest ckbuf mounts"],  # lane inotifybuf: inotify and mount lists of any length without a block above 32 KiB (kmem.failinj=1, set below); also in regress
    "mntgrow": ["/bin/oomtest mntgrow user", "/bin/oomtest mntgrow ns", "/bin/oomtest mntgrow host", "/bin/oomtest mntgrow perm", "/bin/oomtest mntgrow mid", "/bin/oomtest mntgrow caches", "/bin/oomtest mntgrow race", "/bin/oomtest mntgrow names", "/bin/oomtest mntgrow f2fs"],  # lane mountgrow: mount tables and fanotify permission events grow without a block above 32 KiB or give ENOMEM / EPERM (kmem.failinj=1, set below); also in regress
    "shares": ["/bin/oomtest shares offsets", "/bin/oomtest shares pipes", "/bin/oomtest shares ptys", "/bin/oomtest shares ports", "/bin/oomtest shares epoll", "/bin/oomtest shares locks",
               "/bin/oomtest shares socks", "/bin/oomtest shares tmpfs"],  # tables of all users: one user takes its share, others still get places
    "procbench": ["/bin/oomtest procbench"],  # lane procbuf A/B microbench: ns per read of stat, maps, smaps; timing only (fleet perf)
    "openbench": ["/bin/oomtest openbench"],  # lane xfsnofail A/B microbench: open+close, fstat, stat from 1 process and from one per CPU; timing only (fleet perf)
    "kallocab": ["/bin/oomtest abench"],  # lane kallocpol A/B microbench (pipe/epoll create+close, fork, fork+exec); timing: run it with `fleet perf`
    "kallocsmoke": ["/bin/forktest", "/bin/exectest", "/bin/pipebw", "/bin/epolltest", "/bin/mqtest"],  # lane kallocpol: fork/exec, pipe, epoll, mq without the whole regress
    "oomkfail": ["/bin/oomtest kfail"],   # kernel-heap fault injection over a syscall corpus (kmem.failinj=1, set below)
    "oomklocked": ["/bin/oomtest kfail-locked"],  # the same corpus and inotify, with every allocation under a spin lock refused (kmem.failinj=1, set below)
    # Discovery, not a gate: every allocation of the corpus fails once, with no list of known sites; a site without an error path ends
    # its process (KFAIL-KILLED), one under a spin lock still stops the kernel. Alone in its boot (knobs set below).
    "oomkfailkill": ["/bin/oomtest kfail"],
    "memlimits": ["/bin/oomtest limits"],  # the limits for all shared memory and all socket buffers, booted with mm.shmmax_mb and net.maxmem_mb (set below)
    "memcg": ["/bin/oomtest memcg", "/bin/cgtest"],  # memory.max of a cgroup, booted with memcg=1 (set below); cgtest again with accounting on
    "oomfail": ["/bin/oomtest failinj", "/bin/oomtest failsites", "/bin/oomtest tmpfault", "/bin/pcachetest truncrace", "/bin/memfstest", "/bin/fdmaxtest"],  # mm fault injection (mm.failinj=1; failsites also kmem.failinj=1, set below)
    "oomklog": ["/bin/oomtest klog"],  # /proc/klog: content at 40/100/300 KiB of log, no 64 KiB+ heap request, ENOMEM not panic (mm.failinj=1)
    "portalshot": ["host:portalshottest.py"],
    "portalloop": ["host:portallooptest.py"],
    "appstream": ["host:appstreamtest.py"],
    "flatpak": ["host:flatpaktest.py"],
    # lane virglsuites: virgl COSMIC-session suites, each in its own boot (need a host GPU QEMU:
    # Mac GPU QEMU or the box); coreutils = uutils behaviour in a fresh brush guest (no GPU).
    "audio-session": ["host:virglsessiontest.py audio"],
    "ffaudio": ["host:virglsessiontest.py ffaudio"],
    "video": ["host:virglsessiontest.py video"],
    "clickmove": ["host:virglsessiontest.py clickmove"],
    "ccterm": ["host:virglsessiontest.py ccterm"],
    "bttest": ["host:virglsessiontest.py bttest"],
    "udevhot": ["host:virglsessiontest.py udevhot"],
    "gpuev": ["host:virglsessiontest.py gpuev"],
    "gpuevneg": ["host:virglsessiontest.py gpuevneg"],
    "autologin": ["host:autologintest.py"],
    "minimize": ["host:virglsessiontest.py minimize"],
    "notifpanel": ["host:virglsessiontest.py notifpanel"],
    "seatdesk": ["host:virglsessiontest.py seatdesk"],
    "lockscreen": ["host:virglsessiontest.py lockscreen"],
    # The two graphics tests on a Venus device, each in a guest of its own (the farm passes no --venus): needs a host with Venus.
    "venusgate": ["host:suitetest.py venustest --venus", "host:suitetest.py drm --venus"],
    "coreutils": ["host:virglsessiontest.py coreutils"],
    "flathub": ["host:virglsessiontest.py flathub"],
    "storeclick": ["host:virglsessiontest.py storeclick"],
    "virgl": ["host:virglsessiontest.py audio", "host:virglsessiontest.py video",
              "host:virglsessiontest.py clickmove", "host:virglsessiontest.py udevhot"],
    "blkhang": ["host:blkhangtest.py"],
    "espreset": [*PARTS["host:espresettest.py"]],
    "evbtn": ["host:evbtntest.py"],
    "evclock": ["host:evclocktest.py"],
    "vmouse": ["host:virtiomousetest.py"],  # virtio-mouse-pci: its own relative node, motion/buttons/wheel (own boot)
    "f2fscp": ["host:f2fscptest.py"],
    "f2fsdiozc": ["host:f2fscrashtest.py --diozc", "host:f2fscrashtest.py --diozc --linux --iters 4", "host:f2fsdiotest.py --dev nvme --zcwrite"],  # f2fs.diozc=1: direct writes from the program's pages
    "f2fscrash": ["host:f2fscrashtest.py", "host:f2fscrashtest.py --loop --iters 2"],
    "f2fsogen": ["host:f2fsogentest.py"],  # f2fs open must not return a nid-reused file (opendelay_us knob), nor may a change by path reach it (pindelay_us)
    "f2fsmag": ["host:f2fsmagtest.py"],  # open-slot magazine (f2fs.fastopen=3): parallel RO opens, unmount in flight, remount reuse
    "f2fsrfdrop": ["host:f2fsrfdroptest.py"],  # LRF1 data CRC: dropped data blocks (rfdrop hook), seal, overflow
    "f2fsscan": ["host:f2fsscantest.py"],  # lane f2fsscan: fsync roll-forward scan classifies by segment type (dentry bytes vs node footer, fallocate dnodes)
    "f2fstail": ["host:f2fstailtest.py"],  # checkpoint under injected memory, write and table read failures, checked by Linux (linuxtool); also in regress
    "f2fsreaderr": ["host:f2fsreaderrtest.py"],  # requests and mounts with failing reads and wrong inode checksums, checked by Linux (linuxtool); also in regress
    "f2fsdamage": ["host:f2fsdamagetest.py"],  # files with block addresses outside the main area, compressed files, a cut of inline data by path
    "f2fscrashlx": ["host:f2fscrashtest.py --linux --iters 6"],  # Linux recovery of the crashed image through linuxtool (native tools + a Linux VM for the mount); opt-in, not in regress
    "f2fscrashlxext": ["host:f2fscrashtest.py --linux --iters 4 --mkfs lxext"],
    "f2fscrashlxbig": ["host:f2fscrashtest.py --linux --iters 4 --mkfs lx2g"],
    "f2fscrashlxh1": ["host:f2fscrashtest.py --linux --iters 4 --mkfs lxdir"],  # h1 undefined in TODO; mapped to lxdir
    "f2fscrashlxv": ["host:f2fscrashtest.py --linux --iters 4 --mkfs lxext", "host:f2fscrashtest.py --linux --iters 4 --mkfs lx2g", "host:f2fscrashtest.py --linux --iters 4 --mkfs lxdir"],
    "f2fscrashlxcp": LXCP,
    # Measurements, by hand only: the option `lxcp` against the form without it, both in one guest.
    "f2fslxmeasure": ["host:f2fslxmeasure.py --rounds 21"],
    "f2fslxage": ["host:f2fslxmeasure.py --minutes 60"],
    "f2fscrash2": ["host:f2fscrashtest.py --beside --iters 4"],  # the root volume fsyncs at the same time
    "f2fsfull": ["host:f2fsfulltest.py"],
    "f2fsfulllarge": ["host:f2fsfulltest.py --large"],  # a volume of 2.5 GiB reserved and written to the last block
    "f2fsorphan": ["host:f2fsorphantest.py"],
    "f2fsowner": ["host:f2fsownertest.py --repair", "host:f2fsownertest.py --crash", "host:f2fsownertest.py --refuse",
                  "host:f2fsownertest.py --healthy", "host:f2fsownertest.py --ro"],
    "f2fsumdl": ["host:f2fsumdltest.py"],  # lane f2fsumdl: unmount while 3 processes spin on opens (ABBA deadlock), remount
    "f2fsumlazy": ["host:f2fsumlazytest.py"],
    "f2fsnest": ["host:f2fsnesttest.py"],  # f2fs in a file on f2fs: load on both, umount, poweroff with both mounted, clean and complete after it
    # lane umountlazy: umountbusy after ovltest + mnttest in one boot (detach registry must not leak).
    "umlazyleak": ["/bin/ovltest", "/bin/mnttest", "/bin/f2fstest umountbusy /home", "/bin/f2fstest umountbusy /home", "/bin/f2fstest umountbusy /home", "/bin/f2fstest umountbusy /home", "/bin/f2fstest umountbusy /home"],  # lane umountlazy: umount -l with fd/mmap holders keeps the f2fs volume alive, last release tears it down
    "hidkey": ["host:hidkeytest.py"],
    "netwatch": ["host:netwatchtest.py"],
    "nvmemsix": ["host:nvmemsixtest.py"],
    "zen4boot": ["host:zen4boottest.py"],
    "pagecache-crash": ["host:pagecache-crashtest.py"],
    "pcachetest": ["/bin/pcachetest"],
    # Own boots with mm.failinj=2 / 3: the page-cache flusher / every write-back gets no memory, nothing may be lost.
    "pcachebgfail": ["host:pagecache-crashtest.py --failinj 2"],
    "pagecache-nomem": ["host:pagecache-crashtest.py --failinj 3"],
    "powerctl": ["host:powerctltest.py"],
    "batlow": ["host:batlowtest.py"],  # lane battlow: critical battery -> warning levels, grace period, clean power-off (x86_64 fake battery; aarch64 SKIP)
    "reboot": ["host:reboottest.py"],
    # lane rebootlock: reboot / power-off / kexec / panic while a stopped CPU holds the GPU, console and heap locks; the last log lines survive a restart (own boots).
    "stoplock": [*PARTS["host:stoplocktest.py"]],
    "keptlog": ["host:stoplocktest.py --only keptlog"],  # klog.keep=1: the end of the kernel log survives a reset (own boots)
    "resetlog": ["host:stoplocktest.py --only resetlog"],  # ramlog=: the last lines of a shutdown, by itself (own boot)
    "cad": ["host:cadtest.py"],  # Ctrl-Alt-Del on a text console: restart by init, then by the kernel (own boot)
    "stoprep": rounds(5, "host:stoplocktest.py", "host:stackoverflowtest.py"),  # both failed once in a while. Opt-in.
    # lane piwdt: /dev/watchdog uapi + softdog reset (own boot) + host logic (sched/wdtcore-tests).
    "wdt": ["host:wdttest.py"],
    "conloss": ["host:conlosstest.py"],
    "conlossnoise": ["host:conlossnoisetest.py"],
    "uartgap": ["host:uartgaptest.py"],
    "usbstall": ["host:usbstalltest.py"],
    "usbunplug": [*PARTS["host:usbunplugtest.py"]],
    # kmod.helper=1 with usb_storage as a module (fleet run --kcfg usbfsmod or usbfsy): modprobe.d counts for a stick plugged in,
    # the hot-plug scan does not wait for modprobe, and what happens without one.
    "usbhelper": ["host:usbhelpertest.py"],
    # The PC release configuration (fleet run --kcfg x86_64_pc --arch x86_64, or the check fails): disk modules from the initrd, every other
    # driver from /lib/modules of the root when its hardware is there (NVMe root, e1000e + virtio-net, HD Audio, USB keyboard, virtio-gpu),
    # display and input before init goes on, nothing loaded for absent hardware, the command line's blacklist.
    "pcmod": ["host:pcmodtest.py"],
    "blkevent": ["host:blkeventtest.py"],  # a stick is plugged in: block uevents, /sys/devices tree, uevent files
    "ps2led": ["host:ps2ledtest.py"],  # x86_64: the LEDs of a PS/2 keyboard follow the lock keys, no key is lost around a change
    "udisks": ["host:udiskstest.py"],  # udevd, udisks2 and gvfs: a stick is listed, mounted by the user, pulled; start with a failing udevd
    "usbmany": ["host:usbunplugtest.py many"],  # block registry slots are reused: 60 plug-ins of a stick with two partitions
    # With --venus: a Venus session leaves no context, buffer or handle behind (the gpu_ lines of /proc/kobjcount).
    "venusleak": ["/bin/sh -c 'g() { grep ^gpu_ /proc/kobjcount; }; a=$(g); /bin/venustest; r=$?; for i in 1 2 3 4 5 6 7 8 9 10; do b=$(g); [ \"$a\" = \"$b\" ] && break; sleep 1; done; echo before $a; echo after $b; [ $r = 0 ] && [ -n \"$a\" ] && [ \"$a\" = \"$b\" ]'"],
    # slow group: each boots its own VM and takes 2-6 min (too slow for regress,
    # which stays ~10 min); gate with `--suite slow` (box: regress2.sh <ref> <arch> --suite slow).
    # Per-suite timeouts live in HOST_TIMEOUTS.
    "slow": ["host:f2fsorphantest.py", "host:f2fscptest.py", "host:f2fscrashtest.py",
             "host:pagecache-crashtest.py", *PARTS["host:usbunplugtest.py"], "host:powerctltest.py",
             "host:f2fsfulltest.py", *PARTS["host:trialwatchtest.py"]],
    "textroot": ["host:textroottest.py"],
    "rootpick": ["host:rootpicktest.py"],
    "rootstrict": ["host:rootstricttest.py"],
    "cmdline": ["host:cmdlinetest.py"],
    # lane kapifix: ktest=kmodkapi (module API self test in the kernel). Opt-in: not in the default list.
    "kmodkapi": ["host:kmodkapitest.py"],
    # lane instsetup-tests: personalized wipe-mode install on nvme (alice / Europe/Berlin / de:nodeadkeys / --lock-root), ~25+ min per arch. Opt-in.
    "instsetup": ["host:instsetuptest.py"],
    # The installer on a Raspberry Pi 5 (MBR, FAT boot files, cmdline.txt), from a USB stick to a USB disk of a virtual machine. Opt-in.
    "piinstall": ["host:piinstalltest.py"],
    # lane rawwrite: raw block-node write rate (aligned + unaligned head/tail) with MB/s floors on virtio-blk and NVMe. Opt-in.
    "rawwrite": ["host:rawwritetest.py"],
    # lane rawwrite: dualboot-reinstall-test.sh (keep-home reinstall on the 60 GiB fixture). Opt-in, slow; skips without the fixture.
    "dbreinstall": ["host:dbreinstalltest.py"],
    # dualboot-windows-test.sh: refuses a hibernated Windows, installs next to one that is shut down (a disk made for it). Opt-in.
    "dbwindows": ["host:dbwindowstest.py"],
    # lane instsetup-tests: the installer GUI setup pages in a live GPU COSMIC session against the fake backend. Opt-in.
    "guiwalk": ["host:../../../ports/leandros-installer/test/guiwalk.py"],
    # the same pages without a session: the update logic of the installer GUI against the backend in the program itself.
    "instgui": ["/bin/leandros-installer --self-test-setup"],
    # lane sleepwake: ktest=sleepstress (6 kthreads loop msleep, a busy-waiting watcher reports a stuck sleeper). Opt-in.
    "sleepstress": ["host:sleepstresstest.py"],
    # How late a sleep of 100 ms ends during the boot: 21 boots with 80 sleeps, 51 with the one of ktest=sync. By hand, with --keep-output.
    # The round in each command keeps them apart: the farm runs equal commands once.
    "bootsleeprep": [f"host:bootsleeptest.py bootsleep 3 round{i}" for i in range(7)] + [f"host:bootsleeptest.py sync 3 round{i}" for i in range(17)],
    # lane ksyncsleep: ktest=ksyncsleep (IRQ-completion waits under a spin::Mutex sleep, not spin). Opt-in.
    "ksyncsleep": ["host:ksyncsleeptest.py"],
    # lane xfsw3: a write fault that needs the file system's sleeping page_mkwrite (ktest=mkwrite). Opt-in.
    "mkwrite": ["host:mkwritetest.py"],
    "lockdep": ["host:lockdeptest.py"],  # ktest=lockdep lockdep=1: the lock order checker finds its planted faults. Opt-in.
    "lateflush": ["host:lateflushtest.py"],  # ktest=lateflush: pages behind a late TLB flush are collected before memory is refused
    "homewake": ["host:homewaketest.py"],  # ktest=homewake: a task woken on its own busy CPU waits a slice, not its whole lead
    "pctrunc": ["host:pctrunctest.py"],  # ktest=pctrunc: page-cache truncate against fills in flight and stale sizes
    # lane stackguard: guarded kernel stacks (ktest=kstackguard) and a deliberate overflow report (ktest=stackoverflow). Opt-in.
    "kstackguard": ["host:kstackguardtest.py"],
    "stackoverflow": ["host:stackoverflowtest.py"],
    "vheap": ["host:vheaptest.py"],  # lane memfrag: ktest=vheap, heap blocks made of scattered pages (mm::vheap). Opt-in.
    "kvalow": ["host:kvalowtest.py"],  # lane tlbfix: ktest=kvalow, kva page tables under memory pressure with an unmap parked. Opt-in.
    "kmodload": ["host:kmodloadtest.py"],  # ktest=kmodload, the module loader. Opt-in.
    "kmodflush": ["host:kmodflushtest.py"],  # lane tlbfix: ktest=kmodflush, module window unmap from a process root reaches CPUs idling on the kernel root. Opt-in.
    "tlback": ["host:tlbacktest.py"],  # lane tlbfix: ktest=tlback, the TLB-flush ack runs with IRQs masked (x86_64). Opt-in.
    "gpulock": ["host:gpulocktest.py"],  # ktest=gpulock, a console print under the virtio-gpu lock, also from another module. Opt-in.
    "vmatable": ["host:vmatabletest.py"],  # ktest=vmatable, the VMA table and its index against a page model. Opt-in.
    "vmascale": ["/bin/memtest vmascale"],  # cost of mmap+munmap with 25 000 mappings; mprotect pieces join again (also in plain memtest)
    "tlbpark": ["host:tlbparktest.py"],  # ktest=tlbpark, kernel stacks parked behind held TLB flushes. Opt-in.
    "tlbirepeat": ["host:tlbirepeattest.py"],  # ktest=tlbirepeat (aarch64), the errata workaround of arch/aarch64/src/tlbi.rs forced on. Opt-in.
    "execroot": ["/bin/killmt 5 exec_root"],  # an execve between two address spaces while the last sharer of the old one exits
    # aarch64: a64.zeroroot=0 or a64.asid=1 (set below); every other run has the default, a64.zeroroot=1.
    "a64root0": A64_ROOT_CMDS,
    "a64asid": A64_ROOT_CMDS,
    "userroot": ["host:userroottest.py 0", "host:userroottest.py 1", "host:userroottest.py asid", "host:suitea64.py a64root0", "host:suitea64.py a64asid",
                 "/bin/killmt 5 exec_root"],
    "kstackrace": ["host:kstackracetest.py"],  # lane kstackrace: ktest=kstackrace, concurrent first map of a fresh kstack region. Opt-in.
    "ksync": ["host:ksynctest.py"],
    "irqctx": ["host:irqctxtest.py"],  # ktest=irqctx: sleep-context checks, the OOM pick and nofail scopes. Also in regress.
    # lane testflakes: the short boot self-tests many times over, for a verdict or a login prompt that gets lost now and then. Opt-in.
    "ktestrep": rounds(8, "host:ksynctest.py", "host:pinmemtest.py", "host:kvalowtest.py", "host:blkbatchtest.py"),
    # An epoll wait that loses a wakeup now and then, twenty times in one boot; also with --cmdline 'sched.killunwind=1 lockdep=1'. By hand.
    "epollracerep": ["/bin/epolltest race"] * 20,
    # One event that two threads report, and the number of a blocked accept, many times in one boot. By hand.
    "epolloncerep": ["/bin/epolltest once"] * 20,
    "sockacceptrep": ["/bin/sockrace -c accept"] * 10,
    # The core files of proctest five times; also with --cmdline 'sched.killunwind=1'. By hand.
    "corerep": ["/bin/proctest core"] * 5,
    # A process of several threads that kills itself, thousands of times under load. By hand.
    "selfkillrep": ["/bin/killmt 2000 self_kill", "/bin/killmt 1500 self_kill_sh"],
    # The kernel's own tests of work queues and of the cross-CPU MSR call, a boot each. By hand.
    "ktestwq": ["host:workqueuetest.py", "host:msrcalltest.py"],
    # lane testflakes2: conloss_atomic and the split lines, for damage that shows only now and then. Opt-in.
    "futexrep": ["/bin/futextest"] * 10,
    # Wake latency ten times on a machine that does nothing else (FleetCI runs this command alone): `--machine mac`.
    "smpwakerep": ["/bin/smpwaketest"] * 10,
    "conlossrep": rounds(10, "host:conlossnoisetest.py"),
    # lane irqleft: ktest=irqpanic + lockdep=strict (panic from IRQ context reaches the console, no lockdep finding). Opt-in.
    "irqpanic": ["host:irqpanictest.py"],
    # Dead local LAPIC tick (lane deadtimer): the kernel stalls 15 ms inside the one-shot -> periodic
    # switch on cpu1 (x86_64; own boot via cmdline timer.dead_delay=1); the CPU's tick must survive.
    "deadtimer": ["/bin/timertest deadtick"],
    "deadtimerhost": ["host:deadtimertest.py"],
    # Suspend to RAM and back (x86_64): the guest part alone (needs pm.s3=1 nosmp), and with its own boot.
    "s3guest": ["/bin/suspendtest --s3"],
    "s3guesthost": ["host:s3guesttest.py"],
    "s3guestnvme": ["host:s3guesttest.py x86_64 s3guest-nvme nvme"],
    # Virtio-blk I/O error completion: a mapped-page fault must SIGBUS, read() EIO (own boots, ~22 s; in regress).
    "blkfault": ["host:blkfaulttest.py"],
    # NVMe command timeout: the driver resets the controller and the stalled
    # read finishes with intact data (own boot, ~2 min; not in regress).
    "nvmefault": ["host:nvmefaulttest.py", "host:nvmedroptest.py"],
    "nvmeebs": ["host:nvmeebstest.py"],
    # Network management end to end: /dev/netctl conformance, the NM shim on
    # its mock (full, with the snapshot storm, and read-only), then the shim
    # on the REAL stack (nmrealtest.py: its own boot with wifi_sim, nmtest as
    # leandro and as a non-netdev user, profile persistence across a reboot).
    "net-e2e": ["/bin/netctltest",
                "/bin/sh /usr/bin/dbus-run-session -- /bin/nmtest --spawn",
                "/bin/sh /usr/bin/dbus-run-session -- /bin/nmtest --spawn --ro",
                "host:nmrealtest.py",
                # Roaming between two subnets on wifi_sim (listeners and UDP
                # servers across address churn, autoconnect policy, the
                # not-joinable diagnostics): its own boot, see netroamtest.py.
                "host:netroamtest.py",
                # netctl event path on a QMP set_link flap (own boot).
                "host:netflaptest.py",
                # netctl metric + net.metric.<if>= boot knob (own boot).
                "host:netmetrictest.py",
                # EC2 first-boot service vs a fake IMDSv2 (own boot).
                "host:ec2inittest.py",
                # Idle net-daemon wake bound (own boot): netidletest.py.
                "host:netidletest.py",
                # hostfwd connects under bulk load / a held unpumped serial (own boot).
                "host:inloadtest.py",
                # e1000e link monitor on ICR.LSC (set_link flaps, idle wake
                # bound) + netcheck --put TX bulk (own boot): linkmontest.py.
                "host:linkmontest.py",
                # A MACVLAN link on e1000e, whose filter drops frames for other addresses (own boots).
                "host:macvlannictest.py",
                # Bulk upload over a Wi-Fi-like shaped link: no spinning on a
                # full driver TX queue (own boot): nettxtest.py.
                "host:nettxtest.py --tx --shape eth0:20000:20000:64:256:2",
                # Shaped bulk download (tail-dropping AP queue): the guest's
                # SACK must let the sender repair a burst of losses (shapedl).
                "host:nettxtest.py --shape eth0:20000:20000:64:256:2",
                # IP fragmentation, ICMP errors, IGMP, broadcast, cmsgs against
                # a frame-level host peer on a second NIC: udppeertest.py.
                "host:udppeertest.py",
                "host:udppeertest.py --nichop",
                # RA MTU option + NIC DADFAILED over a real wire: v6injecttest.py.
                "host:v6injecttest.py"],
    # netroamtest.py alone.
    "netroam": ["host:netroamtest.py"],
    "netmetric": ["host:netmetrictest.py"],
    "ec2init": ["host:ec2inittest.py"],
    # GICv3 ITS MSI/MSI-X on aarch64 (own boots, ~6 min TCG; aarch64 only, x86_64 skips).
    "a64its": ["host:a64itstest.py"],
    # udppeertest.py alone (udptest peer against the raw-Ethernet host peer).
    "udppeer": ["host:udppeertest.py", "host:udppeertest.py --nichop"],
    # Its two-NIC half alone: answers of a published port leave by the NIC the question came in on.
    "nichop": ["host:udppeertest.py --nichop"],
    # v6injecttest.py alone (host-injected RA MTU option and DAD claims on a 2nd NIC).
    "v6inject": ["host:v6injecttest.py"],
    # linkmontest.py alone.
    "linkmon": ["host:linkmontest.py"],
    # macvlannictest.py alone (two boots with e1000e, without and with net.rxall=1).
    "macvlannic": ["host:macvlannictest.py"],
    # netidletest.py alone.
    "netidle": ["host:netidletest.py"],
    "inload": ["host:inloadtest.py"],
    # nettxtest.py alone (shaped upload).
    "nettx": ["host:nettxtest.py --tx --shape eth0:20000:20000:64:256:2",
              "host:nettxtest.py --shape eth0:20000:20000:64:256:2"],
    # gpuprobe gl is what gpu-env runs before COSMIC; RC=0 only on a hardware
    # renderer (2 = software, 139 = the strict-PAN DRM ioctl SIGSEGV of L11.13).
    # i915 UAPI end to end on the fake device (soft command streamer), the
    # path Mesa iris takes on the laptop: catches a DRM-layer change that
    # breaks i915 ioctl argument access (lane irisseg).
    "i915fake": ["/bin/i915test"],
    # cpuidle POLL-only (idle.max_latency_us=0) on a forced MWAIT mode: an IRQ must end the poll loop, so wake latencies
    # stay far under the 10 ms tick (wakelat limits, smpwaketest). The grep proves the MWAIT driver (not hlt) was active;
    # KVM needs `-overcommit cpu-pm=on` to expose MONITOR/MWAIT (set below if LEANDROS_QEMU_EXTRA is empty).
    "cpuidlepoll": ["/bin/sh -c 'grep -a \"C1 hint\" /proc/cpuidle'", "/bin/wakelat quick", "/bin/smpwaketest", "/bin/polltest"],
    # The learning governor (teo) on the same forced MWAIT mode: only C1 and C1E exist in a guest, so this proves the
    # bookkeeping on every idle entry and the wake-ups, not the choice (host tests in arch/x86_64/src/teo.rs do).
    "cpuidleteo": ["/bin/sh -c 'grep -a \"governor: teo\" /proc/cpuidle && grep -a \"C1 hint\" /proc/cpuidle'", "/bin/wakelat quick", "/bin/smpwaketest", "/bin/polltest"],
    # amdgpu UAPI on the fake device (amdgpu.fake=1; amdfaketest replays the libdrm_amdgpu
    # init/BO/VA/CS/fence ioctl sequence against the values captured from the real GPU).
    # Then the image's own user library: the VA-API driver of Mesa opens the card through libdrm_amdgpu (x86_64 only).
    "amdfake": ["/bin/amdfaketest",
                "if [ \"$(uname -m)\" = x86_64 ]; then __o=$(vainfo --display drm --device /dev/dri/renderD128 2>&1); echo \"$__o\"; "
                "echo \"$__o\" | grep -q 'Driver version: Mesa Gallium driver.*radeonsi'; fi"],
    # Simulated VRR sink (drm.vrrsim=1): vrr_capable=1 from the EDID range, VRR_ENABLED
    # atomic/legacy round trips (lane vrrcore).
    "vrr": ["/bin/drmsmoke --vrr"],
    "i915crtc2": ["/bin/drmsmoke --crtc2"],
    # Three CRTCs on the stub pipes B and C with the global KmsPipes apply, per-CRTC
    # events/vblank/fences, overlays and connector link props (lane multicrtc).
    "i915multi": ["/bin/drmsmoke --multi"],
    # Simulated external sinks plugged/unplugged through DRM_DEBUG_FAKE_HPD: HPD thread ->
    # reprobe -> uevent -> connector status -> atomic enable/disable on the real sequencer
    # (register simulator), pipes B/C freed on disable (lane lapmulti-cosmic).
    "i915hotplug": ["/bin/drmsmoke --hotplug-sim"],
    # The same with every soft-engine fence pending for 2 ms after submit, so
    # CPU fence waits really wait: the fence-wait spin bound (lane rddsys).
    "i915fence": ["/bin/i915test"],
    # NONBLOCK atomic commits with a pending IN_FENCE_FD; the fake engine holds
    # every fence for i915.fake_exec_ms (lane i915infence).
    "i915infence": ["/bin/i915test infence", "/bin/i915test holds"],
    "drm": ["/bin/drmsmoke"],
    "gpugl": ["/bin/gpuprobe gl"],
    # What the self-host build and the tests inside LeandrOS need of a guest before they can start.
    "selfhostpre": SELFHOSTPRE_CHECKS,
    # The file-system rows of a speed test (`ec2bench speed --help`): each prints its BENCH lines and leaves nothing behind.
    "fsspeed": [f"/bin/ec2bench speed {d} && ! ls -d {d}/pfspeed.* 2>/dev/null" for d in ("/tmp", "/home")],
    # Per-plane formats + two-plane ADDFB2 with the test table (drm.testfmts=1: NV12/P030 LINEAR on the primary plane; lane kmsfmts).
    "drmfmts": ["/bin/drmsmoke --fmts"],
    # lane v4l2m2m: V4L2 m2m framework (stateful + stateless/request nodes of the vdec-test decoder, media controller, EXPBUF, events) + the UVC camera probe.
    "vdec": ["/bin/vdectest", "/bin/camtest --probe"],
    # lane v4l2gaps: the V4L2 compliance tool (Alpine v4l-utils) against the vdec-test node with asynchronous jobs.
    "v4l2comp": ["/usr/bin/v4l2-compliance -d /dev/video13"],
    # Fake UVC camera (module uvc, uvc.fake=1): the real capture path through kernel/src/v4l2/camera.rs.
    "uvc": ["/bin/camtest --probe", "/bin/camtest 8", "/bin/camtest --reopen"],
    # Synthetic sysfs: /sys/class/{drm,input} and the /sys/dev/char node
    # identity libdrm/udev consumers read (lane sysfs).
    "sysfs": [SYSFS_CHECK, "/bin/mnttest sysfsbind", "/bin/mnttest sysfspoll", "/bin/mnttest sysfsmodparam"],
    "systree": [SYSTREE_CHECK, "/bin/mnttest sysfsmount", "/bin/mnttest sysfshotplug"],
    "syncfile": [SYNCFILE_CHECK],
    "cfgwrite": [CFGWRITE_CHECK],
    # Harness guard: a 4 KB typed line must reach the shell intact (brush
    # repaints the whole line per burst; lane sysfshang). 120 checks of 30 chars.
    "longline": [LONGLINE_CHECK],
    "rawline": ["/bin/uinputtest", RAWLINE_CHECK],
    # btd on a scripted controller, the org.bluez shim over it, bthid's counts, uinput.
    "bluetooth": ["/bin/bttest", BLUEZ_CHECK, BTHID_STATS_CHECK, "/bin/uinputtest"],
    # The guest's sshd, driven from the host with the real OpenSSH client
    # (sshsmoke.py: banner, password exec, exit status, stdin EOF, pty).
    # sshfull adds key auth, root refusal, window change, sftp/scp, and git
    # over ssh and https.
    "ssh": PARTS["host:sshsmoke.py"],
    "sshstream": [SSHP + "sshdcfg2 --sections stream"],  # the streamlocal section alone
    "sshstream10": rounds(10, SSHP + "sshdcfg2 --sections stream"),
    "sshwhole": ["host:sshsmoke.py"],  # the unsplit run (all phases, one boot)
    "straysweep": ["host:straysweeptest.py"],
    "oldgreetd": ["host:oldgreetdtest.py"],
    "memguard": ["host:memguardtest.py"],
    "sshfull": ["host:sshsmoke.py --full"],
}


# Host scripts that boot their own VM and take longer than one command:
# their timeout (seconds, before scaling) when it exceeds --timeout.
# Guest commands that take longer than the base limit on a slow host: command text -> seconds before the factor of the machine.
# fpostest: 70 s on a desktop, 270 to 290 s on a Pi that shares its 4 cores with two more guests, base limit 300 s.
GUEST_TIMEOUTS = {"/bin/fpostest": 900, "umountbusy": 900, "selfhostpre": 900}  # umountbusy: waits of up to 60 s on a loaded machine


# What a hang leaves behind, read once the ^C has given the console back. The second part says what a thread that uses no
# processor time waits for: the place in the kernel, the system call with its arguments, and the connections of its
# process with their states and queues (the inode in the socket's name is the one in /proc/net/tcp).
STALL_DUMPS = (
    ("processes", "for p in /proc/[0-9]*; do echo STALLPS $p; cat $p/cmdline $p/task/*/stat 2>/dev/null; echo; done"),
    ("waits and connections",
     "cat /proc/net/tcp /proc/net/tcp6 2>/dev/null; for p in /proc/[0-9]*; do echo STALLWAIT $p; "
     "grep . $p/task/*/wchan $p/task/*/syscall /dev/null 2>/dev/null; ls -l $p/fd 2>/dev/null | grep socket:; done"),
)


def guest_timeout(c, timeout, scale):
    """The limit of a guest command: the base limit, or more where GUEST_TIMEOUTS says so."""
    return max([timeout] + [t * scale for k, t in GUEST_TIMEOUTS.items() if k in c])


HOST_TIMEOUTS = {"f2fsdamagetest.py": 900, "f2fstailtest.py": 2400, "f2fsreaderrtest.py": 3000, "usbfstest.py": 1800, "xfsrwmnt.py": 1800, "xfsrwdata.py": 4800, "xfsnofailtest.py": 1800, "xfsrecov.py": 1800, "xfsrotest.py": 600, "zen4boottest.py": 900, "autologintest.py": 1200, "rootstricttest.py": 3600, "deadtimertest.py": 900, "virglsessiontest.py": 1800, "appstreamtest.py": 900, "flatpaktest.py": 900, "sshsmoke.py": 900, "churn127live.py": 900, "podbridgetest.py": 2400, "podpausetest.py": 900, "podpastatest.py": 2400, "netroamtest.py": 1500, "udppeertest.py": 1500, "v6injecttest.py": 1500, "pcibridgetest.py": 600, "mcfgsegtest.py": 600, "kexecacpitest.py": 900, "kvmvhetest.py": 1200, "kexecel2test.py": 3600, "kvmqemutest.py": 3600, "kvmgentest.py": 1800, "kvmqemux86test.py": 3600, "vkwltest.py": 1500, "vkwlload.py": 1800, "usbisochtest.py": 900, "f2fsckpttest.py": 1500, "f2fsownertest.py": 3600, "wdttest.py": 900,
                 "netwatchtest.py": 1200, "blkhangtest.py": 600, "powerctltest.py": 600, "f2fsfulltest.py": 900, "f2fsumdltest.py": 900, "f2fsnesttest.py": 900, "f2fsumlazytest.py": 900, "espresettest.py": 900, "trialwatchtest.py": 1200, "usbunplugtest.py": 1200, "f2fscrashtest.py": 900, "f2fsrfdroptest.py": 1500, "f2fsscantest.py": 900, "portalshottest.py": 900,
                 "f2fscptest.py": 900, "f2fsorphantest.py": 1800, "pagecache-crashtest.py": 600, "kmodbuildtest.py": 1500, "kmodsuitetest.py": 2700, "wifimodtest.py": 1800, "fsabitest.py": 1800, "fsmodtest.py": 5400, "fusemodtest.py": 5400, "ovlmodtest.py": 5400, "mt7921simtest.py": 1800, "instsetuptest.py": 5400, "rawwritetest.py": 900, "dbreinstalltest.py": 7200, "dbwindowstest.py": 5400, "../../../ports/leandros-installer/test/guiwalk.py": 1800}
HOST_TIMEOUTS["stoplocktest.py"] = 5400
HOST_TIMEOUTS["sdcardtest.py"] = 7200  # builds a kernel, then an emulated Pi 4
HOST_TIMEOUTS["libfusetest.py"] = 900
HOST_TIMEOUTS["f2fslxmeasure.py"] = 6000  # --minutes 60, and the volumes before and after it
HOST_TIMEOUTS["piinstalltest.py"] = 3000  # LIMIT in the test is 2700
HOST_TIMEOUTS["cadtest.py"] = 1500
HOST_TIMEOUTS["wdttest.py"] = 2100  # wdtd on a full and a read-only disk, a hanging shutdown
HOST_TIMEOUTS["a64itstest.py"] = 900  # three boots; about 6 minutes emulated
HOST_TIMEOUTS["nvmemsixtest.py"] = 600
HOST_TIMEOUTS["pcmodtest.py"] = 3600  # five boots to the login, one of them with hanging drivers, and one without a root
HOST_TIMEOUTS["usbhelpertest.py"] = 1200  # a helper of 36 s and one that is given up after 180 s
HOST_TIMEOUTS["nvmedroptest.py"] = 600
HOST_TIMEOUTS["ahcitest.py"] = 2100  # eight boots and a kexec
HOST_TIMEOUTS["ahciinsttest.py"] = 5400  # an installation and three boots
HOST_TIMEOUTS["nvmeqtest.py"] = 1200  # six boots: 270 s on a Mac, over 300 s on a Pi 5 with two other guests
HOST_TIMEOUTS["droptest.py"] = 1800  # two boots, up to three runs of 600 s
HOST_TIMEOUTS["fastbuildtest.py"] = 5400
HOST_TIMEOUTS["stepaudittest.py"] = 7200
HOST_TIMEOUTS["twofoldertest.py"] = 1200  # two builds of one program
HOST_TIMEOUTS["textroottest.py"] = 7200  # a root image; the loader runs over every program
HOST_TIMEOUTS["fatrotest.py"] = 1800
HOST_TIMEOUTS["f2fsdiotest.py"] = 1800
HOST_TIMEOUTS["fatrwtest.py"] = 1800
HOST_TIMEOUTS["sharedmnttest.py"] = 1500
HOST_TIMEOUTS["udiskstest.py"] = 1800
HOST_TIMEOUTS["fatmodtest.py"] = 7200
HOST_TIMEOUTS["ext4rotest.py"] = 3600
HOST_TIMEOUTS["ext4rwtest.py"] = 3600
HOST_TIMEOUTS["ext4modtest.py"] = 7200
HOST_TIMEOUTS["f2fsmodtest.py"] = 7200
HOST_TIMEOUTS["hostcratetest.py"] = 1800
HOST_TIMEOUTS["hostunittest.py"] = 900  # compiles the *-tests crates; 150 to 230 s on an idle machine
HOST_TIMEOUTS.update(dict.fromkeys(("suitetest.py", "suitex86.py", "suitea64.py"), 1800))
HOST_TIMEOUTS["podovlsuitetest.py"] = 2400  # four podman tests
HOST_TIMEOUTS["nvmodtest.py"] = 1800  # builds a kernel
HOST_TIMEOUTS["hdmiaudtest.py"] = 900  # compiles
HOST_TIMEOUTS["nfsservertest.py"] = 1500
HOST_TIMEOUTS["serialxfertest.py"] = 2400  # a kernel over the serial line, about 11 KiB/s
HOST_TIMEOUTS["f2fsmagtest.py"] = 900
HOST_TIMEOUTS["s3guesttest.py"] = 900
HOST_TIMEOUTS["batlowtest.py"] = 2100  # own line: the table above conflicts in every merge
HOST_TIMEOUTS["portallooptest.py"] = 2700  # LIMIT in the test


# A failure of these is never load: they count lost and repeated bytes of races, so one bad attempt is a bug and a pass
# on the retry must not hide it.
NO_RETRY = re.compile(r"/bin/(fpostest|sockrace)\b|host:f2fsdiotest\.py")


def flaky_evidence(rdir, cmd, attempt, r, fails):
    """Keep the output of a failed attempt that is about to be retried: <rdir>/flaky/<nn>-<suite>.txt, bounded to
    the last 400 lines plus every line containing FAIL. Returns the path (None when it cannot be written)."""
    try:
        d = os.path.join(rdir, "flaky")
        os.makedirs(d, exist_ok=True)
        nn = len(os.listdir(d)) + 1
        name = re.sub(r"[^A-Za-z0-9_.-]+", "_", cmd).strip("_")[:60] or "suite"
        lines = (r.get("output") or "").splitlines()
        keep = set(range(max(0, len(lines) - 400), len(lines)))
        keep |= {i for i, l in enumerate(lines) if "FAIL" in l}
        path = os.path.join(d, f"{nn:02d}-{name}.txt")
        with open(path, "w") as f:
            f.write(f"suite: {cmd}\nattempt: {attempt}\nrc: {r.get('rc')} status: {r.get('status')} secs: {r.get('secs')} fails: {fails}\n"
                    f"output: {len(keep)} of {len(lines)} lines (last 400 + every FAIL line)\n---\n")
            prev = None
            for i in sorted(keep):
                if prev is not None and i != prev + 1:
                    f.write("[...]\n")
                f.write(lines[i] + "\n")
                prev = i
        return path
    except Exception:  # noqa: BLE001
        return None


def flake_ledger(c, arch, tries):
    """Append a suite that failed and then passed on the inline retry to the flake ledger (tsv: date, suite, arch, ref)."""
    path = os.environ.get("RUNTESTS_FLAKE_LEDGER", "/data/bq-logs/flake-ledger.tsv")
    try:
        ref = subprocess.run(["git", "-C", REPO, "rev-parse", "--short=8", "HEAD"], capture_output=True, text=True, errors="replace").stdout.strip()
        with open(path, "a") as f:
            f.write(f"{time.strftime('%F %T')}\t{c}\t{arch}\t{ref}\t{tries - 1}/{tries}\n")
    except Exception:  # noqa: BLE001
        pass


def find_fails(out):
    """Failing case names from every guest print format:
    `name: FAIL`, `FAIL name: detail`, `FAIL: name`, `[FAIL] name`."""
    pats = (r"^\s*(\S+): FAIL\b", r"^\s*FAIL:?\s+([^\s:]+)", r"^\s*\[FAIL\]\s+([^\s:]+)")
    seen = []
    for pat in pats:
        for n in re.findall(pat, out, re.M):
            if n not in seen:
                seen.append(n)
    return seen


# Host scripts that only make sense on one arch (they boot their own VM of that
# arch). A run of the other arch reports them as a skip, not a failure.
HOST_ARCH_ONLY = {"textroottest.py": "aarch64", "pcmodtest.py": "x86_64", "kvmvhetest.py": "aarch64", "kexecel2test.py": "aarch64", "kvmqemutest.py": "aarch64", "kvmqemux86test.py": "x86_64", "kexecacpitest.py": "x86_64", "kexecstealtest.py": "x86_64", "zen4boottest.py": "x86_64",
                  "nitrotest.py": "x86_64", "nitrolevel.py": "x86_64", "a64itstest.py": "aarch64", "vkwltest.py": "x86_64", "vkwlload.py": "x86_64",
                  "a64acpitest.py": "aarch64", "deadtimertest.py": "x86_64", "s3guesttest.py": "x86_64", "mcfgsegtest.py": "x86_64",
                  "hostcratetest.py": "x86_64",  # it tests the host build: once is enough, and Linux has mkfs.exfat, xfs_db, ...
                  # its 60 GiB fixture is only on the x86_64 desktop
                  "dbreinstalltest.py": "x86_64",
                  "suitex86.py": "x86_64", "suitea64.py": "aarch64", "msrcalltest.py": "x86_64",
                  "batlowtest.py": "x86_64",  # the fake battery is one of ACPI
                  "s3gstest.py": "x86_64", "tlbacktest.py": "x86_64", "kexecdmitest.py": "x86_64",
                  # It builds, under strace. The machine that builds aarch64 is a Mac, which has none; by hand on Linux it takes the
                  # other architecture as its argument.
                  "stepaudittest.py": "x86_64",
                  "pinsservedtest.py": "x86_64",  # looks at the locks of both
                  "sdcardtest.py": "aarch64",
                  "piinstalltest.py": "aarch64",
                  "tlbirepeattest.py": "aarch64", "userroottest.py": "aarch64",
                  "vmmovetest.py": "x86_64",  # the clock of the host (pvclock) is x86_64 only, and it reads /proc of the host
                  "serialxfertest.py": "aarch64"}  # the Pi's way without a network


# Host scripts that drive a GPU session and refuse software rendering: they cannot run on a QEMU
# without virgl + egl-headless (the Pi 5 KVM host's /opt/qemu).
# Skips exist only for the Pi 5 KVM runner (an aarch64 host), and only for HOST_NEEDS_GL and HOST_NEEDS_GICV3.
# (HOST_NEEDS_QEMU below: also on a Mac; the full fastbuildtest: on a machine without what an image build needs; the video
# suite: on an aarch64 host, Linux or macOS, without ffmpeg.) On any other
# host (the x86_64 desktop) a suite that cannot run is a failure, never a skip.
SKIP_ALLOWED = platform.machine() == "aarch64"
EXCLUSIVE_HOST = {"listentagtest.py", "uartgaptest.py", "usbisochtest.py"}
EXCLUSIVE_GUEST = {"/bin/smpwaketest"}   # its limits are on a wakeup while every CPU of the guest is busy (FleetCI: tasks.exclusive_commands)
HOST_NEEDS_GL = {"blanktest.py", "cornertest.py", "portallooptest.py", "portalshottest.py", "powerctltest.py"}
HOST_NEEDS_GICV3 = {"host:stoplocktest.py --only fiq"}   # KVM on a Pi 5 gives a guest the GICv2 of the host; the test sees it in the guest
# One part of a test that needs something of QEMU which the builds for the Pi 5 and the Mac may lack. The x86_64 hosts have it:
# there a skip is a failure.
HOST_NEEDS_QEMU = {"host:usbfstest.py --only altset": "usb-redir", "host:usbunplugtest.py emptyhot": "virgl",
                   "host:sdcardtest.py": "the machine raspi4b", "host:sdcardtest.py mod": "the machine raspi4b",
                   **dict.fromkeys(("host:nvmeqtest.py irqaff", "host:nvmeqtest.py fewkick", "host:nvmedroptest.py", "host:nvmemsixtest.py"), "a GICv3 ITS")}
# Guest commands that only pass on a hardware renderer (RC=2 = softpipe fallback). Without --gpu virgl|venus they run in a
# guest with virgl where the host has a renderer, and are required there; where it has none (gpu_renderer_missing) they are
# reported as skipped, "not applicable".
GPU_ONLY_CMDS = {"/bin/gpuprobe gl"}
# Commands of a kernel option that is off by default: (option, configs/<name>.config). Without it the image does not even have the
# program (scripts/mkfs-f2fs-populated.py), and they are reported as skipped. With it they run, and a missing program is a failure.
KERNEL_ONLY_CMDS = dict.fromkeys(("/bin/nfstest", "host:nfsservertest.py"), ("NFS_FS", "nfs"))


# ---- failure evidence -------------------------------------------------------
# Serial logs (/tmp/leandros-<RUN_ID>-serial-full.log) are truncated by the next boot of the same
# run id, so the moment a suite is bad its VM's evidence is copied into <out>/fail/<NN>-<name>/.
# Nothing here can change a verdict: every step is guarded and any error is swallowed.
EV_CAP = int(os.environ.get("RUNTESTS_EVIDENCE_CAP", str(200 * 1024 * 1024)))
EV_FULL_MAX = 2 * 1024 * 1024      # a serial log smaller than this is copied whole
EV_LOG_MAX = 16 * 1024 * 1024      # per-file cap for any copied log
EV_HEAD_LINES = 400                # lines before the suite's start kept from a big shared log
_ev = {"used": 0, "n": 0}


def _ev_size(path):
    try:
        return os.path.getsize(path)
    except OSError:
        return 0


def _ev_room(n):
    return _ev["used"] + n <= EV_CAP


def _ev_write(path, data):
    if isinstance(data, str):
        data = data.encode(errors="replace")
    if not _ev_room(len(data)):
        data = data[:max(0, EV_CAP - _ev["used"])]
        if not data:
            return
    with open(path, "wb") as f:
        f.write(data)
    _ev["used"] += len(data)


def _ev_serial_slice(path, start_off):
    """Portion of a shared VM log since the suite started plus 400 lines before it; whole log if small."""
    size = _ev_size(path)
    with open(path, "rb") as f:
        if size < EV_FULL_MAX:
            return f.read()
        if start_off is None or start_off > size:  # log was truncated by a reboot: all of it
            start_off = 0
        f.seek(max(0, start_off - 256 * 1024))
        before = f.read(start_off - max(0, start_off - 256 * 1024))
        body = f.read(EV_LOG_MAX)
    head = b"\n".join(before.split(b"\n")[-EV_HEAD_LINES:])
    return head + b"\n=== SUITE STARTED HERE ===\n" + body


def _ev_hmp(sock_path, cmds, timeout=3.0):
    """Read-only HMP commands over the monitor socket (wedged VM state). Returns text."""
    import socket
    out = []
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
    try:
        s.connect(sock_path)
        def rd():
            buf = b""
            try:
                while True:
                    ch = s.recv(65536)
                    if not ch:
                        break
                    buf += ch
                    if buf.rstrip().endswith(b"(qemu)") and len(ch) < 65536:
                        break
            except OSError:
                pass
            return buf.decode(errors="replace")
        out.append(rd())
        for cmd in cmds:
            s.sendall(cmd.encode() + b"\n")
            out.append(f"### {cmd}\n" + rd())
    finally:
        s.close()
    return "\n".join(out)


def snapshot_start():
    """Taken before each suite: (monotonic time, wall time, size of this run's serial-full log)."""
    return {"t": time.time(), "off": _ev_size(driver.SERIAL_FULL_LOG)}


def save_evidence(out, idx, cmd, r, snap, arch, shared_vm):
    """Copy the evidence of a bad suite into <out>/fail/<NN>-<name>/. Returns the dir or None."""
    try:
        name = re.sub(r"[^A-Za-z0-9_.-]+", "_", cmd).strip("_")[:60] or "suite"
        _ev["n"] += 1
        d = os.path.join(out, "fail", f"{_ev['n']:02d}-{name}")
        os.makedirs(d, exist_ok=True)
        rid = driver.RUN_ID or ""
        files = []
        def step(fn):
            try:
                fn()
            except Exception:  # noqa: BLE001
                pass
        step(lambda: _ev_write(os.path.join(d, "output.txt"), r.get("output") or ""))
        def serial():
            if shared_vm and os.path.exists(driver.SERIAL_FULL_LOG):
                _ev_write(os.path.join(d, "serial-full.log"), _ev_serial_slice(driver.SERIAL_FULL_LOG, snap["off"]))
            if cmd.startswith("host:"):
                # host suite (own VMs under its own run ids): every log of this run touched since it started
                import glob
                for p in sorted(glob.glob(f"/tmp/leandros*{rid}*.log")):
                    if "qemu-stderr" in p or p == driver.SERIAL_FULL_LOG and shared_vm or not os.path.isfile(p) or os.path.getmtime(p) < snap["t"]:
                        continue
                    with open(p, "rb") as f:
                        sz = _ev_size(p)
                        if sz > EV_LOG_MAX:
                            f.seek(sz - EV_LOG_MAX)
                        _ev_write(os.path.join(d, "host-" + os.path.basename(p)), f.read())
        step(serial)
        def pictures():
            # those a host suite left for this (powerctltest: the login screen)
            import glob
            for p in sorted(glob.glob(f"/tmp/leandros*{rid}*.png")) if cmd.startswith("host:") and rid else []:
                if os.path.getmtime(p) >= snap["t"]:
                    with open(p, "rb") as f:
                        _ev_write(os.path.join(d, os.path.basename(p)), f.read(EV_LOG_MAX))
                    os.unlink(p)
        step(pictures)
        def qerr():
            import glob
            ps = ([driver.QEMU_STDERR_LOG] if shared_vm else []) + (
                sorted(glob.glob(f"/tmp/leandros*{rid}*qemu-stderr.log")) if cmd.startswith("host:") else [])
            for p in dict.fromkeys(ps):
                if os.path.isfile(p) and (p == driver.QEMU_STDERR_LOG or os.path.getmtime(p) >= snap["t"]):
                    with open(p, "rb") as f:
                        _ev_write(os.path.join(d, "qemu-stderr.log" if p == driver.QEMU_STDERR_LOG else "host-" + os.path.basename(p)), f.read(EV_LOG_MAX))
        step(qerr)
        def hostinfo():
            try:
                t = "loadavg: " + " ".join("%.2f" % x for x in os.getloadavg()) + "\n"   # /proc/loadavg does not exist on macOS
            except OSError:
                t = "loadavg: ?\n"
            try:
                # GNU ps sorts with --sort=-pcpu; BSD/macOS ps has -r (sort by cpu) and no --sort
                psargs = ["ps", "-eo", "pid,pcpu,pmem,etime,args", "-r"] if sys.platform == "darwin" else ["ps", "-eo", "pid,pcpu,pmem,etime,args", "--sort=-pcpu", "-ww"]
                t += "\ntop5 cpu:\n" + subprocess.run(psargs,
                                                       capture_output=True, text=True, errors="replace", timeout=10).stdout.splitlines()[0:6].__str__().replace("', '", "\n").strip("[]'") + "\n"
            except Exception:  # noqa: BLE001
                pass
            for p in ("cpu", "memory", "io"):
                try:
                    t += f"\n/proc/pressure/{p}:\n" + open(f"/proc/pressure/{p}").read()
                except OSError:
                    pass
            _ev_write(os.path.join(d, "host.txt"), t)
        step(hostinfo)
        wedged = r.get("status") == "timeout" or r.get("rc") is None
        def hmp():
            if shared_vm and wedged and os.path.exists(driver.MONITOR_SOCK):
                _ev_write(os.path.join(d, "monitor.txt"),
                          _ev_hmp(driver.MONITOR_SOCK, ["info registers", "info lapic", "info status"]))
        step(hmp)
        def uptime():
            if shared_vm and driver._qemu_pid() is not None and r.get("status") != "panic":   # (that guest answers nothing any more)
                u = driver.serial_run("cat /proc/uptime", timeout=10 if not wedged else 5, arch=arch)
                _ev_write(os.path.join(d, "uptime.txt"), f"{u.get('status')} rc={u.get('rc')}\n{u.get('output')}\n")
        step(uptime)
        def summ():
            shard = os.environ.get("LEANDROS_RUN_ID", "")
            m = re.search(r"-s(\d+)$", shard)
            _ev_write(os.path.join(d, "summary.json"), json.dumps(
                {"suite": cmd, "rc": r.get("rc"), "status": r.get("status"), "secs": r.get("secs"),
                 "shard": int(m.group(1)) if m else None, "run_id": shard,
                 "time": time.strftime("%Y-%m-%dT%H:%M:%S%z")}) + "\n")
        step(summ)
        return d
    except Exception:  # noqa: BLE001
        return None


_LAST_HOST = {"name": None}
_OWN_OUT = [None]   # this runtests' private output dir (tests-<tag>); set in main


def reap_leaked_qemu(paths, label):
    """Kill QEMU processes whose cmdline names one of this shard's own image paths
    (a host test killed by its timeout leaves its VM holding the image's write lock,
    and every later test booting that image fails with 'Failed to get "write" lock').
    Only processes whose cmdline contains one of `paths` are touched. TERM, KILL after 5 s."""
    roots = [os.path.realpath(r) + os.sep for r in (_OWN_OUT[0], driver.REPO_ROOT) if r]
    # only absolute paths under this run's own output dir or a private .hsimg-* clone dir
    paths = [p for p in paths if p and os.path.isabs(p) and (
        os.path.realpath(p).startswith(roots[0] if _OWN_OUT[0] else "\0") or
        (os.path.realpath(p).startswith(roots[-1]) and "/.hsimg-" in p))]
    if not paths:
        return []
    pats = [re.compile(re.escape(p) + r"(?=[, ]|$)") for p in paths]
    uid = os.getuid()
    me = os.getpid()
    hit = []
    for d in glob.glob("/proc/[0-9]*"):
        try:
            pid = int(os.path.basename(d))
            if pid == me:
                continue
            with open(d + "/cmdline", "rb") as f:
                cl = f.read().replace(b"\0", b" ").decode(errors="replace").rstrip()
            with open(d + "/status") as f:
                if int(re.search(r"^Uid:\s+(\d+)", f.read(), re.M).group(1)) != uid:
                    continue
        except (OSError, ValueError, AttributeError):
            continue
        if "qemu-system" in cl and any(rx.search(cl) for rx in pats):
            hit.append(pid)
    for sig, wait in ((signal.SIGTERM, 5), (signal.SIGKILL, 5)):
        left = []
        for pid in hit:
            try:
                os.kill(pid, sig)
                left.append(pid)
            except ProcessLookupError:
                pass
        end = time.time() + wait
        while left and time.time() < end:
            left = [q for q in left if os.path.exists(f"/proc/{q}")]
            time.sleep(0.1)
        if not left:
            break
    for pid in hit:
        print(f"runtests: killed leaked qemu pid {pid} from {label}", flush=True)
    return hit


def host_run(c, timeout, arch=None, scale=1.0):
    """`host:<script> [args]`: run a script of this directory ON THE HOST
    (same LEANDROS_RUN_ID, so it finds this VM), in serial_run's result shape.
    LEANDROS_TEST_ARCH tells a script the arch when this VM is already gone
    (a script that boots its own VM stops it)."""
    script = c.split()[0][len("host:"):]
    argv = [sys.executable, os.path.join(HERE, script)] + c.split()[1:]
    want = HOST_ARCH_ONLY.get(script)
    if want and arch and arch != want:
        return {"rc": 0, "status": "ok", "secs": 0.0,
                "output": f"SKIP {script}: {want} only (this run is {arch})\n"}
    if script in HOST_NEEDS_GL and SKIP_ALLOWED and not driver._gl_capable_qemu(f"qemu-system-{arch or 'aarch64'}"):
        # Not a pass and not a failure: reported as status "skip", counted apart in every summary.
        return {"rc": 0, "status": "skip", "secs": 0.0,
                "output": f"SKIP {script}: needs a QEMU with virtio-gpu-gl-pci and egl-headless (this host's has none)\n"}
    timeout = max(timeout, HOST_TIMEOUTS.get(script, 0) * scale)
    env = dict(os.environ, PYTHONUNBUFFERED="1")  # what a test had printed when its time ran out is not lost
    if arch:
        env["LEANDROS_TEST_ARCH"] = arch
    own = self_boots(c)
    if own and env.get("RUNTESTS_AUTO_HOSTFWD"):  # the port belongs to the shared VM
        for v in AUTO_HOSTFWD:
            env.pop(v, None)
    priv = private_images(env, arch) if own else None
    # A test that starts its own VMs is not seen by the guard of the shared one: with lockdep asked for, the driver notes what the
    # checker printed on every boot of the test and the test fails on it (the image's lockdep= option is kept by set-image-cmdline.sh).
    guard = own and LOCKDEP_ASKED and script not in LOCKDEP_PLANTS
    if guard:
        env["LEANDROS_LOCKDEP_GUARD"] = repr(time.time())
        env["LEANDROS_LOCKDEP_NOTE"] = driver.LOCKDEP_NOTE
        with contextlib.suppress(OSError):
            os.unlink(driver.LOCKDEP_NOTE)
    # The test gets this file's name while the shared VM is up. driver.py start writes to it instead of starting a second VM.
    env.pop(driver.SHARED_VM_NOTE, None)
    note = None
    if not own and driver._qemu_pid() is not None:
        note = env[driver.SHARED_VM_NOTE] = f"/tmp/leandros-{driver.RUN_ID or 'x'}-secondvm-{os.getpid()}.txt"
        if os.path.exists(note):
            os.unlink(note)
    held = [env.get(v) for v in ("LEANDROS_DISK_IMAGE", "LEANDROS_ROOT_IMAGE", "LEANDROS_VARS_FD")]
    if own:
        reap_leaked_qemu(held, _LAST_HOST["name"] or "an earlier test")
    _LAST_HOST["name"] = c
    t0 = time.time()
    try:
        # Popen + TERM-before-KILL on timeout so the script's finally blocks stop its VM
        pr = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                              errors="replace", env=env)
        try:
            out, _ = pr.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            pr.terminate()
            try:
                part, _ = pr.communicate(timeout=20)
            except subprocess.TimeoutExpired:
                pr.kill()
                part, _ = pr.communicate()
            raise subprocess.TimeoutExpired(argv, timeout, output=part)
        finally:
            if own:
                reap_leaked_qemu(held, c)
        r = subprocess.CompletedProcess(argv, pr.returncode, out, "")
        if note and os.path.exists(note):
            return {"rc": r.returncode or 1, "status": "ok", "secs": round(time.time() - t0, 1), "output": out +
                    f"\nFAIL {script}: it starts its own VM, but runtests did not know and has its shared VM up. Put SELF_BOOTS = True into the script.\n"}
        if guard:
            driver.note_lockdep(env["LEANDROS_LOCKDEP_GUARD"])   # a VM that was not stopped by the driver
            with contextlib.suppress(OSError), open(driver.LOCKDEP_NOTE, encoding="utf-8", errors="replace") as nf:
                if found := [l for l in nf.read().splitlines() if l]:
                    r.returncode = r.returncode or 1
                    out += f"\nFAIL {script}: the lock checker reported {len(found)} on its VM(s):" + "".join("\n    | " + x[:400] for x in found) + "\n"
        st = "skip" if SKIP_ALLOWED and (script in HOST_NEEDS_GL or c in HOST_NEEDS_GICV3) and r.returncode == 0 and re.search(r"^\S+: SKIP \(", out, re.M) else "ok"
        if c in HOST_NEEDS_QEMU and r.returncode == 0 and re.search(r"^\S+: SKIP \(", out, re.M):
            if platform.machine() == "x86_64":
                r.returncode = 1
                out += f"\nFAIL {script}: skipped, but the QEMU of an x86_64 host has to have {HOST_NEEDS_QEMU[c]}\n"
            else:
                st = "skip"
        # The video suite needs ffmpeg on the host, which an aarch64 machine (macOS says arm64) may lack.
        if c == "host:virglsessiontest.py video" and platform.machine() in ("aarch64", "arm64") and r.returncode == 0 and re.search(r"^virglsessiontest: SKIP \(", out, re.M):
            st = "skip"
        # A full image build needs checkouts and files that only a build machine has.
        if c == "host:fastbuildtest.py --full" and r.returncode == 0 and re.search(r"^fastbuildtest: SKIP \(", out, re.M):
            st = "skip"
        # A podman suite with no OCI image in the build (no LEANDROS_IMAGE_ARCHIVE) is a
        # visible skip on every arch, never a silent 4 s "ok" that proves nothing.
        if r.returncode == 0 and re.search(r"^pod\w*: SKIP no alpine image", out, re.M):
            st = "skip"
        return {"rc": r.returncode, "status": st, "output": out,
                "secs": round(time.time() - t0, 1)}
    except subprocess.TimeoutExpired as e:
        out = (e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
        return {"rc": None, "status": "timeout", "output": out, "secs": round(time.time() - t0, 1)}
    finally:
        if note and os.path.exists(note):
            os.unlink(note)
        if priv:
            shutil.rmtree(priv, ignore_errors=True)


def private_images(env, arch):
    """A self-booting host: suite gets its own copies of the repo's boot image, root
    image and UEFI NVRAM (reflink/APFS clones, so nearly free). QEMU write-locks every
    disk and pflash file, and these were the tree's shared ones: a second concurrent
    suite of the same tree (another shard, another lane run on this box) died in its
    first second with "Failed to get write lock", no output. Explicit
    LEANDROS_DISK_IMAGE / LEANDROS_ROOT_IMAGE / LEANDROS_VARS_FD are left alone.
    Returns the directory to delete afterwards (None when nothing was cloned)."""
    import imgclone
    if not arch:
        return None
    root = driver.REPO_ROOT
    d = tempfile.mkdtemp(prefix=f".hsimg-{driver.RUN_ID or 'x'}-", dir=root)
    n = 0
    for a in [arch]:
        for var, name in (("LEANDROS_DISK_IMAGE", f"leandros-limine-{a}.img"),
                          ("LEANDROS_ROOT_IMAGE", f"f2fs-data0-{a}.img"),
                          ("LEANDROS_VARS_FD", f"{a}_vars.fd")):
            src = os.path.join(root, name)
            if var in env or not os.path.exists(src):
                continue
            dst = os.path.join(d, name)
            imgclone.clone_file(src, dst)
            # No reflink on this fs (ext4 farm): the clone was a multi-GB real copy still dirty
            # in the page cache; its writeback storm would hit the guest's first reads (seconds
            # of host I/O latency: f2fsatomictest's long-hold/WDOG gates). Flush before booting.
            try:
                fd = os.open(dst, os.O_RDWR)
                try:
                    os.fsync(fd)
                finally:
                    os.close(fd)
            except OSError:
                pass
            env[var] = dst
            n += 1
    if not n:
        shutil.rmtree(d, ignore_errors=True)
        return None
    return d


HOSTFWD_CLASH = "Could not set up host forwarding rule"


def _qemu_stderr_tail():
    try:
        with open(driver.QEMU_STDERR_LOG, "rb") as ef:
            return ef.read()[-2048:].decode(errors="replace")
    except OSError:
        return ""


class _Child:
    """The end of a process that became a child of this one, for driver._started."""
    def __init__(self, pid):
        self.pid, self.code = pid, None

    def poll(self):
        if self.code is None:
            try:
                pid, st = os.waitpid(self.pid, os.WNOHANG)
                self.code = os.waitstatus_to_exitcode(st) if pid else None
            except ChildProcessError:
                pass
        return self.code


_vm = None  # the QEMU that boot_and_login started last, until its end has been asked for


def start_vm(cmd):
    """Run `driver.py start`. It ends at once, and the parent of its QEMU is then this process, not init: only a parent
    learns the exit code. (Linux only; elsewhere the code stays unknown.)"""
    global _vm
    def adopt(on):
        with contextlib.suppress(OSError, AttributeError):
            ctypes.CDLL(None).prctl(36, on, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    if _vm in driver._started:
        driver._exit_code(_vm)  # (reaps the one before)
    adopt(1)
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, errors="replace", timeout=900)
    finally:
        adopt(0)
    _vm = driver._qemu_pid()
    if _vm is not None:
        driver._started[_vm] = _Child(_vm)
    return r


def vm_ended():
    """How the VM of boot_and_login ended if nobody stopped it, else None; told once. `driver.py stop` and the other ways to
    end it remove the pid file, so one that names a dead process is of a QEMU that ended by itself."""
    global _vm
    if _vm is None or driver._qemu_pid() is not None:
        return None
    pid, _vm = _vm, None
    try:
        with open(driver.PID_FILE) as f:
            if f.read().strip() != str(pid):
                return None
    except OSError:
        return None
    os.unlink(driver.PID_FILE)
    return pid


# Tests in the shared VM that start other kernels there. (harnesstest finds one that is missing here.)
KEXECS_SHARED_VM = {"kexecblktest.py", "kexecfdttest.py", "kexecstealtest.py", "kexectrybootest.py", "serialxfertest.py"}


def ends_guest(c):
    """Is it the purpose of command c to end the kernel or the VM? What it leaves behind is no failure then."""
    if c.startswith("host:"):
        return c.split()[0][len("host:"):] in KEXECS_SHARED_VM
    return re.match(r"(/\w+)*/?(poweroff|halt|reboot)\b|(/\w+)*/?kexec\s+-e\b", c.strip()) is not None


def boot_and_login(arch, mode, gpu, scale, run):
    """Start runtests' VM and log in as root (2 attempts). True when it is up.
    A hostfwd port clash (another run took the auto-picked port between the
    pick and QEMU's bind) re-picks the port and relaunches, up to 5 times,
    without using up a normal attempt."""
    start = [sys.executable, DRV, "start", arch, mode] + ([f"--{gpu}"] if gpu != "none" else [])
    attempt = 0
    clashes = 0
    while attempt < 2:
        r = start_vm(start)
        if (r.returncode != 0 and clashes < 5 and os.environ.get("RUNTESTS_AUTO_HOSTFWD")
                and HOSTFWD_CLASH in (r.stdout + r.stderr + _qemu_stderr_tail())):
            clashes += 1
            print(f"run {run}: [harness] hostfwd port clash, retrying with new ports", flush=True)
            subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
            set_auto_hostfwd(str(clashes))
            continue
        attempt += 1
        if r.returncode == 0:
            lg = subprocess.run([sys.executable, DRV, "login", "root", "root",
                                 str(int(60 * scale))],
                                capture_output=True, text=True, errors="replace", timeout=900)
            if lg.returncode == 0:
                console_is_ours()
                return True
            print(f"run {run}: login failed (attempt {attempt}): {lg.stdout[-300:]}{lg.stderr[-300:]}", flush=True)
        else:
            print(f"run {run}: boot failed (attempt {attempt}): {r.stdout[-300:]}{r.stderr[-300:]}", flush=True)
            try:  # QEMU's own error (missing image, lock, bad drive) is what explains an instant death
                with open(driver.QEMU_STDERR_LOG, "rb") as ef:
                    print("[qemu-stderr] " + ef.read()[-600:].decode(errors="replace").strip(), flush=True)
            except OSError:
                pass
        subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
    return False


def relogin(arch, scale):
    """Log in on a console whose session has ended. False: the VM is stopped, so the next command starts it again."""
    r = subprocess.run([sys.executable, DRV, "login", "root", "root", str(int(60 * scale))],
                       capture_output=True, text=True, errors="replace", timeout=900)
    if r.returncode == 0:
        console_is_ours()
        return True
    subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
    return False


_ours = 0  # how long the console's log was at the last login, or when the last command was typed


def console_is_ours():
    global _ours
    _ours = _ev_size(driver.SERIAL_FULL_LOG) or 0


def lost_console():
    """How the session on the console ended since the last command gave its status ("reboot", "panic" or "hangup"), None while
    there is one. A crash ends at a login prompt as well as a hangup does; only the first lines of a kernel tell them apart."""
    try:
        with open(driver.SERIAL_FULL_LOG, "rb") as f:
            f.seek(_ours if _ours <= f.seek(0, os.SEEK_END) else 0)  # (shorter: another VM's log)
            new = f.read()
    except OSError:
        return None
    new = re.split(rb"<<LRC:\w+:\d+>>", new)[-1]  # (the typed line has no number there)
    if driver._BOOT_MARK in new:
        return "reboot"
    if driver.panic_at(new) >= 0 and not driver._at_prompt(new):
        return "panic"
    return "hangup" if driver.console_at_login() else None


HOW_LOST = {"reboot": "the guest has booted again", "panic": "the kernel panicked", "hangup": "the console was hung up"}


def guest_run(c, timeout, arch, scale, lost):
    """driver.serial_run for a command of the shared VM. A command that hangs up the console, or during which the guest
    reboots, fails, as one without an exit status always does, but the ones after it get a shell again instead of running
    into their time limits one by one. After a panic the VM is left as it is, for the evidence; the caller stops it.
    `lost(how)` is called when that has happened before the command: no command
    has failed for it, so the caller has to."""
    for _ in range(3):
        how = lost_console()
        if how:
            lost(how)
            if how == "panic":
                stop_panicked()
            if how == "panic" or not relogin(arch, scale):
                raise RuntimeError("no login after a " + how)
        console_is_ours()
        r = driver.serial_run(c, timeout=timeout, arch=arch, watch_login=True)
        if r["status"] != "hangup" or r["echo_ok"] is not None:
            break  # else it was lost just now, before the command was typed
    if r["status"] == "hangup":
        r["status"] = how = lost_console() or "hangup"
        r["output"] += f"\n--- {HOW_LOST[how]} during the command; logged in again: " + ("yes" if relogin(arch, scale) else "no, VM stopped") + " ---\n"
    return r


# What a command may leave behind for the next ones. Kept in a file of the guest, because the shell draws a typed line again
# and again.
STATE_SCRIPT = ('while read -r d m t o; do echo "+mount $m $t"; done </proc/mounts; '
                'while read -r m o; do echo "+module $m"; done </proc/modules; '
                'for d in /sys/fs/cgroup/*/; do echo "+cgroup $d"; done; '
                'for f in kernel/pid_max kernel/threads-max kernel/core_pattern vm/overcommit_memory fs/file-max; do read -r v </proc/sys/$f; echo "+sysctl $f = $v"; done; '
                # A kernel thread has no memory of its own (field 23, the size) and is nobody's leftover; a zombie (Z) has none either.
                'for p in /proc/[0-9]*/stat; do read -r n c s o <$p && { set -- $o; if [ "$s" = Z ] || [ "${20}" != 0 ]; then echo "+process $c"; fi; }; done')
# Read after each command: counters of the kernel for the guards, and the state.
GUARD_QUERY = "grep -E '^# sigfast|link_bad' /proc/rqhold; grep '^kill_' /proc/leandros_asfree; . /tmp/.state 2>/dev/null"


LOCKDEP_FINDING = driver.LOCKDEP_FINDING
LOCKDEP_ASKED = False   # this run was given lockdep=1 (or log, strict): see host_run
# Host scripts that plant faults for the checker on purpose: their findings are no failure.
LOCKDEP_PLANTS = {"lockdeptest.py"}


def split_lockdep(cmdline):
    """--cmdline without its lockdep= option, and that option. It goes with every suite, and a suite that sets a command
    line of its own only when none was given still does so."""
    words = (cmdline or "").split()
    own = [w for w in words if w.startswith("lockdep=")]
    if not own:
        return cmdline, None
    return " ".join(w for w in words if w not in own) or None, own[-1]


def lockdep_findings(log, seen):
    """What the lock checker (lockdep=1) reported in this piece of the console log and is not in `seen` yet, which it joins.
    The address of the lock differs from boot to boot; the two places in the source do not."""
    new = []
    for m in LOCKDEP_FINDING.finditer(log):
        t = driver.lockdep_text(m)
        if t not in seen:
            seen.add(t)
            new.append(t)
    return new


def lockdep_state(output):
    """(the checker is on, its summary) from /proc/lockdep. Full tables mean that later locks went unchecked."""
    m = re.search(r"^lockdep (\w+) classes \d+ edges \d+ overflow (\d+) edge_full (\d+)[^\r\n]*", output, re.M)
    if not m:
        return False, "no summary in /proc/lockdep"
    full = int(m[2]) or int(m[3])
    sites = re.findall(r"^site (\d+) ([^\r\n]+)", output, re.M)[:5]
    return m[1] != "off", m[0] + (" (tables full: not every lock was checked; most classes: "
                                  + ", ".join(f"{n}x {w.strip()}" for n, w in sites) + ")" if full else "")


def vfast_wrong(cmdline, output):
    """vfs.fast=2 compares each fast answer with the general path: what /proc/lockstat says against it, None if nothing. The kernel
    writes only the first wrong answer to the console, so without this such a run passes."""
    if "vfs.fast=2" not in (cmdline or "").split():
        return None
    m = re.search(r"^vfast mode (\d+) [^\r\n]*\bmismatch (\d+)[^\r\n]*", output, re.M)
    if not m:
        return "no counters in /proc/lockstat"
    return m[0] if int(m[2]) or m[1] != "2" else None


def guest_state(output):
    """The mounts, modules, cgroups, settings and processes (by name) in what STATE_SCRIPT printed; None: it is not whole."""
    found = collections.Counter(m[1].rstrip() for m in re.finditer(r"^\+((?:mount|module|cgroup|sysctl|process) .*?)\r?$", output, re.M))
    return found if any(k.startswith("mount / ") for k in found) and any(k.startswith("process ") for k in found) else None


def left_behind(before, now):
    """What differs, one text each. Not a failure: the next command that fails may be the fault of this one."""
    if before is None or now is None:
        return []
    return [k + (f" (x{n})" if n > 1 else "") for k, n in (now - before).items()] + \
           ["gone: " + k for k in before - now if not k.startswith(("process ", "sysctl "))]


def stop_panicked():
    """End a VM whose kernel stands still after a panic, once its report is out. The next command boots another."""
    end, size = time.time() + 10 * driver.LOGIN_QUIET, -1
    while time.time() < end and size != (size := _ev_size(driver.SERIAL_FULL_LOG)):
        time.sleep(driver.LOGIN_QUIET / 3)
    subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)


def lost_row(how, after, entry, res):
    """The failure of a run whose console was lost between two commands."""
    said = ""
    if how == "panic":
        with contextlib.suppress(OSError), open(driver.SERIAL_FULL_LOG, "rb") as f:
            said = "".join("\n    | " + l[:400] for l in driver.panic_lines(f.read()))
    print(f"=== console guard: FAIL {HOW_LOST[how]} (after {after})" + said, flush=True)
    res.write(f"=== console guard: FAIL {HOW_LOST[how]} after {after}{said}\n")
    entry["results"].append({"cmd": "console-hangup", "rc": 1, "status": "ok", "secs": 0, "fails": [f"console_{how}"]})


def vm_row(pid, after, entry, res, rdir):
    """The failure of a run whose QEMU was gone although nobody had stopped it. To be called before the next boot, which
    begins the logs anew."""
    how, code = driver._own_end(pid), driver._exit_code(pid)
    keep = f"serial-full-ended-{pid}.log"
    try:
        with open(driver.SERIAL_FULL_LOG, "rb") as f:
            log = f.read()
        with open(os.path.join(rdir, keep), "wb") as f:
            f.write(log)
    except OSError:
        log = b""
    said = [l.rstrip() for l in log[-8192:].decode(errors="replace").splitlines() if l.strip()][-12:]
    text = "\n".join([f"=== vm guard: FAIL {how} (after {after}); the last lines on the console ({keep}):"] + ["    | " + l[:400] for l in said])
    print(text, flush=True)
    res.write(text + "\n")
    entry["results"].append({"cmd": "qemu-ended", "rc": 1, "status": "ok", "secs": 0, "fails": [
        "qemu_ended" if code is None else f"qemu_signal_{-code}" if code < 0 else f"qemu_exit_{code}"]})


def self_boots(c):
    """True for a `host:` script that starts (and stops) its own VM under its own
    LEANDROS_RUN_ID. Such a script must not run while runtests' VM is up: both
    would open the same disk image and QEMU's write lock fails the second boot.
    A script states it with a top-level `SELF_BOOTS = True` (or False). Without that, the script and every module of this
    directory it imports are searched for a VM start. A wrong answer fails the test: see SHARED_VM_NOTE."""
    return c.startswith("host:") and script_boots(c.split()[0][len("host:"):])


def _starts_vm(text):
    return '"start"' in text or "cmd_start(" in text or "ffsession.py" in text   # ffsession.py boots its own VM


@functools.lru_cache(maxsize=None)
def script_boots(script):
    todo, seen = [script], {"driver.py", "runtests.py"}   # these start VMs for others: importing them says nothing
    while todo:
        name = todo.pop()
        if name in seen:
            continue
        seen.add(name)
        try:
            with open(os.path.join(HERE, name), encoding="utf-8", errors="replace") as f:
                text = f.read()
            tree = ast.parse(text)
        except (OSError, SyntaxError, ValueError):
            continue
        for n in tree.body:   # the answer of the test itself counts, not that of a module it imports
            if name == script and isinstance(n, ast.Assign) and [getattr(x, "id", "") for x in n.targets] == ["SELF_BOOTS"]:
                return bool(ast.literal_eval(n.value))
        if _starts_vm(text):
            return True
        for n in ast.walk(tree):
            mods = [a.name for a in n.names] if isinstance(n, ast.Import) else [n.module or ""] if isinstance(n, ast.ImportFrom) else []
            todo += [m + ".py" for m in mods]
    return False


DUR_DEFAULT = 20.0   # seconds assumed for a command with no recorded duration
SHARD_VM_COST = 45.0  # booting a shard's VM


def durations_path(arch):
    return os.environ.get("RUNTESTS_DURATIONS") or os.path.join(
        os.environ.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache"), "leandros",
        f"runtests-durations-{arch}.json")


def load_durations(arch):
    try:
        with open(durations_path(arch)) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


# A long suite split into parts (lane slowsplit): until a part has a recorded duration of its own, it
# is scheduled as its share of the unsplit command's recorded duration (so longest-first places the
# parts right on the first run after the split). {part command: (old unsplit command, share)}.
SPLIT_SEED = {c: (old, share) for old, parts in SPLIT_PARTS for c, share in parts}


def seed_durations(dur, cmds):
    """dur with an estimate for every split part that has no record of its own yet."""
    out = dict(dur)
    for c in cmds:
        old = SPLIT_SEED.get(c)
        if c not in out and old and old[0] in out:
            out[c] = round(out[old[0]] * old[1], 1)
    return out


def record_durations(arch, rows):
    """Remember how long each command that passed took (the next sharded run partitions by it)."""
    try:
        d = load_durations(arch)
        for x in rows:
            if x.get("rc") == 0 and x.get("status") in ("ok", "rc-file") and x.get("secs"):
                d[x["cmd"]] = round(float(x["secs"]), 1)
        p = durations_path(arch)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        tmp = f"{p}.{os.getpid()}.tmp"
        with open(tmp, "w") as f:
            json.dump(d, f, indent=0, sort_keys=True)
        os.replace(tmp, p)
    except Exception:  # noqa: BLE001
        pass


def partition(cmds, k, dur):
    """Longest-processing-time-first over k bins. A bin that runs any non-self-booting command also
    pays one VM boot. Inside a bin: the commands that share the bin's VM first (original order), then the
    self-booting scripts (each stops that VM), so the VM is not rebooted between them."""
    order = sorted(range(len(cmds)), key=lambda i: (-dur.get(cmds[i], DUR_DEFAULT), i))
    load, hasvm, bins = [0.0] * k, [False] * k, [[] for _ in range(k)]
    for i in order:
        sb = self_boots(cmds[i])
        j = min(range(k), key=lambda j: load[j] + (0 if sb or hasvm[j] else SHARD_VM_COST))
        if not sb and not hasvm[j]:
            hasvm[j] = True
            load[j] += SHARD_VM_COST
        load[j] += dur.get(cmds[i], DUR_DEFAULT)
        bins[j].append(i)
    return [[cmds[i] for i in sorted(b, key=lambda i: (self_boots(cmds[i]), i))] for b in bins], load


# kvmcfgq: suites that need a CONFIG_KVM=y kernel, and the merge-queue KVM gate (one runtests process each).
KVM_KERNEL_SUITES = {"kvm", "kvmv2", "kvmmte", "kvmvhe", "kvmqemu", "kvmqemuv2", "kvmqemumig", "kvmx86", "kvmx86opt", "kvmqemux86", "kvmgen"}
KVMGATE = ["kvm", "kvmv2", "kvmmte", "kvmvhe"]


def kvmgate_na(arch):
    """Why the gate does not apply to this build, or None. Its sub-suites are for aarch64, and it tests the built-in KVM:
    a kernel with KVM as a module (`--kcfg kvmmod`) has nothing for it."""
    if arch != "aarch64":
        return "the gate is for aarch64 only"
    if kernel_cfg(arch, "KVM") == "m":
        return "the gate needs CONFIG_KVM=y, this kernel has KVM as a module"
    return None


def kernel_has(arch, sym):
    """True if the build's resolved Kconfig (build-all.sh: target/kconfig-<arch>/.config) sets CONFIG_<sym>=y."""
    return kernel_cfg(arch, sym) == "y"


def kernel_cfg(arch, sym):
    """The resolved CONFIG_<sym> value ('y', 'm', ...) of the build, or None when unset."""
    try:
        with open(os.path.join(driver.REPO_ROOT, f"target/kconfig-{arch}/.config")) as f:
            for l in f:
                if l.startswith(f"CONFIG_{sym}="):
                    return l.strip().split("=", 1)[1]
    except OSError:
        pass
    return None


def not_built(c, arch):
    """Why command `c` has nothing to test in this build, or None. Without a .config to read it runs."""
    opt, name = KERNEL_ONLY_CMDS.get(c, (None, None))
    if opt is None or kernel_cfg(arch, opt) or not os.path.exists(os.path.join(driver.REPO_ROOT, f"target/kconfig-{arch}/.config")):
        return None
    return f"SKIP {c}: this kernel is built without CONFIG_{opt}; run it with `fleet run <sha> --suite {name} --kcfg {name}`"


def filesystems_as_built(cmds, arch):
    """The checks of /proc/filesystems as the kernel of `arch` was built: a type that is a module (=m) is not listed
    until its first use, so its alias counts too; ext2 without EXT4_FS must not be listed. Strict (=y) otherwise,
    also when there is no .config to read."""
    xfs, ext4 = kernel_cfg(arch, "XFS_FS"), kernel_cfg(arch, "EXT4_FS")
    if ext4 is None and os.path.exists(os.path.join(driver.REPO_ROOT, f"target/kconfig-{arch}/.config")):
        cmds = [c.replace("&& grep -qw ext2 /proc/filesystems", "&& ! grep -qw ext2 /proc/filesystems") for c in cmds]
    # Both choices look at the command as it is in SUITES: a rewrite for one type must not hide the other.
    out = []
    for c in cmds:
        if "modules.alias" not in c:
            for fs, v in (("xfs", xfs), ("ext2", ext4)):
                if v == "m":
                    have = f"grep -q{'w' if fs == 'ext2' else ''} {fs} /proc/filesystems"
                    c = c.replace(have, f"({have} || grep -qs '^fs {fs}' /lib/modules/*/modules.alias)")
        out.append(c)
    return out


def run_meta(arch, tag, subs, k):
    """Meta-suite: each sub-suite in its own runtests process (own shard tree, run id, TMPDIR), up to k at
    once. '=== ' lines pass through as '=== [sub] ...'. A sub-suite that prints no '=== ' line (an early
    SKIP/return) is a FAIL here: the gate must never pass on nothing run."""
    import shutil
    import threading
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"tests-{tag}")
    rid = os.environ.get("LEANDROS_RUN_ID", "runtests")
    lock, sem, res = threading.Lock(), threading.Semaphore(max(1, k)), {}
    t0 = time.time()

    def one(s):
        with sem:
            sd = os.path.join(out, f"m-{s}")
            shutil.rmtree(sd, ignore_errors=True)
            os.makedirs(os.path.join(sd, "tmp"), exist_ok=True)
            tree = os.path.join(sd, "tree")
            make_shard_tree(tree)
            env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-{s}", FFSESSION_OUT=sd, TMPDIR=os.path.join(sd, "tmp"))
            p = subprocess.Popen([sys.executable, os.path.join(tree, ".claude", "skills", "run-leandros", "runtests.py"),
                                  arch, f"{tag}-{s}", "--suite", s], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                 text=True, errors="replace", bufsize=1, env=env, cwd=tree)
            n = 0
            for line in p.stdout:
                line = line.rstrip("\n")
                with lock:
                    if line.startswith("=== "):
                        n += 1
                        print(f"=== [{s}] {line[4:]}", flush=True)
                    else:
                        print(f"[{s}] {line}", flush=True)
            rc = p.wait()
            if n == 0:
                with lock:
                    print(f"=== [{s}] (no result line): RC=1 [fail, 0.0s] fails=1 nothing ran", flush=True)
                rc = rc or 1
            res[s] = rc
            shutil.rmtree(tree, ignore_errors=True)

    ths = [threading.Thread(target=one, args=(s,), daemon=True) for s in subs]
    for t in ths:
        t.start()
    for t in ths:
        t.join()
    ok = all(res.get(s) == 0 for s in subs)
    failed = sum(1 for s in subs if res.get(s) != 0)
    print(f"=== kvmgate: RC={0 if ok else 1} [ok, {time.time() - t0:.1f}s] fails={failed}")   # the row of the listed command
    print(f"boots failed: {sum(1 for s in subs if res.get(s) != 0)}/{len(subs)}; overall: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


def make_shard_tree(dest):
    """A view of the checkout for one shard: everything symlinked except the mutable disk images and
    EFI vars (reflink copies) and this harness directory (a real copy, so driver.REPO_ROOT, which is
    derived from the script path, is the shard tree and its sockets/images are private)."""
    import shutil
    root = driver.REPO_ROOT
    os.makedirs(dest, exist_ok=True)
    for name in os.listdir(root):
        src, dst = os.path.join(root, name), os.path.join(dest, name)
        if name == ".claude":
            os.makedirs(os.path.join(dst, "skills"), exist_ok=True)
            for n2 in os.listdir(src):
                if n2 != "skills":
                    os.symlink(os.path.join(src, n2), os.path.join(dst, n2))
            for n3 in os.listdir(os.path.join(src, "skills")):
                s3, d3 = os.path.join(src, "skills", n3), os.path.join(dst, "skills", n3)
                if n3 == "run-leandros":
                    shutil.copytree(s3, d3, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
                else:
                    os.symlink(s3, d3)
        elif os.path.isfile(src) and (name.endswith((".img", ".fd", ".img.gpu")) and not os.path.islink(src)):
            if subprocess.run(["cp", "--reflink=auto", "--sparse=always", src, dst]).returncode != 0:
                shutil.copyfile(src, dst)
        else:
            os.symlink(src, dst)


def clean_out_dir(out):
    """Drop a previous run's results so a stale results.txt/fail evidence never sits next to a new verdict.
    Touches only the named entries directly inside out."""
    import glob
    import shutil
    ap = os.path.abspath(out) if out else ""
    if not ap or ap == "/" or os.path.dirname(ap) == ap:
        raise SystemExit(f"runtests: refusing to clean out dir {out!r}")
    for n in ("results.txt", "summary.json"):
        try:
            os.unlink(os.path.join(ap, n))
        except OSError:
            pass
    shutil.rmtree(os.path.join(ap, "fail"), ignore_errors=True)
    for d in glob.glob(os.path.join(glob.escape(ap), "s[0-9]*")):
        if os.path.isdir(d) and not os.path.islink(d):
            shutil.rmtree(d, ignore_errors=True)


def merge_shard_results(out, tag, nshards):
    import glob
    """One current top-level results.txt: every shard's results.txt in shard order under a '## shard j' header."""
    with open(os.path.join(out, "results.txt"), "w") as f:
        for j in range(nshards):
            f.write(f"## shard {j}\n")
            sd = os.path.join(out, f"s{j}", f"tests-{tag}")
            for rp in [os.path.join(sd, "results.txt")] + sorted(glob.glob(os.path.join(glob.escape(sd), "run-*", "results.txt"))):
                try:
                    with open(rp) as r:
                        t = r.read()
                except OSError:
                    continue
                f.write(t if t.endswith("\n") or not t else t + "\n")


def run_sharded(arch, tag, cmds, k, gpu, mode, base_timeout, cmdline, keep, repeat, out):
    import shutil
    import threading
    dur = seed_durations(load_durations(arch), cmds)
    # Latency-limited suites (EXCLUSIVE_HOST) run alone, after every other shard has finished: their
    # limits are on wakeup latency, which a host with every core busy with sibling guests blows through.
    excl = [c for c in cmds if c.startswith("host:") and c.split()[0][len("host:"):] in EXCLUSIVE_HOST or c in EXCLUSIVE_GUEST]
    cmds = [c for c in cmds if c not in excl]
    k = max(1, min(k, len(cmds)))
    bins, load = partition(cmds, k, dur)
    if excl:
        bins = bins + [excl]
        print(f"runtests: exclusive (run alone, other shards idle): {' '.join(excl)}", flush=True)
    cmds = cmds + excl
    rid = os.environ.get("LEANDROS_RUN_ID", "runtests")
    print(f"runtests: sharding {len(cmds)} commands over {k} runs, est. wall "
          f"{max(load):.0f}s (sequential est. {sum(dur.get(c, DUR_DEFAULT) for c in cmds):.0f}s)", flush=True)
    lock = threading.Lock()
    procs = []

    def launch(j, b):
        sd = os.path.join(out, f"s{j}")
        tree = os.path.join(sd, "tree")
        shutil.rmtree(sd, ignore_errors=True)
        os.makedirs(sd, exist_ok=True)
        make_shard_tree(tree)
        os.makedirs(os.path.join(sd, "tmp"), exist_ok=True)
        # a private TMPDIR on the data disk: host scripts' mkdtemp images no longer land on the (often full) tmpfs /tmp
        env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-s{j}", FFSESSION_OUT=sd, RUNTESTS_EVIDENCE_CAP=str(EV_CAP // max(1, len(bins))), TMPDIR=os.path.join(sd, "tmp"))
        if env.get("RUNTESTS_AUTO_HOSTFWD"):  # each shard picks its own port (a shared one made shards clash)
            for k_ in AUTO_HOSTFWD:
                env.pop(k_, None)
        argv = [sys.executable, os.path.join(tree, ".claude", "skills", "run-leandros", "runtests.py"), arch, tag,
                "--timeout", str(base_timeout), "--mode", mode, "--gpu", gpu, "--repeat", str(repeat)]
        if cmdline is not None:
            argv += ["--cmdline", cmdline]
        if keep:
            argv.append("--keep")
        argv += b
        procs.append((j, b, sd, subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                                 text=True, errors="replace", bufsize=1, env=env, cwd=tree)))
        return procs[-1]

    def pump(j, p):
        for line in p.stdout:
            line = line.rstrip("\n")
            with lock:
                print(line if line.startswith("=== ") else f"[s{j}] {line}", flush=True)

    def phase(batch):
        ths = [threading.Thread(target=pump, args=(j, p), daemon=True) for j, _, _, p in batch]
        for t in ths:
            t.start()
        for t in ths:
            t.join()

    phase([launch(j, b) for j, b in enumerate(bins[:len(bins) - (1 if excl else 0)])])
    if excl:
        phase([launch(len(bins) - 1, bins[-1])])
    all_ok, bad_boots, rows_by_cmd, allrows = True, 0, {}, []
    for j, b, sd, p in procs:
        rc = p.wait()
        all_ok &= rc == 0
        sj = os.path.join(sd, f"tests-{tag}", "summary.json")
        try:
            with open(sj) as f:
                runs = json.load(f)["runs"]
        except (OSError, ValueError):
            runs = []
        bad_boots += sum(1 for e in runs if e["boot"] != "ok") + max(0, repeat - len(runs))
        for e in runs:
            for x in e["results"]:
                rows_by_cmd.setdefault(x["cmd"], []).append(x)
                allrows.append(x)
        for c in b:
            if c not in rows_by_cmd and not any(e["boot"] != "ok" for e in runs):
                print(f"=== {c}: RC=? [not-run, 0.0s] fails=? rc-only", flush=True)  # a shard that died mid-list
                all_ok = False
    record_durations(arch, allrows)
    merge_shard_results(out, tag, len(bins))
    summary = {"arch": arch, "gpu": gpu, "shards": k, "runs": [{"cmd": c, "rows": r} for c, r in rows_by_cmd.items()]}
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print("--- summary")
    for c in cmds:
        rows = rows_by_cmd.get(c, [])
        good = sum(1 for x in rows if x["rc"] == 0 and x["status"] in ("ok", "rc-file"))
        unknown = sum(1 for x in rows if x["rc"] is None)
        nskip = sum(1 for x in rows if x["status"] == "skip")
        print(f"{c}: {good}/{len(rows)} RC=0, {unknown} unknown" + (f", {nskip} SKIPPED (not runnable here)" if nskip else ""))
    if not keep:
        for j, _, sd, _ in procs:
            shutil.rmtree(os.path.join(sd, "tree"), ignore_errors=True)
    print_skips(rows_by_cmd)
    print(f"boots failed: {bad_boots}/{k * repeat}; overall: {'PASS' if all_ok else 'FAIL'}")
    return 0 if all_ok else 1


def print_skips(rows_by_cmd):
    """One explicit line listing every suite that was not runnable on this host (never counted as a pass)."""
    sk = [c for c, rows in rows_by_cmd.items() if any(x["status"] == "skip" for x in rows)]
    print(f"skipped (not runnable here, not passes): {len(sk)}" + (": " + ", ".join(sk) if sk else ""))


def read_cmd_list(path):
    """One command per line; blank lines and lines starting with # are ignored."""
    with open(path) as f:
        return [l.rstrip("\n") for l in f if l.strip() and not l.lstrip().startswith("#")]


def filter_cmds(cmds, only_f=None, skip_f=None):
    """--only keeps listed commands, --skip drops listed commands; order and duplicates of the rest are kept."""
    if only_f is not None:
        keep = set(read_cmd_list(only_f))
        cmds = [c for c in cmds if c in keep]
    if skip_f is not None:
        drop = set(read_cmd_list(skip_f))
        cmds = [c for c in cmds if c not in drop]
    return cmds


class FootTap:
    """stdout filter for a part of a split run: passes every line through, but takes the 'boots failed: a/b; overall: X'
    footers out (the caller prints ONE combined footer: its readers expect just one)."""
    RE = re.compile(r"boots failed: (\d+)/(\d+); overall: (\w+)$")

    def __init__(self, f):
        self.f, self.buf, self.foots = f, "", []

    def write(self, s):
        self.buf += s
        while "\n" in self.buf:
            line, self.buf = self.buf.split("\n", 1)
            m = self.RE.match(line)
            if m:
                self.foots.append((int(m[1]), int(m[2]), m[3]))
            else:
                self.f.write(line + "\n")
        return len(s)

    def flush(self):
        self.f.flush()


# Suites that need a small guest (or, oomtest16, a large one), with its RAM. RAM is set for a whole boot, so such a suite never shares one with others:
# in a 1G guest procmax runs out of memory and f2fstest trunc_cold outgrows the RAM-sized f2fs block cache.
SMALL_RAM = {
    "oomtest": "1G",
    "oomtest16": "16G",
    "oomfloor": "1G",
    "oomtables": "1G",
    "oomkheap": "1G",
    "fuseoom": "1G",
    "oomkfrag": "1G",
    "oomkfragrep": "1G",
    "oomkscatter": "1G",
    "oomkslow": "1G",
}


def run_small_split(arch, tag, rest, others, small, cmds):
    """Small-guest suites (SMALL_RAM) exhaust or fragment their guest, taskmax boots 16G, and every suite of one run
    shares one boot: run the other suites/commands first, then each small suite in a boot of its own. The parts see the
    same environment (main() sets knobs in os.environ for its suites: cmdline, image, RAM, machine type), results of a
    small suite go to tests-<tag>/<suite>."""
    valued = ("--only", "--skip", "--gpu", "--repeat", "--timeout", "--mode", "--shards", "--cmdline")
    opts, j = [], 0
    while j < len(rest):
        if rest[j] == "--suite":
            j += 2
        elif rest[j] in valued:
            opts += rest[j:j + 2]; j += 2
        else:
            if rest[j].startswith("--"):
                opts.append(rest[j])
            j += 1
    env0, rcs, foots = dict(os.environ), [], []
    parts = [(tag, others, cmds)] if others or cmds else []
    parts += [(os.path.join(tag, s), [s], []) for s in small]
    for t, names, cs in parts:
        tap, real = FootTap(sys.stdout), sys.stdout
        sys.stdout = tap
        try:
            rcs.append(main([arch, t] + opts + [y for x in names for y in ("--suite", x)] + cs, _claimed=True))
        finally:
            sys.stdout = real
            if tap.buf:
                real.write(tap.buf + "\n")
            os.environ.clear()
            os.environ.update(env0)
        foots += tap.foots
    ok = not any(rcs) and all(x == "PASS" for _, _, x in foots)
    print(f"boots failed: {sum(a for a, _, _ in foots)}/{sum(b for _, b, _ in foots)}; overall: {'PASS' if ok else 'FAIL'}", flush=True)
    return 0 if ok else 1


def set_cmdline(img, cmdline):
    """Write another kernel command line into a boot image (a function of its own: failevidtest has no image)."""
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, cmdline], check=True, stdout=subprocess.DEVNULL)


# Tests that must be the only client of the DRM card. The desktop starts on every card it can use, and a fake one from
# the kernel command line counts: its compositor is then DRM master and VT 1 is in KD_GRAPHICS.
#  * a commit or SET_MASTER of drmsmoke / i915test is refused (EACCES, EBUSY) on a correct kernel
#  * vttest's graphics_mode and master_* cases fail for the same reason
#  * the counts of window spans, blobs and free context slots (venustest, drmsmoke) see the compositor's own objects
CARD_ALONE = re.compile(r"\b(venustest|drmsmoke|vttest|i915test|amdfaketest)\b")


def gpu_renderer_missing(arch):
    """Why this host has no GPU renderer for a virgl guest, or None: it has one, or that could not be told. In doubt the
    guest runs, so that a broken renderer is a failure and never a skip."""
    try:
        exe = driver._qemu_bin(f"qemu-system-{arch}")
        devs, disp = (subprocess.run([exe, o, "help"], capture_output=True, text=True, errors="replace", timeout=20)
                      for o in ("-device", "-display"))
    except (OSError, subprocess.SubprocessError):
        return None
    if devs.returncode or disp.returncode:
        return None
    dev = "virtio-gpu-gl-pci" if arch == "aarch64" else "virtio-vga-gl"   # driver.py: what --virgl gives the guest
    if f'"{dev}"' not in devs.stdout + devs.stderr:
        return f"its QEMU has no {dev} device"
    if "egl-headless" not in disp.stdout + disp.stderr:
        return "its QEMU has no egl-headless display"
    if sys.platform.startswith("linux") and not glob.glob("/dev/dri/renderD*"):
        return "no DRM render node"
    return None


def needs_vdec_test(cmds):
    """Whether a command uses the nodes of the vdec-test decoder, which the kernel creates only with `vdec.test=1`."""
    return any(c.startswith("/bin/vdectest") or "/dev/video13" in c for c in cmds)


def needs_the_card_alone(gpu, cmdline, cmds):
    has_card = gpu in ("venus", "virgl") or re.search(r"\b(i915|amdgpu)\.fake=[1-9]", cmdline or "")
    return bool(has_card) and any(CARD_ALONE.search(c) for c in cmds)


# Where every suite is run. One whose commands are all in `regress` or in `alonenight` needs no word here; harnesstest.py fails for a
# suite that is in neither and has no entry in one of the two tables below. A suite that main() gives boot options, RAM or devices
# counts only as `alone(suite)`: its commands say nothing on another boot.
#
# Suites for a kernel with other settings (configs/<name>.config; `fleet run --kcfg <name>`): on the standard kernel they can only
# fail, so neither list may have them. They need a nightly run of their own.
KCFG = {
    "kvmgate": "kvm", "kvm": "kvm", "kvmv2": "kvm", "kvmmte": "kvm", "kvmvhe": "kvm", "kvmx86": "kvm", "kvmx86opt": "kvm",
    "kvmqemu": "kvm", "kvmqemuv2": "kvm", "kvmqemumig": "kvm", "kvmqemux86": "kvm",
    "kvmgen": "kvmmod",
    "nfs": "nfs",
    "ahci": "ahci",
    "usbfs": "usbfsmod", "usbhelper": "usbfsmod",
    "pcmod": "x86_64_pc",
    "bigmod": "bigmod",
}
_GL = "needs a QEMU with a host GPU (virgl or Venus)"
_SPEED = "a speed test without a verdict: run it with `fleet perf`"
_PLAIN = "also in plain memtest, which is in regress"
BY_HAND = {
    **dict.fromkeys(("gpuq", "venustest", "venusleak", "vkwlload", "straysweep", "memguard", "guiwalk", "virgl", "audio-session", "ffaudio",
                     "video", "gpugl", "clickmove", "ccterm", "bttest", "udevhot", "gpuev", "gpuevneg", "minimize", "notifpanel", "flathub",
                     "storeclick", "seatdesk", "lockscreen", "venusgate"), _GL),
    **dict.fromkeys(("allocbench", "fposbench", "fsspeed", "kallocab", "openbench", "procbench", "sockbench", "sockbenchlo", "sockclosebench", "tablebench", "wrbench"), _SPEED),
    **dict.fromkeys(("execsync", "jitmove", "tmpgrow", "userlimit", "vmascale"), _PLAIN),
    "mnttree": f"boots with vfs.mnttree={1 - MNTTREE_DEFAULT}, which is not the default; run it after a change to the mount trees",
    "gpulock": "two boots for the console lock of virtio-gpu, the module side with --kcfg vgpumod; run it after a change to either",
    "taskmax": "needs a guest of 16 GB; run it after a change to the task tables",
    "oomtest16": "fills a guest of 16 GB; run it after a change to what happens when memory runs out",
    "forkscale": "needs a guest of 16 GB; run it after a change to the task tables",
    "sdcard": "builds a kernel and boots an emulated Pi 4, which takes long; run it after a change to the SD card driver",
    "textroot": "the text-only card's root, which no other image has; run it after a change to scripts/release/text-profile.txt, the image "
                "builder, init or login",
    "deadtimer": "host:deadtimertest.py in regress boots it",
    "s3guest": "host:s3guesttest.py in regress boots it",
    "pidnszap": "host:pidnszaptest.py in regress boots it",
    "harness": "part of host:hostunittest.py, which is in regress",
    "resetlog": "part of host:stoplocktest.py --only gpu,all,cross,resetlog, which is in regress",
    "oomkfrag": "the worker is often killed before it is done; no verdict to rely on",
    "oomkfragrep": "ten times oomkfrag",
    "umountbusyrep": "thirty times umountbusy, which is in regress: look with it for a rare failure",
    "smpwakerep": "ten times /bin/smpwaketest, which is in regress; for a machine that is late now and then",
    "stoprep": "stoplock and stackoverflow (both in regress) five times, for a failure once in a while",
    "ktestrep": "boot self-tests of regress eight times, for a verdict that gets lost now and then",
    "conlossrep": "conlossnoise (in regress) ten times, for damage that shows only now and then",
    "sshstream10": "one part of sshsmoke (in regress) ten times, for a failure once in a while",
    "bootsleeprep": "72 boots; for timed wake-ups that come late during the boot, read with --keep-output",
    "portalloop": "starts the desktop portal again and again for 15 minutes, for a hang seen once on a Pi 5; run it after a change to futexes, "
                  "unix sockets, busd or the portal",
    "corerep": "five times /bin/proctest core, which is in regress; also with sched.killunwind=1",
    "selfkillrep": "many rounds of two modes of /bin/killmt proclife, which is in regress",
    "epolloncerep": "twenty times two cases of /bin/epolltest, which is in regress; for an event that two threads report now and then",
    "sockacceptrep": "ten times one part of /bin/sockrace, which is in regress",
    "epollracerep": "twenty times /bin/epolltest race, which is in regress; for a wakeup that is lost now and then",
    "ktestwq": "two boots for the kernel's work queues and the cross-CPU MSR call; run it after a change to one of them",
    "procopt": "the /proc cases of other suites in one short run; run it after a change to /proc",
    "oomkfailkill": "a search for sites without an error path, not a gate",
    "vmnethealth": "a Mac with socket_vmnet; while it runs no other guest there has a network",
    "kexecel2": "needs a build with BUILD_KVM_SIBLING=1",
    "kexecblk": "needs a build with VIRTIO_BLK=m (--kcfg virtioblkmod, or scripts/kmod/kexecblktest.sh)",
    "ahciinst": "a whole installation onto a SATA disk (needs --kcfg ahci or ahcimod); run it after a change to the AHCI driver or the installer",
    "instsetup": "a whole installation, 25 minutes and more; has not passed on the farm's machines",
    "piinstall": "a whole installation to a USB disk; run it after a change to the installer or to the boot files of the Raspberry Pi 5",
    "dbwindows": "a whole installation next to a made-up Windows; run it after a change to the installer",
    "dbreinstall": "needs the 60 GB disk image of a dual boot machine",
    "f2fslxmeasure": "a measurement without a verdict on speed, up to 100 minutes; run it before the default of f2fs.lxcp changes",
    "f2fslxage": "f2fslxmeasure with an hour of ageing",
    "f2fsmod": "builds a kernel with F2FS_FS=m, which no image has, and takes up to two hours; run it after a change to F2FS or to its module",
    "f2fsdiozc": "boots with f2fs.diozc=1, which is off by default, and cuts the power many times; run it after a change to servers/f2fs/src/diozc.rs",
    "sshfs": "installs sshfs from the package server, so it needs the network",
    "selfhostpre": "installs compilers and QEMU from the package server; run it before a self-host build or a test run inside LeandrOS",
    "lockdep": "boots with lockdep=1 and plants faults for the lock checker; run it after a change to the checker",
}
# main() gives these an option that `regress` has as well, so there their commands are enough.
SAME_BOOT = {"oomsig", "procseq", "ckbuf", "mntgrow", "vdec", "v4l2comp"}


def own_boot():
    """The suites for which main() sets boot options, RAM or devices, read from its text."""
    import inspect
    text = inspect.getsource(main)
    names = set(re.findall(r'"([\w-]+)"(?= in suites\b)', text)) | set(re.findall(r'\("([\w-]+)", "[\w.]+=[^"]*"\)', text))
    for group in re.findall(r"\{([^{}]*)\} & set\(suites\)", text):
        names |= set(re.findall(r'"([\w-]+)"', group))
    return (names | set(SMALL_RAM) | KVM_KERNEL_SUITES) & set(SUITES) - {"regress"} - SAME_BOOT


def where(suite, own=None):
    """What runs the suite: "regress", "alonenight" (some of it only there), "kcfg <settings>", "by hand: <why>"; None: nothing does."""
    if suite in KCFG:
        return "kcfg " + KCFG[suite]
    if suite in BY_HAND:
        return "by hand: " + BY_HAND[suite]
    night, full = set(ALONENIGHT), set(SUITES["regress"])
    if alone(suite) in night | full or suite in (own_boot() if own is None else own):
        need = {alone(suite)}
    else:
        need = {p for c in SUITES[suite] for p in ([c] if c in night | full else PARTS.get(c, [c]))}
    return "regress" if need <= full else "alonenight" if need <= full | night else None


def main(argv, _claimed=False):
    if argv[:1] == ["--where"]:
        own = own_boot()
        for name in SUITES:
            print(f"{name}\t{where(name, own) or 'NOWHERE'}")
        return 0
    if len(argv) < 2 or argv[0] in ("-h", "--help"):
        print(__doc__)
        return 2
    arch, tag = argv[0], argv[1]
    rest = argv[2:]
    if "--list" not in rest and not _claimed:
        driver.claim_run_id("runtests.py " + tag)
    gpu = "virgl" if os.environ.get("RUNTESTS_VIRGL") else "none"
    repeat, base_timeout, mode, keep = 1, 300.0, "uefi", False
    shards = int(os.environ.get("RUNTESTS_SHARDS", "1"))
    cmds, suites = [], []
    cmdline = lockdep = None
    list_only, only_f, skip_f = False, None, None
    i = 0
    while i < len(rest):
        a = rest[i]
        if a == "--list":
            list_only = True; i += 1
        elif a == "--only":
            only_f = rest[i + 1]; i += 2
        elif a == "--skip":
            skip_f = rest[i + 1]; i += 2
        elif a == "--gpu":
            gpu = rest[i + 1]; i += 2
        elif a in ("--virgl", "--venus"):
            gpu = a[2:]; i += 1
        elif a == "--suite":
            suites.append(rest[i + 1]); i += 2
        elif a == "--repeat":
            repeat = int(rest[i + 1]); i += 2
        elif a == "--timeout":
            base_timeout = float(rest[i + 1]); i += 2
        elif a == "--mode":
            mode = rest[i + 1]; i += 2
        elif a == "--keep":
            keep = True; i += 1
        elif a == "--shards":
            shards = int(rest[i + 1]); i += 2
        elif a == "--paneltrace":
            os.environ["FFS_PANELTRACE"] = "1"; i += 1
        elif a == "--cmdline":
            cmdline, lockdep = split_lockdep(rest[i + 1]); i += 2
        else:
            cmds.append(a); i += 1
    if not cmds and not suites:
        suites = ["regress"]
    # Suites that run by themselves: the small guests, and kvmgate, which is one command that starts runtests processes.
    apart = list(dict.fromkeys(x for x in suites if x in SMALL_RAM or x == "kvmgate"))
    others = [x for x in suites if x not in apart]
    small = [x for x in apart if x in SMALL_RAM]
    if apart and (others or cmds or len(apart) > 1) and not list_only:
        return run_small_split(arch, tag, rest, others, apart, cmds)
    if {"straysweep", "memguard"} & set(suites) and gpu == "none":
        gpu = "virgl"  # the test needs greetd up; without a GL renderer init leaves the graphical login off
    if suites == ["kvmgate"] and not cmds and not list_only and filter_cmds(["kvmgate"], only_f, skip_f):
        if why := kvmgate_na(arch):
            print(f"=== kvmgate: RC=0 [skip, 0.0s] fails=0 not applicable: {why}")
            print_skips({"kvmgate": [{"status": "skip"}]})
            print("boots failed: 0/0; overall: PASS")
            return 0
        if not kernel_has(arch, "KVM"):
            print("=== kvmgate: RC=1 [fail, 0.0s] fails=1 kconfig preflight: kernel built without CONFIG_KVM=y "
                  "(farm: fleet run <sha> --kcfg kvm; local: build-all.sh --kconfig kvm)")
            print("boots failed: 0/0; overall: FAIL")
            return 1
        return run_meta(arch, tag, KVMGATE, max(shards, 1))
    for s in suites:
        if s not in SUITES:
            print(f"unknown suite {s!r}; known: {', '.join(SUITES)}")
            return 2
        cmds += ["kvmgate"] if s == "kvmgate" else SUITES[s]
    cmds = filesystems_as_built(cmds, arch)
    cmds = filter_cmds(cmds, only_f, skip_f)
    if list_only:
        print("\n".join(cmds))
        return 0
    if not cmds:
        print("runtests: --only/--skip left no commands")
        print("boots failed: 0/0; overall: PASS")
        return 0
    if "kvm" in suites or "kvmv2" in suites or "kvmmte" in suites:
        # EL2 for the guest kernel exists only under TCG (virtualization=on); HVF/KVM
        # hosts SKIP (A76 has no FEAT_NV, so nested KVM is unavailable there too).
        _fl = driver._accel_flags(arch, mode) if arch == "aarch64" else []
        if "-accel" not in _fl or not _fl[_fl.index("-accel") + 1].startswith("tcg"):
            print("SKIP kvm suites: need aarch64 under TCG (virtualization=on)")
            return 0
        os.environ["LEANDROS_VIRT"] = "1"  # driver.py: virt,virtualization=on + -cpu cortex-a76
        if "kvmmte" in suites:
            os.environ["LEANDROS_VIRT_MTE"] = "1"  # driver.py: ,mte=on and -cpu max (MTE) instead of cortex-a76
        if "kvmv2" in suites:
            os.environ["LEANDROS_GIC"] = "2"  # GICv2 virt machine (Pi 5 shape)
    if {"kvmx86", "kvmx86opt", "kvmqemux86"} & set(suites):
        if arch != "x86_64":
            print("SKIP kvmx86/kvmqemux86: x86_64 only")
            return 0
        os.environ["LEANDROS_X86_SVM"] = "1"  # driver.py: -cpu host,+svm (nested under KVM; TCG max has SVM)
        if kernel_cfg(arch, "KVM") not in ("y", "m"):  # =m: the loadable kvm module (fleet run --kcfg kvmmod)
            print("=== kconfig preflight: RC=1 [fail, 0.0s] fails=1 ['kvmx86'] need CONFIG_KVM=y "
                  "(target/kconfig-x86_64/.config lacks it; farm: fleet run <sha> --kcfg kvm --suite kvmx86; local: build-all.sh --kconfig kvm)")
            print("boots failed: 0/0; overall: FAIL")
            return 1
    if arch == "aarch64" and KVM_KERNEL_SUITES & set(suites) and kernel_cfg(arch, "KVM") not in ("y", "m"):
        _fl = driver._accel_flags(arch, mode)
        if "-accel" in _fl and _fl[_fl.index("-accel") + 1].startswith("tcg"):
            print(f"=== kconfig preflight: RC=1 [fail, 0.0s] fails=1 {sorted(KVM_KERNEL_SUITES & set(suites))} need CONFIG_KVM=y "
                  "(target/kconfig-aarch64/.config lacks it; farm: fleet run <sha> --kcfg kvm; local: build-all.sh --kconfig kvm)")
            print("boots failed: 0/0; overall: FAIL")
            return 1
    if "el2boot" in suites:
        if arch != "aarch64":
            print("SKIP el2boot: aarch64 only")
            return 0
        os.environ["LEANDROS_VIRT"] = "1"
        mode = "uefi-tcg"  # EL2 for the guest is there on no accelerator, and every host can emulate
    if "kvmqemumig" in suites:
        os.environ["LEANDROS_KVMQEMU_CASE"] = "mig"  # kvmqemutest.py: skip the boot cases, run the migrate case only
    if "kvmqemuv2" in suites:
        os.environ["LEANDROS_GIC"] = "2"  # kvmqemutest.py: GICv2 outer machine, nested gic-version=2
    if "taskmax" in suites or "forkscale" in suites:
        os.environ.setdefault("LEANDROS_QEMU_MEM", "16G")  # 5000 threads + 3000 processes at once (a forked process costs ~2.5 MiB here; 8G ran out)
    if small:
        os.environ.setdefault("LEANDROS_QEMU_MEM", SMALL_RAM[small[0]])  # small on purpose; one suite here, see the split above
    if "nitrox86" in suites or "nitrolevel" in suites:
        os.environ["LEANDROS_NITRO"] = "1"  # x86_64: no PIT/HPET/i8042/display device
    if "nitrolevel" in suites:
        os.environ["LEANDROS_X86_KVM_LEVEL"] = "0xd"
    if "deadtimer" in suites and cmdline is None:
        cmdline = "timer.dead_delay=1 timer.fixmask=7 timer.tscdeadline=0"
    if "forkscale" in suites and cmdline is None:
        cmdline = "sched.prof=1"  # the test prints the steps of a fork and an exit per level
    if "s3guest" in suites and cmdline is None:
        cmdline = "pm.s3=1 nosmp"
    # oomfail/oomkfail knobs accumulate (a shared boot: the second `is None` test used to drop kmem.failinj=1, so `oomtest kfail` failed on a missing knob)
    if cmdline is None:
        cmdline = " ".join(dict.fromkeys(k for n, k in (("tmplazy", "mm.tmplazy=1"), ("oomfail", "mm.failinj=1"), ("oomfail", "kmem.failinj=1"), ("oomklog", "mm.failinj=1"), ("forkrestart", "mm.failinj=1"), ("oomkfail", "kmem.failinj=1"), ("oomklocked", "kmem.failinj=1"), ("oomkslow", "kmem.failinj=1"), ("oomkscatter", "kmem.failinj=1"), ("oomsig", "kmem.failinj=1"), ("socknomem", "kmem.failinj=1"), ("procseq", "kmem.failinj=1"), ("ckbuf", "kmem.failinj=1"), ("mntgrow", "kmem.failinj=1"), ("memfdmemfs", f"memfd.memfs={1 - MEMFD_MEMFS_DEFAULT}"), ("memfdmemfs", "io_uring=1"), ("f2fslxcp", "f2fs.lxcp=1"), ("userret", "sched.rt=1")) if n in suites)) or None
    # These fail without /proc/sys/vm/kfail, also in a run with a `--cmdline` of its own.
    if "procseq" in suites or "mntgrow" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["kmem.failinj=1"]))
    if "oomknofail" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["kmem.failinj=1"]))
    if "smbus" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["i2c.stub=1"]))
    if "aio" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["aio=1"]))
    if "uring" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["io_uring=1"]))
    if "memlimits" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["mm.shmmax_mb=64", "net.maxmem_mb=64"]))
    if "memcg" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["memcg=1"]))
    if "oomkfailkill" in suites: cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["kmem.failinj=1", "kalloc.kill=1", "kfail.noknown=1"]))
    if "bigmod" in suites:
        # virtio_gpu first: modules.load= replaces the initrd's list, which loads it at boot.
        cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["modules.load=virtio_gpu,wifi_stack,amdgpu,kvm", "amdgpu.fake=1", "wifi_stack.selftest=1"]))
    if "tasktabinj" in suites and cmdline is None:
        cmdline = "tasktab.failgrow=100"  # alone only (case tasktab refuses a boot with it); 64 failures pass unseen (mapped headroom), the rest are EAGAINs
    if "pidnszap" in suites and cmdline is None:
        cmdline = "pidns.zaptest=1"
    if "memfsall" in suites and cmdline is None:
        cmdline = "memfd.memfs=1 tmpfs.builtin=all"
    if "kvmx86opt" in suites:
        cmdline = " ".join(dict.fromkeys((cmdline or "").split() + ["kvm.irqchip=on", "kvm.tsc_scaling=on", "kvm.smm=on", "kvm.large_pages=on"]))
    if "vrr" in suites and cmdline is None:
        cmdline = "drm.vrrsim=1"
    if "drmfmts" in suites and cmdline is None:
        cmdline = "drm.testfmts=1"
    if "sysfs" in suites and "sysfs.test" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "sysfs.test=1") if x)
    if "cdev" in suites and cmdline is None:
        cmdline = "cdev.selftest=1"
    if "cpuidlepoll" in suites and cmdline is None:
        cmdline = "idle=mwait cpuidle.force=1 idle.max_latency_us=0"
        os.environ.setdefault("LEANDROS_QEMU_EXTRA", "-overcommit cpu-pm=on")
    if "cpuidleteo" in suites and cmdline is None:
        cmdline = "idle=mwait cpuidle.force=1 cpuidle.governor=teo"
        os.environ.setdefault("LEANDROS_QEMU_EXTRA", "-overcommit cpu-pm=on")
    if "i915fake" in suites and cmdline is None:
        cmdline = "i915.fake=2 i915.kms=1 i915.ccs=1"  # i915fence has the same test without CCS
    if "amdfake" in suites and cmdline is None:
        cmdline = "amdgpu.fake=1"
        if kernel_cfg(arch, "AMDGPU") == "m":
            cmdline += " modules.load=amdgpu"  # the fake card has no PCI device that would load it
    if "i915crtc2" in suites and cmdline is None:
        cmdline = "i915.fake=2 i915.kms=1 i915.extout=1 i915.pipeb_stub=1 nvrm.desktop=0"
    # The suites that show pictures need card0 to themselves: no greeter (nvrm.desktop=0).
    if "i915multi" in suites and cmdline is None:
        cmdline = "i915.fake=2 i915.kms=1 i915.extout=1 i915.pipeb_stub=3 nvrm.desktop=0"
    if "i915hotplug" in suites and cmdline is None:
        cmdline = "i915.fake=2 i915.kms=1 i915.extout=1 i915.pipeb_stub=4 nvrm.desktop=0"
    if "i915fence" in suites and cmdline is None:
        cmdline = "i915.fake=2 i915.kms=1 i915.fake_lat_us=2000"
    if ("regress" in suites or needs_vdec_test(cmds)) and "vdec.test" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "vdec.test=1") if x)
    if "regress" in suites:
        # The files oomtest failsites and sigorder write; idle until then. Each on its own: another suite of the run may have set one.
        cmdline = " ".join(x for x in [cmdline] + [f"{k}=1" for k in ("mm.failinj", "kmem.failinj") if k + "=" not in (cmdline or "")] if x)
    if "uvc" in suites and "uvc.fake" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "uvc.fake=1 modules.load=uvc") if x)
    if "i915infence" in suites and cmdline is None:
        cmdline = "i915.fake=2 i915.kms=1 i915.fake_exec_ms=300 i915.extout=1 i915.pipeb_stub=3 nvrm.desktop=0"
    if "keysel" in suites and "sched.keyselftest" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "sched.keyselftest=1") if x)
    if "a64root0" in suites and "a64.zeroroot" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "a64.zeroroot=0") if x)
    if "a64asid" in suites and "a64.asid" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "a64.asid=1") if x)
    for n in ("1", "2"):
        if "onecopy" + n in suites and "fscore.onecopy" not in (cmdline or ""):
            cmdline = " ".join(x for x in (cmdline, "fscore.onecopy=" + n) if x)
    if "farun" in suites and "memfd.memfs" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "memfd.memfs=1") if x)
    # A failure of these is often a CPU that stood still: its late tick then tells whether it executed meanwhile (aarch64).
    if any(c in ("/bin/smpwaketest", "/bin/cgtest cpu") for c in cmds) and "sched.tickcyc" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "sched.tickcyc=1") if x)
    no_renderer = gpu_renderer_missing(arch) if gpu == "none" and GPU_ONLY_CMDS & set(cmds) else None

    def gpu_for(c):
        return "virgl" if gpu == "none" and c in GPU_ONLY_CMDS and not no_renderer else gpu
    # The greeter must not start a desktop on the card of a guest that was not asked to have one.
    if any(gpu_for(c) != gpu for c in cmds) and "nvrm.desktop" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "nvrm.desktop=0") if x)
    if needs_the_card_alone(gpu, cmdline, cmds) and "nvrm.desktop" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "nvrm.desktop=0") if x)
    # venustest imports out-fence eventfds into syncobjs (phase 7f/7h): the sync-file gate is off on virtio by default.
    if gpu in ("venus", "virgl") and any(("venustest" in c or "drmsmoke" in c) for c in cmds) \
            and "drm.syncfile" not in (cmdline or ""):
        cmdline = " ".join(x for x in (cmdline, "drm.syncfile=1") if x)
    # Test boots run with ksync.atomic_sleep=strict (Linux CONFIG_DEBUG_ATOMIC_SLEEP): a sleep in atomic
    # context panics with its call site instead of logging one line. LEANDROS_ATOMIC_SLEEP=warn opts out.
    if "ksync.atomic_sleep" not in (cmdline or "") and os.environ.get("LEANDROS_ATOMIC_SLEEP", "strict") != "warn":
        cmdline = " ".join(x for x in (cmdline, "ksync.atomic_sleep=strict") if x)

    global LOCKDEP_ASKED
    LOCKDEP_ASKED = bool(lockdep) and lockdep != "lockdep=0"
    if lockdep:
        cmdline = " ".join(x for x in (cmdline, lockdep) if x)
    # virglsessiontest boots its own desktop-session VMs and strips nvrm.desktop=0 from this line (the
    # drmsmoke-only knob above must not turn the graphical login off for them).
    if cmdline is not None:
        os.environ["LEANDROS_RUN_CMDLINE"] = cmdline

    scale = driver.wait_scale(arch, mode)
    accel = driver.accel_kind(arch, mode)
    timeout = base_timeout * scale
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"tests-{tag}")
    os.makedirs(out, exist_ok=True)
    clean_out_dir(out)
    _OWN_OUT[0] = out
    # mm.refaudit=1 gate (lane prefarflip): the last command of every guest-booted run recounts PTE references against
    # the dense refcounts; "under"/"owner_missing" must be 0 and the array must be on (a leak or a missed inc fails the run).
    if "mm.refaudit=1" in (cmdline or "") and not (shards > 1 and len(cmds) > 1) and not all(self_boots(c) for c in cmds):
        cmds = cmds + ["/bin/sh -c 'grep -E \"^refaudit array [01] under 0 owner_missing 0 \" /proc/lockstat'"]
    if shards > 1 and len(cmds) > 1:
        print(f"runtests: arch={arch} accel={accel} gpu={gpu} scale={scale} "
              f"timeout={timeout:.0f}s repeat={repeat} shards={shards} out={out}", flush=True)
        return run_sharded(arch, tag, cmds, shards, gpu, mode, base_timeout, cmdline, keep, repeat, out)
    forward_for(cmds)
    if cmdline is not None:
        # A private copy (clonefile on APFS) with the requested cmdline; the
        # driver boots LEANDROS_DISK_IMAGE instead of the build's image.
        import shutil
        src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
        img = os.path.join(out, f"cmdline-{arch}.img")
        if os.path.exists(img): os.unlink(img)
        if subprocess.run([*imgclone.CPC, src, img]).returncode != 0:
            shutil.copyfile(src, img)
        set_cmdline(img, cmdline)
        os.environ["LEANDROS_DISK_IMAGE"] = img
        print(f"runtests: cmdline {cmdline!r}", flush=True)
    print(f"runtests: arch={arch} accel={accel} gpu={gpu} scale={scale} "
          f"timeout={timeout:.0f}s repeat={repeat} out={out}", flush=True)

    summary = {"arch": arch, "accel": accel, "gpu": gpu, "runs": []}
    all_ok = True
    for run in range(repeat):
        rdir = os.path.join(out, f"run-{run}") if repeat > 1 else out
        os.makedirs(rdir, exist_ok=True)
        entry = {"run": run, "boot": None, "results": []}
        summary["runs"].append(entry)
        if driver._qemu_pid() is not None:
            subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
        booted = False
        vm_gpu = gpu_for(cmds[0])   # the GPU of the VM that is up
        if cmds and all(self_boots(c) for c in cmds):
            booted = True  # every command boots its own VM: runtests boots none
        if not booted:
            booted = boot_and_login(arch, mode, vm_gpu, scale, run)
        entry["boot"] = "ok" if booted else "failed"
        if not booted:
            all_ok = False
            continue
        miss_seen = kill_seen = vfast_seen = False
        lock_seen, lock_log, lock_sum = set(), (None, 0), ""
        link_seen = False
        with open(os.path.join(rdir, "results.txt"), "w") as res:
            after = "the login"

            def lost(how):
                nonlocal all_ok
                if not ends_guest(after):
                    all_ok = False
                    lost_row(how, after, entry, res)

            def check_vm():
                nonlocal all_ok
                pid = vm_ended()
                if pid is not None and not ends_guest(after):
                    all_ok = False
                    vm_row(pid, after, entry, res, rdir)
            state = {"vm": None, "was": None}
            for c in cmds:
                def attempt(c, first=True):
                    nonlocal after, vm_gpu
                    check_vm()
                    if driver._qemu_pid() is not None and lost_console() == "panic":   # after the last command had given its status
                        lost("panic")
                        stop_panicked()
                    try:
                        snap = snapshot_start()
                    except Exception:  # noqa: BLE001
                        snap = {"t": time.time(), "off": None}
                    try:
                        if driver._qemu_pid() is not None and (self_boots(c) or vm_gpu != gpu_for(c)):
                            subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
                        if not self_boots(c) and driver._qemu_pid() is None:
                            # an earlier self-booting script stopped our VM, or this command needs another GPU: boot (again)
                            vm_gpu = gpu_for(c)
                            if not boot_and_login(arch, mode, vm_gpu, scale, run):
                                raise RuntimeError("reboot failed")
                        if c in GPU_ONLY_CMDS and gpu == "none" and no_renderer:
                            why = f"not applicable: no GPU renderer on this host ({no_renderer})"
                            r = {"rc": 0, "status": "skip", "secs": 0.0, "why": why, "output": f"SKIP {c}: {why}\n"}
                        elif not_built(c, arch):
                            r = {"rc": 0, "status": "skip", "secs": 0.0, "output": not_built(c, arch) + "\n"}
                        elif c.startswith("host:"):
                            r = host_run(c, timeout, arch, scale)
                        elif c.startswith("rawline:"):
                            r = rawline_run(c, timeout, arch)
                        else:
                            if state["vm"] != driver._qemu_pid():
                                state["vm"], state["was"] = driver._qemu_pid(), guest_state(guest_run(f"echo '{STATE_SCRIPT}' >/tmp/.state; " + GUARD_QUERY, 60, arch, scale, lost)["output"])
                            r = guest_run(c, guest_timeout(c, timeout, scale), arch, scale, lost)
                            if r["status"] in HOW_LOST:
                                state["vm"] = None   # another boot or login: compared again from there
                            if r["status"] == "timeout":
                                # A hang leaves no other trace (nmtest flake, lane
                                # nmflake): record every process left behind after
                                # the ^C with its threads' states from /proc. Only
                                # appended to the output; the verdict is unchanged.
                                for what, dump in STALL_DUMPS:
                                    try:
                                        d = driver.serial_run(dump, timeout=120, arch=arch)
                                        r["output"] += f"\n--- {what} after the timeout ---\n" + d["output"]
                                    except Exception:  # noqa: BLE001
                                        pass
                    except Exception as e:  # noqa: BLE001
                        r = {"rc": None, "status": str(e) if str(e) == "reboot failed" else f"error {e}", "output": "", "secs": 0}
                    after = c
                    if ends_guest(c) and not driver.console_at_login():
                        console_is_ours()  # the kernels in the log are its own
                    fails = find_fails(r["output"]) + ["kernel_panic"] * (r["status"] == "panic")
                    rc = r["rc"] if r["rc"] is not None else "?"
                    ok = r["rc"] == 0 and r["status"] in ("ok", "rc-file", "skip")
                    # Belt and braces for session/gate scripts: a RESULT line that
                    # reports a failed gate is a failure whatever the exit status.
                    if ok and c.startswith("host:") and re.search(
                            r'RESULT.*("pass": false|\bFAIL\b)', r["output"]):
                        ok = False
                        r["rc"] = 1
                        fails.append("RESULT-gate")
                    return r, fails, ok, snap
                r, fails, ok, snap = attempt(c)
                flake = ""
                _nretry = int(os.environ.get("RUNTESTS_RETRY_FAILED", "1"))
                _forced = os.environ.get("RUNTESTS_FORCE_FAIL_ONCE")  # tests only: fail the first attempt of suites matching this regex
                if _forced and ok and re.search(_forced, c):
                    ok = False; r["rc"] = 1; fails = ["forced-first-fail"]
                tries = 1
                prev_tails = []
                if NO_RETRY.search(c): _nretry = 0
                while not ok and tries <= _nretry and r["status"] != "skip":
                    # inline retry (lane qflake): same image, fresh boot when the suite needs it. No fail/ evidence dir for
                    # a failed attempt (lane flakeevid): its output is bounded and kept in <rdir>/flaky/<nn>-<suite>.txt, so
                    # a pass on retry still leaves the evidence besides the flake ledger line; if the last attempt fails
                    # too, its single evidence dir carries the earlier attempts' output tails (attempts-tail.txt).
                    _fpath = flaky_evidence(rdir, c, tries, r, fails)
                    print(f"--- retry {c}: attempt {tries}/{_nretry + 1} failed (rc={r['rc']} {r['status']} fails={fails}), retrying"
                          + (f" (output kept: {_fpath})" if _fpath else ""), flush=True)
                    _tail = "".join(r["output"].splitlines(True)[-60:])
                    prev_tails.append(f"--- attempt {tries} (rc={r['rc']} {r['status']} fails={fails}), last 60 lines ---\n{_tail}\n")
                    if not self_boots(c) and not c.startswith(("host:", "rawline:")) and driver._qemu_pid() is not None:
                        try:  # a fresh boot: a failed guest command may have left the VM unusable
                            subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
                            vm_gpu = gpu_for(c)
                            if not boot_and_login(arch, mode, vm_gpu, scale, run):
                                raise RuntimeError("reboot failed")
                        except Exception:  # noqa: BLE001
                            pass
                    tries += 1
                    r, fails, ok, snap = attempt(c)
                    if ok:
                        flake = f" flake={tries - 1}/{tries}"
                        flake_ledger(c, arch, tries)
                rc = r["rc"] if r["rc"] is not None else "?"
                all_ok &= ok
                if fails:
                    fcount = f"{len(fails)} {','.join(fails)}"
                elif not ok:
                    fcount = "? rc-only"  # failed with no parsable FAIL line
                else:
                    fcount = "0"
                print(f"=== {c}: RC={rc} [{r['status']}, {r['secs']}s] fails={fcount}{flake}" + (f" {r['why']}" if r.get("why") else ""), flush=True)
                if not ok or fails:
                    evd = save_evidence(out, 0, c, r, snap, arch, not self_boots(c))
                    if evd:
                        print(f"    evidence: {evd}", flush=True)
                        if prev_tails:
                            try:
                                with open(os.path.join(evd, "attempts-tail.txt"), "w") as af:
                                    af.write("".join(prev_tails))
                            except Exception:  # noqa: BLE001
                                pass
                if r["status"] == "panic" and driver._qemu_pid() is not None:
                    stop_panicked()
                if c.startswith("host:"):
                    # every host suite's stdout+stderr, so a failure that dies in its first second is diagnosable
                    lname = re.sub(r"[^A-Za-z0-9_.-]+", "_", c[len("host:"):]).strip("_")
                    os.makedirs(os.path.join(rdir, "logs"), exist_ok=True)
                    with open(os.path.join(rdir, "logs", f"{lname}.log"), "w") as lf:
                        lf.write(r["output"])
                    if not ok:
                        tail = [l for l in r["output"].splitlines() if l.strip()][-15:]
                        print("    --- last lines of host:" + c[len("host:"):] + " (full: logs/" + lname + ".log)\n"
                              + "\n".join("    | " + l for l in tail) if tail else
                              f"    --- host:{c[len('host:'):]} printed nothing (rc={rc})", flush=True)
                elif not ok or fails:
                    # a guest command: what each failed check said (the evidence directory does not outlive a farm task)
                    lines = [l for l in r["output"].splitlines() if l.strip()]
                    names = [f for f in fails if len(f) > 3]
                    said = [l for l in lines if "FAIL" in l or any(f in l for f in names)][-12:] or lines[-8:]
                    if r["status"] == "panic":
                        said = driver.panic_lines(r["output"])
                    print("\n".join("    | " + l[:400] for l in said), flush=True)
                else:
                    # how often a race test met its race, how soon a kill worked: says what the PASS is worth
                    for l in r["output"].splitlines():
                        if "with the call running at the" in l or "ms after SIGKILL" in l: print("    | " + l[:400], flush=True)
                res.write(f"=== {c}: RC={rc} [{r['status']}, {r['secs']}s]\n{r['output']}\n")
                res.flush()
                entry["results"].append({"cmd": c, "rc": r["rc"], "status": r["status"],
                                         "secs": r["secs"], "fails": fails})
                check_vm()
                if lockdep and not self_boots(c):
                    # Lock checker: its findings are only lines on the console, so without this a run with lockdep=1 passes.
                    with contextlib.suppress(OSError), open(driver.SERIAL_FULL_LOG, "rb") as lf:
                        boot = driver._qemu_pid() or lock_log[0]
                        at = lf.seek(lock_log[1] if lock_log[0] == boot else 0)   # every boot begins the log anew
                        part = lf.read()
                        part = part[:part.rfind(b"\n") + 1]   # a line that is still being written: next time
                        lock_log = (boot, at + len(part))
                        if new := lockdep_findings(part, lock_seen):
                            all_ok = False
                            print(f"=== lockdep guard: FAIL {len(new)} new (at the boot or in {c})" + "".join("\n    | " + x[:400] for x in new), flush=True)
                            res.write(f"=== lockdep guard: FAIL after {c}\n" + "\n".join(new) + "\n")
                            entry["results"].append({"cmd": "lockdep-guard", "rc": 1, "status": "ok", "secs": 0, "fails": ["lockdep"]})
                # sig_kick guard: any writer of signal state that forgot sig_kick
                # shows up as `miss` > 0 in /proc/rqhold (cumulative since boot).
                # Checked after each command that ran on this VM; the first
                # command after which it is non-zero fails the run.
                # The same for a group kill that freed the stack of a linked waiter or reaped a lock holder
                # (sched/src/killcheck.rs).
                if not self_boots(c) and driver._qemu_pid() is not None:
                    try:
                        q = guest_run(GUARD_QUERY + ("; grep -E '^(lockdep|site) ' /proc/lockdep" if lockdep else "")
                                      + ("; grep '^vfast mode' /proc/lockstat" if "vfs.fast=2" in (cmdline or "").split() else ""), 60, arch, scale, lost)
                        now = guest_state(q["output"])
                        if left := left_behind(state["was"], now) if state["vm"] == driver._qemu_pid() else []:
                            print(f"--- left behind by {c}: {'; '.join(left)[:600]}", flush=True)
                            res.write(f"--- left behind by {c}: {'; '.join(left)}\n")
                        state["was"] = now
                        if now is None:
                            state["vm"] = None   # the command has taken the file away: written again before the next one
                        left = [f"{k}={v}" for k, v in re.findall(r"^kill_(stale_nodes|pinned_reaped) (\d+)", q["output"], re.M) if int(v)]
                        if left and not kill_seen:
                            kill_seen = True
                            all_ok = False
                            print(f"=== group-kill guard: FAIL {' '.join(left)} (after {c})", flush=True)
                            res.write(f"=== group-kill guard: FAIL after {c}\n{q['output']}\n")
                            entry["results"].append({"cmd": "group-kill-guard", "rc": 1, "status": "ok",
                                                     "secs": 0, "fails": ["kill_" + x.split("=")[0] for x in left]})
                        if q["status"] == "ok" and (wrong := vfast_wrong(cmdline, q["output"])) and not vfast_seen:
                            vfast_seen = True
                            all_ok = False
                            print(f"=== vfast guard: FAIL {wrong} (after {c}; the first one is on the console: [vfast])", flush=True)
                            res.write(f"=== vfast guard: FAIL after {c}\n{wrong}\n")
                            entry["results"].append({"cmd": "vfast-guard", "rc": 1, "status": "ok", "secs": 0, "fails": ["vfast"]})
                        m = re.search(r"# sigfast.*?\bmiss (\d+)\b(?: miss_pid (\S+))?", q["output"])
                        if m and int(m.group(1)) > 0 and not miss_seen:
                            miss_seen = True
                            all_ok = False
                            print(f"=== sig_kick guard: FAIL miss={m.group(1)} (after {c}): {q['output'].strip()[-200:]}", flush=True)
                            res.write(f"=== sig_kick guard: FAIL after {c}\n{q['output']}\n")
                            entry["results"].append({"cmd": "sig_kick-guard", "rc": 1, "status": "ok",
                                                     "secs": 0, "fails": ["sig_kick_miss"]})
                        # Task lists (children, threads, process groups): the checker repairs a wrong link, so
                        # nothing else shows that a writer of ppid/tgid/pgid forgot RunQueue::relink.
                        m = re.search(r"\blink_bad (\d+)\b", q["output"])
                        if m and int(m.group(1)) > 0 and not link_seen:
                            link_seen = True
                            all_ok = False
                            print(f"=== task list guard: FAIL link_bad={m.group(1)} (after {c})", flush=True)
                            res.write(f"=== task list guard: FAIL after {c}\n{q['output']}\n")
                            entry["results"].append({"cmd": "link_bad-guard", "rc": 1, "status": "ok",
                                                     "secs": 0, "fails": ["link_bad"]})
                        if lockdep and lockdep != "lockdep=0" and q["status"] == "ok":
                            on, lock_sum = lockdep_state(q["output"])
                            if not on and "off" not in lock_seen:
                                lock_seen.add("off")
                                all_ok = False
                                print(f"=== lockdep guard: FAIL {lockdep} was asked for, but the checker is not on: {lock_sum}", flush=True)
                                entry["results"].append({"cmd": "lockdep-guard", "rc": 1, "status": "ok", "secs": 0, "fails": ["lockdep_off"]})
                        if q["status"] in HOW_LOST:  # left behind by c, not by the query
                            lost(q["status"])
                            if q["status"] == "panic":
                                stop_panicked()
                    except Exception:  # noqa: BLE001
                        pass
            check_vm()
            if lock_sum:
                print(f"--- {lock_sum}", flush=True)
            elif lockdep and lockdep != "lockdep=0":
                # A group of `host:` scripts that boot their own VMs asks nothing of a VM of ours: say so, a missing line looks like "all fine".
                print(f"--- lockdep not checked in this group: {'every command boots its own VM' if cmds and all(self_boots(c) for c in cmds) else 'no summary was read from /proc/lockdep'}", flush=True)
            how = lost_console() if driver._qemu_pid() is not None else None
            if how:  # no command follows that would notice
                lost(how)
        if os.path.exists(driver.SERIAL_LOG):
            subprocess.run(["cp", driver.SERIAL_LOG, os.path.join(rdir, "serial.log")])
        if os.path.exists(driver.SERIAL_FULL_LOG):
            subprocess.run(["cp", driver.SERIAL_FULL_LOG, os.path.join(rdir, "serial-full.log")])
            # A shared interrupt line masked by the kernel's storm guard starves
            # every device on it (L5.13): treat it as a failure of the run.
            with open(os.path.join(rdir, "serial-full.log"), "rb") as lf:
                full = lf.read()
            storms = re.findall(rb"\[IRQ\] line \S+ fired \d+ times[^\n]*", full)
            # init's stray sweep after a greeter exit must not take sshd with
            # it: its tokio threads report init as their parent (lane pihw2).
            if re.search(rb"sshd exited \(status 9\)", full):
                all_ok = False
                print("=== kernel-log: sshd was SIGKILLed (init stray sweep?)", flush=True)
            if "oomtest" in suites:
                # the OOM report must carry the victim's size from before teardown (lane oomreport)
                for m in re.finditer(rb"Out of memory: Killed process \d+ \([^)]*\) total-vm:(\d+)kB", full):
                    if int(m.group(1)) == 0:
                        all_ok = False
                        print("=== kernel-log: OOM kill report with total-vm:0kB", flush=True)
                        break
            if storms:
                all_ok = False
                print(f"=== kernel-log: {len(storms)} IRQ line(s) masked by the storm guard: "
                      f"{storms[0].decode(errors='replace')[:200]}", flush=True)
        if keep and run == repeat - 1:
            break
        subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)

    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    record_durations(arch, [x for e in summary["runs"] for x in e["results"]])
    # Per-command tally over all runs.
    print("--- summary")
    for c in cmds:
        rows = [x for e in summary["runs"] for x in e["results"] if x["cmd"] == c]
        good = sum(1 for x in rows if x["rc"] == 0 and x["status"] in ("ok", "rc-file"))
        unknown = sum(1 for x in rows if x["rc"] is None)
        nskip = sum(1 for x in rows if x["status"] == "skip")
        print(f"{c}: {good}/{len(rows)} RC=0, {unknown} unknown" + (f", {nskip} SKIPPED (not runnable here)" if nskip else ""))
    bad_boots = sum(1 for e in summary["runs"] if e["boot"] != "ok")
    print_skips({c: [x for e in summary["runs"] for x in e["results"] if x["cmd"] == c] for c in cmds})
    print(f"boots failed: {bad_boots}/{repeat}; overall: {'PASS' if all_ok else 'FAIL'}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
