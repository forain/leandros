/*
 * proctest — process accounting, /proc links and process-lifetime ABI, with
 * the results Linux gives. Builds for the host (cc proctest.c -lpthread) and
 * for LeandrOS (scripts/toolchain/<arch>-linux-musl-cc -static).
 *
 *   proctest [-d DIR]...   directories for the rename/unlink cases (default
 *                          /tmp, plus /root when root)
 *
 *   proctest sockq PID...  a tool, no test: each socket and eventfd of the
 *                          processes with its unread bytes and poll events
 *
 * accounting:
 *   wait4_rusage         wait4 fills utime/stime/maxrss/minflt/nvcsw for the
 *                        child (and the grandchild it waited for)
 *   getrusage_maxrss     ru_maxrss of the caller grows with what it touched
 *   majflt_cache_hit     faulting a file mapping whose pages are cached is a
 *                        minor fault (majflt unchanged)
 *   vfork_exec_faults    a vfork child that execs starts with its own fault counts
 *   majflt_cold          first touch of a never-read file is a major fault
 *   thread_faults        a thread's own minflt in task/<tid>/stat and
 *                        RUSAGE_THREAD, not its process's
 * /proc:
 *   status_groups        /proc/self/status with 30 supplementary groups ends
 *                        with Threads: (no truncation)          [root]
 *   sysstat_whole        /proc/sysstat reads to its `# overflow` trailer
 *   sysstat_subrows      per-ioctl-request (0xE000|sub) and user-fault (0xfffb)
 *                        census rows of our own thread group grow as we act
 *   lstat_magic          lstat of /proc/self/{exe,cwd,root,fd/0} is a symlink
 *   exec_proc_self_exe   execv("/proc/self/exe") runs this binary again
 *   proc_auxv            auxv has what getauxval says, mode 0400, not for another
 *                        user; every file listed in /proc/self can be found
 *   fd_rename_follow     /proc/self/fd/N of a file and of a directory follow
 *                        a rename; openat on the renamed directory fd works
 *   fd_deleted           readlink of an unlinked file's / removed directory's
 *                        fd ends with " (deleted)"
 *   fd_reopen_other      open("/proc/<child>/fd/N") reopens the CHILD's fd N
 *                        (content read back); EACCES for another non-root
 *                        uid, ENOENT for a missing fd or pid
 *   wchan_blocked        a child blocked in read(pipe) has a non-0 wchan (also
 *                        under task/<tid>/)
 *   syscall_blocked      its /proc/<pid>/syscall is "nr 0xfd 0x.. x6 0xsp 0xpc"
 *   wchan_syscall_running  a busy child: wchan 0, syscall "running"
 *   sys_topology         /sys: topology and caches of the CPUs, node 0
 *   proc_net_netns       /proc/net and /proc/<pid>/net with two network namespaces
 *   id_net_files         net, uid_map, gid_map, setgroups, oom_score_adj: name, listing, stat, open and read agree;
 *                        a map read from two user namespaces; another user reads and may not write [root]
 *   task_links           cwd, exe, ns, fd ... of one thread below task/<tid>
 *   sys_listings         /sys: queue folders of disks, numbers of USB devices, SD card
 *   sysctl_files         settings without an effect take only their value; kernel.panic, tcp_keepalive_* work
 *   proc_write_errno     a write to a file of /proc that takes none: EINVAL below a process, EIO above
 *   proc_write_files     the files of /proc that take a write: value, right, fstatfs
 *   kernel_log           /dev/kmsg records, /proc/kmsg, syslog(2)       [root]
 *   dmesg_restrict       who may read the log at 0 and at 1             [root]
 *   cmdline_after_exec   an open /proc/<pid>/cmdline shows the arguments of the image that runs now
 *   fdinfo_now           fdinfo/N shows the position at the read; the folder has the open descriptors and no other name
 *   fd_links             fd/N: mode, size, owner and text of the link, names that are none, an ended process
 *   fd_rights            ... who may look: the user, no other one, not after a set-user-ID exec [root]
 *   fd_list_changes      a listing of fd while descriptors open and close, and while the process ends
 *   fd_other_mntns       fd/N leads to a file of another mount namespace [root]
 *   ns_links             ns/<kind>: mode, size, owner and text of the link, names that are none, an ended process
 *   ns_rights            ... who may list, find and read them, a process in another network namespace [root]
 *   exe_link             /proc/<pid>/exe: mode, size, owner, inode of the link by all its names, an ended process
 *   exe_rights           ... who may read it, also after a set-user-ID exec [root]
 *   cwd_link             /proc/<pid>/cwd: as exe_link, and its text after chdir and rename
 *   cwd_rights, cwd_other_mntns  ... who may read it; of a process in another mount namespace [root]
 *   root_link            /proc/<pid>/root: as exe_link, and of a process in a chroot
 *   root_rights, root_other_mntns  ... as for cwd [root]
 *   exe_name             /proc/<pid>/exe after a rename, a removal and through a bind mount
 *   zombie_name          an ended process keeps its name until it is waited for
 *   login_session        /proc/<pid>/loginuid and sessionid: set once per login,
 *                        a new id each time, kept by orphans, changed with
 *                        CAP_AUDIT_CONTROL only, and by the task itself only
 *   syscall_path_trace   /proc/syscall_trace_pid <tgid> logs [SCTRACE] path lines
 * lifetime:
 *   clone3_exit_signal   clone3 exit_signal SIGUSR1: the parent gets SIGUSR1
 *                        and not SIGCHLD; plain waitpid is ECHILD, __WALL
 *                        reaps; exit_signal 0 sends nothing
 *   clone3_set_tid       set_tid picks the child's pid (root), EEXIST when
 *                        taken, EINVAL for a second level, EPERM unprivileged
 *   clone_pidfd_emfile   CLONE_PIDFD with a full table: EMFILE, no child
 *   close_range_unshare  CLOSE_RANGE_UNSHARE from a thread leaves the
 *                        sibling's descriptors open
 *   unshare_files_thread unshare(CLONE_FILES) in a thread: a private table;
 *                        its copy of a pipe end is freed at thread exit
 *   fork_unshared_socket fork from a thread with a private fd table: the
 *                        child holds no socket the thread's table lacks
 *                        (peer sees EOF), and RLIMIT_NOFILE reaches that table
 *   pdeathsig_thread     PR_SET_PDEATHSIG fires when the forking *thread*
 *                        exits, though its process lives on; PR_GET_PDEATHSIG
 *   pdeathsig_process    ... and when the parent process exits
 *   pdeathsig_leader_thread / _chain / _child_thread / _once
 *                        the signal per parent *thread* exit (leader too),
 *                        from any thread of the child, exactly once on the
 *                        last thread's raw exit (real-time signal, counted)
 *   pdeathsig_exec / _exec_thread
 *                        execve ends the thread that forked the child: once
 *   core_dump            a crash with RLIMIT_CORE set leaves an ELF core file
 *                        with every thread's registers and the memory; none
 *                        with limit 0, for a process that is not dumpable and
 *                        for SIGTERM; WCOREDUMP and CLD_DUMPED say which
 *   core_dump_waits      the file has every thread, whatever each waits in
 *   core_dump_exits      a thread that ends at the same moment, 20 times
 *   core_dump_kill       a SIGKILL while the file is written ends the process
 *   core_dump_seccomp    the file says why seccomp ended the program
 *   core_pattern         %p, %s, %e and %% in the name            [root]
 *   sched_policy         policy, priority and reset-on-fork are kept, inherited
 *                        and reported; sched_setattr / sched_getattr  [root]
 *   sched_rt             a FIFO thread runs before a fair one on its CPU, and
 *                        leaves it a part (boot option sched.rt=1)    [root]
 *   stop_leaderless      SIGSTOP/SIGCONT of a child whose leader pthread_exited:
 *                        WUNTRACED/WCONTINUED + SIGCHLD CLD_STOPPED/CONTINUED
 *   stop_thread_sigchld  a worker thread takes SIGTSTP: the parent (not the
 *                        child) gets CLD_STOPPED
 *   clone_fs_threads     threads share cwd and umask; unshare(CLONE_FS) splits
 *   clone_fs_process     clone(CLONE_FS) without CLONE_VM shares cwd/umask
 *                        with the parent; fork does not
 *
 * Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary
 * "proctest: N passed, M failed, K skipped". Exit status = failures.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <sys/mount.h>
#include <signal.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/ioctl.h>
#include <sys/klog.h>
#include <sys/uio.h>
#include <poll.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <sys/sysmacros.h>
#include <sys/mount.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/auxv.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_clone3
#define SYS_clone3 435
#endif
#ifndef SYS_close_range
#define SYS_close_range 436
#endif
#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x1000
#endif
#ifndef CLOSE_RANGE_UNSHARE
#define CLOSE_RANGE_UNSHARE 2
#endif
#ifndef __WALL
#define __WALL 0x40000000
#endif
#ifndef __WCLONE
#define __WCLONE 0x80000000
#endif

static int npass, nfail, nskip;
static ssize_t proc_get(const char *path, char *b, size_t cap);
static int pt_slurp(const char *path, char *buf, size_t n);

static void pass(const char *n) { printf("%s: PASS\n", n); npass++; fflush(stdout); }
static void skip(const char *n, const char *why) { printf("%s: SKIP %s\n", n, why); nskip++; fflush(stdout); }
static void fail(const char *n, const char *fmt, ...) __attribute__((format(printf, 2, 3)));
static void fail(const char *n, const char *fmt, ...) {
    va_list ap;
    printf("%s: FAIL ", n);
    va_start(ap, fmt); vprintf(fmt, ap); va_end(ap);
    printf("\n"); nfail++; fflush(stdout);
}

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static double tv_s(struct timeval t) { return t.tv_sec + t.tv_usec / 1e6; }

/* Wait for `pid` up to `ms`, killing it on timeout. Returns the status, or -1. */
static int wait_for(pid_t pid, int ms, int opts) {
    long long end = now_ms() + ms;
    int st;
    for (;;) {
        pid_t r = waitpid(pid, &st, WNOHANG | opts);
        if (r == pid) return st;
        if (r < 0) return -2;
        if (now_ms() > end) { kill(pid, SIGKILL); waitpid(pid, &st, opts); return -1; }
        usleep(2000);
    }
}

/* Until this process has used `ms` of CPU time, however long that takes on a busy machine; at most 60 s. */
static void burn_ms(int ms) {
    long long end = now_ms() + 60000;
    volatile unsigned long x = 0;
    struct timespec t;
    while (now_ms() < end && clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t) == 0 && t.tv_sec * 1000LL + t.tv_nsec / 1000000 < ms) for (int i = 0; i < 10000; i++) x += i;
    (void)x;
}

static void touch_pages(size_t bytes) {
    char *p = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return;
#ifdef MADV_NOHUGEPAGE
    madvise(p, bytes, MADV_NOHUGEPAGE); /* one fault per 4 KiB page, as counted below */
#endif
    for (size_t i = 0; i < bytes; i += 4096) p[i] = 1;
    munmap(p, bytes);
}

/* Fields 10 (minflt) and 12 (majflt) of a stat file. */
static int stat_faults(const char *path, unsigned long *minflt, unsigned long *majflt) {
    char buf[1024];
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = 0;
    char *p = strrchr(buf, ')');
    if (!p) return -1;
    p += 2; /* state */
    unsigned long v[16];
    int k = 0;
    char *save = NULL;
    for (char *t = strtok_r(p, " ", &save); t && k < 16; t = strtok_r(NULL, " ", &save)) v[k++] = strtoul(t, NULL, 10);
    /* v[0]=state(3) v[1]=ppid ... field f is v[f-3] */
    if (k < 10) return -1;
    *minflt = v[10 - 3];
    *majflt = v[12 - 3];
    return 0;
}

/* ── accounting ──────────────────────────────────────────────────────────── */

static void wait4_rusage(void) {
    const char *n = "wait4_rusage";
    fflush(stdout);
    int pfd[2];
    if (pipe(pfd) != 0) { fail(n, "pipe"); return; }
    pid_t pid = fork();
    if (pid == 0) {
        close(pfd[0]);
        /* A grandchild that burns CPU too: its time reaches us through the
         * child's wait. */
        pid_t g = fork();
        if (g == 0) { burn_ms(150); _exit(0); }
        burn_ms(200);
        touch_pages(16 << 20);
        for (int i = 0; i < 5; i++) usleep(10000);
        struct rusage self;
        long mine = 0;
        if (getrusage(RUSAGE_SELF, &self) == 0) mine = self.ru_nvcsw;
        if (write(pfd[1], &mine, sizeof mine) != (ssize_t)sizeof mine) _exit(9);
        close(pfd[1]);
        int st;
        waitpid(g, &st, 0);
        _exit(7);
    }
    close(pfd[1]);
    long child_nv = -1;
    if (read(pfd[0], &child_nv, sizeof child_nv) != (ssize_t)sizeof child_nv) child_nv = -1;
    close(pfd[0]);
    struct rusage ru;
    memset(&ru, 0xff, sizeof ru);
    int st = 0;
    pid_t r = wait4(pid, &st, 0, &ru);
    if (r != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 7) { fail(n, "wait4 r=%d st=%#x", (int)r, st); return; }
    double cpu = tv_s(ru.ru_utime) + tv_s(ru.ru_stime);
    if (cpu < 0.25 || cpu > 30) { fail(n, "utime+stime %.3f s (want >= 0.25: child 0.2 + grandchild 0.15)", cpu); return; }
    if (ru.ru_maxrss < 16 * 1024) { fail(n, "ru_maxrss %ld KiB (want >= 16384)", ru.ru_maxrss); return; }
    if (ru.ru_minflt < 4096) { fail(n, "ru_minflt %ld (want >= 4096 for 16 MiB touched)", ru.ru_minflt); return; }
    if (child_nv < 0) { fail(n, "child nvcsw not received"); return; }
    if (ru.ru_nvcsw < 1 || ru.ru_nvcsw < child_nv) { fail(n, "ru_nvcsw %ld (want >= 1 and >= child's own %ld)", ru.ru_nvcsw, child_nv); return; }
    if (ru.ru_nivcsw < 0 || ru.ru_majflt < 0) { fail(n, "nivcsw %ld majflt %ld", ru.ru_nivcsw, ru.ru_majflt); return; }
    pass(n);
}

static void getrusage_maxrss(void) {
    const char *n = "getrusage_maxrss";
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        struct rusage a, b;
        getrusage(RUSAGE_SELF, &a);
        touch_pages(32 << 20);
        getrusage(RUSAGE_SELF, &b);
        if (b.ru_maxrss < 32 * 1024) _exit(10);
        if (b.ru_maxrss < a.ru_maxrss) _exit(11);
        _exit(0);
    }
    int st = wait_for(pid, 20000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "child status %#x (10: maxrss below 32 MiB, 11: it shrank)", st);
    struct rusage c;
    getrusage(RUSAGE_CHILDREN, &c);
    if (c.ru_maxrss < 32 * 1024) fail("getrusage_maxrss_children", "RUSAGE_CHILDREN maxrss %ld KiB (want >= 32768)", c.ru_maxrss);
    else pass("getrusage_maxrss_children");
}

static void majflt_cache_hit(const char *dir) {
    char n[96];
    snprintf(n, sizeof n, "majflt_cache_hit(%s)", dir);
    char path[256];
    snprintf(path, sizeof path, "%s/proctest-maj.%d", dir, (int)getpid());
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { skip(n, strerror(errno)); return; }
    size_t len = 2 << 20;
    char *buf = malloc(len);
    memset(buf, 0x5a, len);
    if (write(fd, buf, len) != (ssize_t)len) { fail(n, "write: %s", strerror(errno)); close(fd); unlink(path); free(buf); return; }
    free(buf);
    fsync(fd);
    /* Pass 1 brings every page into the cache (read(2) does that too). */
    char tmp[65536];
    lseek(fd, 0, SEEK_SET);
    while (read(fd, tmp, sizeof tmp) > 0) {}
    struct rusage a, b;
    unsigned long sum = 0;
    for (int pass_no = 0; pass_no < 2; pass_no++) {
        char *m = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
        if (m == MAP_FAILED) { fail(n, "mmap: %s", strerror(errno)); close(fd); unlink(path); return; }
        getrusage(RUSAGE_SELF, &a);
        for (size_t i = 0; i < len; i += 4096) sum += (unsigned char)m[i];
        getrusage(RUSAGE_SELF, &b);
        munmap(m, len);
    }
    close(fd);
    unlink(path);
    if (sum != 2 * (len / 4096) * 0x5a) { fail(n, "content mismatch"); return; }
    long dmaj = b.ru_majflt - a.ru_majflt, dmin = b.ru_minflt - a.ru_minflt;
    if (dmaj != 0) { fail(n, "second pass over cached pages: %ld major faults (want 0), %ld minor", dmaj, dmin); return; }
    /* No minor-fault floor: a mapping may also be populated eagerly. */
    pass(n);
}

static volatile unsigned long thr_min_self;
static volatile int thr_tid;
static volatile int thr_go_exit;

static void *fault_thread(void *arg) {
    (void)arg;
    thr_tid = (int)syscall(SYS_gettid);
    touch_pages(8 << 20); /* 2048 faults */
    struct rusage r;
    getrusage(RUSAGE_THREAD, &r);
    thr_min_self = (unsigned long)r.ru_minflt;
    while (!thr_go_exit) usleep(1000);
    return NULL;
}

static void thread_faults(void) {
    const char *n = "thread_faults";
    thr_go_exit = 0; thr_tid = 0; thr_min_self = 0;
    pthread_t t;
    if (pthread_create(&t, NULL, fault_thread, NULL)) { fail(n, "pthread_create"); return; }
    while (!thr_min_self) usleep(1000);
    char p[128];
    unsigned long tmin = 0, tmaj = 0, mmin = 0, mmaj = 0, pmin = 0, pmaj = 0;
    snprintf(p, sizeof p, "/proc/self/task/%d/stat", thr_tid);
    int e1 = stat_faults(p, &tmin, &tmaj);
    snprintf(p, sizeof p, "/proc/self/task/%d/stat", (int)getpid());
    int e2 = stat_faults(p, &mmin, &mmaj);
    int e3 = stat_faults("/proc/self/stat", &pmin, &pmaj);
    struct rusage me;
    getrusage(RUSAGE_THREAD, &me);
    thr_go_exit = 1;
    pthread_join(t, NULL);
    if (e1 || e2 || e3) { fail(n, "stat reads %d %d %d", e1, e2, e3); return; }
    if (thr_min_self < 2000) { fail(n, "thread's RUSAGE_THREAD minflt %lu (want >= 2000)", thr_min_self); return; }
    if (tmin < 2000) { fail(n, "task/<tid>/stat minflt %lu (want >= 2000)", tmin); return; }
    if (mmin >= tmin) { fail(n, "main thread's task stat minflt %lu not below the faulting thread's %lu", mmin, tmin); return; }
    if ((unsigned long)me.ru_minflt >= tmin) { fail(n, "main RUSAGE_THREAD minflt %ld not below the thread's %lu", me.ru_minflt, tmin); return; }
    if (pmin < tmin + mmin) { fail(n, "process minflt %lu below thread sum %lu", pmin, tmin + mmin); return; }
    pass(n);
}

/* ── /proc ───────────────────────────────────────────────────────────────── */

static ssize_t read_whole(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    size_t len = 0;
    for (;;) {
        if (len == cap) { close(fd); return -2; }
        ssize_t r = read(fd, buf + len, cap - len);
        if (r < 0) { close(fd); return -1; }
        if (r == 0) break;
        len += (size_t)r;
    }
    close(fd);
    return (ssize_t)len;
}

static void status_groups(void) {
    const char *n = "status_groups";
    if (geteuid() != 0) { skip(n, "(needs root for setgroups)"); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        gid_t g[30];
        for (int i = 0; i < 30; i++) g[i] = 1000000000u + (gid_t)i;
        if (setgroups(30, g) != 0) _exit(10);
        static char buf[8192];
        ssize_t len = read_whole("/proc/self/status", buf, sizeof buf - 1);
        if (len <= 0) _exit(11);
        buf[len] = 0;
        char *gl = strstr(buf, "\nGroups:\t");
        if (!gl) _exit(12);
        for (int i = 0; i < 30; i++) {
            char want[16];
            snprintf(want, sizeof want, "%u ", 1000000000u + i);
            if (!strstr(gl, want)) _exit(13);
        }
        if (!strstr(buf, "\nThreads:\t1\n")) _exit(14);
        _exit(0);
    }
    int st = wait_for(pid, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "child status %#x (13: a group missing, 14: no Threads: line = truncated)", st);
}

/* /sys/devices/system/cpu and /sys/devices/cpu: Firefox's sandbox broker AddTree()s
 * both (stat + S_ISDIR) and its content processes read present/possible/online. */
static void sys_devices_cpu(void) {
    const char *n = "sys_devices_cpu";
    struct stat st;
    static const char *dirs[] = { "/sys/devices/system/cpu", "/sys/devices/cpu", "/sys/devices/system/cpu/cpu0" };
    for (int i = 0; i < 3; i++) {
        if (stat(dirs[i], &st) != 0 || !S_ISDIR(st.st_mode)) { fail(n, "%s not a directory (errno %d)", dirs[i], errno); return; }
    }
    static const char *files[] = { "present", "possible", "online", "kernel_max" };
    char path[128], buf[64];
    long onln = sysconf(_SC_NPROCESSORS_ONLN);
    for (int i = 0; i < 4; i++) {
        snprintf(path, sizeof path, "/sys/devices/system/cpu/%s", files[i]);
        ssize_t r = read_whole(path, buf, sizeof buf - 1);
        if (r <= 0) { fail(n, "%s unreadable (%zd, errno %d)", path, r, errno); return; }
        buf[r] = 0;
        if (i == 3) { if (atol(buf) != onln - 1) { fail(n, "kernel_max '%s' vs %ld cpus", buf, onln); return; } }
        else {
            char want[32];
            snprintf(want, sizeof want, "0-%ld\n", onln - 1);
            if (onln > 1 ? strcmp(buf, want) != 0 : strcmp(buf, "0\n") != 0) { fail(n, "%s = '%s' (%ld cpus)", path, buf, onln); return; }
        }
    }
    DIR *d = opendir("/sys/devices/system/cpu");
    int saw0 = 0;
    struct dirent *e;
    while (d && (e = readdir(d))) if (!strcmp(e->d_name, "cpu0")) saw0 = 1;
    if (d) closedir(d);
    if (!saw0) { fail(n, "cpu0 not listed"); return; }
    pass(n);
}

/* The topology, cache and node files: every CPU is among its own siblings, shares its first cache with itself, and node 0 has all. */
static int in_list(const char *s, long n) {
    while (*s) {
        char *e; long a = strtol(s, &e, 10), b = a;
        if (e == s) return 0;
        if (*e == '-') b = strtol(e + 1, &e, 10);
        if (n >= a && n <= b) return 1;
        s = *e == ',' ? e + 1 : e;
        if (*s == '\n') return 0;
    }
    return 0;
}
static void sys_topology(void) {
    const char *n = "sys_topology";
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    char p[160], b[512];
    int bad = 0;
#define TOPO_READ(...) (snprintf(p, sizeof p, __VA_ARGS__), memset(b, 0, sizeof b), read_whole(p, b, sizeof b - 1))
#define TOPO_BAD(...) do { printf("  %s: '%s' ", p, b); printf(__VA_ARGS__); printf("\n"); bad++; } while (0)
    for (long c = 0; c < cpus; c++) {
        static const char *lists[] = { "thread_siblings_list", "core_cpus_list", "cluster_cpus_list", "core_siblings_list", "package_cpus_list" };
        for (int i = 0; i < 5; i++)
            if (TOPO_READ("/sys/devices/system/cpu/cpu%ld/topology/%s", c, lists[i]) <= 0 || !in_list(b, c)) TOPO_BAD("without CPU %ld", c);
        static const char *ids[] = { "physical_package_id", "core_id" };
        for (int i = 0; i < 2; i++)
            if (TOPO_READ("/sys/devices/system/cpu/cpu%ld/topology/%s", c, ids[i]) <= 0 || b[0] < '0' || b[0] > '9') TOPO_BAD("is no number");
        if (TOPO_READ("/sys/devices/system/cpu/cpu%ld/cache/index0/level", c) > 0) {
            if (b[0] < '1' || b[0] > '7') TOPO_BAD("is no level");
            if (TOPO_READ("/sys/devices/system/cpu/cpu%ld/cache/index0/shared_cpu_list", c) <= 0 || !in_list(b, c)) TOPO_BAD("without CPU %ld", c);
        }
        snprintf(p, sizeof p, "/sys/devices/system/node/node0/cpu%ld/topology", c); b[0] = 0;
        if (access(p, F_OK)) TOPO_BAD("%s", strerror(errno));
        snprintf(p, sizeof p, "/sys/devices/system/cpu/cpu%ld/node0/cpulist", c);
        if (access(p, F_OK)) TOPO_BAD("%s", strerror(errno));
    }
    if (TOPO_READ("/sys/devices/system/node/node0/cpulist") <= 0 || !in_list(b, 0) || !in_list(b, cpus - 1)) TOPO_BAD("does not have every CPU");
    if (TOPO_READ("/sys/devices/system/node/node0/meminfo") <= 0 || !strstr(b, "Node 0 MemTotal:")) TOPO_BAD("has no MemTotal");
    if (TOPO_READ("/sys/devices/system/node/online") <= 0 || b[0] != '0') TOPO_BAD("without node 0");
    if (TOPO_READ("/sys/kernel/mm/transparent_hugepage/enabled") <= 0 || !strchr(b, '[')) TOPO_BAD("has no choice");
    if (bad) fail(n, "%d wrong", bad); else pass(n);
}

static void sysstat_whole(void) {
    const char *n = "sysstat_whole";
    size_t cap = 16 << 20;
    char *buf = malloc(cap + 1);
    /* The per-syscall census is opt-in: the first read arms it, the second sees our rows. */
    ssize_t len = read_whole("/proc/sysstat", buf, cap);
    if (len == -1) { free(buf); skip(n, "(no /proc/sysstat: not LeandrOS)"); return; }
    len = read_whole("/proc/sysstat", buf, cap);
    struct stat sst;
    if (access("/proc/sysstat", F_OK) != 0) { fail(n, "access F_OK: %s", strerror(errno)); free(buf); return; }
    if (access("/proc/sysstat", R_OK) != 0) { fail(n, "access R_OK: %s", strerror(errno)); free(buf); return; }
    if (stat("/proc/sysstat", &sst) != 0 || !S_ISREG(sst.st_mode)) { fail(n, "stat: %s mode %o", strerror(errno), sst.st_mode); free(buf); return; }
    if (len < 0) { free(buf); fail(n, "more than 16 MiB"); return; }
    buf[len] = 0;
    /* The trailer is the last line. */
    char *last = len > 1 ? buf + len - 2 : buf;
    while (last > buf && *last != '\n') last--;
    if (last != buf) last++;
    if (strncmp(last, "# overflow ", 11) != 0 || buf[len - 1] != '\n') { fail(n, "%zd bytes, last line not `# overflow N`", len); free(buf); return; }
    /* The census lines of our own thread group are there. */
    char want[32];
    snprintf(want, sizeof want, "\ns %d ", (int)getpid());
    if (!strstr(buf, want)) { fail(n, "no `s %d` line in %zd bytes", (int)getpid(), len); free(buf); return; }
    free(buf);
    pass(n);
}

/* calls of census row `nr` of our own thread group, -1 if unreadable. */
static long long sysstat_calls(unsigned nr) {
    size_t cap = 16 << 20;
    char *buf = malloc(cap + 1);
    ssize_t len = read_whole("/proc/sysstat", buf, cap);
    if (len < 0) { free(buf); return -1; }
    buf[len] = 0;
    char want[48];
    snprintf(want, sizeof want, "\ns %d %u ", (int)getpid(), nr);
    char *at = strstr(buf, want);
    long long c = at ? strtoll(at + strlen(want), NULL, 10) : 0;
    free(buf);
    return c;
}

static void sysstat_subrows(void) {
    const char *n = "sysstat_subrows";
    const unsigned NR_FIONREAD = 0xE000 | (0x541B & 0x7ff), NR_UFAULT = 0xfffb;
    long long i0 = sysstat_calls(NR_FIONREAD), f0 = sysstat_calls(NR_UFAULT);
    if (i0 < 0) { skip(n, "(no /proc/sysstat: not LeandrOS)"); return; }
    int pfd[2];
    if (pipe(pfd) != 0) { fail(n, "pipe: %s", strerror(errno)); return; }
    for (int i = 0; i < 200; i++) { int q = 0; ioctl(pfd[0], FIONREAD, &q); }
    close(pfd[0]); close(pfd[1]);
    touch_pages(64 * 4096);
    long long i1 = sysstat_calls(NR_FIONREAD), f1 = sysstat_calls(NR_UFAULT);
    if (i1 - i0 < 200) { fail(n, "FIONREAD row %u grew %lld, want >= 200", NR_FIONREAD, i1 - i0); return; }
    if (f1 - f0 < 64) { fail(n, "user-fault row grew %lld, want >= 64", f1 - f0); return; }
    pass(n);
}

static void lstat_magic(void) {
    const char *n = "lstat_magic";
    const char *links[] = { "/proc/self/exe", "/proc/self/cwd", "/proc/self/root", "/proc/self/fd/0" };
    for (unsigned i = 0; i < sizeof links / sizeof *links; i++) {
        struct stat st;
        if (lstat(links[i], &st) != 0) { fail(n, "lstat %s: %s", links[i], strerror(errno)); return; }
        if (!S_ISLNK(st.st_mode)) { fail(n, "lstat %s: mode %o, not a symlink", links[i], st.st_mode); return; }
        if (st.st_uid != geteuid()) { fail(n, "lstat %s: uid %d (want %d)", links[i], (int)st.st_uid, (int)geteuid()); return; }
        if (fstatat(AT_FDCWD, links[i], &st, AT_SYMLINK_NOFOLLOW) != 0 || !S_ISLNK(st.st_mode)) {
            fail(n, "fstatat NOFOLLOW %s", links[i]); return;
        }
    }
    struct stat st;
    if (stat("/proc/self/exe", &st) != 0 || !S_ISREG(st.st_mode)) { fail(n, "stat /proc/self/exe does not follow"); return; }
    if (lstat("/proc/999999/exe", &st) == 0 || errno != ENOENT) { fail(n, "lstat of a dead pid's exe: %s (want ENOENT)", strerror(errno)); return; }
    pass(n);
}

/* /proc/self and /proc/thread-self are symlinks (lstat: S_IFLNK 0777, size =
 * strlen(target)); every following call lands on the /proc/<tgid> directory. */
/* Every name listed below /proc/sys/<dir> can be looked up, with the number and type the listing gave; `want` (space separated)
 * must be among them. Files that can be read are read (root may be refused by the mode: drop_caches). Returns the entry count. */
static int sysctl_dir_ok(const char *n, const char *dir, const char *want) {
    char p[400], names[4096] = " ";
    snprintf(p, sizeof p, "/proc/sys/%s", dir);
    struct stat ds, st;
    if (lstat(p, &ds) || !S_ISDIR(ds.st_mode) || (ds.st_mode & 0222)) { fail(n, "%s: %s mode %o (want a directory nobody may write)", p, strerror(errno), ds.st_mode); return -1; }
    DIR *d = opendir(p);
    if (!d) { fail(n, "opendir %s: %s", p, strerror(errno)); return -1; }
    int k = 0;
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        k++;
        size_t l = strlen(names);
        snprintf(names + l, sizeof names - l, "%s ", e->d_name);
        snprintf(p, sizeof p, "/proc/sys/%s/%s", dir, e->d_name);
        if (lstat(p, &st)) { fail(n, "%s is listed but lstat says %s", p, strerror(errno)); closedir(d); return -1; }
        if (st.st_ino != e->d_ino || st.st_dev != ds.st_dev || e->d_type != (S_ISDIR(st.st_mode) ? DT_DIR : DT_REG)) {
            fail(n, "%s: d_ino %llu st_ino %llu d_type %d mode %o", p, (unsigned long long)e->d_ino, (unsigned long long)st.st_ino, e->d_type, st.st_mode);
            closedir(d); return -1;
        }
        if (S_ISREG(st.st_mode) && (st.st_mode & 0444)) {
            char b[512];
            int fd = open(p, O_RDONLY);
            if (fd < 0 || read(fd, b, sizeof b) <= 0) { fail(n, "read %s: %s", p, strerror(errno)); if (fd >= 0) close(fd); closedir(d); return -1; }
            close(fd);
        }
    }
    closedir(d);
    char w[64];
    while (sscanf(want, "%63s", w) == 1) {
        char pat[70];
        snprintf(pat, sizeof pat, " %s ", w);
        if (!strstr(names, pat)) { fail(n, "/proc/sys/%s does not list %s:%s", dir, w, names); return -1; }
        want = strstr(want, w) + strlen(w);
    }
    return k;
}

/* The directories below /proc/sys list what is there. */
static void proc_sys_tree(void) {
    const char *n = "proc_sys_tree";
    static const char *const t[][2] = {
        { "fs/inotify", "max_queued_events max_user_instances max_user_watches" },
        { "kernel/random", "boot_id uuid" },
        { "user", "max_user_namespaces max_net_namespaces" },
        { "net/ipv4/conf", "all default lo" },
        { "net/ipv4/conf/lo", "forwarding rp_filter arp_notify" },
    };
    for (unsigned i = 0; i < sizeof t / sizeof *t; i++) if (sysctl_dir_ok(n, t[i][0], t[i][1]) < 0) return;
    /* These hold files a reader may be refused (or that differ by kernel): only the names. */
    static const char *const f[] = { "fs/inotify", "fs/nr_open", "fs/file-max", "kernel/pid_max", "kernel/hostname", "kernel/random", "vm/drop_caches", "vm/max_map_count", "net/ipv4" };
    for (unsigned i = 0; i < sizeof f / sizeof *f; i++) {
        char p[100]; int hit = 0;
        snprintf(p, sizeof p, "/proc/sys/%s", f[i]);
        char *sl = strrchr(p, '/'); *sl = 0;
        DIR *d = opendir(p);
        struct dirent *e;
        while (d && (e = readdir(d))) if (!strcmp(e->d_name, sl + 1)) hit++;
        if (d) closedir(d);
        if (hit != 1) { fail(n, "%s lists %s %d times", p, sl + 1, hit); return; }
    }
    struct stat st;
    if (stat("/proc/sys/kernel/no_such_sysctl", &st) == 0 || errno != ENOENT) { fail(n, "a name that does not exist: %s", strerror(errno)); return; }
    /* A read-only sysctl cannot be opened for writing, not even by root. */
    int fd = open("/proc/sys/kernel/osrelease", O_WRONLY);
    if (fd >= 0 || errno != EACCES) { fail(n, "write open of kernel/osrelease: fd %d %s (want EACCES)", fd, strerror(errno)); if (fd >= 0) close(fd); return; }
    /* The hostname is the one of the reader's UTS namespace. */
    char h[70] = "", g[70] = "";
    fd = open("/proc/sys/kernel/hostname", O_RDONLY);
    ssize_t r = fd >= 0 ? read(fd, h, sizeof h - 1) : -1;
    if (fd >= 0) close(fd);
    gethostname(g, sizeof g - 2);
    strcat(g, "\n");
    if (r <= 0 || strcmp(h, g)) { fail(n, "kernel/hostname '%s' gethostname '%s'", h, g); return; }
    pass(n);
}

/* conf/ has a directory per link of the reader's network namespace, and only of that one: a name seen a moment ago in another
 * namespace is gone (ENOENT). */
static void proc_sys_conf_netns(void) {
    const char *n = "proc_sys_conf_netns";
    char link[64] = "", p[200];
    DIR *d = opendir("/proc/sys/net/ipv4/conf");
    if (!d) { fail(n, "opendir: %s", strerror(errno)); return; }
    struct dirent *e;
    while ((e = readdir(d))) if (e->d_name[0] != '.' && strcmp(e->d_name, "all") && strcmp(e->d_name, "default") && strcmp(e->d_name, "lo")) snprintf(link, sizeof link, "%s", e->d_name);
    closedir(d);
    if (!link[0]) { skip(n, "(no network link but lo)"); return; }
    snprintf(p, sizeof p, "net/ipv4/conf/%s", link);
    if (sysctl_dir_ok(n, p, "forwarding rp_filter") < 0) return;
    snprintf(p, sizeof p, "/proc/sys/net/ipv4/conf/%s/forwarding", link);
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        struct stat st;
        if (stat(p, &st)) _exit(10);
        if (unshare(CLONE_NEWNET) && unshare(CLONE_NEWUSER | CLONE_NEWNET)) _exit(77);
        if (stat(p, &st) == 0) _exit(11);
        if (errno != ENOENT) _exit(12);
        if (open(p, O_RDONLY) >= 0) _exit(13);
        d = opendir("/proc/sys/net/ipv4/conf");
        int lo = 0, other = 0;
        while (d && (e = readdir(d))) { if (!strcmp(e->d_name, "lo")) lo++; if (!strcmp(e->d_name, link)) other++; }
        _exit(lo == 1 && !other ? 0 : 14);
    }
    int s = -1;
    waitpid(c, &s, 0);
    if (WIFEXITED(s) && WEXITSTATUS(s) == 77) { skip(n, "(no new network namespace)"); return; }
    if (s) { fail(n, "child status %x (link %s)", s, link); return; }
    pass(n);
}

/* The whole of `dir`/`file`, or what is left of `fd` when `dir` is NULL. -1: it can't be read. */
static ssize_t net_text(const char *dir, const char *file, int fd, char *b, size_t cap) {
    char p[96];
    if (dir) { snprintf(p, sizeof p, "%s/%s", dir, file); fd = open(p, O_RDONLY); }
    if (fd < 0) return -1;
    size_t n = 0;
    ssize_t r;
    while (n < cap - 1 && (r = read(fd, b + n, cap - 1 - n)) > 0) n += r;
    b[n] = 0;
    if (dir) close(fd);
    return n;
}
static int net_lines(const char *b) { int n = 0; for (; *b; b++) n += *b == '\n'; return n; }
/* One socket of every kind on `port`; a unix one is called after it. */
static int net_sockets(int port) {
    int one = 1;
    for (int v6 = 0; v6 < 2; v6++) for (int tcp = 0; tcp < 2; tcp++) {
        int s = socket(v6 ? AF_INET6 : AF_INET, tcp ? SOCK_STREAM : SOCK_DGRAM, 0);
        struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(port) };
        struct sockaddr_in6 a6 = { .sin6_family = AF_INET6, .sin6_port = htons(port) };
        if (s < 0) return -1;
        if (v6) setsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &one, sizeof one);
        if (bind(s, v6 ? (void *)&a6 : (void *)&a, v6 ? sizeof a6 : sizeof a)) return -1;
        if (tcp && listen(s, 1)) return -1;
    }
    struct sockaddr_un u = { .sun_family = AF_UNIX };
    int s = socket(AF_UNIX, SOCK_STREAM, 0), l = snprintf(u.sun_path + 1, sizeof u.sun_path - 1, "netfiles-%d", port);
    if (s < 0 || bind(s, (void *)&u, offsetof(struct sockaddr_un, sun_path) + 1 + l) || listen(s, 1)) return -1;
    return 0;
}
/* The files in `dir` list the sockets on `own` and not those on `other`. 0, or which file is wrong (+10: it lists the others). */
static int net_dir_ok(const char *dir, int own, int other) {
    static const char *const f[] = { "tcp", "udp", "tcp6", "udp6", "unix" };
    static char b[262144];
    for (int i = 0; i < 5; i++) {
        char a[24], o[24];
        snprintf(a, sizeof a, i < 4 ? ":%04X " : "netfiles-%d\n", own);
        snprintf(o, sizeof o, i < 4 ? ":%04X " : "netfiles-%d\n", other);
        if (net_text(dir, f[i], -1, b, sizeof b) <= 0 || !strstr(b, a)) return 1 + i;
        if (strstr(b, o)) return 11 + i;
    }
    return 0;
}

/* /proc/net has the files of the reader's network namespace, /proc/<pid>/net those of that process's, and an open file stays with
 * the namespace it was opened in. */
static void proc_net_netns(void) {
    const char *n = "proc_net_netns";
    enum { MINE = 7311, THEIRS = 7312 };
    static char b[262144];
    char dir[64], l[96];
    int up[2], down[2], r, s = -1;
    ssize_t k = readlink("/proc/net", l, sizeof l - 1);
    if (k < 0 || (l[k] = 0, strcmp(l, "self/net"))) { fail(n, "/proc/net is no link to self/net"); return; }
    struct stat st;
    if (stat("/proc/self/net", &st) || (st.st_mode & 07777) != 0555 || !S_ISDIR(st.st_mode)) { fail(n, "/proc/self/net: mode %o", st.st_mode); return; }
    if (stat("/proc/thread-self/net/tcp", &st) || (st.st_mode & 07777) != 0444 || !S_ISREG(st.st_mode)) { fail(n, "tcp: mode %o", st.st_mode); return; }
    if (stat("/proc/net/no-such-file", &st) == 0 || errno != ENOENT) { fail(n, "a file that isn't there"); return; }
    fflush(stdout);
    if (pipe(up) || pipe(down)) { fail(n, "pipe"); return; }
    /* The sockets go with a process of their own. */
    pid_t c = fork();
    if (c == 0) {
        char x;
        if (net_sockets(MINE)) _exit(40);
        int raw = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
        int was = open("/proc/net/tcp", O_RDONLY), root = getuid() == 0;
        /* An open file goes on without the process it was opened below. */
        pid_t p = fork();
        if (p == 0) for (;;) pause();
        snprintf(dir, sizeof dir, "/proc/%d/net/tcp", (int)p);
        int over = p > 0 ? open(dir, O_RDONLY) : -1;
        if (p > 0) { kill(p, SIGKILL); waitpid(p, &s, 0); }
        snprintf(l, sizeof l, ":%04X ", MINE);
        if (over < 0 || net_text(NULL, NULL, over, b, sizeof b) <= 0 || !strstr(b, l)) _exit(51);
        pid_t me = getpid(), g = fork();
        if (g == 0) {
            if (unshare(CLONE_NEWNET) && unshare(CLONE_NEWUSER | CLONE_NEWNET)) _exit(77);
            if (net_sockets(THEIRS)) _exit(41);
            if ((r = net_dir_ok("/proc/net", THEIRS, MINE))) _exit(100 + r);
            if ((r = net_dir_ok("/proc/thread-self/net", THEIRS, MINE))) _exit(120 + r);
            snprintf(dir, sizeof dir, "/proc/%d/net", (int)me);
            if ((r = net_dir_ok(dir, MINE, THEIRS))) _exit(140 + r);
            /* Opened before the move, read after it. */
            snprintf(l, sizeof l, ":%04X ", MINE);
            if (net_text(NULL, NULL, was, b, sizeof b) <= 0 || !strstr(b, l)) _exit(42);
            /* No raw socket and no route here. */
            if (net_text("/proc/net", "raw", -1, b, sizeof b) <= 0 || net_lines(b) != 1) _exit(43);
            if (root && raw >= 0 && (net_text(dir, "raw", -1, b, sizeof b) <= 0 || net_lines(b) < 2)) _exit(44);
            if (net_text("/proc/net", "route", -1, b, sizeof b) < 0 || net_lines(b) > 1) _exit(45);
            if (write(up[1], "x", 1) != 1 || read(down[0], &x, 1) != 1) _exit(46);
            _exit(0);
        }
        close(up[1]);
        if (read(up[0], &x, 1) != 1) { waitpid(g, &s, 0); _exit(WIFEXITED(s) ? WEXITSTATUS(s) : 47); }
        snprintf(dir, sizeof dir, "/proc/%d/net", (int)g);
        r = net_dir_ok(dir, THEIRS, MINE);
        if (!r && (r = net_dir_ok("/proc/net", MINE, THEIRS))) r += 20;
        int late = net_text(dir, "tcp", -1, b, sizeof b) > 0 ? (snprintf(l, sizeof l, "%s/udp", dir), open(l, O_RDONLY)) : -1;
        if (write(down[1], "x", 1) != 1) _exit(48);
        waitpid(g, &s, 0);
        if (r) _exit(160 + r);
        if (!WIFEXITED(s) || WEXITSTATUS(s)) _exit(49);
        /* The namespace is gone, the open file is still its own. */
        snprintf(l, sizeof l, ":%04X ", MINE);
        if (late < 0 || net_text(NULL, NULL, late, b, sizeof b) < 0 || strstr(b, l)) _exit(50);
        _exit(0);
    }
    for (int i = 0; i < 2; i++) { close(up[i]); close(down[i]); }
    waitpid(c, &s, 0);
    if (WIFEXITED(s) && WEXITSTATUS(s) == 77) { skip(n, "(no new network namespace)"); return; }
    if (s) { fail(n, "child status %x", s); return; }
    pass(n);
}

/* The text of `path` is a map line of these three numbers. */
static int map_is(const char *path, unsigned long in, unsigned long out, unsigned long len) {
    char b[256];
    unsigned long v[3];
    return pt_slurp(path, b, sizeof b) > 0 && sscanf(b, "%lu %lu %lu", &v[0], &v[1], &v[2]) == 3 && v[0] == in && v[1] == out && v[2] == len;
}
/* The set files and the network folder of a process: every way to ask names the same object, and who asks decides the text of a map. */
static void id_net_files(void) {
    const char *n = "id_net_files";
    static const struct { const char *f; mode_t m; } e[] = {
        { "net", S_IFDIR | 0555 }, { "uid_map", S_IFREG | 0644 }, { "gid_map", S_IFREG | 0644 }, { "setgroups", S_IFREG | 0644 }, { "oom_score_adj", S_IFREG | 0644 } };
    char d[4][64], p[400], b[256], x = 0;
    struct stat st, fs;
    snprintf(d[0], sizeof d[0], "/proc/self");
    snprintf(d[1], sizeof d[1], "/proc/thread-self");
    snprintf(d[2], sizeof d[2], "/proc/%d", (int)getpid());
    snprintf(d[3], sizeof d[3], "/proc/%d/task/%d", (int)getpid(), (int)getpid());
    for (int i = 0; i < 4; i++) for (int j = 0; j < 5; j++) {
        snprintf(p, sizeof p, "%s/%s", d[i], e[j].f);
        if (stat(p, &st) || st.st_mode != e[j].m) { fail(n, "%s: mode %o", p, st.st_mode); return; }
        int f = open(p, O_RDONLY), r = f < 0 ? -1 : fstat(f, &fs);
        ssize_t k = f < 0 || !j ? 1 : read(f, b, sizeof b);
        if (f >= 0) close(f);
        if (r || k <= 0 || fs.st_ino != st.st_ino || fs.st_mode != st.st_mode) { fail(n, "%s: the open file is another one, or empty", p); return; }
        DIR *o = opendir(d[i]);
        struct dirent *t;
        int seen = 0;
        while (o && (t = readdir(o))) if (!strcmp(t->d_name, e[j].f)) seen += t->d_ino == st.st_ino && t->d_type == (j ? DT_REG : DT_DIR) ? 1 : 100;
        if (o) closedir(o);
        if (seen != 1) { fail(n, "%s: listing %d", p, seen); return; }
    }
    int first = map_is("/proc/self/uid_map", 0, 0, 4294967295UL), uid = (int)geteuid();
    int go[2], done[2], s = -1, bad = 0;
    fflush(stdout);
    if (pipe2(go, O_CLOEXEC) || pipe2(done, O_CLOEXEC)) { fail(n, "pipe"); return; }
    pid_t me = getpid(), c = first ? fork() : -1;
    if (c == 0) {
        close(go[1]); close(done[0]);
        snprintf(b, sizeof b, "5 %d 1\n", uid);
        int own;
        if (unshare(CLONE_NEWUSER)) _exit(77);
        if ((own = open("/proc/self/uid_map", O_WRONLY)) < 0 || write(own, b, strlen(b)) != (ssize_t)strlen(b)) _exit(1);
        close(own);
        /* Only `uid` has a number here: the first namespace starts at 5 for root, at none for others. */
        for (int i = 0; i < 3; i++) {
            if (write(done[1], "x", 1) != 1 || read(go[0], &x, 1) != 1) _exit(2);
            snprintf(p, sizeof p, "/proc/%d/uid_map", (int)me);
            if (!map_is(p, 0, uid ? 4294967295UL : 5, 4294967295UL)) _exit(3);
            if (!map_is("/proc/self/uid_map", 5, uid, 1)) _exit(4);
        }
        if (write(done[1], "x", 1) != 1) _exit(5);
        _exit(0);
    }
    close(go[0]); close(done[1]);
    for (int i = 0; i < 4 && !bad && read(done[0], &x, 1) == 1; i++) {
        snprintf(p, sizeof p, "/proc/%d/uid_map", (int)me);
        if (!map_is(p, 0, 0, 4294967295UL)) bad = 1;
        if (i < 3) {
            snprintf(p, sizeof p, "/proc/%d/uid_map", (int)c);
            if (!map_is(p, 5, uid, 1)) bad = 2;
            if (write(go[1], "x", 1) != 1) bad = 3;
        }
    }
    close(go[1]); close(done[0]);
    if (c > 0) waitpid(c, &s, 0);
    if (c > 0 && WIFEXITED(s) && WEXITSTATUS(s) == 77) { skip(n, "(no new user namespace)"); return; }
    if (first && (bad || s)) { fail(n, "two user namespaces: step %d, child status %x", bad, s); return; }
    if (uid != 0) { skip(n, "(another user: needs root)"); return; }
    c = fork();
    if (c == 0) {
        if (setgid(1000) || setuid(1000)) _exit(1);
        for (int j = 0; j < 5; j++) {
            snprintf(p, sizeof p, "/proc/%d/%s", (int)me, e[j].f);
            int f = open(p, O_RDONLY);
            if (f < 0 || close(f)) _exit(10 + j);
            if (j && (open(p, O_WRONLY) >= 0 || errno != EACCES)) _exit(20 + j);
        }
        _exit(0);
    }
    waitpid(c, &s, 0);
    if (s) { fail(n, "another user: child status %x", s); return; }
    pass(n);
}

/* An open sysctl belongs to the network namespace of whoever opened it: a task of another namespace that has the descriptor reads
 * that value, a write from there needs the right over that namespace, and the lookups of the other namespace do not end it. */
static void proc_sys_fd_netns(void) {
    const char *n = "proc_sys_fd_netns";
    char link[64] = "", p[2][200], was[2][16];
    int fd[2] = { -1, -1 };
    DIR *d = opendir("/proc/sys/net/ipv4/conf");
    struct dirent *e;
    while (d && (e = readdir(d))) if (e->d_name[0] != '.' && strcmp(e->d_name, "all") && strcmp(e->d_name, "default") && strcmp(e->d_name, "lo")) snprintf(link, sizeof link, "%s", e->d_name);
    if (d) closedir(d);
    /* One file every namespace has, and one that only this one has. */
    snprintf(p[0], sizeof p[0], "/proc/sys/net/ipv4/ping_group_range");
    snprintf(p[1], sizeof p[1], "/proc/sys/net/ipv4/conf/%s/rp_filter", link);
    int k = link[0] ? 2 : 1;
    for (int i = 0; i < k; i++) {
        memset(was[i], 0, sizeof was[i]);
        fd[i] = open(p[i], O_RDONLY);
        if (fd[i] < 0 || pread(fd[i], was[i], sizeof was[i] - 1, 0) <= 0) { fail(n, "%s: %s", p[i], strerror(errno)); return; }
    }
    int go[2], done[2];
    if (pipe(go) || pipe(done)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        char b[16], x;
        if (unshare(CLONE_NEWNET) && unshare(CLONE_NEWUSER | CLONE_NEWNET)) _exit(77);
        for (int i = 0; i < k; i++) {
            struct stat st;
            memset(b, 0, sizeof b);
            if (fstat(fd[i], &st)) _exit(20 + i);
            if (pread(fd[i], b, sizeof b - 1, 0) <= 0) _exit(30 + i);
            if (strcmp(b, was[i])) _exit(40 + i);
        }
        /* A new namespace starts with "1 0" there: the path is this namespace's file. */
        int f = open(p[0], O_RDONLY);
        memset(b, 0, sizeof b);
        if (f < 0 || pread(f, b, sizeof b - 1, 0) <= 0) _exit(50);
        if (strcmp(b, "1\t0\n")) _exit(51);
        close(f);
        /* Many new names below /proc: whatever tidies up there now runs in this namespace. */
        for (int i = 0; i < 300; i++) {
            pid_t g = fork();
            if (g == 0) { char q[64]; struct stat st; snprintf(q, sizeof q, "/proc/%d/stat", (int)getpid()); int h = open(q, O_RDONLY); (void)stat(q, &st); _exit(h < 0); }
            if (g < 0) _exit(60);
            waitpid(g, NULL, 0);
        }
        if (write(done[1], "x", 1) != 1 || read(go[0], &x, 1) != 1) _exit(61);
        _exit(0);
    }
    char x; int s = -1, bad = 0;
    close(done[1]);
    if (read(done[0], &x, 1) == 1) {
        for (int i = 0; i < k && !bad; i++) {
            char b[16] = "";
            if (pread(fd[i], b, sizeof b - 1, 0) <= 0) { fail(n, "%s read again: %s", p[i], strerror(errno)); bad = 1; }
            else if (strcmp(b, was[i])) { fail(n, "%s was '%s' is '%s'", p[i], was[i], b); bad = 1; }
        }
    }
    (void)!write(go[1], "x", 1);
    waitpid(c, &s, 0);
    close(go[0]); close(go[1]); close(done[0]);
    for (int i = 0; i < k; i++) close(fd[i]);
    if (bad) return;
    if (WIFEXITED(s) && WEXITSTATUS(s) == 77) { skip(n, "(no new network namespace)"); return; }
    if (s) { fail(n, "child status %x (link '%s')", s, link); return; }
    pass(n);
}

/* readdir("/proc") d_ino agrees with stat() for the process directories, the dirs that are not synth-served and the
 * synth-served files; the listing has "self" and the caller's pid exactly once. */
static void proc_root_dirino(void) {
    const char *n = "proc_root_dirino";
    DIR *d = opendir("/proc");
    if (!d) { fail(n, "opendir: %s", strerror(errno)); return; }
    struct dirent *e; int mypid = 0, nself = 0, bad = 0, total = 0; char mine[16];
    snprintf(mine, sizeof mine, "%d", (int)getpid());
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        total++;
        if (!strcmp(e->d_name, mine)) mypid++;
        if (!strcmp(e->d_name, "self")) nself++;
        if (!strcmp(e->d_name, "self") || !strcmp(e->d_name, "thread-self")) continue; /* per-caller targets */
        char p[300]; struct stat st;
        snprintf(p, sizeof p, "/proc/%s", e->d_name);
        if (lstat(p, &st) != 0) continue; /* exited meanwhile */
        if (st.st_ino != e->d_ino) { if (bad++ < 3) printf("  %s d_ino %llu st_ino %llu\n", e->d_name, (unsigned long long)e->d_ino, (unsigned long long)st.st_ino); }
    }
    closedir(d);
    if (bad) fail(n, "%d entries with d_ino != st_ino", bad);
    else if (mypid != 1 || nself != 1) fail(n, "own pid listed %d times, self %d times (of %d)", mypid, nself, total);
    else pass(n);
}

static void proc_self_link(void) {
    const char *n = "proc_self_link";
    char want[32], tgt[64], tw[96];
    snprintf(want, sizeof want, "%d", (int)getpid());
    snprintf(tw, sizeof tw, "%d/task/%ld", (int)getpid(), (long)syscall(SYS_gettid));
    const char *links[] = { "/proc/self", "/proc/thread-self" };
    const char *wants[] = { want, tw };
    for (int i = 0; i < 2; i++) {
        const char *l = links[i];
        struct stat st;
        if (lstat(l, &st) != 0) { fail(n, "lstat %s: %s", l, strerror(errno)); return; }
        if (!S_ISLNK(st.st_mode) || (st.st_mode & 0777) != 0777) { fail(n, "lstat %s: mode %o", l, st.st_mode); return; }
        if (st.st_size != 0) { fail(n, "lstat %s: size %ld want 0", l, (long)st.st_size); return; }
        if (fstatat(AT_FDCWD, l, &st, AT_SYMLINK_NOFOLLOW) != 0 || !S_ISLNK(st.st_mode)) { fail(n, "fstatat NOFOLLOW %s", l); return; }
        if (stat(l, &st) != 0 || !S_ISDIR(st.st_mode) || (st.st_mode & 0777) != 0555) { fail(n, "stat %s: mode %o", l, st.st_mode); return; }
        if (fstatat(AT_FDCWD, l, &st, 0) != 0 || !S_ISDIR(st.st_mode)) { fail(n, "fstatat %s not a dir", l); return; }
        unsigned char sx[256];
        memset(sx, 0, sizeof sx);
        if (syscall(SYS_statx, AT_FDCWD, l, 0, 0x7ff, sx) != 0) { fail(n, "statx %s: %s", l, strerror(errno)); return; }
        unsigned short m; memcpy(&m, sx + 28, 2);
        if ((m & S_IFMT) != S_IFDIR) { fail(n, "statx %s mode %o not dir", l, m); return; }
        memset(sx, 0, sizeof sx);
        if (syscall(SYS_statx, AT_FDCWD, l, AT_SYMLINK_NOFOLLOW, 0x7ff, sx) != 0) { fail(n, "statx NOFOLLOW %s: %s", l, strerror(errno)); return; }
        memcpy(&m, sx + 28, 2);
        if ((m & S_IFMT) != S_IFLNK) { fail(n, "statx NOFOLLOW %s mode %o not link", l, m); return; }
        ssize_t r = readlink(l, tgt, sizeof tgt - 1);
        if (r < 0) { fail(n, "readlink %s: %s", l, strerror(errno)); return; }
        tgt[r] = 0;
        if (strcmp(tgt, wants[i])) { fail(n, "readlink %s = %s want %s", l, tgt, wants[i]); return; }
        int fd = open(l, O_PATH | O_NOFOLLOW);
        if (fd < 0) { fail(n, "open O_PATH|O_NOFOLLOW %s: %s", l, strerror(errno)); return; }
        { /* the fd is the LINK itself */
            struct stat fs; char rb[64];
            if (fstat(fd, &fs) != 0 || !S_ISLNK(fs.st_mode) || fs.st_size != 0) { fail(n, "fstat of O_PATH|O_NOFOLLOW %s: mode %o size %ld", l, fs.st_mode, (long)fs.st_size); close(fd); return; }
            ssize_t rr = readlinkat(fd, "", rb, sizeof rb - 1);
            if (rr < 0) { fail(n, "readlinkat(fd,\"\") %s: %s", l, strerror(errno)); close(fd); return; }
            rb[rr] = 0;
            if (strcmp(rb, wants[i])) { fail(n, "readlinkat(fd,\"\") %s = %s want %s", l, rb, wants[i]); close(fd); return; }
            char lp[40];
            snprintf(lp, sizeof lp, "/proc/self/fd/%d", fd);
            rr = readlink(lp, rb, sizeof rb - 1);
            if (rr < 0) { fail(n, "readlink %s of %s: %s", lp, l, strerror(errno)); close(fd); return; }
            rb[rr] = 0;
            if (strcmp(rb, l)) { fail(n, "readlink %s = %s want %s", lp, rb, l); close(fd); return; }
            if (fstatat(fd, "", &fs, AT_EMPTY_PATH) != 0 || !S_ISLNK(fs.st_mode)) { fail(n, "fstatat(fd,\"\",AT_EMPTY_PATH) not a link"); close(fd); return; }
            /* and no directory: nothing can be looked up below it, an absolute path does not care */
            int e1 = openat(fd, "status", O_RDONLY) >= 0 ? 0 : errno;
            int e2 = fstatat(fd, "status", &fs, 0) == 0 ? 0 : errno;
            int e3 = openat(fd, ".", O_RDONLY) >= 0 ? 0 : errno;
            int e4 = fchdir(fd) == 0 ? 0 : errno;
            if (e1 != ENOTDIR || e2 != ENOTDIR || e3 != ENOTDIR || e4 != ENOTDIR) { fail(n, "below the link fd of %s: openat %d fstatat %d openat . %d fchdir %d, want ENOTDIR", l, e1, e2, e3, e4); close(fd); return; }
            if (fstatat(fd, "/proc", &fs, 0) != 0) { fail(n, "absolute path with the link fd of %s: %s", l, strerror(errno)); close(fd); return; }
        }
        close(fd);
        fd = open(l, O_RDONLY | O_DIRECTORY);
        if (fd < 0) { fail(n, "open O_DIRECTORY %s: %s", l, strerror(errno)); return; }
        if (fstat(fd, &st) != 0 || !S_ISDIR(st.st_mode)) { fail(n, "fstat of opened %s not a dir", l); close(fd); return; }
        close(fd);
        DIR *d = opendir(l);
        if (!d) { fail(n, "opendir %s: %s", l, strerror(errno)); return; }
        int saw = 0; struct dirent *e;
        while ((e = readdir(d))) if (!strcmp(e->d_name, "status")) saw = 1;
        closedir(d);
        if (!saw) { fail(n, "opendir %s: no status entry", l); return; }
    }
    /* The same for a link in a file system. */
    if (symlink("/proc", "/tmp/proctest_lnk") != 0 && errno != EEXIST) { fail(n, "symlink: %s", strerror(errno)); return; }
    int lf = open("/tmp/proctest_lnk", O_PATH | O_NOFOLLOW);
    struct stat ls, lt;
    int same = lf >= 0 && fstat(lf, &ls) == 0 && lstat("/tmp/proctest_lnk", &lt) == 0 && S_ISLNK(ls.st_mode)
        && ls.st_mode == lt.st_mode && ls.st_size == lt.st_size && ls.st_ino == lt.st_ino;
    int le = lf < 0 ? -errno : openat(lf, "uptime", O_RDONLY) >= 0 ? 0 : errno;
    if (lf >= 0) close(lf);
    unlink("/tmp/proctest_lnk");
    if (!same) { fail(n, "fstat of the O_PATH fd of a symlink differs from lstat"); return; }
    if (le != ENOTDIR) { fail(n, "openat below the O_PATH fd of a symlink: %d, want ENOTDIR", le); return; }
    if (open("/proc/self", O_RDONLY | O_NOFOLLOW) >= 0 || errno != ELOOP) { fail(n, "open O_NOFOLLOW on link: %s (want ELOOP)", strerror(errno)); return; }
    struct stat st1, st2;
    snprintf(tw, sizeof tw, "/proc/%d", (int)getpid());
    if (stat("/proc/self", &st1) != 0 || stat(tw, &st2) != 0 || st1.st_ino != st2.st_ino) { fail(n, "stat /proc/self ino != stat %s", tw); return; }
    pass(n);
}

static void exec_proc_self_exe(void) {
    const char *n = "exec_proc_self_exe";
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        char *argv[] = { "proctest", "--exec-check", NULL };
        execv("/proc/self/exe", argv);
        _exit(100 + (errno & 0x1f));
    }
    int st = wait_for(pid, 20000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 42) pass(n);
    else fail(n, "child status %#x (exit 100+errno: execv failed)", st);
}

static int fd_link(int fd, char *out, size_t cap) {
    char p[64];
    snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    ssize_t r = readlink(p, out, cap - 1);
    if (r < 0) return -1;
    out[r] = 0;
    return 0;
}

static void fd_rename_follow(const char *dir) {
    char n[96];
    snprintf(n, sizeof n, "fd_rename_follow(%s)", dir);
    char d1[256], d2[256], f[256], g[256], got[512], want[512];
    snprintf(d1, sizeof d1, "%s/proctest-d1.%d", dir, (int)getpid());
    snprintf(d2, sizeof d2, "%s/proctest-d2.%d", dir, (int)getpid());
    snprintf(f, sizeof f, "%s/f", d1);
    if (mkdir(d1, 0700) != 0) { skip(n, strerror(errno)); return; }
    int dfd = open(d1, O_RDONLY | O_DIRECTORY);
    int ffd = open(f, O_RDWR | O_CREAT, 0600);
    if (dfd < 0 || ffd < 0) { fail(n, "open: %s", strerror(errno)); goto out; }
    /* Resolve the directory as the kernel names it (a symlinked /tmp). */
    char real1[512];
    if (fd_link(dfd, real1, sizeof real1)) { fail(n, "readlink dir fd"); goto out; }
    if (rename(d1, d2) != 0) { fail(n, "rename dir: %s", strerror(errno)); goto out; }
    char base_dir[512];
    snprintf(base_dir, sizeof base_dir, "%s", real1);
    char *slash = strrchr(base_dir, '/');
    if (!slash) { fail(n, "odd path %s", real1); goto out_r; }
    snprintf(slash + 1, sizeof base_dir - (size_t)(slash + 1 - base_dir), "proctest-d2.%d", (int)getpid());
    if (fd_link(dfd, got, sizeof got) || strcmp(got, base_dir)) { fail(n, "dir fd reads %s (want %s)", got, base_dir); goto out_r; }
    snprintf(want, sizeof want, "%s/f", base_dir);
    if (fd_link(ffd, got, sizeof got) || strcmp(got, want)) { fail(n, "file fd reads %s (want %s)", got, want); goto out_r; }
    int nfd = openat(dfd, "new", O_RDWR | O_CREAT, 0600);
    if (nfd < 0) { fail(n, "openat on the renamed dir fd: %s", strerror(errno)); goto out_r; }
    close(nfd);
    snprintf(g, sizeof g, "%s/new", d2);
    if (access(g, F_OK) != 0) { fail(n, "openat created the file somewhere else"); goto out_r; }
    /* A file renamed within its directory. */
    char f2[256], g2[256];
    snprintf(f2, sizeof f2, "%s/f", d2);
    snprintf(g2, sizeof g2, "%s/g", d2);
    if (rename(f2, g2) != 0) { fail(n, "rename file: %s", strerror(errno)); goto out_r; }
    snprintf(want, sizeof want, "%s/g", base_dir);
    if (fd_link(ffd, got, sizeof got) || strcmp(got, want)) { fail(n, "file fd after its rename reads %s (want %s)", got, want); goto out_r; }
    unlink(g); unlink(g2);
    close(ffd); close(dfd); rmdir(d2);
    pass(n);
    return;
out_r:
    snprintf(g, sizeof g, "%s/new", d2); unlink(g);
    snprintf(g, sizeof g, "%s/f", d2); unlink(g);
    snprintf(g, sizeof g, "%s/g", d2); unlink(g);
    rmdir(d2);
out:
    if (ffd >= 0) close(ffd);
    if (dfd >= 0) close(dfd);
    unlink(f); rmdir(d1);
}

static int ends_with(const char *s, const char *suf) {
    size_t a = strlen(s), b = strlen(suf);
    return a >= b && !strcmp(s + a - b, suf);
}

static void fd_deleted(const char *dir) {
    char n[96];
    snprintf(n, sizeof n, "fd_deleted(%s)", dir);
    char d[256], f[256], got[512], before[512], want[600];
    snprintf(d, sizeof d, "%s/proctest-del.%d", dir, (int)getpid());
    snprintf(f, sizeof f, "%s/f", d);
    if (mkdir(d, 0700) != 0) { skip(n, strerror(errno)); return; }
    int dfd = open(d, O_RDONLY | O_DIRECTORY);
    int ffd = open(f, O_RDWR | O_CREAT, 0600);
    if (dfd < 0 || ffd < 0) { fail(n, "open: %s", strerror(errno)); if (ffd >= 0) close(ffd); if (dfd >= 0) close(dfd); unlink(f); rmdir(d); return; }
    if (write(ffd, "abc", 3) != 3) { fail(n, "write"); }
    fd_link(ffd, before, sizeof before);
    if (unlink(f) != 0) { fail(n, "unlink: %s", strerror(errno)); close(ffd); close(dfd); rmdir(d); return; }
    snprintf(want, sizeof want, "%s (deleted)", before);
    if (fd_link(ffd, got, sizeof got) || strcmp(got, want)) { fail(n, "unlinked file fd reads '%s' (want '%s')", got, want); close(ffd); close(dfd); rmdir(d); return; }
    char b3[4] = {0};
    if (pread(ffd, b3, 3, 0) != 3 || memcmp(b3, "abc", 3)) { fail(n, "unlinked file no longer readable"); }
    close(ffd);
    fd_link(dfd, before, sizeof before);
    if (rmdir(d) != 0) { fail(n, "rmdir: %s", strerror(errno)); close(dfd); return; }
    snprintf(want, sizeof want, "%s (deleted)", before);
    if (fd_link(dfd, got, sizeof got) || strcmp(got, want)) { fail(n, "removed dir fd reads '%s' (want '%s')", got, want); close(dfd); return; }
    errno = 0;
    int x = openat(dfd, "x", O_RDWR | O_CREAT, 0600);
    if (x >= 0 || errno != ENOENT) { fail(n, "openat O_CREAT in a removed dir: %d %s (want ENOENT)", x, strerror(errno)); if (x >= 0) close(x); close(dfd); return; }
    close(dfd);
    (void)ends_with;
    pass(n);
}

/* ── lifetime ────────────────────────────────────────────────────────────── */

struct clone_args_v2 {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls, set_tid, set_tid_size, cgroup;
};

static long clone3_fork(struct clone_args_v2 *a) {
    return syscall(SYS_clone3, a, sizeof *a);
}

static volatile sig_atomic_t got_usr1, got_chld;
static void on_usr1(int s) { (void)s; got_usr1++; }
static void on_chld(int s) { (void)s; got_chld++; }

static void clone3_exit_signal(void) {
    const char *n = "clone3_exit_signal";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1; sigaction(SIGUSR1, &sa, NULL);
    sa.sa_handler = on_chld; sigaction(SIGCHLD, &sa, NULL);
    got_usr1 = got_chld = 0;
    struct clone_args_v2 a;
    memset(&a, 0, sizeof a);
    a.exit_signal = SIGUSR1;
    fflush(stdout);
    long pid = clone3_fork(&a);
    if (pid < 0) { fail(n, "clone3: %s", strerror(errno)); goto out; }
    if (pid == 0) { usleep(20000); _exit(3); }
    for (int i = 0; i < 2000 && !got_usr1; i++) usleep(1000);
    usleep(20000);
    int st;
    errno = 0;
    pid_t r = waitpid((pid_t)pid, &st, WNOHANG);
    if (!(r < 0 && errno == ECHILD)) { fail(n, "waitpid without __WCLONE: %d %s (want ECHILD)", (int)r, strerror(errno)); wait_for((pid_t)pid, 5000, __WALL); goto out; }
    st = wait_for((pid_t)pid, 5000, __WALL);
    if (st < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 3) { fail(n, "waitpid __WALL status %#x", st); goto out; }
    if (got_usr1 != 1 || got_chld != 0) { fail(n, "signals: SIGUSR1 %d SIGCHLD %d (want 1, 0)", (int)got_usr1, (int)got_chld); goto out; }
    /* exit_signal 0: nothing at all; __WCLONE waits for it. */
    a.exit_signal = 0;
    got_usr1 = got_chld = 0;
    pid = clone3_fork(&a);
    if (pid < 0) { fail(n, "clone3 sig 0: %s", strerror(errno)); goto out; }
    if (pid == 0) _exit(4);
    st = wait_for((pid_t)pid, 5000, __WCLONE);
    if (st < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 4) { fail(n, "exit_signal 0 child: __WCLONE status %#x", st); goto out; }
    usleep(20000);
    if (got_usr1 || got_chld) { fail(n, "exit_signal 0 sent SIGUSR1 %d SIGCHLD %d", (int)got_usr1, (int)got_chld); goto out; }
    /* A SIGCHLD child is not a __WCLONE child. */
    a.exit_signal = SIGCHLD;
    pid = clone3_fork(&a);
    if (pid == 0) _exit(5);
    usleep(30000);
    errno = 0;
    r = waitpid((pid_t)pid, &st, WNOHANG | __WCLONE);
    if (!(r < 0 && errno == ECHILD)) { fail(n, "__WCLONE on a SIGCHLD child: %d %s (want ECHILD)", (int)r, strerror(errno)); wait_for((pid_t)pid, 5000, 0); goto out; }
    st = wait_for((pid_t)pid, 5000, 0);
    if (st < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 5) { fail(n, "SIGCHLD child status %#x", st); goto out; }
    pass(n);
out:
    signal(SIGUSR1, SIG_DFL);
    signal(SIGCHLD, SIG_DFL);
}

static void clone3_set_tid(void) {
    const char *n = "clone3_set_tid";
    struct clone_args_v2 a;
    memset(&a, 0, sizeof a);
    a.exit_signal = SIGCHLD;
    pid_t want = 0;
    /* A free pid well above the current ones. */
    for (pid_t p = getpid() + 7919; p < getpid() + 7919 + 1000; p++) {
        if (kill(p, 0) != 0 && errno == ESRCH) { want = p; break; }
    }
    pid_t tid[2] = { want, 1 };
    a.set_tid = (uint64_t)(uintptr_t)tid;
    a.set_tid_size = 1;
    fflush(stdout);
    if (geteuid() != 0) {
        errno = 0;
        long r = clone3_fork(&a);
        if (r == 0) _exit(0);
        if (r > 0) { waitpid((pid_t)r, NULL, 0); fail(n, "unprivileged set_tid succeeded"); return; }
        if (errno != EPERM) { fail(n, "unprivileged: %s (want EPERM)", strerror(errno)); return; }
        pass(n);
        return;
    }
    long r = clone3_fork(&a);
    if (r == 0) _exit(getpid() == want ? 0 : 1);
    if (r < 0) { fail(n, "set_tid %d: %s", (int)want, strerror(errno)); return; }
    int st = wait_for((pid_t)r, 5000, 0);
    if (r != want || st < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 0) { fail(n, "got pid %ld (want %d), status %#x", r, (int)want, st); return; }
    tid[0] = getpid();
    errno = 0;
    r = clone3_fork(&a);
    if (r == 0) _exit(0);
    if (r > 0) { waitpid((pid_t)r, NULL, 0); fail(n, "set_tid of a live pid succeeded"); return; }
    if (errno != EEXIST) { fail(n, "set_tid of a live pid: %s (want EEXIST)", strerror(errno)); return; }
    tid[0] = want; a.set_tid_size = 2;
    errno = 0;
    r = clone3_fork(&a);
    if (r == 0) _exit(0);
    if (r > 0) { waitpid((pid_t)r, NULL, 0); fail(n, "two-level set_tid succeeded"); return; }
    if (errno != EINVAL) { fail(n, "two-level set_tid: %s (want EINVAL)", strerror(errno)); return; }
    pass(n);
}

static void clone_pidfd_emfile(void) {
    const char *n = "clone_pidfd_emfile";
    fflush(stdout);
    pid_t outer = fork();
    if (outer == 0) {
        struct rlimit rl = { 64, 64 };
        if (setrlimit(RLIMIT_NOFILE, &rl) != 0) _exit(10);
        int last = -1;
        for (;;) { int fd = open("/dev/null", O_RDONLY); if (fd < 0) break; last = fd; }
        if (errno != EMFILE || last < 0) _exit(11);
        struct clone_args_v2 a;
        memset(&a, 0, sizeof a);
        int pfd = -1;
        a.flags = CLONE_PIDFD;
        a.pidfd = (uint64_t)(uintptr_t)&pfd;
        a.exit_signal = SIGCHLD;
        errno = 0;
        long r = clone3_fork(&a);
        if (r == 0) _exit(0);
        if (r > 0) { waitpid((pid_t)r, NULL, 0); _exit(12); }
        if (errno != EMFILE) _exit(13);
        errno = 0;
        if (waitpid(-1, NULL, WNOHANG) != -1 || errno != ECHILD) _exit(14);
        _exit(0);
    }
    int st = wait_for(outer, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status %#x (12: child created, 13: not EMFILE, 14: a child exists)", st);
}

static volatile int cru_fd = -1, cru_done;
static void *cru_thread(void *arg) {
    (void)arg;
    cru_done = (int)syscall(SYS_close_range, cru_fd, cru_fd, CLOSE_RANGE_UNSHARE) == 0 ? 1 : -1;
    /* Closed for this thread. */
    if (fcntl(cru_fd, F_GETFD) != -1 || errno != EBADF) cru_done = -2;
    return NULL;
}

static void close_range_unshare(void) {
    const char *n = "close_range_unshare";
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        cru_fd = open("/dev/null", O_RDONLY);
        pthread_t t;
        pthread_create(&t, NULL, cru_thread, NULL);
        pthread_join(t, NULL);
        if (cru_done != 1) _exit(10 - cru_done);
        if (fcntl(cru_fd, F_GETFD) == -1) _exit(20);
        _exit(0);
    }
    int st = wait_for(pid, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status %#x (20: the sibling's fd was closed too)", st);
}

static int ufs_p[2];
static volatile int ufs_res;
static void *ufs_thread(void *arg) {
    (void)arg;
    if (unshare(CLONE_FILES) != 0) { ufs_res = -1; return NULL; }
    close(ufs_p[0]);
    if (fcntl(ufs_p[0], F_GETFD) != -1 || errno != EBADF) { ufs_res = -2; return NULL; }
    /* Hold the private copy of the write end while main closes its own. */
    usleep(50000);
    ufs_res = 1;
    return NULL;
}

static void unshare_files_thread(void) {
    const char *n = "unshare_files_thread";
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        /* Alone: a no-op. */
        if (unshare(CLONE_FILES) != 0) _exit(30);
        if (pipe(ufs_p) != 0) _exit(31);
        pthread_t t;
        if (pthread_create(&t, NULL, ufs_thread, NULL)) _exit(32);
        usleep(10000);
        close(ufs_p[1]);
        /* The thread's private table still holds a write end or is about to
         * be freed; main's read end must be open regardless. */
        if (fcntl(ufs_p[0], F_GETFD) == -1) _exit(33);
        pthread_join(t, NULL);
        if (ufs_res != 1) _exit(10 - ufs_res);
        /* The thread exited: its private table and write end are gone. */
        alarm(5);
        char c;
        if (read(ufs_p[0], &c, 1) != 0) _exit(34);
        _exit(0);
    }
    int st = wait_for(pid, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status %#x (34: no EOF after the thread exited, 33: main lost fd)", st);
}


static int fus_sv[2];
static volatile int fus_step, fus_res, fus_child;
static void *fus_thread(void *arg) {
    (void)arg;
    if (unshare(CLONE_FILES) != 0) { fus_res = -1; return NULL; }
    close(fus_sv[0]);               /* only the process table keeps it now */
    pid_t c = fork();
    if (c == 0) { usleep(1500000); _exit(0); }
    fus_child = c;
    fus_step = 1;
    while (fus_step < 2) usleep(2000);
    /* main lowered RLIMIT_NOFILE: this private table must obey it. */
    if (dup2(fus_sv[1], 40) != -1 || errno != EBADF) { fus_res = -2; return NULL; }
    fus_res = 1;
    return NULL;
}

static void fork_unshared_socket(void) {
    const char *n = "fork_unshared_socket";
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, fus_sv) != 0) _exit(30);
        pthread_t t;
        if (pthread_create(&t, NULL, fus_thread, NULL)) _exit(31);
        while (fus_step < 1) usleep(2000);
        close(fus_sv[0]);           /* the process table's last reference */
        struct timeval tv = { 0, 600000 };
        setsockopt(fus_sv[1], SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        char c;
        ssize_t r = read(fus_sv[1], &c, 1);   /* EOF, with the child alive */
        if (r != 0) _exit(32);
        struct rlimit rl = { 30, 30 };
        if (setrlimit(RLIMIT_NOFILE, &rl) != 0) _exit(33);
        fus_step = 2;
        pthread_join(t, NULL);
        if (fus_res != 1) _exit(10 - fus_res);
        kill(fus_child, SIGKILL);
        waitpid(fus_child, NULL, 0);
        _exit(0);
    }
    int st = wait_for(pid, 15000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status %#x (32: peer saw no EOF - child holds the socket, 12: RLIMIT_NOFILE did not reach the thread's table)", st);
}

static volatile sig_atomic_t pdeath_got;
static void on_pdeath(int s) { (void)s; pdeath_got = 1; }

static void *pdeath_forker(void *arg) {
    int *pfd = arg;
    pid_t c = fork();
    if (c == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = on_pdeath;
        sigaction(SIGUSR2, &sa, NULL);
        if (prctl(PR_SET_PDEATHSIG, SIGUSR2) != 0) _exit(10);
        int v = 0;
        if (prctl(PR_GET_PDEATHSIG, &v) != 0 || v != SIGUSR2) _exit(11);
        if (write(pfd[1], "r", 1) != 1) _exit(12);
        for (int i = 0; i < 3000 && !pdeath_got; i++) usleep(1000);
        _exit(pdeath_got ? 0 : 13);
    }
    char b;
    if (read(pfd[0], &b, 1) != 1) return (void *)(intptr_t)-1;
    return (void *)(intptr_t)c; /* the thread exits right after the child is armed */
}

static void pdeathsig_thread(void) {
    const char *n = "pdeathsig_thread";
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pthread_t t;
    void *ret;
    pthread_create(&t, NULL, pdeath_forker, pfd);
    pthread_join(t, &ret);
    pid_t c = (pid_t)(intptr_t)ret;
    close(pfd[0]); close(pfd[1]);
    if (c <= 0) { fail(n, "fork in thread"); return; }
    int st = wait_for(c, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "child status %#x (13: no signal when the forking thread exited; -2: not waitable by the process)", st);
}

static void pdeathsig_process(void) {
    const char *n = "pdeathsig_process";
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t mid = fork();
    if (mid == 0) {
        pid_t c = fork();
        if (c == 0) {
            close(pfd[0]);
            pid_t orig = getppid();
            struct sigaction sa;
            memset(&sa, 0, sizeof sa);
            sa.sa_handler = on_pdeath;
            sigaction(SIGUSR2, &sa, NULL);
            prctl(PR_SET_PDEATHSIG, SIGUSR2);
            if (getppid() != orig) _exit(1);
            kill(orig, SIGTERM);
            for (int i = 0; i < 3000 && !pdeath_got; i++) usleep(1000);
            char r = pdeath_got ? 'y' : 'n';
            if (write(pfd[1], &r, 1) != 1) _exit(2);
            _exit(0);
        }
        for (;;) pause();
    }
    close(pfd[1]);
    char r = 0;
    struct timeval tv = { 5, 0 };
    fd_set rf; FD_ZERO(&rf); FD_SET(pfd[0], &rf);
    if (select(pfd[0] + 1, &rf, NULL, NULL, &tv) == 1) { if (read(pfd[0], &r, 1) != 1) r = 0; }
    close(pfd[0]);
    wait_for(mid, 2000, 0);
    if (r == 'y') pass(n);
    else fail(n, "grandchild reported '%c' (n: no PDEATHSIG when its parent process died)", r ? r : '?');
}

static char cfs_buf[512];
static volatile int cfs_step;

static void *cfs_thread(void *arg) {
    const char *dir = arg;
    if (chdir(dir) != 0) { cfs_step = -1; return NULL; }
    umask(0027);
    cfs_step = 1;
    while (cfs_step != 2) usleep(1000);
    if (unshare(CLONE_FS) != 0) { cfs_step = -2; return NULL; }
    if (chdir("/") != 0) { cfs_step = -3; return NULL; }
    umask(0077);
    cfs_step = 3;
    return NULL;
}

static void clone_fs_threads(const char *dir) {
    const char *n = "clone_fs_threads";
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        if (chdir("/") != 0) _exit(9);
        umask(022);
        pthread_t t;
        pthread_create(&t, NULL, cfs_thread, (void *)dir);
        while (cfs_step == 0) usleep(1000);
        if (cfs_step < 0) _exit(10);
        char want[512];
        if (!getcwd(cfs_buf, sizeof cfs_buf)) _exit(11);
        int fd = open(dir, O_RDONLY | O_DIRECTORY);
        if (fd < 0) _exit(12);
        char p[64]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
        ssize_t l = readlink(p, want, sizeof want - 1);
        if (l < 0) _exit(13);
        want[l] = 0; close(fd);
        if (strcmp(cfs_buf, want)) _exit(14);           /* the thread's chdir is ours */
        mode_t m = umask(022); umask(m);
        if (m != 0027) _exit(15);                       /* and its umask */
        cfs_step = 2;
        pthread_join(t, NULL);
        if (cfs_step != 3) _exit(20 - cfs_step);
        if (!getcwd(cfs_buf, sizeof cfs_buf) || strcmp(cfs_buf, want)) _exit(16); /* split: still dir */
        m = umask(022); umask(m);
        if (m != 0027) _exit(17);
        _exit(0);
    }
    int st = wait_for(pid, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status %#x (14: cwd not shared, 15: umask not shared, 16/17: unshare did not split)", st);
}

static int cfs_child(void *arg) {
    const char *dir = arg;
    if (chdir(dir) != 0) return 1;
    umask(0037);
    return 0;
}

static void clone_fs_process(const char *dir) {
    const char *n = "clone_fs_process";
    fflush(stdout);
    pid_t outer = fork();
    if (outer == 0) {
        if (chdir("/") != 0) _exit(9);
        umask(022);
        size_t ssz = 64 << 10;
        char *stk = mmap(NULL, ssz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        pid_t c = clone(cfs_child, stk + ssz, CLONE_FS | SIGCHLD, (void *)dir);
        if (c < 0) _exit(10);
        int st;
        if (waitpid(c, &st, 0) != c || !WIFEXITED(st) || WEXITSTATUS(st)) _exit(11);
        if (!getcwd(cfs_buf, sizeof cfs_buf) || !strcmp(cfs_buf, "/")) _exit(12);
        mode_t m = umask(022); umask(m);
        if (m != 0037) _exit(13);
        /* fork does not share. */
        if (chdir("/") != 0) _exit(14);
        pid_t f = fork();
        if (f == 0) { if (chdir(dir)) _exit(1); umask(0); _exit(0); }
        waitpid(f, &st, 0);
        if (!getcwd(cfs_buf, sizeof cfs_buf) || strcmp(cfs_buf, "/")) _exit(15);
        m = umask(022); umask(m);
        if (m != 0037) _exit(16);
        _exit(0);
    }
    int st = wait_for(outer, 10000, 0);
    if (st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status %#x (12: CLONE_FS child's chdir not seen, 13: its umask, 15/16: fork shared)", st);
}

/* ---- PR_SET_PDEATHSIG across threads (L10.6a) ---------------------------
 * Linux sends the signal once per exit of the *parent thread* (also a
 * leader that pthread_exits), reads it from every thread of the child, and
 * sends it once when the parent's last thread leaves. A real-time signal
 * queues, so the deliveries can be counted. The child C reports
 * {got, getppid()} over a pipe every `step` ms; the outer process G reads. */
struct pdrec { int got; int ppid; };
static volatile sig_atomic_t pd_got;
static void on_pd_rt(int s) { (void)s; pd_got++; }

static void pd_child(int wfd, int sig, int arm_here, int nrec, int step_ms) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_pd_rt;
    sigaction(sig, &sa, NULL);
    if (arm_here && prctl(PR_SET_PDEATHSIG, sig) != 0) _exit(10);
    for (int i = 0; i < nrec; i++) {
        usleep(step_ms * 1000);
        struct pdrec r = { pd_got, getppid() };
        if (write(wfd, &r, sizeof r) != sizeof r) _exit(11);
    }
    _exit(0);
}

/* Read up to `max` records; returns how many arrived within 6 s. */
static int pd_read(int rfd, struct pdrec *out, int max) {
    int n = 0;
    while (n < max) {
        struct timeval tv = { 6, 0 };
        fd_set rf; FD_ZERO(&rf); FD_SET(rfd, &rf);
        if (select(rfd + 1, &rf, NULL, NULL, &tv) != 1) break;
        if (read(rfd, &out[n], sizeof out[n]) != sizeof out[n]) break;
        n++;
    }
    return n;
}

static int pd_wfd;
static pid_t pd_c;

/* leader_thread: P forks C from its main thread, then main pthread_exits. */
static void *pd_lt_worker(void *a) {
    (void)a;
    usleep(150000);
    pid_t r = waitpid(pd_c, NULL, 0);
    _exit(r == pd_c ? 0 : 1);
}
static void pdeathsig_leader_thread(void) {
    const char *n = "pdeathsig_leader_thread";
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        close(pfd[0]);
        pd_c = fork();
        if (pd_c == 0) pd_child(pfd[1], SIGRTMIN + 1, 1, 8, 100);
        close(pfd[1]);
        usleep(30000); /* let C arm before the leader goes */
        pthread_t t;
        pthread_create(&t, NULL, pd_lt_worker, NULL);
        pthread_exit(NULL);
    }
    close(pfd[1]);
    struct pdrec r[8];
    int nr = pd_read(pfd[0], r, 8);
    close(pfd[0]);
    int st = wait_for(p, 10000, 0);
    if (nr < 8) { fail(n, "only %d reports", nr); return; }
    for (int i = 0; i < 8; i++)
        if (r[i].ppid != p) { fail(n, "rec %d getppid %d != %d", i, r[i].ppid, p); return; }
    if (r[7].got != 1) { fail(n, "got %d (want 1: the leader's pthread_exit)", r[7].got); return; }
    if (st < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 0) { fail(n, "worker waitpid(C) status %#x", st); return; }
    pass(n);
}

/* chain: W1 forks C and exits, then the leader pthread_exits, then W2 and
 * with it the process leave: three parent-thread exits, three signals. */
static void *pd_ch_w1(void *a) {
    (void)a;
    pd_c = fork();
    if (pd_c == 0) pd_child(pd_wfd, SIGRTMIN + 1, 1, 10, 50);
    usleep(50000);
    return NULL;
}
static void *pd_ch_w2(void *a) { (void)a; usleep(250000); _exit(0); }
static void pdeathsig_chain(void) {
    const char *n = "pdeathsig_chain";
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        close(pfd[0]);
        pd_wfd = pfd[1];
        pthread_t t1, t2;
        pthread_create(&t2, NULL, pd_ch_w2, NULL);
        pthread_create(&t1, NULL, pd_ch_w1, NULL);
        usleep(120000);
        pthread_exit(NULL);
    }
    close(pfd[1]);
    struct pdrec r[10];
    int nr = pd_read(pfd[0], r, 10);
    close(pfd[0]);
    wait_for(p, 10000, 0);
    if (nr < 10) { fail(n, "only %d reports", nr); return; }
    for (int i = 0; i < 4; i++)
        if (r[i].ppid != p) { fail(n, "rec %d getppid %d != %d while the parent lives", i, r[i].ppid, p); return; }
    if (r[3].got != 2 || r[9].got != 3) { fail(n, "got %d at 200 ms, %d at the end (want 2, 3)", r[3].got, r[9].got); return; }
    pass(n);
}

/* child_thread: only a *worker thread* of C asked for the signal. */
static int pd_ready_fd;
static void *pd_ct_arm(void *a) {
    (void)a;
    prctl(PR_SET_PDEATHSIG, SIGRTMIN + 2);
    char b = 'r';
    if (write(pd_ready_fd, &b, 1) != 1) _exit(12);
    for (;;) pause();
}
static void pdeathsig_child_thread(void) {
    const char *n = "pdeathsig_child_thread";
    int rp[2], pfd[2];
    if (pipe(rp) || pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        close(pfd[0]);
        pid_t c = fork();
        if (c == 0) {
            close(rp[0]);
            pd_ready_fd = rp[1];
            struct sigaction sa;
            memset(&sa, 0, sizeof sa);
            sa.sa_handler = on_pd_rt;
            sigaction(SIGRTMIN + 2, &sa, NULL);
            pthread_t t;
            pthread_create(&t, NULL, pd_ct_arm, NULL);
            pd_child(pfd[1], SIGRTMIN + 2, 0, 4, 100);
        }
        close(rp[1]);
        char b;
        if (read(rp[0], &b, 1) != 1) _exit(1);
        usleep(50000);
        _exit(0);
    }
    close(pfd[1]); close(rp[0]); close(rp[1]);
    struct pdrec r[4];
    int nr = pd_read(pfd[0], r, 4);
    close(pfd[0]);
    wait_for(p, 10000, 0);
    if (nr < 4) { fail(n, "only %d reports", nr); return; }
    if (r[3].got != 1) { fail(n, "got %d (want 1: the worker thread's setting must fire)", r[3].got); return; }
    pass(n);
}

/* once: the forking thread is the group's last thread and leaves with a raw
 * exit: the signal arrives once, not once for the thread and once more for
 * the process. */
static void *pd_once_worker(void *a) {
    (void)a;
    usleep(50000);
    pd_c = fork();
    if (pd_c == 0) pd_child(pd_wfd, SIGRTMIN + 3, 1, 4, 100);
    usleep(30000); /* let the child arm before its parent thread goes */
    syscall(SYS_exit, 0);
    return NULL;
}
static void pdeathsig_once(void) {
    const char *n = "pdeathsig_once";
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        close(pfd[0]);
        pd_wfd = pfd[1];
        pthread_t t;
        pthread_create(&t, NULL, pd_once_worker, NULL);
        pthread_exit(NULL);
    }
    close(pfd[1]);
    struct pdrec r[4];
    int nr = pd_read(pfd[0], r, 4);
    close(pfd[0]);
    wait_for(p, 10000, 0);
    if (nr < 4) { fail(n, "only %d reports", nr); return; }
    if (r[3].got != 1) { fail(n, "got %d (want exactly 1)", r[3].got); return; }
    pass(n);
}

/* exec: an execve ends the other threads. The child of such a thread gets the signal, once; the child of the thread that
 * execs does not. With `from_thread` a thread execs and the main thread's child is the one to be told. */
static volatile int pd_e_kids;
static void pd_e_fork(int wfd) {
    fflush(stdout);
    if (fork() == 0) pd_child(wfd, SIGRTMIN + 4, 1, 6, 100);
    __atomic_add_fetch(&pd_e_kids, 1, __ATOMIC_SEQ_CST);
}
static void pd_e_exec(void) {
    while (__atomic_load_n(&pd_e_kids, __ATOMIC_SEQ_CST) != 2) usleep(1000);
    usleep(100000); /* the children arm first */
    execl("/proc/self/exe", "proctest", "--sleep", (char *)NULL);
    _exit(1);
}
static int pd_e_fd[2];
static int pd_e_thread_execs;
static void *pd_e_worker(void *a) {
    (void)a;
    pd_e_fork(pd_e_fd[pd_e_thread_execs ? 0 : 1]);
    if (pd_e_thread_execs) pd_e_exec();
    for (;;) pause();
}
static void pdeathsig_exec(int from_thread) {
    const char *n = from_thread ? "pdeathsig_exec_thread" : "pdeathsig_exec";
    int own[2], other[2];
    if (pipe2(own, O_CLOEXEC) || pipe2(other, O_CLOEXEC)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        close(own[0]); close(other[0]);
        pd_e_kids = 0;
        pd_e_thread_execs = from_thread;
        pd_e_fd[0] = own[1]; pd_e_fd[1] = other[1];
        pthread_t t;
        pthread_create(&t, NULL, pd_e_worker, NULL);
        pd_e_fork(pd_e_fd[from_thread ? 1 : 0]);
        if (!from_thread) pd_e_exec();
        for (;;) pause();
    }
    close(own[1]); close(other[1]);
    struct pdrec a[6], b[6];
    int na = pd_read(own[0], a, 6), nb = pd_read(other[0], b, 6);
    close(own[0]); close(other[0]);
    kill(p, SIGKILL);
    wait_for(p, 10000, 0);
    if (na < 6 || nb < 6) { fail(n, "only %d and %d reports", na, nb); return; }
    if (b[5].got != 1) { fail(n, "the ended thread's child got %d (want 1)", b[5].got); return; }
    if (a[5].got != 0) { fail(n, "the exec'ing thread's child got %d (want 0)", a[5].got); return; }
    if (a[5].ppid != p || b[5].ppid != p) { fail(n, "parents %d and %d, not %d", a[5].ppid, b[5].ppid, (int)p); return; }
    pass(n);
}

/* ---- core files */
#define CORE_MAGIC 0x636f7265c0de5a5aull
static volatile uint64_t core_word = 0;
static void *core_idle(void *a) { (void)a; for (;;) pause(); }
static void *core_spin(void *a) { volatile unsigned long *n = a; for (;;) ++*n; }

/* A child in `dir` that ends by `sig` (0: a bad store) with RLIMIT_CORE `lim`; its wait status, or -1. `secret`: where it
 * put a page with MADV_DONTDUMP. */
static int core_child(const char *dir, int sig, rlim_t lim, int dumpable, uintptr_t *secret, siginfo_t *si, pid_t *who) {
    int fd[2];
    if (pipe2(fd, O_CLOEXEC)) return -1;
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        struct rlimit r;
        if (chdir(dir) || getrlimit(RLIMIT_CORE, &r)) _exit(90);
        r.rlim_cur = lim;
        if (setrlimit(RLIMIT_CORE, &r)) _exit(91);
        prctl(PR_SET_DUMPABLE, dumpable);
        core_word = CORE_MAGIC;
        uint64_t *s = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (s == MAP_FAILED || madvise(s, 4096, MADV_DONTDUMP)) _exit(92);
        s[0] = ~CORE_MAGIC;
        /* Much address space that nobody touches: it costs nothing in the file. */
        if (mmap(NULL, 1ul << 32, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0) == MAP_FAILED) _exit(93);
        uintptr_t at = (uintptr_t)s;
        if (write(fd[1], &at, sizeof at) != sizeof at) _exit(94);
        static unsigned long spun;
        pthread_t t;
        pthread_create(&t, NULL, core_idle, NULL);
        pthread_create(&t, NULL, core_spin, &spun);
        while (!*(volatile unsigned long *)&spun) usleep(1000);
        signal(sig ? sig : SIGSEGV, SIG_DFL);
        if (sig) raise(sig); else *(volatile int *)8 = 1;
        _exit(95);
    }
    close(fd[1]);
    uintptr_t at = 0;
    if (read(fd[0], &at, sizeof at) != sizeof at) at = 0;
    close(fd[0]);
    if (secret) *secret = at;
    if (who) *who = p;
    int ms = 0, st;
    memset(si, 0, sizeof *si);
    while (ms < 60000 && waitid(P_PID, p, si, WEXITED | WNOWAIT | WNOHANG) == 0 && si->si_pid == 0) { usleep(10000); ms += 10; }
    if (si->si_pid == 0) kill(p, SIGKILL);
    return waitpid(p, &st, 0) == p && si->si_pid ? st : -1;
}

/* The word at `va` in the core file, or 0: not in it. */
static uint64_t core_at(int fd, const Elf64_Ehdr *e, uintptr_t va) {
    for (int i = 0; i < e->e_phnum; i++) {
        Elf64_Phdr h;
        uint64_t w = 0;
        if (pread(fd, &h, sizeof h, e->e_phoff + (off_t)i * sizeof h) != sizeof h) return 0;
        if (h.p_type != PT_LOAD || va < h.p_vaddr || va + 8 > h.p_vaddr + h.p_filesz) continue;
        return pread(fd, &w, 8, h.p_offset + (va - h.p_vaddr)) == 8 ? w : 0;
    }
    return 0;
}

static void core_dump(void) {
    const char *n = "core_dump";
    char dir[] = "/tmp/coreXXXXXX", path[64];
    char pat[8] = "";
    int f = open("/proc/sys/kernel/core_pattern", O_RDONLY);
    if (f < 0 || read(f, pat, 7) < 4) { if (f >= 0) close(f); skip(n, "no core_pattern"); return; }
    close(f);
    if (strcmp(pat, "core\n")) { skip(n, "core_pattern is not \"core\""); return; }
    if (!mkdtemp(dir)) { fail(n, "mkdtemp: %s", strerror(errno)); return; }
    snprintf(path, sizeof path, "%s/core", dir);
    siginfo_t si;
    char why[160] = "";
    static const struct { int sig; rlim_t lim; int dumpable; } none[] = {
        { SIGABRT, 0, 1 }, { SIGABRT, RLIM_INFINITY, 0 }, { SIGTERM, RLIM_INFINITY, 1 } };
    for (int i = 0; i < 3 && !*why; i++) {
        int st = core_child(dir, none[i].sig, none[i].lim, none[i].dumpable, NULL, &si, NULL);
        if (st != none[i].sig || si.si_code != CLD_KILLED) snprintf(why, sizeof why, "case %d: status %#x code %d", i, st, si.si_code);
        else if (access(path, F_OK) == 0) snprintf(why, sizeof why, "case %d left a file", i);
    }
    static char notes[1 << 20];
    static const int sigs[] = { 0, SIGABRT };
    for (int i = 0; i < 2 && !*why; i++) {
        int want = sigs[i] ? sigs[i] : SIGSEGV, fd = -1;
        uintptr_t secret = 0;
        int st = core_child(dir, sigs[i], RLIM_INFINITY, 1, &secret, &si, NULL);
        struct stat s;
        Elf64_Ehdr e;
        Elf64_Phdr h;
        if (!WIFSIGNALED(st) || WTERMSIG(st) != want || !WCOREDUMP(st) || si.si_code != CLD_DUMPED || si.si_status != want)
            snprintf(why, sizeof why, "signal %d: status %#x code %d status %d", want, st, si.si_code, si.si_status);
        else if ((fd = open(path, O_RDONLY)) < 0 || fstat(fd, &s)) snprintf(why, sizeof why, "no file: %s", strerror(errno));
        else if ((s.st_mode & 07777) != 0600 || s.st_uid != geteuid()) snprintf(why, sizeof why, "mode %o uid %d", s.st_mode, (int)s.st_uid);
        else if (pread(fd, &e, sizeof e, 0) != sizeof e || memcmp(e.e_ident, ELFMAG, 4) || e.e_type != ET_CORE || e.e_phnum < 3
                 || pread(fd, &h, sizeof h, e.e_phoff) != sizeof h || h.p_type != PT_NOTE || h.p_filesz > sizeof notes
                 || pread(fd, notes, h.p_filesz, h.p_offset) != (ssize_t)h.p_filesz) snprintf(why, sizeof why, "not a core file");
        else {
            int regs = 0, fp = 0, info = 0, aux = 0, files = 0, sig0 = 0;
            for (size_t o = 0; o + 12 <= h.p_filesz;) {
                Elf64_Nhdr *x = (void *)(notes + o);
                char *d = notes + o + 12 + ((x->n_namesz + 3) & ~3u);
                if (x->n_type == NT_PRSTATUS) { if (!regs++) memcpy(&sig0, d, 4); }
                else if (x->n_type == NT_PRFPREG) fp++;
                else if (x->n_type == NT_AUXV) aux++;
                else if (x->n_type == 0x53494749) memcpy(&info, d, 4);
                else if (x->n_type == 0x46494c45) files++;
                o += 12 + ((x->n_namesz + 3) & ~3u) + ((x->n_descsz + 3) & ~3u);
            }
            if (regs != 3 || fp != 3 || sig0 != want || info != want || aux != 1 || files != 1)
                snprintf(why, sizeof why, "notes: regs %d fp %d signals %d %d auxv %d files %d", regs, fp, sig0, info, aux, files);
            else if (core_at(fd, &e, (uintptr_t)&core_word) != CORE_MAGIC) snprintf(why, sizeof why, "the memory is not in it");
            else if (!secret || core_at(fd, &e, secret)) snprintf(why, sizeof why, "MADV_DONTDUMP memory is in it");
            else if (s.st_blocks > (64 << 20) / 512) snprintf(why, sizeof why, "%lld blocks", (long long)s.st_blocks);
        }
        if (fd >= 0) close(fd);
        /* The second file takes the place of the first. */
    }
    unlink(path);
    if (rmdir(dir) && !*why) snprintf(why, sizeof why, "rmdir: %s", strerror(errno));
    if (*why) fail(n, "%s", why); else pass(n);
}

/* A child that crashes with threads in several waits. `mode` 0: pause, a loop, a pipe, a futex, a thread that waits for its
 * vfork child (only a fatal signal ends that wait). 1: pause, a loop, and one that ends as the crash comes.
 * 2: pause, a loop, and 64 MiB of memory to write. */
static int core_pipe[2];
static volatile int core_word32 = 1, core_in = 0, core_go = 0;
static void core_ready(void) { __atomic_add_fetch(&core_in, 1, __ATOMIC_SEQ_CST); }
static void *core_t_pause(void *a) { (void)a; core_ready(); for (;;) pause(); }
static void *core_t_spin(void *a) { (void)a; core_ready(); for (volatile unsigned long n = 0;; n++) {} }
static void *core_t_pipe(void *a) { char c; core_ready(); while (read(core_pipe[0], &c, 1) != 0) {} return a; }
static void *core_t_futex(void *a) {
    core_ready();
    for (;;) syscall(SYS_futex, &core_word32, 0 /* FUTEX_WAIT */, 1, NULL, NULL, 0);
    return a;
}
static int core_vforked(void *me) {
    /* Until the process is gone, and not for ever. */
    struct timespec t = { 0, 5000000 };
    core_ready();
    for (int i = 0; i < 6000 && getppid() == (pid_t)(intptr_t)me; i++) syscall(SYS_nanosleep, &t, NULL);
    syscall(SYS_exit_group, 0);
    return 0;
}
static void *core_t_vfork(void *a) {
    static char stack[16384] __attribute__((aligned(16)));
    clone(core_vforked, stack + sizeof stack, CLONE_VM | CLONE_VFORK | SIGCHLD, (void *)(intptr_t)getpid());
    for (;;) pause();
    return a;
}
static void *core_t_exit(void *a) {
    core_ready();
    while (!core_go) {}
    for (volatile long n = (long)a; n > 0; n--) {}
    syscall(SYS_exit, 0);
    return NULL;
}

static pid_t core_crash(const char *dir, int mode, long delay) {
    fflush(stdout);
    pid_t p = fork();
    if (p) return p;
    static void *(*const with[3][6])(void *) = {
        { core_t_pause, core_t_spin, core_t_pipe, core_t_futex, core_t_vfork, NULL },
        { core_t_pause, core_t_spin, core_t_exit, NULL }, { core_t_pause, core_t_spin, NULL } };
    struct rlimit r = { RLIM_INFINITY, RLIM_INFINITY };
    if (chdir(dir) || getrlimit(RLIMIT_CORE, &r)) _exit(90);
    r.rlim_cur = r.rlim_max;
    if (setrlimit(RLIMIT_CORE, &r) || pipe(core_pipe)) _exit(91);
    if (mode == 2) {
        size_t len = 64 << 20;
        char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (m == MAP_FAILED) _exit(92);
        for (size_t i = 0; i < len; i += 4096) m[i] = (char)(i >> 12 | 1);
    }
    signal(SIGSEGV, SIG_DFL);
    int n = 0;
    pthread_t t;
    for (; with[mode][n]; n++) if (pthread_create(&t, NULL, with[mode][n], (void *)delay)) _exit(93);
    while (core_in < n) usleep(1000);
    if (mode == 0) usleep(20000); /* the last steps into the waits; what is checked holds without it, too */
    core_go = 1;
    *(volatile int *)8 = 1;
    _exit(95);
}

/* Its wait status, or -1 after `ms`: then it is killed. */
static int core_reap(pid_t p, int ms) {
    int st;
    for (; ms > 0; ms -= 5) {
        pid_t r = waitpid(p, &st, WNOHANG);
        if (r == p) return st;
        if (r < 0) return -1;
        usleep(5000);
    }
    kill(p, SIGKILL);
    for (int i = 0; i < 1000 && waitpid(p, &st, WNOHANG) == 0; i++) usleep(5000);
    return -1;
}

/* Threads in the core file at `path`: how many have general and floating point registers, 0 if one is there twice, has no
 * program counter, or if it is no core file. */
static int core_threads(const char *path) {
    static char b[1 << 20];
    Elf64_Ehdr e;
    Elf64_Phdr h;
    int fd = open(path, O_RDONLY), regs = 0, fp = 0, bad = 0;
    int32_t seen[16];
    if (fd < 0) return 0;
    int ok = pread(fd, &e, sizeof e, 0) == sizeof e && !memcmp(e.e_ident, ELFMAG, 4) && e.e_type == ET_CORE
        && pread(fd, &h, sizeof h, e.e_phoff) == sizeof h && h.p_type == PT_NOTE && h.p_filesz <= sizeof b
        && pread(fd, b, h.p_filesz, h.p_offset) == (ssize_t)h.p_filesz;
    close(fd);
    if (!ok) return 0;
    for (size_t o = 0; o + 12 <= h.p_filesz;) {
        Elf64_Nhdr *x = (void *)(b + o);
        char *d = b + o + 12 + ((x->n_namesz + 3) & ~3u);
        if (x->n_type == NT_PRSTATUS && regs < 16) {
            uint64_t pc;
            /* elf_prstatus: pr_pid at 32, pr_reg at 112; rip is its 17th word, pc on aarch64 its 33rd. */
            memcpy(&seen[regs], d + 32, 4);
            memcpy(&pc, d + 112 + 8 * (e.e_machine == EM_X86_64 ? 16 : 32), 8);
            for (int i = 0; i < regs; i++) bad |= seen[i] == seen[regs];
            bad |= pc == 0;
            regs++;
        } else if (x->n_type == NT_PRFPREG) fp++;
        o += 12 + ((x->n_namesz + 3) & ~3u) + ((x->n_descsz + 3) & ~3u);
    }
    return bad || regs != fp ? 0 : regs;
}

/* A directory for the file, if core_pattern is the plain one. */
static int core_place(const char *n, char *dir, char *path, size_t len) {
    char pat[8] = "";
    int f = open("/proc/sys/kernel/core_pattern", O_RDONLY);
    ssize_t r = f < 0 ? -1 : read(f, pat, 7);
    if (f >= 0) close(f);
    if (r < 4 || strcmp(pat, "core\n")) { skip(n, "core_pattern is not \"core\""); return 0; }
    if (!mkdtemp(dir)) { fail(n, "mkdtemp: %s", strerror(errno)); return 0; }
    snprintf(path, len, "%s/core", dir);
    return 1;
}

static void core_dump_threads(const char *n, int mode, int rounds, int least, int most) {
    char dir[] = "/tmp/coretXXXXXX", path[64], why[120] = "";
    if (!core_place(n, dir, path, sizeof path)) return;
    for (int i = 0; i < rounds && !*why; i++) {
        pid_t p = core_crash(dir, mode, i * 3000L);
        int st = p < 0 ? -1 : core_reap(p, 60000), k = core_threads(path);
        if (st == -1 || !WIFSIGNALED(st) || WTERMSIG(st) != SIGSEGV || !WCOREDUMP(st)) snprintf(why, sizeof why, "round %d: status %#x", i, st);
        else if (k < least || k > most) snprintf(why, sizeof why, "round %d: %d threads (want %d to %d)", i, k, least, most);
        unlink(path);
    }
    rmdir(dir);
    if (*why) fail(n, "%s", why); else pass(n);
}

static void core_dump_kill(void) {
    const char *n = "core_dump_kill";
    char dir[] = "/tmp/corekXXXXXX", path[64], why[120] = "";
    if (!core_place(n, dir, path, sizeof path)) return;
    for (int i = 0; i < 5 && !*why; i++) {
        pid_t p = core_crash(dir, 2, 0);
        int st = 0, ms = 0;
        struct stat s;
        /* From the first byte on, each round a little later. */
        while (p > 0 && ms < 30000 && !(stat(path, &s) == 0 && s.st_size > 0)) { usleep(1000); ms++; }
        usleep(i * 2000);
        if (p > 0) kill(p, SIGKILL);
        st = p < 0 ? -1 : core_reap(p, 30000);
        if (ms >= 30000) snprintf(why, sizeof why, "round %d: no file, status %#x", i, st);
        else if (st == -1 || !WIFSIGNALED(st) || (WTERMSIG(st) != SIGSEGV && WTERMSIG(st) != SIGKILL)) snprintf(why, sizeof why, "round %d: status %#x", i, st);
        unlink(path);
    }
    rmdir(dir);
    if (*why) fail(n, "%s", why); else pass(n);
}

static void core_no_op(int s) { (void)s; }

/* A filter ends the program: the file has the reason, not that of the SIGSYS the program took before. */
static void core_dump_seccomp(void) {
    const char *n = "core_dump_seccomp";
    char dir[] = "/tmp/corecXXXXXX", path[64], why[160] = "";
    /* What the filter answers, and what is done with SIGSYS. KILL_THREAD in the only thread. */
    static const struct { uint32_t act; int block; } how[] = {
        { 0x30000 /* TRAP */, 0 }, { 0x30000, 1 }, { 0 /* KILL_THREAD */, 0 }, { 0x80000000u /* KILL_PROCESS */, 0 } };
    if (!core_place(n, dir, path, sizeof path)) return;
    for (int i = 0; i < 4 && !*why; i++) {
        fflush(stdout);
        pid_t p = fork();
        if (p == 0) {
            struct rlimit r;
            if (chdir(dir) || getrlimit(RLIMIT_CORE, &r)) _exit(90);
            r.rlim_cur = RLIM_INFINITY;
            if (setrlimit(RLIMIT_CORE, &r)) _exit(91);
            prctl(PR_SET_DUMPABLE, 1);
            signal(SIGSYS, core_no_op);
            raise(SIGSYS);
            signal(SIGSYS, SIG_DFL);
            sigset_t m;
            sigemptyset(&m);
            sigaddset(&m, SIGSYS);
            if (how[i].block) sigprocmask(SIG_BLOCK, &m, NULL);
            /* Load the number; getppid: `act` with 77; anything else is allowed. */
            struct { uint16_t code; uint8_t jt, jf; uint32_t k; } f[] = {
                { 0x20, 0, 0, 0 }, { 0x15, 0, 1, SYS_getppid }, { 0x06, 0, 0, how[i].act | 77 }, { 0x06, 0, 0, 0x7fff0000 } };
            struct { uint16_t len; void *f; } g = { 4, f };
            if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) || prctl(PR_SET_SECCOMP, 2, &g, 0, 0)) _exit(92);
            syscall(SYS_getppid);
            _exit(93);
        }
        int st = p < 0 ? -1 : core_reap(p, 60000), fd = open(path, O_RDONLY), seen = 0;
        static char notes[1 << 16];
        Elf64_Ehdr e;
        Elf64_Phdr h;
        siginfo_t si;
        if (st == -1 || !WIFSIGNALED(st) || WTERMSIG(st) != SIGSYS || !WCOREDUMP(st)) snprintf(why, sizeof why, "case %d: status %#x", i, st);
        else if (fd < 0 || pread(fd, &e, sizeof e, 0) != sizeof e || pread(fd, &h, sizeof h, e.e_phoff) != sizeof h || h.p_type != PT_NOTE
                 || h.p_filesz > sizeof notes || pread(fd, notes, h.p_filesz, h.p_offset) != (ssize_t)h.p_filesz) snprintf(why, sizeof why, "case %d: no core file", i);
        else for (size_t o = 0; o + 12 <= h.p_filesz;) {
            Elf64_Nhdr *x = (void *)(notes + o);
            size_t d = o + 12 + ((x->n_namesz + 3) & ~3u);
            if (x->n_type == 0x53494749 && d + sizeof si <= sizeof notes) { memcpy(&si, notes + d, sizeof si); seen = 1; }
            o = d + ((x->n_descsz + 3) & ~3u);
        }
        if (!*why && (!seen || si.si_signo != SIGSYS || si.si_code != 1 /* SYS_SECCOMP */ || si.si_errno != 77 || si.si_syscall != SYS_getppid || !si.si_call_addr))
            snprintf(why, sizeof why, "case %d: found %d signal %d code %d errno %d call %d", i, seen, si.si_signo, si.si_code, si.si_errno, si.si_syscall);
        if (fd >= 0) close(fd);
        unlink(path);
    }
    rmdir(dir);
    if (*why) fail(n, "%s", why); else pass(n);
}

static void core_pattern(void) {
    const char *n = "core_pattern", *f = "/proc/sys/kernel/core_pattern";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    char old[160] = "", dir[] = "/tmp/corepXXXXXX", name[200], want[200];
    int fd = open(f, O_RDWR);
    ssize_t l = fd < 0 ? -1 : read(fd, old, sizeof old - 1);
    if (l <= 0) { if (fd >= 0) close(fd); skip(n, "no core_pattern"); return; }
    if (!mkdtemp(dir)) { close(fd); fail(n, "mkdtemp: %s", strerror(errno)); return; }
    int w = snprintf(name, sizeof name, "%s/%%e.%%s.%%p%%%%", dir);
    siginfo_t si;
    pid_t p = 0;
    int ok = pwrite(fd, name, w, 0) == w, st = ok ? core_child("/", SIGQUIT, RLIM_INFINITY, 1, NULL, &si, &p) : -1;
    if (pwrite(fd, old, l, 0) != l) fail(n, "the old pattern could not be set again");
    close(fd);
    snprintf(want, sizeof want, "%s/proctest.%d.%d%%", dir, SIGQUIT, (int)p);
    int there = unlink(want) == 0;
    if (rmdir(dir) || !ok || !there || !WCOREDUMP(st)) fail(n, "set %d, status %#x, file %s: %s", ok, st, want, there ? "there" : "missing");
    else pass(n);
}

static void core_files(void) {
    core_dump();
    core_dump_threads("core_dump_waits", 0, 5, 6, 6);
    core_dump_threads("core_dump_exits", 1, 20, 3, 4);
    core_dump_kill();
    core_dump_seccomp();
    core_pattern();
}

/* ---- scheduling policies. Raw calls: musl's wrappers only return ENOSYS. */
struct sattr { uint32_t size, policy; uint64_t flags; int32_t nice; uint32_t prio; uint64_t dl[3]; uint32_t util[2]; uint64_t more; };

static int set_policy(int policy, int prio) { return syscall(SYS_sched_setscheduler, 0, policy, &prio); }

/* Fields 18 (priority), 19 (nice), 40 (rt_priority), 41 (policy) of our stat. */
static int stat_sched(int v[4]) {
    char b[1024], *p;
    int fd = open("/proc/self/stat", O_RDONLY);
    ssize_t l = fd < 0 ? -1 : read(fd, b, sizeof b - 1);
    if (fd >= 0) close(fd);
    if (l <= 0) return -1;
    b[l] = 0;
    if (!(p = strrchr(b, ')'))) return -1;
    p++;
    for (int f = 3, k = 0; f <= 41; f++) {
        if (!(p = strchr(p, ' '))) return -1;
        p++;
        if (f == 18 || f == 19 || f == 40 || f == 41) v[k++] = atoi(p);
    }
    return 0;
}

static int sched_policy_child(void) {
    int prio = -1, v[4], st;
    struct sattr a;
    struct timespec ts;
    if (syscall(SYS_sched_getscheduler, 0) != SCHED_OTHER) return 1;
    if (set_policy(SCHED_FIFO, 0) != -1 || errno != EINVAL) return 2;
    if (set_policy(SCHED_OTHER, 1) != -1 || errno != EINVAL) return 3;
    if (set_policy(SCHED_RR | 0x40000000, 7)) return 4;
    if (syscall(SYS_sched_getscheduler, 0) != (SCHED_RR | 0x40000000)) return 5;
    if (syscall(SYS_sched_getparam, 0, &prio) || prio != 7) return 6;
    if (syscall(SYS_sched_rr_get_interval, 0, &ts) || ts.tv_sec || ts.tv_nsec != 100000000) return 7;
    if (stat_sched(v) || v[0] != -8 || v[1] != 0 || v[2] != 7 || v[3] != SCHED_RR) return 8;
    /* Reset on fork: the child is an ordinary one. */
    pid_t p = fork();
    if (p == 0) _exit(syscall(SYS_sched_getscheduler, 0) != SCHED_OTHER);
    if (p < 0 || waitpid(p, &st, 0) != p || st) return 9;
    /* sched_setparam changes the priority alone. */
    prio = 9;
    if (syscall(SYS_sched_setparam, 0, &prio) || syscall(SYS_sched_getscheduler, 0) != (SCHED_RR | 0x40000000)) return 10;
    if (set_policy(SCHED_FIFO, 3)) return 11;
    p = fork();
    if (p == 0) _exit(syscall(SYS_sched_getscheduler, 0) != SCHED_FIFO || syscall(SYS_sched_getparam, 0, &prio) || prio != 3);
    if (p < 0 || waitpid(p, &st, 0) != p || st) return 12;
    memset(&a, 0xff, sizeof a);
    if (syscall(SYS_sched_getattr, 0, &a, sizeof a, 0) || a.size != 56 || a.policy != SCHED_FIFO || a.flags || a.prio != 3 || a.nice) return 13;
    a = (struct sattr){ .size = 48, .policy = SCHED_BATCH, .nice = 5 };
    if (syscall(SYS_sched_setattr, 0, &a, 0)) return 14;
    if (stat_sched(v) || v[0] != 25 || v[1] != 5 || v[2] || v[3] != SCHED_BATCH) return 15;
    /* 8: keep the policy. */
    a = (struct sattr){ .size = 48, .policy = SCHED_FIFO, .flags = 8, .nice = 6 };
    if (syscall(SYS_sched_setattr, 0, &a, 0) || syscall(SYS_sched_getscheduler, 0) != SCHED_BATCH) return 16;
    if (syscall(SYS_sched_getattr, 0, &a, 48, 0) || a.size != 48 || a.nice != 6) return 17;
    a = (struct sattr){ .size = sizeof a, .more = 1 };
    if (syscall(SYS_sched_setattr, 0, &a, 0) != -1 || errno != E2BIG || a.size < 48) return 18;
    if (syscall(SYS_sched_getattr, 0, &a, 40, 0) != -1 || errno != EINVAL) return 19;
    /* Without rights: a real-time policy may be left, not taken. */
    struct rlimit none = { 0, 0 };
    if (set_policy(SCHED_FIFO, 2) || setrlimit(RLIMIT_RTPRIO, &none) || setresuid(65534, 65534, 65534)) return 20;
    if (set_policy(SCHED_FIFO, 1)) return 21;
    if (set_policy(SCHED_FIFO, 2) != -1 || errno != EPERM) return 22;
    if (set_policy(SCHED_OTHER, 0)) return 23;
    if (set_policy(SCHED_RR, 1) != -1 || errno != EPERM) return 24;
    return 0;
}

static void sched_policy(void) {
    const char *n = "sched_policy";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int st = -1;
    pid_t p = fork();
    if (p == 0) _exit(sched_policy_child());
    if (p < 0 || waitpid(p, &st, 0) != p) fail(n, "fork: %s", strerror(errno));
    else if (st) fail(n, "status %#x, step %d", st, WEXITSTATUS(st));
    else pass(n);
}

static void sched_rt(void) {
    const char *n = "sched_rt";
    static char b[1 << 16];
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    size_t l = 0;
    int fd = open("/proc/rqhold", O_RDONLY);
    for (ssize_t r; fd >= 0 && l < sizeof b - 1 && (r = read(fd, b + l, sizeof b - 1 - l)) > 0;) l += r;
    if (fd >= 0) close(fd);
    b[l] = 0;
    if (!strstr(b, " rt 1 ")) { skip(n, "sched.rt is off"); return; }
    cpu_set_t was, one;
    if (sched_getaffinity(0, sizeof was, &was)) { fail(n, "sched_getaffinity: %s", strerror(errno)); return; }
    int cpu = CPU_SETSIZE - 1;
    while (cpu > 0 && !CPU_ISSET(cpu, &was)) cpu--;
    CPU_ZERO(&one);
    CPU_SET(cpu, &one);
    /* Two spinners on one CPU for 3 s: 0 fair, 1 FIFO. */
    volatile unsigned long *c = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (c == MAP_FAILED) { fail(n, "mmap: %s", strerror(errno)); return; }
    pid_t p[2];
    for (int i = 0; i < 2; i++) {
        p[i] = fork();
        if (p[i]) continue;
        if (sched_setaffinity(0, sizeof one, &one) || (i && set_policy(SCHED_FIFO, 10))) _exit(1);
        struct timespec t;
        for (;;) { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t); c[i * 8] = t.tv_sec * 1000 + t.tv_nsec / 1000000; }
    }
    sleep(1);
    unsigned long a0 = c[0], a1 = c[8];
    sleep(3);
    unsigned long d0 = c[0] - a0, d1 = c[8] - a1;
    for (int i = 0; i < 2; i++) if (p[i] > 0) { kill(p[i], SIGKILL); waitpid(p[i], NULL, 0); }
    munmap((void *)c, 4096);
    /* 95 to 5, with room for a busy host. */
    if (d1 < 4 * d0 || d0 == 0) fail(n, "in 3 s the fair one ran %lu ms, the FIFO one %lu ms", d0, d1);
    else pass(n);
}

/* ---- stop/continue reports of a child whose leader pthread_exited (L5.12a) */
static volatile sig_atomic_t chld_code;
static void on_chld_info(int s, siginfo_t *si, void *u) { (void)s; (void)u; chld_code = si->si_code; }

static void *sl_pauser(void *a) {
    int *pfd = a;
    pid_t tid = syscall(SYS_gettid);
    if (pfd[1] >= 0 && write(pfd[1], &tid, sizeof tid) != sizeof tid) _exit(12);
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGTSTP);
    pthread_sigmask(SIG_UNBLOCK, &m, NULL); /* only this thread can take SIGTSTP */
    for (;;) pause();
}

/* Poll waitpid(c, opts|WNOHANG) up to 1 s. */
static int sl_poll(pid_t c, int *st, int opts) {
    long long end = now_ms() + 1000;
    for (;;) {
        pid_t r = waitpid(c, st, opts | WNOHANG);
        if (r != 0) return r;
        if (now_ms() > end) return 0;
        usleep(2000);
    }
}

/* The SIGCHLD may land a moment after the wait status is visible (cross-CPU delivery). */
static void sl_chld_wait(void) {
    for (int i = 0; i < 100 && !chld_code; i++) usleep(2000);
}

static void stop_child_run(const char *n, int leaderless) {
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        setpgid(0, 0); /* an orphaned group would discard SIGTSTP */
        close(pfd[0]);
        sigset_t m; sigemptyset(&m); sigaddset(&m, SIGTSTP);
        pthread_sigmask(SIG_BLOCK, &m, NULL);
        pthread_t t;
        static int targ[2];
        targ[0] = 0; targ[1] = leaderless ? -1 : pfd[1];
        pthread_create(&t, NULL, sl_pauser, targ);
        if (leaderless) pthread_exit(NULL);
        for (;;) pause();
    }
    close(pfd[1]);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_chld_info;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGCHLD, &sa, NULL);
    usleep(80000);
    int stopsig = SIGSTOP;
    chld_code = 0;
    if (leaderless) {
        kill(c, SIGSTOP);
    } else {
        pid_t tid = 0;
        if (read(pfd[0], &tid, sizeof tid) != sizeof tid) { fail(n, "no tid"); kill(c, SIGKILL); waitpid(c, NULL, 0); return; }
        stopsig = SIGTSTP;
        syscall(SYS_tgkill, c, tid, SIGTSTP);
    }
    close(pfd[0]);
    int st = 0;
    const char *err = NULL;
    char buf[96] = "";
    if (sl_poll(c, &st, WUNTRACED) != c) err = "stop not reported";
    else if (!WIFSTOPPED(st) || WSTOPSIG(st) != stopsig) { snprintf(buf, sizeof buf, "status %#x", st); err = buf; }
    else if (sl_chld_wait(), chld_code != CLD_STOPPED) { snprintf(buf, sizeof buf, "SIGCHLD si_code %d, not CLD_STOPPED", (int)chld_code); err = buf; }
    else if (waitpid(c, &st, WUNTRACED | WNOHANG) != 0) err = "stop reported twice";
    else {
        chld_code = 0;
        kill(c, SIGCONT);
        if (sl_poll(c, &st, WCONTINUED) != c || !WIFCONTINUED(st)) err = "continue not reported";
        else if (sl_chld_wait(), chld_code != CLD_CONTINUED) { snprintf(buf, sizeof buf, "SIGCHLD si_code %d, not CLD_CONTINUED", (int)chld_code); err = buf; }
    }
    kill(c, SIGKILL);
    int fst = 0;
    waitpid(c, &fst, 0);
    signal(SIGCHLD, SIG_DFL);
    if (err) fail(n, "%s", err);
    else if (!WIFSIGNALED(fst) || WTERMSIG(fst) != SIGKILL) fail(n, "final status %#x", fst);
    else pass(n);
}
static void stop_leaderless(void) { stop_child_run("stop_leaderless", 1); }
static void stop_thread_sigchld(void) { stop_child_run("stop_thread_sigchld", 0); }

static void fd_reopen_other(void) {
    const char *n = "fd_reopen_other";
    int rp[2], ap[2];
    if (pipe(rp) || pipe(ap)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        close(ap[1]); close(rp[0]);   /* so the parent's close(ap[1]) is the EOF */
        if (geteuid() == 0) { setgid(1000); setuid(1000); }
        int fd = syscall(SYS_memfd_create, "reopen", 0);
        if (fd < 0 || write(fd, "child-secret", 12) != 12) _exit(3);
        unsigned char b = (unsigned char)fd;
        if (write(rp[1], &b, 1) != 1) _exit(4);
        char x; (void)!read(ap[0], &x, 1);   /* pause until the parent is done */
        _exit(0);
    }
    unsigned char b = 0;
    if (read(rp[0], &b, 1) != 1) { fail(n, "child setup failed"); goto out; }
    char p[64], buf[32] = {0};
    snprintf(p, sizeof p, "/proc/%d/fd/%d", (int)c, (int)b);
    int fd = open(p, O_RDONLY);
    if (fd < 0) { fail(n, "open(%s): %s", p, strerror(errno)); goto out; }
    ssize_t r = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (r != 12 || memcmp(buf, "child-secret", 12)) { fail(n, "read %zd bytes '%s' (want child-secret)", r, buf); goto out; }
    snprintf(p, sizeof p, "/proc/%d/fd/%d", (int)c, 900);
    if (open(p, O_RDONLY) >= 0 || errno != ENOENT) { fail(n, "missing fd: errno %d (want ENOENT)", errno); goto out; }
    snprintf(p, sizeof p, "/proc/%d/fd/%d", 999999, (int)b);
    if (open(p, O_RDONLY) >= 0 || errno != ENOENT) { fail(n, "missing pid: errno %d (want ENOENT)", errno); goto out; }
    if (geteuid() == 0) {
        pid_t o = fork();
        if (o == 0) {
            setgid(2000); setuid(2000);
            snprintf(p, sizeof p, "/proc/%d/fd/%d", (int)c, (int)b);
            int f = open(p, O_RDONLY);
            _exit(f < 0 && errno == EACCES ? 0 : 1);
        }
        int st = 0; waitpid(o, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "other uid did not get EACCES"); goto out; }
    }
    pass(n);
out:
    close(ap[1]);
    waitpid(c, NULL, 0);
}

/* open("/proc/self/fd/N") of a pipe end is a new description on the same
 * pipe; the end follows the access mode, whichever end N was. */
static void fd_reopen_pipe(void) {
    const char *n = "fd_reopen_pipe";
    int pp[2];
    if (pipe(pp)) { fail(n, "pipe"); return; }
    char p[64], buf[16] = {0};
    snprintf(p, sizeof p, "/proc/self/fd/%d", pp[1]);
    int rd = open(p, O_RDONLY);
    if (rd < 0) { fail(n, "open(%s, O_RDONLY): %s", p, strerror(errno)); goto out; }
    if (write(pp[1], "hello", 5) != 5) { fail(n, "write"); close(rd); goto out; }
    ssize_t r = read(rd, buf, sizeof buf - 1);
    close(rd);
    if (r != 5 || memcmp(buf, "hello", 5)) { fail(n, "read %zd '%s' (want hello)", r, buf); goto out; }
    snprintf(p, sizeof p, "/proc/self/fd/%d", pp[0]);
    int wr = open(p, O_WRONLY);
    if (wr < 0) { fail(n, "open(%s, O_WRONLY): %s", p, strerror(errno)); goto out; }
    if (write(wr, "back", 4) != 4) { fail(n, "write via reopened write end"); close(wr); goto out; }
    close(wr);
    memset(buf, 0, sizeof buf);
    r = read(pp[0], buf, sizeof buf - 1);
    if (r != 4 || memcmp(buf, "back", 4)) { fail(n, "read %zd '%s' (want back)", r, buf); goto out; }
    pass(n);
out:
    close(pp[0]); close(pp[1]);
}

/* A file on a mounted filesystem is reopened by path with a fresh offset. */
static void fd_reopen_mounted(void) {
    const char *n = "fd_reopen_mounted";
    const char *f = "/bin/.proctest-reopen";
    int fd = open(f, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0) { skip(n, "(cannot create test file)"); return; }
    char p[64], buf[16] = {0};
    if (write(fd, "mounted-data", 12) != 12) { fail(n, "write"); goto out; }
    snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    int r2 = open(p, O_RDONLY);
    if (r2 < 0) { fail(n, "open(%s): %s", p, strerror(errno)); goto out; }
    ssize_t r = read(r2, buf, sizeof buf - 1);
    close(r2);
    if (r != 12 || memcmp(buf, "mounted-data", 12)) { fail(n, "read %zd '%s' (want mounted-data)", r, buf); goto out; }
    pass(n);
out:
    close(fd);
    unlink(f);
}

#ifndef PROCTEST_COLD
#define PROCTEST_COLD "/bin/proctest-cold.bin"   /* staged by mkfs-f2fs-populated.py */
#endif
/* First touch of a file nothing has read this boot is a MAJOR fault. Once
 * per boot: a /tmp marker (tmpfs, empty at boot) stops a rerun failing. */
static void majflt_cold(void) {
    const char *n = "majflt_cold";
    int fd = open(PROCTEST_COLD, O_RDONLY);
    if (fd < 0) { skip(n, "(no cold file: not LeandrOS image)"); return; }
    int mk = open("/tmp/.proctest-cold-used", O_CREAT | O_EXCL | O_WRONLY, 0600);
    if (mk < 0) { close(fd); skip(n, "(cold file already read this boot)"); return; }
    close(mk);
    size_t len = 2 << 20;
    char *m = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) { fail(n, "mmap: %s", strerror(errno)); close(fd); return; }
    unsigned long min0, maj0, min1, maj1;
    stat_faults("/proc/self/stat", &min0, &maj0);
    unsigned long sum = 0;
    for (size_t i = 0; i < len; i += 4096) sum += (unsigned char)m[i];
    stat_faults("/proc/self/stat", &min1, &maj1);
    munmap(m, len); close(fd);
    if (sum == 0) { fail(n, "file reads as zeros"); return; }
    if (maj1 <= maj0) { fail(n, "cold mmap read: majflt %lu -> %lu (want an increase), minflt %lu -> %lu", maj0, maj1, min0, min1); return; }
    pass(n);
}

/* A vfork child that execs starts with its own fault counters, not its
 * parent's: dirty many pages first so the parent's minflt is large. */
static void vfork_exec_faults(const char *self) {
    const char *n = "vfork_exec_faults";
    size_t len = 32 << 20;
    char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) { fail(n, "mmap"); return; }
    for (size_t i = 0; i < len; i += 4096) m[i] = 1;   /* ~8192 minor faults */
    unsigned long pmin = 0, pmaj = 0;
    stat_faults("/proc/self/stat", &pmin, &pmaj);
    int pfd[2];
    if (pipe(pfd)) { fail(n, "pipe"); munmap(m, len); return; }
    fflush(stdout);
    pid_t c = vfork();
    if (c == 0) {
        dup2(pfd[1], 1);
        execl(self, self, "--print-faults", (char *)NULL);
        _exit(127);
    }
    close(pfd[1]);
    char buf[64] = {0};
    ssize_t r = read(pfd[0], buf, sizeof buf - 1);
    close(pfd[0]);
    int st = wait_for(c, 5000, 0);
    munmap(m, len);
    unsigned long cmin = 0, cmaj = 0;
    if (r <= 0 || sscanf(buf, "%lu %lu", &cmin, &cmaj) != 2 || st < 0) { fail(n, "child output '%s' st %#x", buf, st); return; }
    if (pmin < 8000) { fail(n, "parent minflt %lu: setup did not fault", pmin); return; }
    if (cmin >= pmin) { fail(n, "exec'd vfork child minflt %lu >= parent's %lu (inherited)", cmin, pmin); return; }
    pass(n);
}

/* aarch64 /proc/cpuinfo carries the Linux arm64 fields (podman's getCPUInfo
 * looks for "CPU architecture"). */
static void cpuinfo_arm64_fields(void) {
#ifdef __aarch64__
    static const char *want[] = { "processor", "BogoMIPS", "Features", "CPU implementer",
        "CPU architecture: 8", "CPU variant", "CPU part", "CPU revision" };
    char buf[4096];
    int fd = open("/proc/cpuinfo", O_RDONLY);
    ssize_t n = fd < 0 ? -1 : read(fd, buf, sizeof buf - 1);
    if (fd >= 0) close(fd);
    if (n <= 0) { fail("cpuinfo_arm64_fields", "read failed"); return; }
    buf[n] = 0;
    for (unsigned i = 0; i < sizeof want / sizeof *want; i++)
        if (!strstr(buf, want[i])) { fail("cpuinfo_arm64_fields", "missing %s", want[i]); return; }
    pass("cpuinfo_arm64_fields");
#endif
}


/* ── flatpak/ostree/bwrap procfs + tmpfile contract (lane flatfs) ───────────── */

/* `s` is a lowercase 8-4-4-4-12 UUID plus the newline Linux appends. */
static int uuid_ok(const char *s, ssize_t n) {
    if (n != 37 || s[36] != '\n') return 0;
    for (int i = 0; i < 36; i++) {
        if (i == 8 || i == 13 || i == 18 || i == 23) { if (s[i] != '-') return 0; }
        else if (!((s[i] >= '0' && s[i] <= '9') || (s[i] >= 'a' && s[i] <= 'f'))) return 0;
    }
    return 1;
}

static ssize_t slurp(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, cap);
    close(fd);
    return n;
}

static void random_uuid_files(void) {
    char a[64], b[64], u1[64], u2[64];
    ssize_t na = slurp("/proc/sys/kernel/random/boot_id", a, sizeof a);
    if (na < 0) { fail("boot_id", "open: %s", strerror(errno)); return; }
    ssize_t nb = slurp("/proc/sys/kernel/random/boot_id", b, sizeof b);
    if (!uuid_ok(a, na)) { fail("boot_id_format", "bad content (%zd bytes)", na); return; }
    if (nb != na || memcmp(a, b, na)) { fail("boot_id_stable", "two reads differ"); return; }
    struct stat st;
    if (stat("/proc/sys/kernel/random/boot_id", &st) || !S_ISREG(st.st_mode)) { fail("boot_id_stat", "not a regular file"); return; }
    pass("boot_id");
    ssize_t n1 = slurp("/proc/sys/kernel/random/uuid", u1, sizeof u1);
    ssize_t n2 = slurp("/proc/sys/kernel/random/uuid", u2, sizeof u2);
    if (!uuid_ok(u1, n1) || !uuid_ok(u2, n2)) { fail("random_uuid_format", "bad content (%zd, %zd)", n1, n2); return; }
    if (n1 == n2 && !memcmp(u1, u2, n1)) { fail("random_uuid_fresh", "two reads equal"); return; }
    pass("random_uuid");
}

/* /proc/<pid>/ns is a directory: bwrap opens it and openat()s each link. */
static int ns_dir_check(const char *dir, const char *what) {
    struct stat st;
    if (stat(dir, &st)) { fail(what, "stat %s: %s", dir, strerror(errno)); return 0; }
    if (!S_ISDIR(st.st_mode)) { fail(what, "%s is not a directory", dir); return 0; }
    DIR *d = opendir(dir);
    if (!d) { fail(what, "opendir %s: %s", dir, strerror(errno)); return 0; }
    static const char *want[] = { "user", "mnt", "pid", "net", "uts", "ipc", "cgroup" };
    int seen[7] = {0}, bad = 0;
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        int k = -1;
        for (int i = 0; i < 7; i++) if (!strcmp(e->d_name, want[i])) k = i;
        if (k >= 0) seen[k] = 1;
        else if (!strcmp(e->d_name, "pid_for_children")) continue;
        else if (!strcmp(e->d_name, "time") || !strcmp(e->d_name, "time_for_children")) continue;
        else bad = 1;
    }
    closedir(d);
    for (int i = 0; i < 7; i++) if (!seen[i]) { fail(what, "readdir lacks %s", want[i]); return 0; }
    if (bad) { fail(what, "readdir lists an unknown entry"); return 0; }
    int fd = open(dir, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) { fail(what, "open(O_PATH|O_DIRECTORY): %s", strerror(errno)); return 0; }
    int lfd = openat(fd, "user", O_RDONLY | O_CLOEXEC);
    if (lfd < 0) { fail(what, "openat(fd, user): %s", strerror(errno)); close(fd); return 0; }
    struct stat ls;
    if (fstat(lfd, &ls)) { fail(what, "fstat(user): %s", strerror(errno)); close(lfd); close(fd); return 0; }
    close(lfd);
    char tgt[64];
    ssize_t n = readlinkat(fd, "mnt", tgt, sizeof tgt - 1);
    close(fd);
    if (n < 5 || strncmp(tgt, "mnt:[", 5)) { fail(what, "readlinkat(mnt) = %zd", n); return 0; }
    return 1;
}

static void proc_ns_dir(void) {
    char p[64];
    snprintf(p, sizeof p, "/proc/%d/ns", (int)getpid());
    if (ns_dir_check("/proc/self/ns", "proc_self_ns_dir") && ns_dir_check(p, "proc_pid_ns_dir")) pass("proc_ns_dir");
}

/* ---- /proc/<pid>/{wchan,syscall} and the per-pid path trace knob ---- */
static int pt_slurp(const char *path, char *buf, size_t n) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t r = read(fd, buf, n - 1);
    close(fd);
    if (r < 0) return -1;
    buf[r] = 0;
    return (int)r;
}

/* Read `wpath` until it is (or is not) the running value "0" (<= 3 s). */
static int wait_state(const char *wpath, int want_blocked, char *out, size_t n) {
    out[0] = 0;
    for (int i = 0; i < 300; i++) {
        if (pt_slurp(wpath, out, n) > 0) {
            int zero = !strcmp(out, "0") || !strcmp(out, "0\n");
            if (want_blocked ? !zero : zero) return 1;
        }
        usleep(10000);
    }
    return 0;
}

static void wchan_syscall(void) {
    int p[2];
    if (pipe(p)) { fail("wchan_blocked", "pipe: %s", strerror(errno)); return; }
    pid_t c = fork();
    if (c == 0) {
        char b;
        close(p[1]);
        (void)!read(p[0], &b, 1);
        _exit(0);
    }
    close(p[0]);
    char wp[64], sp[64], twp[80], tsp[80], a[256], t[256], l[256] = "";
    snprintf(wp, sizeof wp, "/proc/%d/wchan", (int)c);
    snprintf(sp, sizeof sp, "/proc/%d/syscall", (int)c);
    snprintf(twp, sizeof twp, "/proc/%d/task/%d/wchan", (int)c, (int)c);
    snprintf(tsp, sizeof tsp, "/proc/%d/task/%d/syscall", (int)c, (int)c);
    if (!wait_state(wp, 1, a, sizeof a)) fail("wchan_blocked", "child blocked in read(pipe): wchan stayed 0 or unreadable: '%s'", a);
    else {
        int ok = pt_slurp(twp, t, sizeof t) > 0 && strcmp(t, "0") && strcmp(t, "0\n");
        for (char *q = a; *q; q++) if (*q == '\n') *q = 0;
        if (ok && strlen(a) >= 2 && !strchr(a, ' ')) pass("wchan_blocked");
        else fail("wchan_blocked", "wchan '%s', task/<tid>/wchan '%s'", a, ok ? t : "0");
    }
    char want[24];
    snprintf(want, sizeof want, "%d 0x%x ", (int)SYS_read, p[0]);
    t[0] = 0;
    if (pt_slurp(sp, l, sizeof l) > 0 && !strncmp(l, want, strlen(want))) {
        unsigned long long sp_v = 0, pc_v = 0, ar[6]; int nr;
        int n = sscanf(l, "%d %llx %llx %llx %llx %llx %llx %llx %llx", &nr, &ar[0], &ar[1], &ar[2], &ar[3], &ar[4], &ar[5], &sp_v, &pc_v);
        if (n == 9 && sp_v && pc_v && ar[2] == 1 && pt_slurp(tsp, t, sizeof t) > 0 && !strncmp(t, want, strlen(want))) pass("syscall_blocked");
        else fail("syscall_blocked", "format '%s' (n=%d) task line '%s'", l, n, t);
    } else fail("syscall_blocked", "want prefix '%s', got '%s'", want, l);
    (void)!write(p[1], "x", 1);
    wait_for(c, 3000, 0);
    close(p[1]);

    /* A busy child is running: syscall "running", wchan 0. */
    c = fork();
    if (c == 0) { for (;;) __asm__ volatile("" ::: "memory"); }
    snprintf(wp, sizeof wp, "/proc/%d/wchan", (int)c);
    snprintf(sp, sizeof sp, "/proc/%d/syscall", (int)c);
    usleep(50000);
    char w2[64] = "";
    l[0] = 0;
    int okw = pt_slurp(wp, w2, sizeof w2) > 0 && (!strcmp(w2, "0") || !strcmp(w2, "0\n"));
    int oks = pt_slurp(sp, l, sizeof l) > 0 && !strcmp(l, "running\n");
    if (okw && oks) pass("wchan_syscall_running");
    else fail("wchan_syscall_running", "wchan '%s' syscall '%s'", w2, l);
    kill(c, SIGKILL);
    wait_for(c, 3000, 0);
}

static void syscall_path_trace(void) {
    const char *knob = "/proc/syscall_trace_pid";
    const char *marker = "/tmp/proctest-sctrace-marker-7f3a";
    char b[32], pidtxt[16];
    int fd = open(knob, O_RDWR);
    if (fd < 0) { fail("syscall_path_trace", "open %s: %s", knob, strerror(errno)); return; }
    snprintf(pidtxt, sizeof pidtxt, "%d", (int)getpid());
    if (write(fd, pidtxt, strlen(pidtxt)) < 0) { fail("syscall_path_trace", "write: %s", strerror(errno)); close(fd); return; }
    struct stat st;
    (void)stat(marker, &st);
    (void)!access(marker, F_OK);
    int fd2 = open(knob, O_RDONLY);
    ssize_t r = fd2 >= 0 ? read(fd2, b, sizeof b - 1) : -1;
    if (fd2 >= 0) close(fd2);
    b[r > 0 ? r : 0] = 0;
    int readback = atoi(b) == (int)getpid();
    (void)!write(fd, "0", 1);
    close(fd);
    (void)stat(marker, &st); /* off again: must not be logged */
    int kf = open("/proc/klog", O_RDONLY);
    int hits = 0;
    if (kf >= 0) {
        /* mapped and unmapped again: a 1 MiB static buffer would stay resident and make every later fork copy its page tables */
        const size_t bigsz = 1 << 20;
        char *big = mmap(NULL, bigsz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (big == MAP_FAILED) { close(kf); fail("syscall_path_trace", "mmap: %s", strerror(errno)); return; }
        size_t have = 0; ssize_t n;
        while (have < bigsz - 1 && (n = read(kf, big + have, bigsz - 1 - have)) > 0) have += n;
        big[have] = 0;
        close(kf);
        for (char *q = big; (q = strstr(q, "[SCTRACE]")); q++) {
            char *e = strchr(q, '\n');
            if (e) *e = 0;
            if (strstr(q, marker) && strstr(q, pidtxt)) hits++;
            if (!e) break;
            *e = '\n';
        }
        munmap(big, bigsz);
    }
    if (readback && hits == 2) pass("syscall_path_trace");
    else fail("syscall_path_trace", "readback %d, [SCTRACE] lines for the marker %d (want 2: stat + access, none after off)", readback, hits);
}

/* Kernel keyrings and listmount(2): quiet ENOSYS, as Linux without them. */
static void quiet_enosys(void) {
#ifdef __aarch64__
    const long keyctl = 219, listmount = 458;
#else
    const long keyctl = 250, listmount = 458;
#endif
    errno = 0;
    long r = syscall(keyctl, 0 /* KEYCTL_GET_KEYRING_ID */, -3, 0, 0, 0);
    if (r != -1 || errno != ENOSYS) { fail("keyctl_enosys", "r=%ld errno=%d", r, errno); return; }
    errno = 0;
    r = syscall(listmount, 0, 0, 0, 0);
    if (r != -1 || errno != ENOSYS) { fail("listmount_enosys", "r=%ld errno=%d", r, errno); return; }
    pass("keyctl_listmount_enosys");
}

/* O_TMPFILE + linkat via /proc/self/fd (ostree's glnx_link_tmpfile_at). Either
 * the filesystem refuses O_TMPFILE the way Linux does when unsupported (callers
 * fall back to a named temp file), or the fd must be linkable. A fd that opens
 * but cannot be linked was the "linkat: ENOENT" of `flatpak remote-add`. */
static void tmpfile_link(const char *dir) {
    char name[96];
    snprintf(name, sizeof name, "tmpfile_link %s", dir);
    int fd = open(dir, O_TMPFILE | O_RDWR | O_CLOEXEC, 0600);
    if (fd < 0) {
        if (errno == EOPNOTSUPP || errno == EISDIR || errno == ENOSYS) { pass(name); return; }
        fail(name, "open(O_TMPFILE): %s", strerror(errno));
        return;
    }
    static const char data[] = "tmpfile-data";
    if (write(fd, data, sizeof data - 1) != (ssize_t)sizeof data - 1) { fail(name, "write: %s", strerror(errno)); close(fd); return; }
    char src[48], dst[PATH_MAX];
    snprintf(src, sizeof src, "/proc/self/fd/%d", fd);
    snprintf(dst, sizeof dst, "%s/.tmpfile-link-%d", dir, (int)getpid());
    unlink(dst);
    if (linkat(AT_FDCWD, src, AT_FDCWD, dst, AT_SYMLINK_FOLLOW) != 0) {
        fail(name, "linkat(%s): %s", src, strerror(errno));
        close(fd);
        return;
    }
    char back[32] = {0};
    ssize_t n = slurp(dst, back, sizeof back);
    unlink(dst);
    close(fd);
    if (n != (ssize_t)sizeof data - 1 || memcmp(back, data, n)) { fail(name, "linked file reads %zd bytes", n); return; }
    pass(name);
}

/* ---- procfs on synth (lane procfs): task/ dirs, zombies, "(deleted)", stable inodes, seq reads ---- */

static volatile int td_tid;
static volatile int td_stop;
static void *td_thread(void *a) {
    (void)a;
    td_tid = (int)syscall(SYS_gettid);
    while (!td_stop) usleep(2000);
    return NULL;
}

/* A thread with a directory of its own. */
static void *tl_thread(void *a) {
    if (unshare(CLONE_FS) || chdir((const char *)a)) { td_tid = -1; return NULL; }
    return td_thread(NULL);
}

static int dir_has_num(const char *dir, int want) {
    DIR *d = opendir(dir);
    if (!d) return -1;
    struct dirent *e;
    int found = 0;
    while ((e = readdir(d))) if (e->d_name[0] != '.' && atoi(e->d_name) == want) found = 1;
    closedir(d);
    return found;
}

/* dead pid: every /proc/<dead> path is ENOENT and the pid is absent from /proc (claim is syntactic). */
static void dead_pid(void) {
    const char *n = "dead_pid";
    pid_t c = fork();
    if (c < 0) { fail(n, "fork"); return; }
    if (c == 0) _exit(0);
    int stt;
    if (waitpid(c, &stt, 0) != c) { fail(n, "waitpid"); return; }
    char p[128];
    struct stat st;
    snprintf(p, sizeof p, "/proc/%d", (int)c);
    if (!stat(p, &st) || errno != ENOENT) { fail(n, "stat %s errno %d", p, errno); return; }
    if (open(p, O_RDONLY) >= 0 || errno != ENOENT) { fail(n, "open %s errno %d", p, errno); return; }
    if (open(p, O_RDONLY | O_DIRECTORY) >= 0 || errno != ENOENT) { fail(n, "open dir %s errno %d", p, errno); return; }
    if (dir_has_num("/proc", (int)c) != 0) { fail(n, "/proc listing has dead pid %d", (int)c); return; }
    snprintf(p, sizeof p, "/proc/%d/status", (int)c);
    if (!stat(p, &st) || errno != ENOENT) { fail(n, "stat %s errno %d", p, errno); return; }
    snprintf(p, sizeof p, "/proc/%d/task", (int)c);
    if (!stat(p, &st) || errno != ENOENT) { fail(n, "stat %s errno %d", p, errno); return; }
    pthread_t th;
    td_tid = 0; td_stop = 0;
    if (pthread_create(&th, NULL, td_thread, NULL)) { fail(n, "pthread_create"); return; }
    for (int i = 0; i < 500 && !td_tid; i++) usleep(2000);
    int tid = td_tid;
    td_stop = 1;
    pthread_join(th, NULL);
    snprintf(p, sizeof p, "/proc/self/task/%d", tid);
    int gone = 0;
    for (int i = 0; i < 500; i++) { if (stat(p, &st) && errno == ENOENT) { gone = 1; break; } usleep(2000); }
    if (!gone) { fail(n, "dead tid %d still stat-able", tid); return; }
    if (open(p, O_RDONLY) >= 0 || errno != ENOENT) { fail(n, "open %s errno %d", p, errno); return; }
    pass(n);
}

/* A pid that did not exist when /proc/<pid> was opened exists as soon as a process gets it: the miss is not remembered. */
static void pid_miss_then_live(void) {
    const char *n = "pid_miss_then_live";
    char p[64];
    pid_t c = fork();
    if (c == 0) _exit(0);
    if (c < 0 || waitpid(c, NULL, 0) != c) { fail(n, "fork: %s", strerror(errno)); return; }
    int tried = 0;
    for (int round = 0; round < 20; round++) {
        enum { AHEAD = 6 };
        char missed[AHEAD + 1] = {0};
        for (int i = 1; i <= AHEAD; i++) {
            snprintf(p, sizeof p, "/proc/%d", (int)c + i);
            int f = open(p, O_RDONLY | O_DIRECTORY);
            if (f >= 0) close(f); else if (errno == ENOENT) missed[i] = 1;
            snprintf(p, sizeof p, "/proc/%d/status", (int)c + i);
            f = open(p, O_RDONLY);
            if (f >= 0) { close(f); missed[i] = 0; }
        }
        pid_t base = c;
        fflush(stdout);
        c = fork();
        if (c == 0) { pause(); _exit(0); }
        if (c < 0) { fail(n, "fork: %s", strerror(errno)); return; }
        int d = (int)c - (int)base, bad = 0;
        if (d >= 1 && d <= AHEAD && missed[d]) {
            tried++;
            static const char *const f[] = { "", "/status", "/task", "/comm" };
            for (unsigned i = 0; i < 4 && !bad; i++) {
                snprintf(p, sizeof p, "/proc/%d%s", (int)c, f[i]);
                int fd = open(p, O_RDONLY);
                if (fd < 0) { bad = errno; break; }
                close(fd);
            }
        }
        kill(c, SIGKILL);
        waitpid(c, NULL, 0);
        if (bad) { fail(n, "open %s of a new process: %s", p, strerror(bad)); return; }
    }
    if (!tried) { skip(n, "(no process got a pid that was looked up before)"); return; }
    pass(n);
}

/* /proc/<pid>/task: lists every live thread, is a directory, exited threads vanish. */
/* The links and folders of /proc/<pid>/task/<tid> are that thread's: cwd, root, exe, ns, fd, fdinfo. The files that are set
 * with the rights of the opener work there and below thread-self too. */
static void task_links(void) {
    const char *n = "task_links";
    pthread_t th;
    char d[64], p[128], a[512], b[512], here[512];
    struct stat st, want;
    ssize_t l, k;
    int f = -1, t = 0;
    td_tid = 0; td_stop = 0;
    if (!getcwd(here, sizeof here) || chdir("/") || pthread_create(&th, NULL, tl_thread, "/proc/self")) { fail(n, "start: %s", strerror(errno)); return; }
    for (int i = 0; i < 500 && !td_tid; i++) usleep(2000);
    if (td_tid <= 0) { td_stop = 1; pthread_join(th, NULL); fail(n, "unshare or chdir in the thread"); return; }
    for (int i = 0; i < 2; i++) {
        snprintf(d, sizeof d, i ? "/proc/%d/task/%d" : "/proc/self/task/%d", i ? (int)getpid() : td_tid, td_tid);
        t = 10 * i + 1;
        snprintf(p, sizeof p, "%s/cwd", d);
        snprintf(b, sizeof b, "/proc/%d", (int)getpid());
        if ((l = readlink(p, a, sizeof a - 1)) < 0 || (a[l] = 0, strcmp(a, b))) goto bad;
        t++;
        if (stat(p, &st) || stat(b, &want) || st.st_ino != want.st_ino || lstat(p, &st) || !S_ISLNK(st.st_mode)) goto bad;
        t++;
        snprintf(p, sizeof p, "%s/cwd/stat", d);
        if ((f = open(p, O_RDONLY)) < 0 || close(f)) goto bad;
        t++;
        static const char *const same[] = { "exe", "root", "ns/net", "ns/user" };
        for (int j = 0; j < 4; j++) {
            snprintf(p, sizeof p, "%s/%s", d, same[j]);
            l = readlink(p, a, sizeof a);
            snprintf(p, sizeof p, "/proc/self/%s", same[j]);
            k = readlink(p, b, sizeof b);
            if (l <= 0 || l != k || memcmp(a, b, l)) goto bad;
        }
        t++;
        if ((f = open("/dev/null", O_RDONLY)) < 0) goto bad;
        snprintf(p, sizeof p, "%s/fd", d);
        int in = dir_has_num(p, f);
        snprintf(p, sizeof p, "%s/fd/%d", d, f);
        l = readlink(p, a, sizeof a);
        snprintf(p, sizeof p, "%s/fdinfo/%d", d, f);
        k = pt_slurp(p, b, sizeof b);
        close(f);
        if (in != 1 || l != 9 || memcmp(a, "/dev/null", 9) || k <= 0 || !strstr(b, "flags:")) goto bad;
        t++;
        snprintf(p, sizeof p, "%s/ns", d);
        DIR *nd = opendir(p);
        if (!nd) goto bad;
        closedir(nd);
        t++;
        /* The modes of the folders, by name and by descriptor. */
        static const struct { const char *f; unsigned m; } fo[] = { { "fd", 0500 }, { "fdinfo", 0555 }, { "ns", 0511 } };
        const char *const at[] = { d, "/proc/self", "/proc/thread-self" };
        for (int j = 0; j < 9; j++) {
            snprintf(p, sizeof p, "%s/%s", at[j / 3], fo[j % 3].f);
            if (stat(p, &st) || (st.st_mode & 07777) != fo[j % 3].m || !S_ISDIR(st.st_mode)) goto bad;
            if ((f = open(p, O_RDONLY)) < 0) goto bad;
            k = fstat(f, &want);
            close(f);
            if (k || want.st_mode != st.st_mode || want.st_ino != st.st_ino) goto bad;
        }
        t++;
        snprintf(p, sizeof p, "%s/oom_score_adj", i ? d : "/proc/thread-self");
        if (pt_slurp(p, a, sizeof a) <= 0 || (f = open(p, O_WRONLY)) < 0) goto bad;
        k = write(f, a, strlen(a));
        close(f);
        if (k != (ssize_t)strlen(a) || pt_slurp(p, b, sizeof b) <= 0 || strcmp(a, b)) goto bad;
        t++;
        snprintf(p, sizeof p, "%s/setgroups", d);
        if (pt_slurp(p, a, sizeof a) <= 0 || (strcmp(a, "allow\n") && strcmp(a, "deny\n"))) goto bad;
    }
    /* The folder a process went to by /proc/self is its own, also for its child. */
    t = 20;
    snprintf(p, sizeof p, "child");
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        if (chdir("/proc/self")) _exit(1);
        snprintf(b, sizeof b, "/proc/%d", (int)getpid());
        pid_t g = fork();
        if (g == 0) _exit(!getcwd(a, sizeof a) || strcmp(a, b) || stat(".", &st) || stat(b, &want) || st.st_ino != want.st_ino);
        int s = -1;
        waitpid(g, &s, 0);
        _exit(s ? 2 : 0);
    }
    int cs = -1;
    waitpid(c, &cs, 0);
    if (cs) goto bad;
    /* A thread of another process is not there. */
    t = 30;
    snprintf(p, sizeof p, "/proc/1/task/%d/cwd", td_tid);
    if (readlink(p, a, sizeof a) >= 0 || errno != ENOENT) goto bad;
    td_stop = 1;
    pthread_join(th, NULL);
    if (chdir(here)) { fail(n, "back to %s", here); return; }
    pass(n);
    return;
bad:
    fail(n, "step %d: %s: %s", t, p, strerror(errno));
    td_stop = 1;
    pthread_join(th, NULL);
    if (chdir(here)) printf("%s: can't go back to %s\n", n, here);
}

static void task_dir(void) {
    const char *n = "task_dir";
    pthread_t th;
    td_tid = 0; td_stop = 0;
    if (pthread_create(&th, NULL, td_thread, NULL)) { fail(n, "pthread_create"); return; }
    for (int i = 0; i < 500 && !td_tid; i++) usleep(2000);
    int me = (int)getpid(), tid = td_tid;
    char p[128], c[64], s[2048], want[32];
    struct stat st;
    snprintf(p, sizeof p, "/proc/%d/task", me);
    int a = dir_has_num(p, me), b = dir_has_num(p, tid);
    if (a != 1 || b != 1) { fail(n, "%s lists leader %d thread %d (want 1 1)", p, a, b); goto out; }
    snprintf(p, sizeof p, "/proc/self/task/%d", tid);
    if (stat(p, &st) || !S_ISDIR(st.st_mode)) { fail(n, "stat %s: %s", p, strerror(errno)); goto out; }
    snprintf(p, sizeof p, "/proc/%d/task/%d/comm", me, tid);
    if (pt_slurp(p, c, sizeof c) <= 0) { fail(n, "read %s: %s", p, strerror(errno)); goto out; }
    snprintf(p, sizeof p, "/proc/%d/task/%d/status", me, tid);
    snprintf(want, sizeof want, "Pid:\t%d", tid);
    if (pt_slurp(p, s, sizeof s) <= 0 || !strstr(s, want)) { fail(n, "task/%d/status has no '%s'", tid, want); goto out; }
    /* Every file of a thread directory answers below /proc/self too, also with stat and by a relative open. */
    static const char *tf[] = { "stat", "status", "statm", "comm", "maps", "smaps", "smaps_rollup", "environ", "limits", "cgroup",
        "mountinfo", "mounts", "wchan", "cmdline" };
    for (unsigned i = 0; i < sizeof tf / sizeof *tf; i++) {
        snprintf(p, sizeof p, "/proc/self/task/%d/%s", tid, tf[i]);
        if (stat(p, &st) || !S_ISREG(st.st_mode)) { fail(n, "stat %s: %s", p, strerror(errno)); goto out; }
        int f = open(p, O_RDONLY);
        if (f < 0) { fail(n, "open %s: %s", p, strerror(errno)); goto out; }
        ssize_t r = read(f, s, sizeof s - 1);
        close(f);
        if (r < 0) { fail(n, "read %s: %s", p, strerror(errno)); goto out; }
        if (i == 1) { s[r] = 0; if (!strstr(s, want)) { fail(n, "%s has no '%s'", p, want); goto out; } }
    }
    snprintf(p, sizeof p, "/proc/self/task/%d", tid);
    int td = open(p, O_RDONLY | O_DIRECTORY), rf = td >= 0 ? openat(td, "stat", O_RDONLY) : -1;
    if (rf < 0) { fail(n, "openat(%s, stat): %s", p, strerror(errno)); if (td >= 0) close(td); goto out; }
    close(rf); close(td);
    snprintf(p, sizeof p, "/proc/self/task/%d/no_such_file", tid);
    if (stat(p, &st) == 0 || errno != ENOENT) { fail(n, "stat %s: %s (want ENOENT)", p, strerror(errno)); goto out; }
    td_stop = 1;
    pthread_join(th, NULL);
    snprintf(p, sizeof p, "/proc/self/task/%d", tid);
    int gone = 0;
    for (int i = 0; i < 500; i++) { if (stat(p, &st) && errno == ENOENT) { gone = 1; break; } usleep(2000); }
    snprintf(p, sizeof p, "/proc/%d/task", me);
    if (!gone || dir_has_num(p, tid) != 0) { fail(n, "joined thread %d still visible (stat gone=%d)", tid, gone); return; }
    pass(n);
    return;
out:
    td_stop = 1;
    pthread_join(th, NULL);
}

/* A zombie keeps its name: the program's, one that prctl set, and the leader's when another thread ended last or a signal did. */
static void *zn_last(void *a) { usleep(50000); _exit(0); return a; }
static void zombie_name(void) {
    const char *n = "zombie_name";
    char self[32], p[64], b[2048], want[48];
    if (proc_get("/proc/self/comm", self, sizeof self) < 0) { fail(n, "own comm"); return; }
    self[strcspn(self, "\n")] = 0;
    for (int k = 0; k < 4; k++) {
        pid_t c = fork();
        if (c == 0) {
            if (k) prctl(PR_SET_NAME, "zombie-name");
            if (k == 2) { pthread_t t; pthread_create(&t, NULL, zn_last, NULL); pthread_exit(NULL); }
            if (k == 3) kill(getpid(), SIGKILL);
            _exit(0);
        }
        siginfo_t si;
        if (c < 0 || waitid(P_PID, (id_t)c, &si, WEXITED | WNOWAIT)) { fail(n, "%s", strerror(errno)); return; }
        snprintf(p, sizeof p, "/proc/%d/status", (int)c);
        snprintf(want, sizeof want, "Name:\t%s\n", k ? "zombie-name" : self);
        ssize_t r = proc_get(p, b, sizeof b);
        waitpid(c, NULL, 0);
        if (r < 0 || strncmp(b, want, strlen(want))) { b[r < 0 ? 0 : strcspn(b, "\n")] = 0; fail(n, "case %d: '%s'", k, b); return; }
    }
    pass(n);
}

/* A zombie is visible as state Z (stat/status), has no cmdline/exe; reaped it is ENOENT. */
static void zombie(void) {
    const char *n = "zombie";
    pid_t c = fork();
    if (c < 0) { fail(n, "fork"); return; }
    if (c == 0) _exit(7);
    char p[96], b[2048], l[256];
    int ok = 0, st = 0;
    struct stat sb;
    ssize_t r;
    snprintf(p, sizeof p, "/proc/%d/stat", (int)c);
    b[0] = 0;
    for (int i = 0; i < 1000 && !ok; i++) {
        if (pt_slurp(p, b, sizeof b) > 0) {
            char *rp = strrchr(b, ')');
            if (rp && rp[1] == ' ' && rp[2] == 'Z') ok = 1;
        }
        if (!ok) usleep(2000);
    }
    if (!ok) { fail(n, "/proc/%d/stat never showed state Z: '%.60s'", (int)c, b); goto reap; }
    snprintf(p, sizeof p, "/proc/%d/status", (int)c);
    errno = 0;
    ssize_t sr = pt_slurp(p, b, sizeof b);
    if (sr <= 0 || !strstr(b, "State:\tZ")) { int e = errno; char st[64]; st[0] = 0; if (sr > 0) { const char *q = strstr(b, "State:"); snprintf(st, sizeof st, "%.20s", q ? q : "?"); for (char *c = st; *c; c++) if (*c == '\n') *c = '|'; } fail(n, "status lacks State:\\tZ (read %zd errno %d '%s')", sr, e, st); goto reap; }
    snprintf(p, sizeof p, "/proc/%d/cmdline", (int)c);
    int fd = open(p, O_RDONLY);
    if (fd < 0) { fail(n, "open cmdline of zombie: %s", strerror(errno)); goto reap; }
    r = read(fd, b, sizeof b);
    close(fd);
    if (r != 0) { fail(n, "zombie cmdline read %zd (want 0)", r); goto reap; }
    snprintf(p, sizeof p, "/proc/%d/exe", (int)c);
    if (readlink(p, l, sizeof l) >= 0 || errno != ENOENT) { fail(n, "zombie exe readlink errno %d (want ENOENT)", errno); goto reap; }
    if (dir_has_num("/proc", (int)c) != 1) { fail(n, "zombie missing from /proc listing"); goto reap; }
    if (waitpid(c, &st, 0) != c || !WIFEXITED(st) || WEXITSTATUS(st) != 7) { fail(n, "waitpid"); return; }
    snprintf(p, sizeof p, "/proc/%d", (int)c);
    if (!stat(p, &sb) || errno != ENOENT || dir_has_num("/proc", (int)c) != 0) { fail(n, "reaped %d still visible", (int)c); return; }
    snprintf(p, sizeof p, "/proc/%d/stat", (int)c);
    if (open(p, O_RDONLY) >= 0 || errno != ENOENT) { fail(n, "reaped stat open errno %d", errno); return; }
    pass(n);
    return;
reap:
    waitpid(c, NULL, 0);
}

/* An unlinked-but-open file: fd link ends in " (deleted)", stat through the link still reaches the inode. */
/* /proc/self/fd/N of an open directory names it, for the generated filesystems too: bwrap opens a bind source O_PATH and mounts
 * /proc/self/fd/N, and flatpak binds /sys/block into every sandbox. */
static void fd_link_dirs(void) {
    const char *n = "fd_link_dirs";
    static const char *const d[] = { "/sys", "/sys/block", "/sys/class", "/sys/class/net", "/sys/devices/system/cpu", "/proc/sys", "/proc/sys/kernel", "/dev" };
    for (unsigned i = 0; i < sizeof d / sizeof *d; i++) for (int k = 0; k < 2; k++) {
        int fd = open(d[i], (k ? O_PATH : O_RDONLY) | O_DIRECTORY);
        if (fd < 0) { fail(n, "open %s: %s", d[i], strerror(errno)); return; }
        char lp[40], l[256], want[PATH_MAX];
        snprintf(lp, sizeof lp, "/proc/self/fd/%d", fd);
        ssize_t r = readlink(lp, l, sizeof l - 1);
        int e = errno;
        /* /sys/block is a link to class/block here and a directory on Linux: the descriptor names what was opened. */
        if (!realpath(d[i], want)) { fail(n, "realpath %s: %s", d[i], strerror(errno)); close(fd); return; }
        struct stat a, b;
        int ok = fstat(fd, &a) == 0 && stat(lp, &b) == 0 && a.st_ino == b.st_ino && a.st_dev == b.st_dev;
        close(fd);
        if (r < 0) { fail(n, "readlink of %s: %s", d[i], strerror(e)); return; }
        l[r] = 0;
        if (strcmp(l, want)) { fail(n, "link '%s' want '%s'", l, want); return; }
        if (!ok) { fail(n, "%s: stat through the link differs from fstat", d[i]); return; }
    }
    pass(n);
}

static void deleted_fd(const char *dir) {
    char nm[64];
    snprintf(nm, sizeof nm, "deleted_fd[%s]", dir);
    char f[256], l[512], lp[64];
    snprintf(f, sizeof f, "%s/proctest-delfd.%d", dir, (int)getpid());
    int fd = open(f, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { fail(nm, "create %s: %s", f, strerror(errno)); return; }
    if (write(fd, "abc", 3) != 3) { fail(nm, "write"); close(fd); unlink(f); return; }
    if (unlink(f)) { fail(nm, "unlink"); close(fd); return; }
    snprintf(lp, sizeof lp, "/proc/self/fd/%d", fd);
    ssize_t r = readlink(lp, l, sizeof l - 1);
    if (r < 0) { fail(nm, "readlink: %s", strerror(errno)); close(fd); return; }
    l[r] = 0;
    char want[300];
    snprintf(want, sizeof want, "%s (deleted)", f);
    if (strcmp(l, want)) { fail(nm, "link '%s' want '%s'", l, want); close(fd); return; }
    struct stat a, b;
    if (fstat(fd, &a) || stat(lp, &b) || a.st_ino != b.st_ino || a.st_size != 3 || b.st_nlink != 0) {
        fail(nm, "stat via fd link: ino %lu/%lu size %ld nlink %lu", (unsigned long)a.st_ino, (unsigned long)b.st_ino, (long)b.st_size, (unsigned long)b.st_nlink);
        close(fd); return;
    }
    int fd2 = open(lp, O_RDONLY);
    char buf[8] = {0};
    if (fd2 < 0 || read(fd2, buf, 8) != 3 || memcmp(buf, "abc", 3)) { fail(nm, "reopen through the deleted link: %s", strerror(errno)); if (fd2 >= 0) close(fd2); close(fd); return; }
    close(fd2);
    /* Linux re-runs may_open on the inode: a reopen may ask a different access mode than the fd had, and O_TRUNC works. */
    int ro = open(lp, O_RDONLY);
    int rw = ro >= 0 ? open(lp, O_WRONLY) : -1;
    if (rw < 0 || write(rw, "Z", 1) != 1 || pread(fd, buf, 3, 0) != 3 || memcmp(buf, "Zbc", 3)) {
        fail(nm, "write reopen of the deleted file: %s", strerror(errno)); if (ro >= 0) close(ro); if (rw >= 0) close(rw); close(fd); return;
    }
    close(ro); close(rw);
    int tr = open(lp, O_WRONLY | O_TRUNC);
    if (tr < 0 || fstat(fd, &a) || a.st_size != 0 || a.st_nlink != 0) {
        fail(nm, "O_TRUNC reopen: %s size %ld", strerror(errno), (long)a.st_size); if (tr >= 0) close(tr); close(fd); return;
    }
    close(tr); close(fd);
    pass(nm);
}

/* A descriptor keeps its mount: a write or truncating reopen through /proc/self/fd/N of a file opened via a
 * read-only bind mount is EROFS even when the file is unlinked; a read-only reopen still works. */
static void fd_reopen_romount(const char *dir) {
    char nm[64];
    snprintf(nm, sizeof nm, "fd_reopen_romount[%s]", dir);
    char src[256], bnd[256], f[300], g[300], lp[64];
    snprintf(src, sizeof src, "%s/psl6ro.%d", dir, (int)getpid());
    snprintf(bnd, sizeof bnd, "%s/psl6rb.%d", dir, (int)getpid());
    snprintf(f, sizeof f, "%s/f", src);
    snprintf(g, sizeof g, "%s/f", bnd);
    if (mkdir(src, 0755) || mkdir(bnd, 0755)) { skip(nm, "(cannot make dirs)"); return; }
    int fd = -1, w = open(f, O_CREAT | O_WRONLY, 0644);
    if (w < 0 || write(w, "abc", 3) != 3) { skip(nm, "(cannot create file)"); goto out; }
    close(w);
    if (mount(src, bnd, NULL, MS_BIND, NULL) || mount(NULL, bnd, NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL)) {
        skip(nm, "(no ro bind mount)"); goto out;
    }
    fd = open(g, O_RDONLY);
    if (fd < 0) { fail(nm, "open via bind: %s", strerror(errno)); goto umnt; }
    if (unlink(f)) { fail(nm, "unlink: %s", strerror(errno)); goto umnt; }
    snprintf(lp, sizeof lp, "/proc/self/fd/%d", fd);
    int a = open(lp, O_RDWR), ae = errno;
    int b = open(lp, O_RDONLY | O_TRUNC), be = errno;
    if (a >= 0 || ae != EROFS) { fail(nm, "O_RDWR reopen via ro mount: fd %d %s (want EROFS)", a, strerror(ae)); if (a >= 0) close(a); }
    else if (b >= 0 || be != EROFS) { fail(nm, "O_TRUNC reopen via ro mount: fd %d %s (want EROFS)", b, strerror(be)); if (b >= 0) close(b); }
    else {
        char buf[8] = {0};
        int c = open(lp, O_RDONLY);
        if (c < 0 || read(c, buf, 8) != 3) fail(nm, "O_RDONLY reopen: %s", strerror(errno));
        else if (fchmod(c, 0600) == 0 || errno != EROFS) fail(nm, "fchmod on the reopened fd of a ro mount: %s (want EROFS)", strerror(errno));
        else pass(nm);
        if (c >= 0) close(c);
    }
umnt:
    if (fd >= 0) close(fd);
    umount(bnd);
out:
    unlink(f);
    rmdir(src); rmdir(bnd);
}

/* Inode numbers of /proc nodes do not change between lookups, and stat == fstat. */
static void proc_stable_ino(void) {
    const char *n = "proc_stable_ino";
    const char *paths[] = { "/proc", "/proc/self", "/proc/self/status", "/proc/self/task", "/proc/self/fd", "/proc/version" };
    for (unsigned i = 0; i < sizeof paths / sizeof *paths; i++) {
        struct stat a, b, c;
        if (stat(paths[i], &a) || stat(paths[i], &b)) { fail(n, "stat %s: %s", paths[i], strerror(errno)); return; }
        int fd = open(paths[i], O_RDONLY);
        if (fd < 0 || fstat(fd, &c)) { fail(n, "open/fstat %s: %s", paths[i], strerror(errno)); if (fd >= 0) close(fd); return; }
        close(fd);
        if (a.st_ino != b.st_ino || a.st_ino != c.st_ino) {
            fail(n, "%s ino %lu / %lu / fstat %lu", paths[i], (unsigned long)a.st_ino, (unsigned long)b.st_ino, (unsigned long)c.st_ino);
            return;
        }
    }
    struct stat x, y;
    char p[64];
    snprintf(p, sizeof p, "/proc/%d", (int)getpid());
    if (stat(p, &x) || stat("/proc/self", &y) || x.st_ino != y.st_ino) { fail(n, "/proc/<pid> and /proc/self differ in ino"); return; }
    pass(n);
}

/* seq-file reads: short reads, then lseek and re-read, reproduce one coherent stream. */
static void proc_seq_short(void) {
    const char *n = "proc_seq_short";
    char full[4096], part[4096], b[16];
    int fd = open("/proc/version", O_RDONLY);
    if (fd < 0) { fail(n, "open /proc/version"); return; }
    ssize_t t = read(fd, full, sizeof full);
    if (t <= 8) { fail(n, "full read %zd", t); close(fd); return; }
    if (lseek(fd, 0, SEEK_SET) != 0) { fail(n, "lseek 0"); close(fd); return; }
    ssize_t got = 0;
    for (;;) {
        ssize_t r = read(fd, part + got, 5);
        if (r < 0) { fail(n, "short read: %s", strerror(errno)); close(fd); return; }
        if (r == 0) break;
        got += r;
        if (got >= (ssize_t)sizeof part - 8) break;
    }
    if (got != t || memcmp(full, part, t)) { fail(n, "5-byte reads gave %zd bytes (want %zd) / differ", got, t); close(fd); return; }
    if (pread(fd, b, 4, 3) != 4 || memcmp(b, full + 3, 4)) { fail(n, "pread at offset 3"); close(fd); return; }
    if (lseek(fd, 2, SEEK_SET) != 2 || read(fd, b, 4) != 4 || memcmp(b, full + 2, 4)) { fail(n, "lseek 2 + read"); close(fd); return; }
    close(fd);
    pass(n);
}


/* procsyn7: open-time permission gates of /proc/<pid>/{environ,maps}, /proc/self through the walk. */
static void environ_fdpass(void) {
    const char *n = "environ_fdpass";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    setenv("PROCTEST_E", "1", 1);
    char path[64]; snprintf(path, sizeof path, "/proc/%d/environ", (int)getpid());
    int fd = open(path, O_RDONLY);
    if (fd < 0) { fail(n, "open %s: %s", path, strerror(errno)); return; }
    pid_t c = fork();
    if (c == 0) {
        char b[64];
        if (setgid(1000) || setuid(1000)) _exit(10);
        if (open("/proc/1/environ", O_RDONLY) >= 0 || errno != EACCES) _exit(11);
        ssize_t r = read(fd, b, sizeof b);   /* decided at open: still readable */
        _exit(r > 0 ? 0 : 12);
    }
    int st = 0; waitpid(c, &st, 0); close(fd);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x", st); return; }
    pass(n);
}

/* The files of /proc that take a write: each reads back what was set, wants the right to at the open, at the write and at an
 * open through /proc/self/fd, and is procfs for fstatfs. */
static ssize_t proc_get(const char *path, char *b, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t r = read(fd, b, cap - 1);
    close(fd);
    b[r > 0 ? r : 0] = 0;
    return r;
}
/* Settings of /proc/sys that have no effect: their value is accepted, another is EINVAL. And those that have one. */
static int st_put(const char *path, const char *v) {
    int fd = open(path, O_WRONLY);
    if (fd < 0) return errno;
    int e = write(fd, v, strlen(v)) == (ssize_t)strlen(v) ? 0 : errno;
    close(fd);
    return e;
}
static void sysctl_files(void) {
    const char *n = "sysctl_files";
    static const struct { const char *path, *val, *other; } f[] = {   /* other NULL: 0444 */
        { "/proc/sys/vm/swappiness", "60", "10" }, { "/proc/sys/vm/panic_on_oom", "0", "1" }, { "/proc/sys/vm/dirty_ratio", "20", "5" },
        { "/proc/sys/kernel/panic_on_oops", "1", "0" }, { "/proc/sys/kernel/keys/root_maxkeys", "1000000", "5" },
        { "/proc/sys/kernel/keys/root_maxbytes", "25000000", "5" }, { "/proc/sys/kernel/random/entropy_avail", "256", NULL },
        { "/proc/sys/kernel/random/poolsize", "256", NULL }, { "/proc/sys/net/ipv4/tcp_fin_timeout", "60", "30" },
        { "/proc/sys/net/ipv4/tcp_available_congestion_control", "reno cubic", NULL }, { "/proc/sys/net/ipv4/tcp_timestamps", "0", "1" },
        { "/proc/sys/net/core/rmem_default", "212992", "1" }, { "/proc/sys/kernel/seccomp/actions_avail", NULL, NULL },
    };
    char b[256];
    int bad = 0, root = geteuid() == 0;
    for (size_t i = 0; i < sizeof f / sizeof *f; i++) {
        struct stat st;
        if (stat(f[i].path, &st) || (st.st_mode & 07777) != (f[i].other ? 0644 : 0444)) { printf("  %s: mode %o\n", f[i].path, st.st_mode); bad++; }
        if (proc_get(f[i].path, b, sizeof b) <= 0 || b[strlen(b) - 1] != '\n') { printf("  %s: %s\n", f[i].path, strerror(errno)); bad++; continue; }
        b[strlen(b) - 1] = 0;
        if (f[i].val && strcmp(b, f[i].val)) { printf("  %s: '%s'\n", f[i].path, b); bad++; }
        if (!root) continue;
        int e = st_put(f[i].path, b);
        if (e != (f[i].other ? 0 : EACCES)) { printf("  %s: writing its value: %s\n", f[i].path, strerror(e)); bad++; }
        if (f[i].other && (e = st_put(f[i].path, f[i].other)) != EINVAL) { printf("  %s: writing '%s': %s\n", f[i].path, f[i].other, strerror(e)); bad++; }
    }
    if (root) {
        /* what `sysctl -w` and the kubelet set */
        static const struct { const char *path, *val, *no; } w[] = {
            { "/proc/sys/kernel/panic", "10", "x" }, { "/proc/sys/vm/overcommit_memory", "1", "2" },
            { "/proc/sys/net/ipv4/tcp_keepalive_time", "600", "40000" }, { "/proc/sys/net/ipv4/tcp_keepalive_intvl", "30", "-1" },
            { "/proc/sys/net/ipv4/tcp_keepalive_probes", "5", "128" }, { "/proc/sys/net/ipv4/tcp_congestion_control", "cubic", NULL },
        };
        enum { W = sizeof w / sizeof *w };
        char was[W][64];
        for (int i = 0; i < W; i++) {
            if (proc_get(w[i].path, was[i], sizeof was[i]) <= 0) { was[i][0] = 0; printf("  %s: %s\n", w[i].path, strerror(errno)); bad++; continue; }
            int e = st_put(w[i].path, w[i].val);
            if (e || proc_get(w[i].path, b, sizeof b) <= 0 || strncmp(b, w[i].val, strlen(w[i].val))) { printf("  %s: set to %s: %s, reads '%s'\n", w[i].path, w[i].val, strerror(e), b); bad++; }
            if (w[i].no && (e = st_put(w[i].path, w[i].no)) != EINVAL) { printf("  %s: writing '%s': %s\n", w[i].path, w[i].no, strerror(e)); bad++; }
        }
        int s = socket(AF_INET, SOCK_STREAM, 0), v[3] = { 0, 0, 0 }, own = 77;
        socklen_t l = sizeof(int);
        getsockopt(s, IPPROTO_TCP, TCP_KEEPIDLE, &v[0], &l); getsockopt(s, IPPROTO_TCP, TCP_KEEPINTVL, &v[1], &l); getsockopt(s, IPPROTO_TCP, TCP_KEEPCNT, &v[2], &l);
        if (v[0] != 600 || v[1] != 30 || v[2] != 5) { printf("  keepalive of a socket: %d %d %d\n", v[0], v[1], v[2]); bad++; }
        setsockopt(s, IPPROTO_TCP, TCP_KEEPIDLE, &own, sizeof own); getsockopt(s, IPPROTO_TCP, TCP_KEEPIDLE, &v[0], &l);
        if (v[0] != 77) { printf("  own keepalive time: %d\n", v[0]); bad++; }
        close(s);
        for (int i = 0; i < W; i++) if (was[i][0] && st_put(w[i].path, was[i])) { printf("  %s: not put back\n", w[i].path); bad++; }
    }
    if (bad) fail(n, "%d wrong", bad); else pass(n);
}

/* /sys: every file a disk's queue folder lists is there, once; USB devices have numbers of their own, the root hub is 1; the
 * registers of an SD card. */
static int sl_text(const char *dir, const char *f, char *b, size_t cap) {
    char p[300];
    snprintf(p, sizeof p, "%s/%s", dir, f);
    ssize_t r = proc_get(p, b, cap);
    if (r > 0 && b[r - 1] == '\n') b[r - 1] = 0;
    return r > 0 ? 0 : -1;
}
static void sys_listings(void) {
    const char *n = "sys_listings";
    int bad = 0, disks = 0;
    char p[300], b[128];
    DIR *d = opendir("/sys/class/block");
    for (struct dirent *e; d && (e = readdir(d));) {
        if (e->d_name[0] == '.') continue;
        snprintf(p, sizeof p, "/sys/class/block/%s/queue", e->d_name);
        DIR *q = opendir(p);
        if (!q) continue;
        char seen[32][40]; int k = 0, sizes = 0;
        for (struct dirent *f; (f = readdir(q));) {
            if (f->d_name[0] == '.') continue;
            for (int i = 0; i < k; i++) if (!strcmp(seen[i], f->d_name)) { printf("  %s lists %s twice\n", p, f->d_name); bad++; }
            if (k < 32) snprintf(seen[k++], sizeof seen[0], "%s", f->d_name);
            if (sl_text(p, f->d_name, b, sizeof b)) { printf("  %s/%s: %s\n", p, f->d_name, strerror(errno)); bad++; }
            sizes += !strcmp(f->d_name, "logical_block_size") || !strcmp(f->d_name, "physical_block_size");
        }
        closedir(q);
        if (sizes != 2) { printf("  %s: a block size is not listed\n", p); bad++; }
        disks++;
    }
    if (d) closedir(d);
    unsigned char nums[128][16] = { { 0 } };
    d = opendir("/sys/bus/usb/devices");
    for (struct dirent *e; d && (e = readdir(d));) {
        if (e->d_name[0] == '.' || strchr(e->d_name, ':')) continue;
        snprintf(p, sizeof p, "/sys/bus/usb/devices/%s", e->d_name);
        int bus = sl_text(p, "busnum", b, sizeof b) ? 0 : atoi(b), num = sl_text(p, "devnum", b, sizeof b) ? 0 : atoi(b);
        int hub = !strncmp(e->d_name, "usb", 3);
        if (bus < 1 || num < 1 || num > 127 || (hub != (num == 1))) { printf("  %s: bus %d device %d\n", p, bus, num); bad++; continue; }
        if (nums[num][bus / 8 % 16] >> bus % 8 & 1) { printf("  %s: a second device %d\n", p, num); bad++; }
        nums[num][bus / 8 % 16] |= 1 << bus % 8;
        if (hub && (sl_text(p, "idVendor", b, sizeof b) || strcmp(b, "1d6b") || sl_text(p, "bDeviceClass", b, sizeof b) || strcmp(b, "09") || sl_text(p, "maxchild", b, sizeof b) || atoi(b) < 1)) {
            printf("  %s: root hub: '%s'\n", p, b); bad++;
        }
    }
    if (d) closedir(d);
    d = opendir("/sys/bus/mmc/devices");
    for (struct dirent *e; d && (e = readdir(d));) {
        if (e->d_name[0] == '.') continue;
        snprintf(p, sizeof p, "/sys/bus/mmc/devices/%s", e->d_name);
        if (sl_text(p, "cid", b, sizeof b) || strspn(b, "0123456789abcdef") != 32 || sl_text(p, "type", b, sizeof b) || strcmp(b, "SD")) { printf("  %s: '%s'\n", p, b); bad++; }
        snprintf(p, sizeof p, "/sys/bus/mmc/devices/%s/block", e->d_name);
        if (access(p, F_OK)) { printf("  %s: %s\n", p, strerror(errno)); bad++; }
    }
    if (d) closedir(d); else { printf("  /sys/bus/mmc/devices: %s\n", strerror(errno)); bad++; }
    if (bad) fail(n, "%d wrong", bad); else if (!disks) skip(n, "no disk"); else pass(n);
}

/* A file without a write function: root may open it for writing, and a write is EINVAL below a process, EIO above. */
static void proc_write_errno(void) {
    const char *n = "proc_write_errno";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    static const struct { const char *path; int err; } f[] = {
        { "/proc/self/stat", EINVAL }, { "/proc/self/status", EINVAL }, { "/proc/self/maps", EINVAL }, { "/proc/self/environ", EINVAL },
        { "/proc/self/cmdline", EINVAL }, { "/proc/self/mountinfo", EINVAL }, { "/proc/thread-self/statm", EINVAL },
        { "/proc/version", EIO }, { "/proc/meminfo", EIO }, { "/proc/uptime", EIO }, { "/proc/filesystems", EIO },
    };
    int bad = 0;
    for (size_t i = 0; i < sizeof f / sizeof *f; i++) for (int m = O_WRONLY; m <= O_RDWR; m++) {
        int d = open(f[i].path, m);
        errno = 0;
        ssize_t r = write(d, "x", 1);
        if (d < 0 || r != -1 || errno != f[i].err) { printf("  %s (mode %d): write %zd, %s\n", f[i].path, m, r, strerror(errno)); bad++; }
        if (d >= 0) close(d);
    }
    if (open("/proc/sys/kernel/osrelease", O_WRONLY) >= 0 || errno != EACCES) { printf("  osrelease: open for writing: %s\n", strerror(errno)); bad++; }
    if (bad) fail(n, "%d wrong", bad); else pass(n);
}
static void proc_write_files(void) {
    const char *n = "proc_write_files";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    static const struct { const char *path, *bad; int own; } f[] = {
        { "/proc/self/comm", NULL, 1 },
        { "/proc/self/oom_score_adj", "x", 1 },
        { "/proc/sys/net/ipv4/ip_forward", "x", 0 },
        { "/proc/sys/user/max_net_namespaces", "x", 0 },
        { "/proc/sys/fs/inotify/max_user_watches", "x", 0 },
        { "/proc/sys/net/ipv6/dhcp6_duid", "x", 0 },
        { "/proc/syscall_trace_pid", "x", 0 },
        { "/proc/leandros_asfree", "x", 0 },
        { "/proc/leandros_timer", "x", 0 },
        { "/proc/sys/vm/drop_caches", "9", 0 },
    };
    enum { N = sizeof f / sizeof *f };
    int bad = 0, fds[N];
    for (int i = 0; i < N; i++) {
        char was[512], now[512], lp[40];
        struct statfs sf;
        if (proc_get(f[i].path, was, sizeof was) < 0) { printf("  %s: read: %s\n", f[i].path, strerror(errno)); bad++; }
        int r = open(f[i].path, O_RDONLY);
        errno = 0;
        if (r < 0 || write(r, "0", 1) != -1 || errno != EBADF) { printf("  %s: write to a read-only fd: %s\n", f[i].path, strerror(errno)); bad++; }
        if (r >= 0) close(r);
        int w = fds[i] = open(f[i].path, O_RDWR);
        if (w < 0) { printf("  %s: open for writing: %s\n", f[i].path, strerror(errno)); bad++; continue; }
        if (fstatfs(w, &sf) || sf.f_type != 0x9fa0) { printf("  %s: fstatfs type %lx\n", f[i].path, (unsigned long)sf.f_type); bad++; }
        errno = 0;
        if (f[i].bad && (write(w, f[i].bad, strlen(f[i].bad)) != -1 || errno != EINVAL)) { printf("  %s: took '%s' (%s)\n", f[i].path, f[i].bad, strerror(errno)); bad++; }
        if (i < 7) {    /* the others do not read as what was written */
            size_t l = strlen(was);
            snprintf(lp, sizeof lp, "/proc/self/fd/%d", w);
            int w2 = open(lp, O_WRONLY);
            if (write(w, was, l) != (ssize_t)l || (w2 >= 0 && write(w2, was, l) != (ssize_t)l) || proc_get(f[i].path, now, sizeof now) < 0 || strcmp(was, now)) {
                printf("  %s: wrote '%s', reads '%s' (%s)\n", f[i].path, was, now, strerror(errno)); bad++;
            }
            if (w2 >= 0) close(w2);
        }
    }
    int c1 = fds[N - 1];
    if (c1 >= 0 && write(c1, "1", 1) != 1) { printf("  drop_caches: %s\n", strerror(errno)); bad++; }
    /* a new value each, then the old one */
    int p = fork();
    if (p == 0) {
        char b[64];
        int c = open("/proc/self/comm", O_WRONLY), o = open("/proc/self/oom_score_adj", O_WRONLY);
        if (write(c, "newname\n", 8) != 8 || proc_get("/proc/self/comm", b, sizeof b) < 0 || strcmp(b, "newname\n")) _exit(1);
        if (write(o, "321", 3) != 3 || proc_get("/proc/self/oom_score_adj", b, sizeof b) < 0 || atoi(b) != 321) _exit(2);
        if (write(o, "1001", 4) != -1 || errno != EINVAL) _exit(3);
        _exit(0);
    }
    int st = 0; waitpid(p, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { printf("  comm, oom_score_adj: child st=%#x\n", st); bad++; }
    /* the file is about that process: once it is gone a write fails, whoever has the number now */
    int g[2]; char gp[48];
    if (pipe(g) == 0) {
        p = fork();
        if (p == 0) { char x; close(g[1]); read(g[0], &x, 1); _exit(0); }
        snprintf(gp, sizeof gp, "/proc/%d/oom_score_adj", p);
        int o = open(gp, O_WRONLY);
        close(g[0]); close(g[1]); waitpid(p, &st, 0);
        errno = 0;
        if (o < 0 || write(o, "100", 3) != -1 || errno != ESRCH) { printf("  oom_score_adj of a process that is gone: %s (want ESRCH)\n", strerror(errno)); bad++; }
        if (o >= 0) close(o);
    }
    /* without the right */
    p = fork();
    if (p == 0) {
        int e = 0;
        if (setgid(1000) || setuid(1000)) _exit(100);
        for (int i = 0; i < N; i++) {
            char lp[40];
            const char *path = !f[i].own ? f[i].path : i == 0 ? "/proc/1/comm" : "/proc/1/oom_score_adj";
            errno = 0;
            if (open(path, O_WRONLY) >= 0 || errno != EACCES) { printf("  %s: open as uid 1000: %s\n", path, strerror(errno)); e++; }
            if (f[i].own || fds[i] < 0) continue;
            errno = 0;
            if (write(fds[i], "0", 1) != -1 || (errno != EPERM && (errno != EACCES || !strncmp(path, "/proc/sys/", 10)))) { printf("  %s: write as uid 1000: %s\n", path, strerror(errno)); e++; }
            snprintf(lp, sizeof lp, "/proc/self/fd/%d", fds[i]);
            if (open(lp, O_WRONLY) >= 0) { printf("  %s: opened again as uid 1000\n", path); e++; }
        }
        fflush(stdout);
        _exit(e);
    }
    waitpid(p, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { printf("  uid 1000: child st=%#x\n", st); bad++; }
    for (int i = 0; i < N; i++) if (fds[i] >= 0) close(fds[i]);
    if (bad) fail(n, "%d wrong", bad); else pass(n);
}

/* Read records until one contains `mark`; its text in `b`. Numbers must grow by one from record to record. */
static int kmsg_find(int fd, const char *mark, char *b, size_t cap, char *why, size_t wl) {
    unsigned long long last = 0, seq; int have = 0;
    for (int k = 0; k < 2000000; k++) { /* the log may hold far more than 20000 records; its end is EAGAIN */
        ssize_t r = read(fd, b, cap - 1);
        if (r < 0 && errno == EPIPE) { have = 0; continue; }
        if (r < 0) { snprintf(why, wl, "read: %s before '%s'", strerror(errno), mark); return -1; }
        b[r] = 0;
        if (sscanf(b, "%*u,%llu,%*u,-;", &seq) != 1 || b[r - 1] != '\n') { snprintf(why, wl, "no record: %.60s", b); return -1; }
        if (have && seq != last + 1) { snprintf(why, wl, "number %llu after %llu", seq, last); return -1; }
        have = 1; last = seq;
        if (strstr(b, mark)) return 0;
    }
    snprintf(why, wl, "'%s' not found", mark);
    return -1;
}

static void kernel_log(void) {
    const char *n = "kernel_log";
    char b[8192], mark[64], line[128], why[160] = "";
    struct stat st;
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    if (stat("/dev/kmsg", &st) || !S_ISCHR(st.st_mode) || st.st_rdev != makedev(1, 11) || (st.st_mode & 07777) != 0644) { fail(n, "node /dev/kmsg mode %o", (unsigned)st.st_mode); return; }
    int fd = open("/dev/kmsg", O_RDWR | O_NONBLOCK);
    if (fd < 0) { fail(n, "open: %s", strerror(errno)); return; }
    /* a level, bytes that need an escape */
    snprintf(mark, sizeof mark, "proctest-%d-a", (int)getpid());
    if (lseek(fd, 0, SEEK_END) != 0) { fail(n, "SEEK_END: %s", strerror(errno)); goto out; }
    int l = snprintf(line, sizeof line, "<3>%s x\\y\tz\n", mark);
    if (write(fd, line, l) != l) { fail(n, "write: %s", strerror(errno)); goto out; }
    if (kmsg_find(fd, mark, b, sizeof b, why, sizeof why)) { fail(n, "%s", why); goto out; }
    if (atoi(b) != 11 || !strstr(b, " x\\x5cy\\x09z\n")) { fail(n, "record: %s", b); goto out; }
    /* a writev is one record; without a level it is user.warning */
    snprintf(mark, sizeof mark, "proctest-%d-b", (int)getpid());
    struct iovec v[3] = { { mark, strlen(mark) }, { " two", 4 }, { " three", 6 } };
    if (writev(fd, v, 3) != (ssize_t)strlen(mark) + 10) { fail(n, "writev: %s", strerror(errno)); goto out; }
    if (kmsg_find(fd, mark, b, sizeof b, why, sizeof why)) { fail(n, "%s", why); goto out; }
    if (atoi(b) != 12 || !strstr(b, "-b two three\n")) { fail(n, "writev record: %s", b); goto out; }
    /* limits */
    static char big[1025];
    memset(big, 'x', sizeof big);
    if (write(fd, big, sizeof big) != -1 || errno != EINVAL) { fail(n, "write of 1025: %s", strerror(errno)); goto out; }
    if (lseek(fd, 1, SEEK_SET) != -1 || errno != ESPIPE) { fail(n, "lseek 1: %s", strerror(errno)); goto out; }
    if (lseek(fd, 0, SEEK_CUR) != -1 || errno != EINVAL) { fail(n, "SEEK_CUR: %s", strerror(errno)); goto out; }
    if (lseek(fd, 0, SEEK_SET) != 0 || read(fd, b, 4) != -1 || errno != EINVAL) { fail(n, "short read: %s", strerror(errno)); goto out; }
    if (kmsg_find(fd, mark, b, sizeof b, why, sizeof why)) { fail(n, "from the start: %s", why); goto out; }
    /* poll and a blocking read wake for a new line */
    int bl = open("/dev/kmsg", O_RDONLY);
    if (bl < 0 || lseek(bl, 0, SEEK_END)) { fail(n, "second open: %s", strerror(errno)); goto out; }
    snprintf(mark, sizeof mark, "proctest-%d-c", (int)getpid());
    pid_t c = fork();
    if (c == 0) {
        usleep(200000); int w = open("/dev/kmsg", O_WRONLY);
        l = snprintf(line, sizeof line, "%s\n", mark);
        _exit(write(w, line, l) != l);
    }
    alarm(20);
    int e = kmsg_find(bl, mark, b, sizeof b, why, sizeof why);
    alarm(0); close(bl);
    int ws = 0; waitpid(c, &ws, 0);
    if (e || ws) { fail(n, "blocking read: %s, writer %#x", why, ws); goto out; }
    lseek(fd, 0, SEEK_END);
    c = fork();
    if (c == 0) { usleep(200000); int w = open("/dev/kmsg", O_WRONLY); _exit(write(w, "proctest poll\n", 14) != 14); }
    struct pollfd p = { fd, POLLIN, 0 };
    int pr = poll(&p, 1, 10000);
    waitpid(c, &ws, 0);
    if (pr != 1 || !(p.revents & POLLIN)) { fail(n, "poll: %d %x", pr, p.revents); goto out; }
    /* syslog(2) */
    int size = klogctl(10, NULL, 0);
    char *all = size > 0 ? malloc((size_t)size + 1) : NULL;
    if (!all) { fail(n, "SIZE_BUFFER: %d %s", size, strerror(errno)); goto out; }
    int got = klogctl(3, all, size);
    if (got <= 0) { fail(n, "READ_ALL: %s", strerror(errno)); free(all); goto out; }
    all[got] = 0;
    char *at = strstr(all, mark);
    if (all[0] != '<' || !at) { fail(n, "READ_ALL: %.60s, mark %s", all, at ? "there" : "missing"); free(all); goto out; }
    while (at > all && at[-1] != '\n') at--;
    if (strncmp(at, "<12>[", 5)) { fail(n, "READ_ALL line: %.40s", at); free(all); goto out; }
    got = klogctl(3, all, 200);
    if (got <= 0 || got > 200 || all[0] != '<' || all[got - 1] != '\n') { fail(n, "READ_ALL of 200: %d", got); free(all); goto out; }
    free(all);
    if (klogctl(3, NULL, 10) != -1 || errno != EINVAL || klogctl(3, b, -1) != -1 || errno != EINVAL || klogctl(77, NULL, 0) != -1 || errno != EINVAL
        || klogctl(3, (char *)8, 100) != -1 || errno != EFAULT || klogctl(8, NULL, 9) != -1 || errno != EINVAL) { fail(n, "bad arguments: %s", strerror(errno)); goto out; }
    /* /proc/kmsg takes what syslog(2) READ takes */
    int pk = open("/proc/kmsg", O_RDONLY | O_NONBLOCK);
    if (pk < 0 || fstat(pk, &st) || (st.st_mode & 0177777) != 0100400) { fail(n, "/proc/kmsg: %s, mode %o", strerror(errno), (unsigned)st.st_mode); goto out; }
    while (read(pk, b, sizeof b) > 0) ;
    if (errno != EAGAIN) { fail(n, "/proc/kmsg read: %s", strerror(errno)); close(pk); goto out; }
    if (write(fd, "proctest last\n", 14) != 14 || klogctl(9, NULL, 0) <= 0) { fail(n, "SIZE_UNREAD"); close(pk); goto out; }
    if (read(pk, b, 3) != 3 || b[0] != '<') { fail(n, "/proc/kmsg in pieces"); close(pk); goto out; }
    close(pk);
    pass(n);
out:
    close(fd);
}

static void dmesg_restrict(void) {
    const char *n = "dmesg_restrict", *f = "/proc/sys/kernel/dmesg_restrict";
    char was[16];
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    if (proc_get(f, was, sizeof was) < 0) { fail(n, "%s: %s", f, strerror(errno)); return; }
    int w = open(f, O_WRONLY), bad = 0;
    if (w < 0 || write(w, "2", 1) != -1 || errno != EINVAL) { fail(n, "took 2: %s", strerror(errno)); if (w >= 0) close(w); return; }
    for (int on = 0; on < 2; on++) {
        if (write(w, on ? "1" : "0", 1) != 1) { fail(n, "write: %s", strerror(errno)); bad = 1; break; }
        int k = open("/proc/klog", O_RDONLY), d = open("/dev/kmsg", O_RDONLY);
        if (k < 0 || d < 0 || klogctl(10, NULL, 0) <= 0) { fail(n, "root at %d: %s", on, strerror(errno)); bad = 1; }
        if (k >= 0) close(k);
        if (d >= 0) close(d);
        pid_t c = fork();
        if (c == 0) {
            char b[4096];
            if (setgid(1000) || setuid(1000)) _exit(1);
            int e = on ? EPERM : 0;
            #define WANT(x, code) do { errno = 0; long r_ = (x); if (e ? (r_ != -1 || errno != e) : r_ < 0) _exit(code); } while (0)
            WANT(open("/proc/klog", O_RDONLY), 2);
            WANT(open("/dev/kmsg", O_RDONLY), 3);
            WANT(klogctl(3, b, sizeof b), 4);
            WANT(klogctl(10, NULL, 0), 5);
            e = EPERM;
            WANT(klogctl(2, b, sizeof b), 6);
            WANT(klogctl(5, NULL, 0), 7);
            e = EACCES;
            WANT(open("/proc/kmsg", O_RDONLY), 8);
            WANT(open("/dev/kmsg", O_WRONLY), 9);
            WANT(open("/proc/sys/kernel/dmesg_restrict", O_WRONLY), 10);
            #undef WANT
            _exit(0);
        }
        int st = 0; waitpid(c, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "uid 1000 at %d: child st=%#x", on, st); bad = 1; }
    }
    if (write(w, was, strlen(was)) < 0) bad = 1;
    close(w);
    if (!bad) pass(n);
}

/* user, system and idle of the first line of /proc/stat, and btime */
static int stat_times(unsigned long long v[4]) {
    static char b[16384];
    unsigned long long nice;
    if (pt_slurp("/proc/stat", b, sizeof b) <= 0 || sscanf(b, "cpu %llu %llu %llu %llu", &v[0], &nice, &v[1], &v[2]) != 4) return -1;
    char *t = strstr(b, "\nbtime ");
    return t && sscanf(t, "\nbtime %llu", &v[3]) == 1 ? 0 : -1;
}
/* ms of this process's CPU time: what a busy host takes from a guest is neither user nor system time. At most 10 s by the clock. */
static void spin_ms(int ms, int sys) {
    struct timespec a, t, w0, w;
    clock_gettime(CLOCK_MONOTONIC, &w0);
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &a);
    volatile unsigned x = 0;
    char z[4096];
    int fd = open("/dev/zero", O_RDONLY);
    do {
        for (int i = 0; i < 2000; i++) { if (sys) { if (read(fd, z, sizeof z) < 0) break; } else for (int k = 0; k < 500; k++) x += k; }
        clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t);
        clock_gettime(CLOCK_MONOTONIC, &w);
    } while ((t.tv_sec - a.tv_sec) * 1000 + (t.tv_nsec - a.tv_nsec) / 1000000 < ms && w.tv_sec - w0.tv_sec < 10);
    if (fd >= 0) close(fd);
}
/* /proc/stat tells system calls from computing, and when the machine was started. */
static void stat_split(void) {
    const char *n = "stat_split";
    unsigned long long a[4], b[4], c[4];
    struct timespec up;
    if (stat_times(a)) { fail(n, "no cpu or btime line"); return; }
    clock_gettime(CLOCK_BOOTTIME, &up);
    long long want = (long long)time(NULL) - up.tv_sec, off = (long long)a[3] - want;
    if (off < -2 || off > 2) { fail(n, "btime %llu, now - uptime is %lld", a[3], want); return; }
    spin_ms(1000, 1);
    if (stat_times(b)) { fail(n, "second read"); return; }
    spin_ms(1000, 0);
    if (stat_times(c)) { fail(n, "third read"); return; }
    printf("  reading /dev/zero 1 s: user +%llu system +%llu; computing 1 s: user +%llu system +%llu\n", b[0] - a[0], b[1] - a[1], c[0] - b[0], c[1] - b[1]);
    if (b[0] < a[0] || b[1] < a[1] || c[0] < b[0] || c[1] < b[1]) { fail(n, "a figure went back"); return; }
    /* 100 jiffies each; other tasks only add to them */
    if (b[1] - a[1] < 40 || c[0] - b[0] < 60) { fail(n, "system +%llu while reading (want 40), user +%llu while computing (want 60)", b[1] - a[1], c[0] - b[0]); return; }
    pass(n);
}
/* The vDSO and its data page have their Linux names and rights in maps. */
static void maps_vdso(void) {
    const char *n = "maps_vdso";
    unsigned long at = getauxval(33); /* AT_SYSINFO_EHDR */
    if (!at) { skip(n, "no vDSO"); return; }
    FILE *f = fopen("/proc/self/maps", "r");
    char l[512]; int vdso = 0, vvar = 0;
    while (f && fgets(l, sizeof l, f)) {
        unsigned long s, e; char pr[8] = "";
        if (sscanf(l, "%lx-%lx %7s", &s, &e, pr) != 3) continue;
        if (strstr(l, "[vdso]")) { vdso += s <= at && at < e && !strcmp(pr, "r-xp") ? 1 : 100; }
        if (strstr(l, "[vvar]")) { vvar += !strcmp(pr, "r--p") ? 1 : 100; }
    }
    if (f) fclose(f);
    if (vdso != 1 || vvar != 1) { fail(n, "[vdso] %d [vvar] %d (want 1 and 1)", vdso, vvar); return; }
    pass(n);
}

static void maps_other_uid(void) {
    const char *n = "maps_other_uid";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    pid_t c = fork();
    if (c == 0) {
        if (setgid(1000) || setuid(1000)) _exit(10);
        int own = open("/proc/self/maps", O_RDONLY);
        if (own < 0) _exit(11);
        int fd = open("/proc/1/maps", O_RDONLY);
        if (fd >= 0 || errno != EACCES) _exit(12);
        fd = open("/proc/1/smaps", O_RDONLY);
        if (fd >= 0 || errno != EACCES) _exit(13);
        fd = open("/proc/1/pagemap", O_RDONLY);
        if (fd >= 0 || errno != EACCES) _exit(14);
        _exit(0);
    }
    int st = 0; waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x", st); return; }
    pass(n);
}

/* /proc/<pid>/auxv (proc_pid_auxv(5)): the vector the kernel gave the program at exec. */
static void proc_auxv(void) {
    const char *n = "proc_auxv";
    char own[64];
    snprintf(own, sizeof own, "/proc/%d/auxv", (int)getpid());
    const char *paths[] = { "/proc/self/auxv", "/proc/thread-self/auxv", own };
    for (int p = 0; p < 3; p++) {
        unsigned long v[128], x;
        int fd = open(paths[p], O_RDONLY | O_CLOEXEC);
        if (fd < 0) { fail(n, "open %s: %s", paths[p], strerror(errno)); return; }
        struct stat st;
        int sr = fstat(fd, &st);
        ssize_t r = read(fd, v, sizeof v);
        ssize_t end = r > 0 ? read(fd, &x, sizeof x) : -1;
        close(fd);
        if (sr || !S_ISREG(st.st_mode) || (st.st_mode & 07777) != 0400) {
            fail(n, "%s: fstat=%d mode=%o", paths[p], sr, sr ? 0 : (unsigned)st.st_mode); return;
        }
        if (r <= 0 || r % (ssize_t)(2 * sizeof v[0]) || end != 0) {
            fail(n, "%s: read %zd, then %zd", paths[p], r, end); return;
        }
        int pairs = (int)(r / (ssize_t)(2 * sizeof v[0])), seen = 0;
        for (int i = 0; i < pairs; i++) {
            unsigned long tag = v[2 * i], val = v[2 * i + 1];
            if ((tag == AT_NULL) != (i == pairs - 1)) {
                fail(n, "%s: pair %d of %d has tag %lu", paths[p], i, pairs, tag); return;
            }
            if (tag == AT_NULL || tag == AT_IGNORE) continue;
            int skip = 0;
#if defined(__GLIBC__) && defined(__x86_64__)
            skip = tag == AT_HWCAP;  /* glibc puts its own mask there */
#endif
            if (!skip && getauxval(tag) != val) {
                fail(n, "%s: tag %lu is %#lx, getauxval %#lx", paths[p], tag, val, getauxval(tag)); return;
            }
            if (tag == AT_PAGESZ) seen |= 1;
            if (tag == AT_HWCAP) seen |= 2;
            if (tag == AT_RANDOM) seen |= 4;
            if (tag == AT_ENTRY) seen |= 8;
        }
        if (seen != 15) { fail(n, "%s: tags seen %#x, want 0xf", paths[p], seen); return; }
    }

    /* Every regular file the directory lists can be found. */
    DIR *d = opendir("/proc/self");
    if (!d) { fail(n, "opendir: %s", strerror(errno)); return; }
    int listed = 0;
    for (struct dirent *e; (e = readdir(d));) {
        if (!strcmp(e->d_name, "auxv")) listed = 1;
        if (e->d_type != DT_REG) continue;
        int fd = openat(dirfd(d), e->d_name, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        if (fd >= 0) close(fd);
        else if (errno == ENOENT) {
            fail(n, "/proc/self/%s is listed but open gives ENOENT", e->d_name);
            closedir(d); return;
        }
    }
    closedir(d);
    if (!listed) { fail(n, "auxv is not listed in /proc/self"); return; }

    if (geteuid() == 0) {
        pid_t c = fork();
        if (c == 0) {
            if (setgid(1000) || setuid(1000)) _exit(2);
            int fd = open("/proc/1/auxv", O_RDONLY | O_CLOEXEC);
            _exit(fd >= 0 ? 1 : errno == EACCES ? 0 : 3);
        }
        int ws = -1;
        if (c < 0 || waitpid(c, &ws, 0) != c || !WIFEXITED(ws) || WEXITSTATUS(ws)) {
            fail(n, "another user opening /proc/1/auxv: wait status %#x, want EACCES", ws); return;
        }
    }
    pass(n);
}

/* /proc/<pid>/pagemap: one 64-bit word for each page (Linux admin-guide/mm/pagemap.rst). */
#define PM_PRESENT (1ull << 63)
#define PM_FILE (1ull << 61)
#define PM_EXCL (1ull << 56)
#define PM_SOFT (1ull << 55) /* Linux sets it for untouched pages of a new mapping too */
#define PM_PFN ((1ull << 55) - 1)
static uint64_t pm_word(int fd, const void *p) {
    uint64_t w = ~0ull;
    off_t at = (off_t)((uintptr_t)p / (uintptr_t)getpagesize() * 8);
    return pread(fd, &w, 8, at) == 8 ? w : ~0ull;
}
static void pagemap(void) {
    const char *n = "pagemap";
    size_t pg = (size_t)getpagesize();
    int fd = open("/proc/self/pagemap", O_RDONLY);
    if (fd < 0) { fail(n, "open: %s", strerror(errno)); return; }
    struct stat sb;
    if (fstat(fd, &sb) || (sb.st_mode & 07777) != 0400 || sb.st_size != 0) { fail(n, "mode %o size %lld", (unsigned)sb.st_mode, (long long)sb.st_size); close(fd); return; }
    volatile char *a = mmap(NULL, 8 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int self = open("/proc/self/exe", O_RDONLY);
    volatile char *f = mmap(NULL, pg, PROT_READ, MAP_PRIVATE, self, 0);
    volatile char *s = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (self < 0 || a == MAP_FAILED || f == MAP_FAILED || s == MAP_FAILED) { fail(n, "mmap: %s", strerror(errno)); close(fd); return; }
    madvise((void *)a, 8 * pg, MADV_NOHUGEPAGE);
    /* A fault may bring in neighbours of the page that was touched, so the pages that must be absent allow no access. */
    if (mprotect((void *)a, 2 * pg, PROT_NONE) || mprotect((void *)(a + 4 * pg), 4 * pg, PROT_NONE)) { fail(n, "mprotect: %s", strerror(errno)); close(fd); return; }
    a[2 * pg] = 1; a[3 * pg] = 1; s[0] = 1; (void)f[0];
    uint64_t w[8];
    off_t at = (off_t)((uintptr_t)a / pg * 8);
    int root = geteuid() == 0;
    /* A window over pages with and without memory. */
    if (pread(fd, w, sizeof w, at) != (ssize_t)sizeof w) { fail(n, "pread: %s", strerror(errno)); return; }
    for (int i = 0; i < 8; i++) {
        int on = i == 2 || i == 3;
        if (!!(w[i] & PM_PRESENT) != on || (!on && (w[i] & ~PM_SOFT))) { fail(n, "page %d word %#llx", i, (unsigned long long)w[i]); return; }
        if (on && ((w[i] & PM_FILE) || !(w[i] & PM_EXCL))) { fail(n, "own page %d word %#llx", i, (unsigned long long)w[i]); return; }
        if (on && root && !(w[i] & PM_PFN)) { fail(n, "no frame number for root"); return; }
    }
    if (root && (w[2] & PM_PFN) == (w[3] & PM_PFN)) { fail(n, "two pages in one frame"); return; }
    /* lseek + read says the same as pread. */
    uint64_t one = 0;
    if (lseek(fd, at + 16, SEEK_SET) != at + 16 || read(fd, &one, 8) != 8 || one != w[2]) { fail(n, "read after lseek %#llx", (unsigned long long)one); return; }
    uint64_t wf = pm_word(fd, (void *)f), ws = pm_word(fd, (void *)s);
    if (wf == ~0ull || (wf & (PM_PRESENT | PM_FILE)) != (PM_PRESENT | PM_FILE)) { fail(n, "file page %#llx", (unsigned long long)wf); return; }
    if (ws == ~0ull || (ws & (PM_PRESENT | PM_FILE | PM_EXCL)) != (PM_PRESENT | PM_FILE | PM_EXCL)) { fail(n, "shared page %#llx", (unsigned long long)ws); return; }
    /* Whole words only. */
    errno = 0; if (pread(fd, w, 12, at) != -1 || errno != EINVAL) { fail(n, "12 bytes: %s", strerror(errno)); return; }
    errno = 0; if (pread(fd, w, 8, at + 4) != -1 || errno != EINVAL) { fail(n, "offset + 4: %s", strerror(errno)); return; }
    /* The end is the end of the address space. */
    if (pread(fd, w, 8, (off_t)1 << 50) != 0) { fail(n, "read past the end"); return; }
    /* A child shares the page until one of the two writes it, and has no frame numbers without the capability. */
    int up[2], dn[2];
    if (pipe(up) || pipe(dn)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        char b = 0;
        int cf = open("/proc/self/pagemap", O_RDONLY);
        uint64_t x = pm_word(cf, (void *)(a + 2 * pg));
        if (x == ~0ull || !(x & PM_PRESENT) || (x & PM_EXCL)) _exit(1);
        a[2 * pg] = 2;
        x = pm_word(cf, (void *)(a + 2 * pg));
        if (x == ~0ull || !(x & PM_EXCL)) _exit(2);
        close(cf);
        if (write(up[1], &b, 1) != 1 || read(dn[0], &b, 1) != 1) _exit(3);
        if (root) {
            if (setgid(1000) || setuid(1000)) _exit(4);
            prctl(PR_SET_DUMPABLE, 1);
            cf = open("/proc/self/pagemap", O_RDONLY);
            if (cf < 0) _exit(5);
            x = pm_word(cf, (void *)(a + 2 * pg));
            if (x == ~0ull || !(x & PM_PRESENT) || (x & PM_PFN)) _exit(6);
        }
        _exit(0);
    }
    char b = 0, p[64];
    int bad = 0;
    close(up[1]);
    if (read(up[0], &b, 1) == 1) {
        /* The file of another process, and through its task directory. */
        for (int k = 0; k < 2 && !bad; k++) {
            if (k) snprintf(p, sizeof p, "/proc/%d/task/%d/pagemap", c, c); else snprintf(p, sizeof p, "/proc/%d/pagemap", c);
            int o = open(p, O_RDONLY);
            uint64_t x = o < 0 ? ~0ull : pm_word(o, (void *)(a + 2 * pg));
            if (x == ~0ull || !(x & PM_PRESENT) || (root && (x & PM_PFN) == (w[2] & PM_PFN))) { fail(n, "%s: word %#llx", p, (unsigned long long)x); bad = 1; }
            if (o >= 0) close(o);
        }
    }
    if (write(dn[1], &b, 1) != 1 && !bad) { fail(n, "child gone"); bad = 1; }
    int st = 0; waitpid(c, &st, 0);
    close(up[0]); close(dn[0]); close(dn[1]);
    if (bad) return;
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x", st); return; }
    /* What is unmapped reads 0. */
    munmap((void *)(a + 2 * pg), pg);
    if (pm_word(fd, (void *)(a + 2 * pg)) != 0) { fail(n, "unmapped page is there"); return; }
    munmap((void *)a, 8 * pg); munmap((void *)f, pg); munmap((void *)s, pg);
    close(self); close(fd);
    pass(n);
}

/* The kernel's own diagnostic files are for the administrator: 0400, EACCES for others; module addresses read 0. */
static void diag_files_root_only(void) {
    const char *n = "diag_files_root_only";
    static const char *f[] = { "sysstat", "kmemstat", "kobjcount", "wakestat", "epollstat", "pollfds", "rqhold", "lockstat", "lockdep", "kstackstat", "vtstat", "vtgrid", "leandros_killunwind" };
    char p[64]; struct stat sb;
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    for (unsigned i = 0; i < sizeof f / sizeof *f; i++) {
        snprintf(p, sizeof p, "/proc/%s", f[i]);
        int fd = open(p, O_RDONLY);
        if (fd < 0) { fail(n, "root open %s: %s", p, strerror(errno)); return; }
        close(fd);
        if (stat(p, &sb) || (sb.st_mode & 07777) != 0400) { fail(n, "%s mode %o", p, (unsigned)sb.st_mode); return; }
    }
    pid_t c = fork();
    if (c == 0) {
        if (setgid(1000) || setuid(1000)) _exit(1);
        for (unsigned i = 0; i < sizeof f / sizeof *f; i++) {
            snprintf(p, sizeof p, "/proc/%s", f[i]);
            if (open(p, O_RDONLY) >= 0 || errno != EACCES) _exit(10 + (int)i);
        }
        FILE *m = fopen("/proc/modules", "r");
        char l[256];
        if (!m) _exit(2);
        while (fgets(l, sizeof l, m)) { char *a = strstr(l, " 0x"); if (a && strspn(a + 3, "0") != strcspn(a + 3, "\n")) _exit(3); }
        _exit(0);
    }
    int st = 0; waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x", st); return; }
    pass(n);
}

/* procsyn10b: /proc/<pid>/syscall is gated by PTRACE_MODE_ATTACH_FSCREDS at read (Linux lock_trace); wchan reads "0" instead
 * (proc_pid_wchan, READ_FSCREDS). A same-uid reader of a non-dumpable target gets EACCES on syscall and "0" on wchan. */
static void syscall_wchan_gate(void) {
    const char *n = "syscall_wchan_gate";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int up[2];
    if (pipe(up)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        if (setgid(1000) || setuid(1000)) _exit(10);
        int sync[2], rdy[2];
        if (pipe(sync) || pipe(rdy)) _exit(11);
        pid_t t = fork();
        if (t == 0) {
            char b;
            prctl(PR_SET_DUMPABLE, 0);
            if (write(rdy[1], "x", 1) != 1) _exit(1);
            (void)read(sync[0], &b, 1);
            _exit(0);
        }
        char b; (void)read(rdy[0], &b, 1);
        char p[64]; int rc = 0;
        snprintf(p, sizeof p, "/proc/%d/syscall", (int)t);
        int fd = open(p, O_RDONLY);
        if (fd >= 0) { char x[128]; ssize_t r = read(fd, x, sizeof x); if (r >= 0 || errno != EACCES) rc = 12; close(fd); }
        else if (errno != EACCES) rc = 13;
        snprintf(p, sizeof p, "/proc/%d/wchan", (int)t);
        fd = open(p, O_RDONLY);
        if (fd < 0) rc = 14;
        else { char x[64]; ssize_t r = read(fd, x, sizeof x - 1); if (r != 1 || x[0] != '0') rc = 15; close(fd); }
        (void)write(sync[1], "x", 1);
        waitpid(t, NULL, 0);
        _exit(rc);
    }
    int st = 0; waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x", st); return; }
    pass(n);
}

/* procsyn10b: mountinfo captured at open names the target's mount namespace; once that namespace is gone (and its slot reused by
 * another one) the open file must read empty, never the host's table or the new namespace's mounts. */
static void mountinfo_dead_ns(void) {
    const char *n = "mountinfo_dead_ns";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int rdy[2], go[2];
    if (pipe(rdy) || pipe(go)) { fail(n, "pipe"); return; }
    pid_t c1 = fork();
    if (c1 == 0) {
        char b;
        if (unshare(CLONE_NEWNS)) _exit(10);
        (void)write(rdy[1], "x", 1);
        (void)read(go[0], &b, 1);
        _exit(0);
    }
    char b; (void)read(rdy[0], &b, 1);
    char p[64]; snprintf(p, sizeof p, "/proc/%d/mountinfo", (int)c1);
    int fd = open(p, O_RDONLY);
    if (fd < 0) { fail(n, "open %s: %s", p, strerror(errno)); (void)write(go[1], "x", 1); waitpid(c1, NULL, 0); return; }
    (void)write(go[1], "x", 1);
    waitpid(c1, NULL, 0);
    /* another namespace with a recognisable mount takes the freed slot */
    int rdy2[2], go2[2];
    if (pipe(rdy2) || pipe(go2)) { fail(n, "pipe2"); close(fd); return; }
    pid_t c2 = fork();
    if (c2 == 0) {
        char x;
        if (unshare(CLONE_NEWNS)) _exit(10);
        mkdir("/tmp/psm_unique_dir", 0755);
        if (mount("tmpfs", "/tmp/psm_unique_dir", "tmpfs", 0, "")) _exit(11);
        (void)write(rdy2[1], "x", 1);
        (void)read(go2[0], &x, 1);
        _exit(0);
    }
    (void)read(rdy2[0], &b, 1);
    static char buf[65536];
    ssize_t r = pread(fd, buf, sizeof buf - 1, 0);
    if (r < 0) r = 0;
    buf[r] = 0;
    int bad = strstr(buf, "psm_unique_dir") != NULL;
    (void)write(go2[1], "x", 1);
    waitpid(c2, NULL, 0);
    close(fd);
    if (bad) { fail(n, "dead namespace's file shows another namespace's mounts"); return; }
    pass(n);
}

/* procsyn10b: a long-lived mountinfo fd of a live namespace keeps working while an unrelated mount namespace is created and dies
 * (the slot generation is per namespace slot, never global). Own namespace: a private one, so the generation check is exercised. */
static void mountinfo_unrelated_ns(void) {
    const char *n = "mountinfo_unrelated_ns";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    pid_t c = fork();
    if (c == 0) {
        if (unshare(CLONE_NEWNS)) _exit(10);
        int fd = open("/proc/self/mountinfo", O_RDONLY);
        if (fd < 0) _exit(11);
        static char a[65536], b[65536];
        ssize_t ra = pread(fd, a, sizeof a - 1, 0);
        if (ra <= 0) _exit(12);
        pid_t k = fork();
        if (k == 0) { _exit(unshare(CLONE_NEWNS) ? 13 : 0); }
        int st = 0; waitpid(k, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st)) _exit(14);
        pid_t k2 = fork();
        if (k2 == 0) { _exit(unshare(CLONE_NEWNS) ? 13 : 0); }
        waitpid(k2, &st, 0);
        if (lseek(fd, 0, SEEK_SET) != 0) _exit(15);
        ssize_t rb = read(fd, b, sizeof b - 1);
        _exit(rb == ra && !memcmp(a, b, (size_t)ra) ? 0 : 16);
    }
    int st = 0; waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x", st); return; }
    pass(n);
}

static void environ_after_exec(void) {
    const char *n = "environ_after_exec";
    int sync[2], pv[2];
    if (pipe2(sync, O_CLOEXEC) || pipe(pv)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        char b;
        close(sync[0]); close(pv[1]);
        if (read(pv[0], &b, 1) != 1) _exit(1);
        char *av[] = { "proctest", "--sleep", NULL };
        execv("/proc/self/exe", av);   /* sync[1] is closed by a successful exec */
        _exit(2);
    }
    close(sync[1]); close(pv[0]);
    char path[64]; snprintf(path, sizeof path, "/proc/%d/environ", (int)c);
    int fd = open(path, O_RDONLY);
    if (fd < 0) { fail(n, "open %s: %s", path, strerror(errno)); kill(c, SIGKILL); waitpid(c, NULL, 0); return; }
    write(pv[1], "x", 1);
    char b[256];
    if (read(sync[0], b, 1) != 0) { fail(n, "no exec"); kill(c, SIGKILL); waitpid(c, NULL, 0); return; }
    ssize_t r = read(fd, b, sizeof b);
    kill(c, SIGKILL); waitpid(c, NULL, 0); close(fd);
    if (r != 0) { fail(n, "read after exec = %zd (want 0)", r); return; }
    pass(n);
}

static void self_fork_dirfd(void) {
    const char *n = "self_fork_dirfd";
    int d = open("/proc/self", O_RDONLY | O_DIRECTORY);
    if (d < 0) { fail(n, "open /proc/self: %s", strerror(errno)); return; }
    pid_t me = getpid();
    pid_t c = fork();
    if (c == 0) {
        char b[1024];
        int f = openat(d, "status", O_RDONLY);
        if (f < 0) _exit(10);
        ssize_t r = read(f, b, sizeof b - 1);
        if (r <= 0) _exit(11);
        b[r] = 0;
        char *p = strstr(b, "\nPid:");
        if (!p) _exit(12);
        _exit(atoi(p + 5) == (int)getppid() ? 0 : 13);
    }
    int st = 0; waitpid(c, &st, 0); close(d);
    (void)me;
    if (!WIFEXITED(st) || WEXITSTATUS(st)) { fail(n, "child st=%#x (want the parent's /proc/<pid>)", st); return; }
    pass(n);
}

static void openat2_self_nosymlinks(void) {
    const char *n = "openat2_self_nosymlinks";
    struct { unsigned long long flags, mode, resolve; } how = { O_RDONLY | O_DIRECTORY, 0, 0x04 /* RESOLVE_NO_SYMLINKS */ };
    long r = syscall(437, AT_FDCWD, "/proc/self", &how, sizeof how);
    if (r == -1 && errno == ENOSYS) { skip(n, "no openat2"); return; }
    if (r >= 0 || errno != ELOOP) { fail(n, "r=%ld errno=%d (want ELOOP)", r, errno); if (r >= 0) close((int)r); return; }
    pass(n);
}

/* A directory fd on /proc/<pid> of a process that died is ENOENT (Linux keeps the struct pid), and when the same pid number is
 * handed to a new process the old fd still does not show it. */
static void pid_reuse_dirfd(void) {
    const char *n = "pid_reuse_dirfd";
    struct clone_args_v2 a;
    memset(&a, 0, sizeof a);
    a.exit_signal = SIGCHLD;
    pid_t want = 0;
    for (pid_t p = getpid() + 6007; p < getpid() + 6007 + 1000; p++)
        if (kill(p, 0) != 0 && errno == ESRCH) { want = p; break; }
    pid_t tid[2] = { want, 1 };
    a.set_tid = (uint64_t)(uintptr_t)tid;
    a.set_tid_size = 1;
    fflush(stdout);
    if (geteuid() != 0 || !want) { skip(n, "needs root + set_tid"); return; }
    long c = clone3_fork(&a);
    if (c == 0) { sleep(30); _exit(0); }
    if (c < 0) { skip(n, "clone3 set_tid"); return; }
    char path[64];
    snprintf(path, sizeof path, "/proc/%ld", c);
    int d = open(path, O_RDONLY | O_DIRECTORY);
    if (d < 0) { fail(n, "open %s: %s", path, strerror(errno)); kill((pid_t)c, SIGKILL); waitpid((pid_t)c, NULL, 0); return; }
    int f = openat(d, "stat", O_RDONLY);
    if (f < 0) { fail(n, "openat live: %s", strerror(errno)); close(d); kill((pid_t)c, SIGKILL); waitpid((pid_t)c, NULL, 0); return; }
    close(f);
    kill((pid_t)c, SIGKILL); waitpid((pid_t)c, NULL, 0);
    errno = 0;
    f = openat(d, "stat", O_RDONLY);
    if (f >= 0 || errno != ENOENT) { fail(n, "openat after death: fd=%d errno=%d (want ENOENT)", f, errno); if (f >= 0) close(f); close(d); return; }
    char b[512]; errno = 0;
    long g = syscall(SYS_getdents64, d, b, sizeof b);
    if (g >= 0) { close(d); skip(n, "pid dirs are legacy snapshots (procsyn8 left them off the synth tree: perf gate)"); return; }
    if (errno != ENOENT) { fail(n, "getdents after death: %ld errno=%d (want ENOENT)", g, errno); close(d); return; }
    /* Same pid number, new process. */
    tid[0] = (pid_t)c;
    long c2 = clone3_fork(&a);
    if (c2 == 0) { sleep(30); _exit(0); }
    if (c2 < 0) { close(d); skip(n, "reuse clone3"); return; }
    errno = 0;
    f = openat(d, "stat", O_RDONLY);
    int e = errno;
    kill((pid_t)c2, SIGKILL); waitpid((pid_t)c2, NULL, 0);
    if (f >= 0 || e != ENOENT) { fail(n, "reused pid via old dirfd: fd=%d errno=%d (want ENOENT)", f, e); if (f >= 0) close(f); close(d); return; }
    close(d);
    pass(n);
}

/* /proc/<pid>, /proc/<pid>/task and /proc/<pid>/task/<tid> list the Linux name set, with the right types. */
static void pid_dir_names(void) {
    const char *n = "pid_dir_names";
    static const char *want[] = { "fd", "fdinfo", "ns", "environ", "status", "cmdline", "comm", "stat", "statm", "maps",
                                  "smaps", "pagemap", "mountinfo", "cgroup", "exe", "cwd", "root", "task", NULL };
    char path[64]; snprintf(path, sizeof path, "/proc/%d", (int)getpid());
    DIR *d = opendir(path);
    if (!d) { fail(n, "opendir %s: %s", path, strerror(errno)); return; }
    int got[32] = {0};
    struct dirent *e;
    while ((e = readdir(d))) for (int i = 0; want[i]; i++) if (!strcmp(e->d_name, want[i])) got[i]++;
    closedir(d);
    for (int i = 0; want[i]; i++) if (got[i] != 1) { fail(n, "%s listed %d times", want[i], got[i]); return; }
    snprintf(path, sizeof path, "/proc/%d/task/%d", (int)getpid(), (int)syscall(SYS_gettid));
    d = opendir(path);
    if (!d) { fail(n, "opendir %s: %s", path, strerror(errno)); return; }
    int seen_task = 0, seen_status = 0;
    while ((e = readdir(d))) { if (!strcmp(e->d_name, "task")) seen_task = 1; if (!strcmp(e->d_name, "status")) seen_status = 1; }
    closedir(d);
    if (seen_task || !seen_status) { fail(n, "task/<tid> task=%d status=%d", seen_task, seen_status); return; }
    struct stat st;
    snprintf(path, sizeof path, "/proc/%d", (int)getpid());
    if (stat(path, &st) || !S_ISDIR(st.st_mode) || st.st_uid != geteuid()) { fail(n, "stat %s", path); return; }
    pass(n);
}

static long long now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return (long long)t.tv_sec * 1000000000LL + t.tv_nsec; }
static int cmp_ll(const void *a, const void *b) { long long x = *(const long long *)a, y = *(const long long *)b; return x < y ? -1 : x > y; }
/* `proctest bench`: ns per operation, median of 3 runs of N iterations in one process. */
static void bench_one(const char *name, int kind, const char *path, int iters) {
    long long r[3];
    char buf[4096];
    int hold = -1;
    for (int run = 0; run < 3; run++) {
        long long t0 = now_ns();
        for (int i = 0; i < iters; i++) {
            if (kind == 0) { int f = open(path, O_RDONLY); if (f >= 0) { if (read(f, buf, sizeof buf) < 0) {} close(f); } }
            else if (kind == 1) { int f = open(path, O_RDONLY | O_DIRECTORY); if (f >= 0) { while (syscall(SYS_getdents64, f, buf, sizeof buf) > 0) {} close(f); } }
            else if (kind == 2) { struct stat st; if (stat(path, &st)) {} }
            else if (kind == 7) { struct stat st; if (lstat(path, &st)) {} }
            else if (kind == 4) { int f = open(path, O_RDONLY | O_DIRECTORY); if (f >= 0) close(f); }
            else if (kind == 6) { pid_t c = fork(); if (c == 0) _exit(0); if (c > 0) waitpid(c, NULL, 0); }
            else if (kind == 5) { if (hold < 0) hold = open(path, O_RDONLY | O_DIRECTORY); if (hold >= 0) { lseek(hold, 0, SEEK_SET); if (syscall(SYS_getdents64, hold, buf, sizeof buf) < 0) {} } }
            else if (kind == 8) { if (hold < 0) hold = open(path, O_RDONLY | O_DIRECTORY); if (hold >= 0) { lseek(hold, 0, SEEK_SET); while (syscall(SYS_getdents64, hold, buf, sizeof buf) > 0) {} } }
            else { if (readlink(path, buf, sizeof buf) < 0) {} }
        }
        r[run] = (now_ns() - t0) / iters;
    }
    if (hold >= 0) close(hold);
    qsort(r, 3, sizeof r[0], cmp_ll);
    printf("BENCH %s %lld ns/op\n", name, r[1]);
    fflush(stdout);
}
static void bench(int iters) {
    char p[64];
    bench_one("open+read /proc/self/status", 0, "/proc/self/status", iters);
    snprintf(p, sizeof p, "/proc/%d/status", (int)getpid());
    bench_one("open+read /proc/<pid>/status", 0, p, iters);
    snprintf(p, sizeof p, "/proc/%d/stat", (int)getpid());
    bench_one("open+read /proc/<pid>/stat", 0, p, iters);
    bench_one("getdents /proc/self/fd", 1, "/proc/self/fd", iters);
    snprintf(p, sizeof p, "/proc/%d/task", (int)getpid());
    bench_one("getdents /proc/<pid>/task", 1, p, iters);
    snprintf(p, sizeof p, "/proc/%d", (int)getpid());
    bench_one("stat /proc/<pid>", 2, p, iters);
    bench_one("getdents /proc/<pid>", 1, p, iters);
    bench_one("  open+close /proc/<pid>", 4, p, iters);
    bench_one("  lseek+getdents held /proc/<pid>", 5, p, iters);
    bench_one("held list /proc/self/fd", 8, "/proc/self/fd", iters);
    bench_one("held list /proc/self/fdinfo", 8, "/proc/self/fdinfo", iters);
    bench_one("held list /proc/self/ns", 8, "/proc/self/ns", iters);
    snprintf(p, sizeof p, "/proc/%d/task", (int)getpid());
    bench_one("held list /proc/<pid>/task", 8, p, iters);
    bench_one("readlink /proc/self/fd/0", 3, "/proc/self/fd/0", iters);
    bench_one("stat /proc/self/fd/0", 2, "/proc/self/fd/0", iters);
    bench_one("lstat /proc/self/fd/0", 7, "/proc/self/fd/0", iters);
    bench_one("readlink /proc/self/ns/net", 3, "/proc/self/ns/net", iters);
    bench_one("readlink /proc/self/exe", 3, "/proc/self/exe", iters);
    bench_one("lstat /proc/self/exe", 7, "/proc/self/exe", iters);
    bench_one("lstat /proc/self/ns/net", 7, "/proc/self/ns/net", iters);
    bench_one("stat /proc/self", 2, "/proc/self", iters);
    bench_one("open+read /proc/self/cmdline", 0, "/proc/self/cmdline", iters);
    int of = open("/proc/self/exe", O_RDONLY);
    snprintf(p, sizeof p, "/proc/self/fdinfo/%d", of);
    bench_one("open+read /proc/self/fdinfo/N", 0, p, iters);
    close(of);
    bench_one("getdents /proc/self/fdinfo", 1, "/proc/self/fdinfo", iters);
    bench_one("readlink /proc/self/cwd", 3, "/proc/self/cwd", iters);
    bench_one("lstat /proc/self/cwd", 7, "/proc/self/cwd", iters);
    bench_one("readlink /proc/self/root", 3, "/proc/self/root", iters);
    bench_one("lstat /proc/self/root", 7, "/proc/self/root", iters);
    bench_one("getdents /proc/self/ns", 1, "/proc/self/ns", iters);
    bench_one("open+read /proc/self/net/dev", 0, "/proc/self/net/dev", iters);
    bench_one("open+read /proc/self/uid_map", 0, "/proc/self/uid_map", iters);
    bench_one("open+read /proc/self/oom_score_adj", 0, "/proc/self/oom_score_adj", iters);
    bench_one("fork_exit_wait", 6, "", iters / 10 > 0 ? iters / 10 : 1);
}

/* credgen: the owner of /proc/<pid> follows euid/dumpable/exec; a held directory fd and a fresh open both see every change at once
 * (the open revalidation is memoized on a credential generation: a stale answer after a cred change is a security bug). */
static int cg_owner(int d, const char *path, uid_t *held, uid_t *fresh) {
    struct stat a, b, c;
    for (int i = 0; i < 3; i++) {   /* repeat: the second and third look hit the memo */
        if (fstat(d, &a) || stat(path, &b)) return -1;
        int f = openat(d, "status", O_RDONLY);
        if (f < 0) return -2;
        close(f);
        int g = open(path, O_RDONLY | O_DIRECTORY);
        if (g < 0) return -3;
        int r = fstat(g, &c);
        close(g);
        if (r) return -1;
        *held = c.st_uid; *fresh = b.st_uid;   /* held: a freshly opened fd; the old fd's own owner is reported by legacy as of its open */
        if (c.st_uid != b.st_uid) { errno = (int)(i * 10000000 + a.st_uid * 100000 + c.st_uid * 100 + b.st_uid / 10); return -4; }
    }
    return 0;
}

static int cg_step(int d, const char *path, const char *what, uid_t want, char *msg, size_t ml) {
    uid_t h = 99, f = 99;
    int r = cg_owner(d, path, &h, &f);
    if (r) { snprintf(msg, ml, "%s: probe %d errno %d", what, r, errno); return 1; }
    if (h != want || f != want) { snprintf(msg, ml, "%s: held %u fresh %u want %u", what, h, f, want); return 1; }
    return 0;
}

static void cred_dirfd_gen(void) {
    const char *n = "cred_dirfd_gen";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int cmd[2], ack[2];
    if (pipe(cmd) || pipe(ack)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        char b;
        while (read(cmd[0], &b, 1) == 1) {
            int r = 0;
            switch (b) {
            case 'a': r = setresuid(1000, 1000, 0); break;          /* euid 1000, saved 0: not dumpable */
            case 'b': r = prctl(PR_SET_DUMPABLE, 1); break;
            case 'c': r = prctl(PR_SET_DUMPABLE, 0); break;
            case 'd': r = seteuid(0); break;                        /* euid change drops dumpable again */
            case 'e': r = prctl(PR_SET_DUMPABLE, 1); break;
            default: _exit(0);
            }
            char o = r ? 'E' : 'k';
            if (write(ack[1], &o, 1) != 1) _exit(1);
        }
        _exit(0);
    }
    char path[64], msg[128] = "";
    snprintf(path, sizeof path, "/proc/%d", (int)c);
    int d = open(path, O_RDONLY | O_DIRECTORY);
    if (d < 0) { fail(n, "open %s: %s", path, strerror(errno)); kill(c, SIGKILL); waitpid(c, NULL, 0); return; }
    static const struct { char op; const char *what; uid_t want; } st[] = {
        { 0,   "initial",                       0 },
        { 'a', "setresuid(1000,1000,0)",        0 },     /* non-dumpable: the root of the user namespace */
        { 'b', "PR_SET_DUMPABLE 1",             1000 },
        { 'c', "PR_SET_DUMPABLE 0",             0 },
        { 'b', "PR_SET_DUMPABLE 1 again",       1000 },
        { 'd', "seteuid(0)",                    0 },
        { 'e', "PR_SET_DUMPABLE 1 as euid 0",   0 },
    };
    int bad = 0;
    for (unsigned i = 0; i < sizeof st / sizeof st[0] && !bad; i++) {
        if (st[i].op) {
            char o = 0;
            if (write(cmd[1], &st[i].op, 1) != 1 || read(ack[0], &o, 1) != 1 || o != 'k') { snprintf(msg, sizeof msg, "%s: child failed", st[i].what); bad = 1; break; }
        }
        bad = cg_step(d, path, st[i].what, st[i].want, msg, sizeof msg);
    }
    close(cmd[1]); close(d);
    kill(c, SIGKILL); waitpid(c, NULL, 0);
    if (bad) { fail(n, "%s", msg); return; }
    pass(n);
}

/* /proc/<pid>/exe follows the program's file: a rename of it or of its folder, a file moved over it, its removal; and names a
 * program that was run through a bind mount by the name it was run by. */
static int en_is(pid_t c, const char *want, char *got, size_t cap) {
    char p[64];
    snprintf(p, sizeof p, "/proc/%d/exe", (int)c);
    ssize_t r = readlink(p, got, cap - 1);
    got[r < 0 ? 0 : r] = 0;
    return !strcmp(got, want);
}
static int en_copy(const char *to) {
    int in = open("/proc/self/exe", O_RDONLY), out = open(to, O_WRONLY | O_CREAT | O_TRUNC, 0755), bad = in < 0 || out < 0;
    char b[8192]; ssize_t r;
    while (!bad && (r = read(in, b, sizeof b)) > 0) bad = write(out, b, r) != r;
    if (in >= 0) close(in);
    if (out >= 0) close(out);
    return bad ? -1 : 0;
}
static pid_t en_run(const char *path) {
    int s[2]; char b;
    if (pipe2(s, O_CLOEXEC)) return -1;
    pid_t c = fork();
    if (c == 0) { execl(path, "exe-name", "--sleep", (char *)0); if (write(s[1], "x", 1) != 1) _exit(4); _exit(3); }
    close(s[1]);
    ssize_t r = read(s[0], &b, 1);   /* end of file: it runs */
    close(s[0]);
    if (c > 0 && r) { waitpid(c, NULL, 0); return -1; }
    return c;
}
/* /proc/<pid>/fdinfo: the names are the open descriptors, and an open file of it tells the state at the time of the read. */
static void fdinfo_now(void) {
    const char *n = "fdinfo_now";
    char p[96], b[256];
    char f[] = "/tmp/fdinfoXXXXXX";
    int low = mkstemp(f), at = 0, i = -1, fd = fcntl(low, F_DUPFD_CLOEXEC, 200);   /* a number the folder itself does not get */
    if (low >= 0) close(low);
    if (fd < 0 || unlink(f) || write(fd, "abcdef", 6) != 6) { fail(n, "file: %s", strerror(errno)); return; }
    snprintf(p, sizeof p, "/proc/%d/fdinfo/%d", (int)getpid(), fd);
    ssize_t r;
#define FI(c) do { at++; if (!(c)) goto bad; } while (0)
    FI((i = open(p, O_RDONLY | O_CLOEXEC)) >= 0);
    FI(lseek(fd, 3, SEEK_SET) == 3);
    FI((r = pread(i, b, sizeof b - 1, 0)) > 0 && (b[r] = 0, strstr(b, "pos:\t3\n")));
    FI(lseek(fd, 5, SEEK_SET) == 5);
    FI((r = pread(i, b, sizeof b - 1, 0)) > 0 && (b[r] = 0, strstr(b, "pos:\t5\n")) && strstr(b, "flags:\t0"));
    snprintf(b, sizeof b, "/proc/%d/fdinfo", (int)getpid());
    FI(dir_has_num(b, fd) == 1 && dir_has_num("/proc/self/fdinfo", fd) == 1 && dir_has_num("/proc/thread-self/fdinfo", fd) == 1);
    snprintf(b, sizeof b, "/proc/self/fdinfo/0%d", fd);
    FI(access(b, F_OK) && errno == ENOENT);
    FI(access("/proc/self/fdinfo/x", F_OK) && errno == ENOENT);
    /* Another user may neither list the folder nor go through it. */
    if (geteuid() == 0) {
        fflush(stdout);
        pid_t c = fork();
        if (c == 0) {
            if (setgid(1000) || setuid(1000)) _exit(1);
            snprintf(b, sizeof b, "/proc/%d/fdinfo", (int)getppid());
            if (open(b, O_RDONLY) >= 0 || errno != EACCES) _exit(2);
            _exit(open(p, O_RDONLY) >= 0 || errno != EACCES ? 3 : 0);
        }
        int s = -1;
        waitpid(c, &s, 0);
        FI(s == 0);
    }
    close(fd);
    FI(dir_has_num("/proc/self/fdinfo", fd) == 0);
    FI(open(p, O_RDONLY) < 0 && errno == ENOENT);
    FI(pread(i, b, sizeof b, 0) < 0 && errno == ENOENT);
    close(i);
    pass(n);
    return;
bad:
    fail(n, "step %d: %s", at, strerror(errno));
#undef FI
}

/* An open cmdline is of the image the process runs at the read, also after an exec. */
static void cmdline_after_exec(void) {
    const char *n = "cmdline_after_exec";
    char b[4096], p[64];
    int d, go[2], up[2];
    ssize_t k;
    if (pipe2(go, O_CLOEXEC) || pipe2(up, O_CLOEXEC)) { fail(n, "pipe2: %s", strerror(errno)); return; }
    pid_t c = fork();
    if (c == 0) {
        close(up[0]); close(go[1]);
        if (read(go[0], p, 1) != 1) _exit(3);
        execl("/proc/self/exe", "cmdline-new-image", "--sleep", (char *)0);
        _exit(4);
    }
    close(go[0]); close(up[1]);
    snprintf(p, sizeof p, "/proc/%d/cmdline", (int)c);
    d = open(p, O_RDONLY);
    int w = write(go[1], "x", 1) == 1;
    k = read(up[0], p, 1);          /* the end of the pipe: the exec closed the child's end */
    k = d >= 0 ? pread(d, b, sizeof b, 0) : -1;
    static const char want[] = "cmdline-new-image\0--sleep";
    if (c < 0 || !w || k != (ssize_t)sizeof want || memcmp(b, want, sizeof want)) fail(n, "read %zd: '%.40s'", k, k > 0 ? b : "");
    else pass(n);
    if (d >= 0) close(d);
    close(go[1]); close(up[0]);
    if (c > 0) { kill(c, SIGKILL); waitpid(c, NULL, 0); }
}
static void exe_name(const char *dir) {
    const char *n = "exe_name";
    char d[128], d2[140], a[160], b[160], want[200], got[4200], comm[32], p[64];
    snprintf(d, sizeof d, "%s/pt-exe-%d", dir, (int)getpid());
    snprintf(d2, sizeof d2, "%s-2", d);
    if (mkdir(d, 0755) || !realpath(d, got) || strlen(got) >= sizeof d) { fail(n, "%s: %s", d, strerror(errno)); return; }
    strcpy(d, got);   /* the folder may be reached over a symlink */
    snprintf(d2, sizeof d2, "%s-2", d);
    snprintf(a, sizeof a, "%s/one", d);
    snprintf(b, sizeof b, "%s/two", d);
    pid_t c = -1;
    const char *step = "copy";
    if (en_copy(a) || (step = "run", c = en_run(a)) < 0) { fail(n, "%s: %s", step, strerror(errno)); goto out; }
    if (!en_is(c, a, got, sizeof got)) { step = "start"; strcpy(want, a); goto bad; }
    if (rename(a, b)) { step = "rename"; goto err; }
    if (!en_is(c, b, got, sizeof got)) { step = "rename"; strcpy(want, b); goto bad; }
    snprintf(p, sizeof p, "/proc/%d/comm", (int)c);
    if (proc_get(p, comm, sizeof comm) < 0 || strcmp(comm, "one\n")) { fail(n, "the thread name changed: '%s'", comm); goto out; }
    if (rename(d, d2)) { step = "rename folder"; goto err; }
    snprintf(want, sizeof want, "%s/two", d2);
    if (!en_is(c, want, got, sizeof got)) { step = "rename folder"; goto bad; }
    if (rename(d2, d) || en_copy(a) || rename(a, b)) { step = "replace"; goto err; }
    snprintf(want, sizeof want, "%s (deleted)", b);
    if (!en_is(c, want, got, sizeof got)) { step = "replace"; goto bad; }
    kill(c, SIGKILL); waitpid(c, NULL, 0);
    if ((c = en_run(b)) < 0 || unlink(b)) { step = "remove"; goto err; }
    if (!en_is(c, want, got, sizeof got)) { step = "remove"; goto bad; }
    if (geteuid() == 0) {
        kill(c, SIGKILL); waitpid(c, NULL, 0); c = -1;
        if (mkdir(d2, 0755) || en_copy(a) || mount(d, d2, NULL, MS_BIND, NULL)) { step = "bind"; goto err; }
        snprintf(want, sizeof want, "%s/one", d2);
        c = en_run(want);
        int ok = c > 0 && en_is(c, want, got, sizeof got);
        if (c > 0) { kill(c, SIGKILL); waitpid(c, NULL, 0); }
        c = -1;
        umount(d2);
        if (!ok) { step = "bind"; goto bad; }
    }
    pass(n);
    goto out;
err:
    fail(n, "%s: %s", step, strerror(errno));
    goto out;
bad:
    fail(n, "%s: '%.120s', want '%s'", step, got, want);
out:
    if (c > 0) { kill(c, SIGKILL); waitpid(c, NULL, 0); }
    unlink(a); unlink(b); rmdir(d); rmdir(d2);
}

/* exec of a set-user-ID-root image from a dumpable uid-1000 process: the owner goes 1000 -> 0 (secure exec, not dumpable). */
static void cred_dirfd_exec(void) {
    const char *n = "cred_dirfd_exec";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    const char *su = "/credgen-su";
    int in = open("/proc/self/exe", O_RDONLY), out = open(su, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (in < 0 || out < 0) { fail(n, "copy: %s", strerror(errno)); return; }
    char buf[8192]; ssize_t r;
    while ((r = read(in, buf, sizeof buf)) > 0) if (write(out, buf, r) != r) break;
    close(in);
    if (fchown(out, 0, 0) || fchmod(out, 04755)) { fail(n, "chmod: %s", strerror(errno)); close(out); return; }
    close(out);
    int sync[2], pv[2];
    if (pipe2(sync, O_CLOEXEC) || pipe(pv)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        char b;
        close(sync[0]); close(pv[1]);
        if (setgid(1000) || setuid(1000) || prctl(PR_SET_DUMPABLE, 1)) _exit(1);
        if (read(pv[0], &b, 1) != 1) _exit(2);
        char *av[] = { "credgen-su", "--sleep", NULL };
        execv(su, av);
        _exit(3);
    }
    close(sync[1]); close(pv[0]);
    char path[64], msg[128] = "";
    snprintf(path, sizeof path, "/proc/%d", (int)c);
    int d = open(path, O_RDONLY | O_DIRECTORY);
    int bad = d < 0;
    if (bad) snprintf(msg, sizeof msg, "open %s: %s", path, strerror(errno));
    for (int i = 0; !bad && i < 100; i++) {   /* wait for the child's setuid + dumpable */
        uid_t h = 99, f = 99;
        if (cg_owner(d, path, &h, &f) == 0 && h == 1000 && f == 1000) break;
        if (i == 99) { snprintf(msg, sizeof msg, "pre-exec owner never 1000 (held %u fresh %u)", h, f); bad = 1; }
        usleep(10000);
    }
    if (!bad) {
        char b;
        write(pv[1], "x", 1);
        if (read(sync[0], &b, 1) != 0) { snprintf(msg, sizeof msg, "no exec"); bad = 1; }
        /* EOF does not mean that the new ids are in place: exec closes the close-on-exec descriptors before it commits them, on
         * Linux too (begin_new_exec: do_close_on_exec, later commit_creds). So wait for the owner to change, 2 s at most. It goes
         * from 1000 to 0 once and never back: a look that still says 1000 after one that said 0 is a stale answer, not the race. */
        for (int i = 0; !bad && i < 2000; i++) {
            struct stat a, b;
            if (fstatat(d, "status", &a, 0) || stat(path, &b)) { snprintf(msg, sizeof msg, "wait for exec: %s", strerror(errno)); bad = 1; break; }
            if (b.st_uid == 0) break;
            if (a.st_uid == 0) { snprintf(msg, sizeof msg, "after setuid-root exec: status 0, then dir %u", b.st_uid); bad = 1; break; }
            usleep(1000);
        }
        if (!bad) bad = cg_step(d, path, "after setuid-root exec", 0, msg, sizeof msg);
    }
    if (d >= 0) close(d);
    kill(c, SIGKILL); waitpid(c, NULL, 0); unlink(su);
    if (bad) { fail(n, "%s", msg); return; }
    pass(n);
}

/* Dead pids must not keep their synth nodes: spawn and reap many processes whose per-pid files were read, MemFree must not grow. */
static long memfree_kb(void) {
    char b[4096]; ssize_t n = read_whole("/proc/meminfo", b, sizeof b - 1);
    if (n <= 0) return -1;
    b[n] = 0;
    char *p = strstr(b, "MemFree:");
    return p ? atol(p + 8) : -1;
}
static void synth_reap_round(int rounds) {
    static const char *files[] = { "mountinfo", "limits", "cmdline", "mounts", "status", "stat" };
    for (int i = 0; i < rounds; i++) {
        int pp[2];
        if (pipe(pp) != 0) return;
        pid_t c = fork();
        if (c == 0) { char x; close(pp[1]); (void)!read(pp[0], &x, 1); _exit(0); }
        close(pp[0]);
        for (unsigned f = 0; f < sizeof files / sizeof *files; f++) {
            char path[64], buf[4096];
            snprintf(path, sizeof path, "/proc/%d/%s", (int)c, files[f]);
            int fd = open(path, O_RDONLY);
            if (fd >= 0) { (void)!read(fd, buf, sizeof buf); close(fd); }
        }
        close(pp[1]);
        waitpid(c, NULL, 0);
    }
}
/* An fd opened on /proc/<pid>/status of a process that died must never show the process that got the same pid number later:
 * ESRCH (or an empty read), as Linux; the new process's text is a bug. */
static void synth_pid_reuse_fd(void) {
    const char *n = "synth_pid_reuse_fd";
    int pp[2];
    if (pipe(pp) != 0) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) { char x; close(pp[1]); (void)!read(pp[0], &x, 1); _exit(0); }
    close(pp[0]);
    char path[64], buf[4096];
    snprintf(path, sizeof path, "/proc/%d/status", (int)c);
    int fd = open(path, O_RDONLY);
    if (fd < 0) { fail(n, "open %s: %s", path, strerror(errno)); close(pp[1]); waitpid(c, NULL, 0); return; }
    close(pp[1]);
    waitpid(c, NULL, 0);
    /* Hand the number to a new process: set_tid when allowed, otherwise fork until the counter wraps to it. */
    pid_t np = 0;
    int reused = 0;
    if (geteuid() == 0) {
        struct clone_args_v2 a;
        memset(&a, 0, sizeof a);
        a.exit_signal = SIGCHLD;
        pid_t tid[2] = { c, 1 };
        a.set_tid = (uint64_t)(uintptr_t)tid;
        a.set_tid_size = 1;
        long r = clone3_fork(&a);
        if (r == 0) { sleep(30); _exit(0); }
        if (r > 0) { np = (pid_t)r; reused = (np == c); }
    }
    for (int i = 0; !reused && i < 70000; i++) {
        pid_t q = fork();
        if (q == 0) { sleep(30); _exit(0); }
        if (q < 0) break;
        if (q == c) { np = q; reused = 1; break; }
        kill(q, SIGKILL); waitpid(q, NULL, 0);
    }
    if (!reused) { close(fd); skip(n, "pid never reused within the bound"); return; }
    errno = 0;
    ssize_t r = read(fd, buf, sizeof buf - 1);
    int e = errno;
    kill(np, SIGKILL); waitpid(np, NULL, 0);
    close(fd);
    if (r > 0) { buf[r] = 0; fail(n, "old fd of pid %d read %zd bytes of the new process (want ESRCH or 0)", (int)c, r); return; }
    if (r < 0 && e != ESRCH && e != ESTALE) { fail(n, "old fd read errno %d (want ESRCH)", e); return; }
    pass(n);
}

static void synth_reap(void) {
    const char *n = "synth_reap";
    synth_reap_round(200); /* warm up allocator and caches */
    long a = memfree_kb();
    synth_reap_round(2000);
    long b = memfree_kb();
    printf("synth_reap: MemFree %ld -> %ld kB (growth %ld kB over 2000 reaped pids)\n", a, b, a - b);
    if (a < 0 || b < 0) { skip(n, "no MemFree"); return; }
    if (a - b > 3072) fail(n, "MemFree grew %ld kB over 2000 dead pids (synth nodes not reaped)", a - b);
    else pass(n);
}

static long long read_id(const char *path) {
    char b[32]; int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, b, sizeof b - 1); close(fd);
    if (n <= 0) return -2;
    b[n] = 0;
    return strtoll(b, NULL, 10);
}
/* 0, or the errno. */
static int write_id(const char *path, const char *v) {
    int fd = open(path, O_WRONLY);
    if (fd < 0) return errno;
    int e = write(fd, v, strlen(v)) == (ssize_t)strlen(v) ? 0 : errno;
    close(fd);
    return e;
}
#define LOGINUID "/proc/self/loginuid"
#define SESSIONID "/proc/self/sessionid"
static void login_session(void) {
    const char *n = "login_session";
    const long long unset = 4294967295LL;
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int p[2];
    if (pipe(p)) { fail(n, "pipe"); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        close(p[0]);
        int bad = 0;
        if (write_id(LOGINUID, "1000") || read_id(LOGINUID) != 1000) bad |= 1;
        long long a = read_id(SESSIONID);
        if (write_id(LOGINUID, "1000")) bad |= 2;
        long long b = read_id(SESSIONID);
        if (a <= 0 || b <= 0 || a == unset || b == unset || a == b) bad |= 4;
        if (write_id(LOGINUID, "x") != EINVAL || write_id(LOGINUID, "4294967296") != EINVAL) bad |= 8;
        char other[64]; snprintf(other, sizeof other, "/proc/%d/loginuid", (int)getppid());
        if (write_id(other, "1000") != EPERM) bad |= 16;
        /* mode 0444 does not stop root from opening it; there is nothing to write, though */
        int sw = open(SESSIONID, O_WRONLY);
        if (sw < 0 || write(sw, "5", 1) != -1 || read_id(SESSIONID) != b) bad |= 32;
        if (sw >= 0) close(sw);
        pid_t c = fork();
        if (c == 0) {
            if (fork()) _exit(0);
            /* an orphan with a session and credentials of its own */
            setsid();
            if (setgid(1000) || setuid(1000)) bad |= 64;
            for (int i = 0; i < 200 && getppid() != 1; i++) usleep(10000);
            if (read_id(SESSIONID) != b || read_id(LOGINUID) != 1000) bad |= 128;
            if (write_id(LOGINUID, "1000") != EPERM || write_id(LOGINUID, "4294967295") != EPERM) bad |= 256;
            if (read_id(SESSIONID) != b) bad |= 512;
            if (write(p[1], &bad, sizeof bad)) {}
            _exit(0);
        }
        int st; waitpid(c, &st, 0);
        if (write_id(LOGINUID, "4294967295") || read_id(SESSIONID) != unset || read_id(LOGINUID) != unset) _exit(1);
        _exit(0);
    }
    close(p[1]);
    int bad = -1, st = wait_for(pid, 20000, 0);
    if (read(p[0], &bad, sizeof bad) != sizeof bad) bad = -1;
    close(p[0]);
    if (bad != 0 || st != 0) fail(n, "checks 0x%x, status 0x%x", bad, st); else pass(n);
}

/* On LeandrOS: is `opt` on the kernel command line? Elsewhere: yes. */
static int proc_opt(const char *opt) {
    char o[4096] = "";
    struct utsname u;
    pt_slurp("/proc/cmdline", o, sizeof o);
    return uname(&u) || !strstr(u.release, "leandros") || strstr(o, opt);
}
/* Both lstat and readlink of `p` give the errno `e` (0: both work). */
static int link_errno(const char *p, int e) {
    struct stat st;
    char l[PATH_MAX];
    errno = 0;
    int a = lstat(p, &st) ? errno : 0;
    errno = 0;
    int b = readlink(p, l, sizeof l) < 0 ? errno : 0;
    if (a == e && b == e) return 1;
    printf("%s: lstat %d, readlink %d, want %d\n", p, a, b, e);
    return 0;
}
/* A child that has become user 1000 and can be looked at (a change of user ends that), or that then waits to become a set-user-ID
 * image of root (`su`, closes `up` with it). It ends with the parent's end of `go`. */
static pid_t link_target(const char *su, int go[2], int up[2]) {
    if (pipe2(go, O_CLOEXEC) || pipe2(up, O_CLOEXEC)) return -1;
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        char b = 0;
        close(go[1]); close(up[0]);
        if (setgid(1000) || setuid(1000) || prctl(PR_SET_DUMPABLE, 1) || write(up[1], "r", 1) != 1) _exit(1);
        if (read(go[0], &b, 1) == 1 && su) execl(su, "link-su", "--sleep", (char *)0);
        _exit(2);
    }
    close(go[0]); close(up[1]);
    char b;
    if (c > 0 && read(up[0], &b, 1) != 1) { kill(c, SIGKILL); waitpid(c, NULL, 0); return -1; }
    return c;
}
/* A copy of this program that runs as root whoever starts it. */
static int link_su(const char *su) {
    char buf[8192];
    ssize_t r = -1;
    int in = open("/proc/self/exe", O_RDONLY | O_CLOEXEC), out = open(su, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0755);
    while (in >= 0 && out >= 0 && (r = read(in, buf, sizeof buf)) > 0) if (write(out, buf, r) != r) { r = -1; break; }
    int bad = r < 0 || fchown(out, 0, 0) || fchmod(out, 04755);
    if (in >= 0) close(in);
    if (out >= 0) close(out);
    return bad ? -1 : 0;
}
/* The rights to the link `what` of a process. `free`: lstat needs none. The own user reads it, another one does not, and the
 * own user no longer does when the process has become a set-user-ID program. 0, or the step that failed. */
static int link_rights(const char *what, int free) {
    struct utsname u;                   /* the /tmp of LeandrOS is nosuid */
    const char *su = !uname(&u) && strstr(u.release, "leandros") ? "/proctest-link-su" : "/tmp/proctest-link-su";
    int go[2], up[2], s = -1;
    char p[96], b;
    struct stat st;
    if (link_su(su)) return 1;
    pid_t c = link_target(su, go, up);
    if (c < 0) { unlink(su); return 2; }
    snprintf(p, sizeof p, "/proc/%d/%s", (int)c, what);
    int bad = !link_errno(p, 0) || lstat(p, &st) || st.st_uid != 1000 || st.st_gid != 1000 ? 3 : 0;
    int rp[2], wp[2];
    if (pipe2(rp, O_CLOEXEC) || pipe2(wp, O_CLOEXEC)) bad = 4;
    pid_t w = bad ? -1 : fork();
    if (w == 0) {                      /* the reader: user 1000, a second one of user 1001 */
        pid_t o = fork();
        uid_t id = o ? 1000 : 1001;
        char l[PATH_MAX];
        if (o < 0 || setgid(id) || setuid(id)) _exit(5);
        if (!o) {
            if (readlink(p, l, sizeof l) >= 0 || errno != EACCES) _exit(6);
            if (free ? lstat(p, &st) != 0 : lstat(p, &st) == 0 || errno != EACCES) _exit(7);
            _exit(0);
        }
        int r = 0;
        if (waitpid(o, &r, 0) != o || r) _exit(WIFEXITED(r) ? WEXITSTATUS(r) : 8);
        if (readlink(p, l, sizeof l) < 0 || lstat(p, &st)) _exit(9);
        if (write(rp[1], "x", 1) != 1 || read(wp[0], l, 1) != 1) _exit(10);
        if (readlink(p, l, sizeof l) >= 0 || errno != EACCES) _exit(11);
        if (free ? lstat(p, &st) || st.st_uid != 0 : lstat(p, &st) == 0 || errno != EACCES) _exit(12);
        _exit(0);
    }
    if (w > 0) {
        close(rp[1]);
        if (read(rp[0], &b, 1) == 1) {
            if (write(go[1], "x", 1) != 1 || read(up[0], &b, 1) != 0) bad = 13;   /* the exec closes the child's end */
            if (write(wp[1], "x", 1) != 1) bad = 14;
        }
        if (waitpid(w, &s, 0) != w || s) bad = WIFEXITED(s) ? WEXITSTATUS(s) : 15;
        close(rp[0]); close(wp[0]); close(wp[1]);
    } else if (!bad) bad = 16;
    close(go[1]); close(up[0]);
    kill(c, SIGKILL); waitpid(c, NULL, 0); unlink(su);
    return bad;
}
/* The links of a process that has ended are gone, for whoever still has its folder open too. 0, or the step that failed. */
static int link_ended(const char *what) {
    char p[96], l[PATH_MAX];
    struct stat st;
    int go[2], up[2];
    pid_t c = -1;
    if (pipe2(go, O_CLOEXEC) || pipe2(up, O_CLOEXEC)) return 21;
    fflush(stdout);
    if ((c = fork()) == 0) { char b; close(go[1]); if (read(go[0], &b, 1)) {} _exit(0); }
    close(go[0]); close(up[0]); close(up[1]);
    snprintf(p, sizeof p, "/proc/%d", (int)c);
    int d = open(p, O_RDONLY | O_DIRECTORY | O_CLOEXEC), bad = 0;
    if (c < 0 || d < 0 || readlinkat(d, what, l, sizeof l) < 0 || fstatat(d, what, &st, AT_SYMLINK_NOFOLLOW)) bad = 22;
    close(go[1]);
    siginfo_t si;
    if (waitid(P_PID, c, &si, WEXITED | WNOWAIT)) bad = 23;
    int ns = !strncmp(what, "ns/", 3);     /* what a process not yet waited for says of them is not looked at */
    if (!bad && !ns && (readlinkat(d, what, l, sizeof l) >= 0 || errno != ENOENT)) bad = 24;
    waitpid(c, NULL, 0);
    if (!bad && (readlinkat(d, what, l, sizeof l) >= 0 || (errno != ENOENT && errno != ESRCH))) bad = 25;
    if (!bad && (fstatat(d, what, &st, AT_SYMLINK_NOFOLLOW) == 0 || (errno != ENOENT && errno != ESRCH))) bad = 26;
    snprintf(p, sizeof p, "/proc/%d/%s", (int)c, what);
    if (!bad && !link_errno(p, ENOENT)) bad = 27;
    if (d >= 0) close(d);
    return bad;
}
/* The entry `name` of folder `dir` is a link with the inode number that lstat gives. */
static int link_dirent(const char *dir, const char *name) {
    char p[128];
    struct stat st;
    snprintf(p, sizeof p, "%s/%s", dir, name);
    DIR *d = opendir(dir);
    struct dirent *e;
    int ok = 0;
    if (!d || lstat(p, &st)) { if (d) closedir(d); return 0; }
    while ((e = readdir(d))) if (!strcmp(e->d_name, name)) ok = e->d_type == DT_LNK && e->d_ino == st.st_ino;
    closedir(d);
    return ok;
}

/* The links in /proc/<pid>/fd: size 64, the mode says how the descriptor is open, the text names the object. */
static void fd_links(void) {
    const char *n = "fd_links";
    char f[] = "/tmp/fdlinksXXXXXX", p[128], l[PATH_MAX], want[64];
    int fd[12], at = 0, pp[2], step = 0, r = 0;
    int t = mkstemp(f);
    if (t < 0 || pipe2(pp, O_CLOEXEC)) { fail(n, "setup: %s", strerror(errno)); return; }
    fd[0] = open(f, O_RDONLY | O_CLOEXEC); fd[1] = open(f, O_WRONLY | O_CLOEXEC); fd[2] = open(f, O_RDWR | O_CLOEXEC);
    fd[3] = open(f, O_PATH | O_CLOEXEC); fd[4] = open("/tmp", O_RDONLY | O_DIRECTORY | O_CLOEXEC); fd[5] = pp[0]; fd[6] = pp[1];
    fd[7] = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0); fd[8] = epoll_create1(EPOLL_CLOEXEC); fd[9] = eventfd(0, EFD_CLOEXEC);
    fd[10] = open(f, O_ACCMODE | O_CLOEXEC); fd[11] = open(f, O_RDWR | O_APPEND | O_NONBLOCK | O_CLOEXEC);
    static const unsigned mode[] = { 0500, 0300, 0700, 0, 0500, 0500, 0300, 0700, 0700, 0700, 0, 0700 };
    char num[16];
    struct stat st, o;
    char dirs[3][48] = { "/proc/self/fd", "/proc/thread-self/fd" };
    snprintf(dirs[2], sizeof dirs[2], "/proc/%d/fd", (int)getpid());
    for (int i = 0; i < 36; i++) {
        at = i;
        snprintf(num, sizeof num, "%d", fd[i % 12]);
        snprintf(p, sizeof p, "%s/%s", dirs[i / 12], num);
        if (lstat(p, &st) || !S_ISLNK(st.st_mode) || (st.st_mode & 07777) != mode[i % 12] || st.st_size != 64 || st.st_uid != geteuid() || st.st_gid != getegid()) {
            fail(n, "%s (%d): mode %o want %o, size %ld, owner %d: %s", p, i % 12, st.st_mode, mode[i % 12], (long)st.st_size, (int)st.st_uid, strerror(errno));
            goto out;
        }
        ssize_t k = readlink(p, l, sizeof l - 1);
        l[k > 0 ? k : 0] = 0;
        fstat(fd[i % 12], &o);
        const char *w = f;
        if (i % 12 == 4) w = "/tmp";
        if (i % 12 == 5 || i % 12 == 6) { snprintf(want, sizeof want, "pipe:[%lu]", (unsigned long)o.st_ino); w = want; }
        if (i % 12 == 7) { snprintf(want, sizeof want, "socket:[%lu]", (unsigned long)o.st_ino); w = want; }
        if (i % 12 == 8) w = "anon_inode:[eventpoll]";
        if (i % 12 == 9) w = "anon_inode:[eventfd]";
        if (strcmp(l, w)) { fail(n, "%s: '%s' want '%s'", p, l, w); goto out; }
        if (readlink(p, l, 3) != 3 || strncmp(l, w, 3)) { fail(n, "%s: short buffer", p); goto out; }
        if (access(p, F_OK)) { fail(n, "access %s (%s): %s", p, w, strerror(errno)); goto out; }
        if (!link_dirent(dirs[i / 12], num)) { fail(n, "%s: not listed as a link with its inode", p); goto out; }
    }
    /* No other names than the numbers of what is open. */
    static const char *const no[] = { "/proc/self/fd/0%d", "/proc/self/fd/+%d", "/proc/self/fd/%dx", "/proc/self/fd/ %d", "/proc/self/fd/-%d", "/proc/thread-self/fd/00%d" };
    for (unsigned i = 0; i < sizeof no / sizeof *no; i++) {
        snprintf(p, sizeof p, no[i], fd[0]);
        if (!link_errno(p, ENOENT)) { fail(n, "%s", p); goto out; }
        if (open(p, O_RDONLY) >= 0 || errno != ENOENT) { fail(n, "open %s", p); goto out; }
    }
    snprintf(p, sizeof p, "/proc/0%d/fd/%d", (int)getpid(), fd[0]);
    if (!link_errno(p, ENOENT) || !link_errno("/proc/self/fd/4294967296", ENOENT) || !link_errno("/proc/self/fd/987654", ENOENT)) { fail(n, "a name that is none"); goto out; }
    step = 1;
    close(fd[0]);
    snprintf(p, sizeof p, "/proc/self/fd/%d", fd[0]);
    if (!link_errno(p, ENOENT) || access(p, F_OK) == 0 || errno != ENOENT) { fail(n, "a closed descriptor"); goto out; }
    snprintf(num, sizeof num, "fd/%d", fd[1]);
    if ((r = link_ended(num))) { fail(n, "ended process: step %d: %s", r, strerror(errno)); goto out; }
    pass(n);
out:
    (void)at;
    for (int i = step; i < 12; i++) if (fd[i] >= 0) close(fd[i]);
    close(t);
    unlink(f);
}

/* Who may look into /proc/<pid>/fd: the owner, not another user, and not the owner once the program has become root's; a process
 * always into its own. */
static void fd_rights(void) {
    const char *n = "fd_rights";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int r = link_rights("fd/0", 0);
    if (r) { fail(n, "step %d: %s", r, strerror(errno)); return; }
    int pp[2];
    if (pipe2(pp, O_CLOEXEC)) { fail(n, "pipe: %s", strerror(errno)); return; }
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        char p[64], l[64];
        struct stat st;
        /* A change of user makes the files of the process root's. */
        if (setgid(1000) || setuid(1000)) _exit(1);
        if (prctl(PR_GET_DUMPABLE) != 0 && prctl(PR_SET_DUMPABLE, 0)) _exit(2);
        if (dir_has_num("/proc/self/fd", 0) != 1) _exit(3);
        if (readlink("/proc/self/fd/0", l, sizeof l) < 0 || lstat("/proc/self/fd/0", &st) || st.st_uid != 0) _exit(4);
        if (access("/proc/self/fd/0", F_OK) && errno != EACCES) _exit(5);
        snprintf(p, sizeof p, "/proc/%d/fd", (int)getppid());
        if (open(p, O_RDONLY | O_DIRECTORY) >= 0 || errno != EACCES) _exit(6);
        if (stat(p, &st) || (st.st_mode & 07777) != 0500 || st.st_uid != 0) _exit(7);
        strcat(p, "/987654");      /* not even that it is not there */
        if (lstat(p, &st) == 0 || errno != EACCES || readlink(p, l, sizeof l) >= 0 || errno != EACCES) _exit(8);
        /* root's pipe is there, but not this user's to open */
        snprintf(p, sizeof p, "/proc/self/fd/%d", pp[0]);
        if (access(p, F_OK) || access(p, R_OK) == 0 || errno != EACCES) _exit(9);
        _exit(0);
    }
    int s = -1;
    close(pp[0]); close(pp[1]);
    waitpid(c, &s, 0);
    if (s) fail(n, "own folder: step %d", WIFEXITED(s) ? WEXITSTATUS(s) : -1); else pass(n);
}

struct ld64 { uint64_t ino; int64_t off; unsigned short len; unsigned char type; char name[]; };
/* A listing of fd while descriptors come and go has every one that stays, once and in order; that of an ended process is empty. */
static void fd_list_changes(void) {
    const char *n = "fd_list_changes";
    enum { LO = 100, CNT = 300 };
    char buf[256] __attribute__((aligned(8)));
    static unsigned char seen[LO + CNT];
    int z = open("/dev/null", O_RDONLY | O_CLOEXEC), d = open("/proc/self/fd", O_RDONLY | O_DIRECTORY | O_CLOEXEC), last = -1;
    if (z < 0 || d < 0) { fail(n, "open: %s", strerror(errno)); return; }
    memset(seen, 0, sizeof seen);
    for (int i = 0; i < CNT; i++) if (dup3(z, LO + i, O_CLOEXEC) < 0) { fail(n, "dup3: %s", strerror(errno)); goto out; }
    long k;
    int turn = 0;
    while ((k = syscall(SYS_getdents64, d, buf, sizeof buf)) > 0) {
        for (long o = 0; o < k; o += ((struct ld64 *)(buf + o))->len) {
            const struct ld64 *e = (const struct ld64 *)(buf + o);
            if (e->name[0] == '.') continue;
            int v = atoi(e->name);
            if (v <= last) { fail(n, "%d after %d", v, last); goto out; }
            last = v;
            if (v >= LO && v < LO + CNT) seen[v]++;
        }
        /* The odd ones close and open again. */
        for (int i = 1; i < CNT; i += 2) if (turn & 1) dup3(z, LO + i, O_CLOEXEC); else close(LO + i);
        turn++;
    }
    if (k < 0) { fail(n, "getdents: %s", strerror(errno)); goto out; }
    for (int i = 0; i < CNT; i += 2) if (seen[LO + i] != 1) { fail(n, "%d listed %d times", LO + i, seen[LO + i]); goto out; }
    /* The process ends between two reads. */
    char p[64];
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) { pause(); _exit(0); }
    snprintf(p, sizeof p, "/proc/%d/fd", (int)c);
    int e = open(p, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    k = e >= 0 ? syscall(SYS_getdents64, e, buf, 64) : -1;
    kill(c, SIGKILL);
    waitpid(c, NULL, 0);
    if (e < 0 || k <= 0) { fail(n, "list %s: %s", p, strerror(errno)); if (e >= 0) close(e); goto out; }
    k = syscall(SYS_getdents64, e, buf, sizeof buf);
    if (k > 0 || (k < 0 && errno != ENOENT)) { fail(n, "the list of an ended process: %ld, %s", k, strerror(errno)); close(e); goto out; }
    close(e);
    pass(n);
out:
    for (int i = 0; i < CNT; i++) close(LO + i);
    close(z); close(d);
}

/* fd/N of a process leads to its open file, also when that lies in a file system only its mount namespace has. */
static void fd_other_mntns(void) {
    const char *n = "fd_other_mntns";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int rp[2], ap[2];
    if (pipe(rp) || pipe(ap)) { fail(n, "pipe"); return; }
    const char *dir = "/tmp/proctest-fdns";
    mkdir(dir, 0755);
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        char b = 1;
        close(rp[0]); close(ap[1]);
        int fd = -1;
        if (unshare(CLONE_NEWNS) || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) || mount("tmpfs", dir, "tmpfs", 0, NULL)) b = 2;
        else if ((fd = open("/tmp/proctest-fdns/in", O_RDWR | O_CREAT, 0600)) < 0 || write(fd, "inside", 6) != 6 || dup2(fd, 77) != 77) b = 3;
        if (write(rp[1], &b, 1) == 1 && read(ap[0], &b, 1)) {}
        _exit(0);
    }
    close(rp[1]); close(ap[0]);
    char b = 0, p[64], buf[16] = "";
    struct stat st;
    snprintf(p, sizeof p, "/proc/%d/fd/77", (int)c);
    if (read(rp[0], &b, 1) != 1 || b != 1) skip(n, "no mount namespace");
    else {
        int fd = open(p, O_RDONLY);
        ssize_t r = fd >= 0 ? read(fd, buf, sizeof buf) : -1;
        int gone = access("/tmp/proctest-fdns/in", F_OK) && errno == ENOENT;
        if (r != 6 || memcmp(buf, "inside", 6) || !gone || lstat(p, &st) || (st.st_mode & 07777) != 0700 || st.st_size != 64) fail(n, "read %zd, mode %o: %s", r, st.st_mode, strerror(errno));
        else if (readlink(p, buf, sizeof buf) <= 0) fail(n, "readlink: %s", strerror(errno));
        else pass(n);
        if (fd >= 0) close(fd);
    }
    close(ap[1]); close(rp[0]);
    waitpid(c, NULL, 0);
    rmdir(dir);
}

/* The links in /proc/<pid>/ns: 0777, size 0, the text names the kind and the number that stat through the link reports. */
static void ns_links(void) {
    const char *n = "ns_links";
    static const char *const k[] = { "user", "pid", "net", "ipc", "mnt", "uts", "cgroup", "pid_for_children" };
    char dirs[3][48] = { "/proc/self/ns", "/proc/thread-self/ns" }, p[128], l[128], want[128];
    snprintf(dirs[2], sizeof dirs[2], "/proc/%d/ns", (int)getpid());
    struct stat st, to;
    for (int i = 0; i < 24; i++) {
        const char *nm = k[i % 8];
        snprintf(p, sizeof p, "%s/%s", dirs[i / 8], nm);
        if (lstat(p, &st) || st.st_mode != (S_IFLNK | 0777) || st.st_size != 0 || st.st_uid != geteuid() || st.st_gid != getegid()) {
            fail(n, "%s: mode %o, size %ld, owner %d: %s", p, st.st_mode, (long)st.st_size, (int)st.st_uid, strerror(errno));
            return;
        }
        ssize_t r = readlink(p, l, sizeof l - 1);
        l[r > 0 ? r : 0] = 0;
        if (stat(p, &to)) { fail(n, "stat %s: %s", p, strerror(errno)); return; }
        snprintf(want, sizeof want, "%s:[%lu]", i % 8 == 7 ? "pid" : nm, (unsigned long)to.st_ino);
        if (strcmp(l, want)) { fail(n, "%s: '%s' want '%s'", p, l, want); return; }
        if (!link_dirent(dirs[i / 8], nm)) { fail(n, "%s: not listed as a link with its inode", p); return; }
    }
    if (!link_errno("/proc/self/ns/none", ENOENT) || !link_errno("/proc/self/ns/ne", ENOENT) || !link_errno("/proc/self/ns/net0", ENOENT)) { fail(n, "a name that is none"); return; }
    int r = link_ended("ns/net");
    if (r) { fail(n, "ended process: step %d: %s", r, strerror(errno)); return; }
    pass(n);
}

/* Any user finds the names in /proc/<pid>/ns, only the owner lists them, and only who may look into the process reads the text. */
static void ns_rights(void) {
    const char *n = "ns_rights";
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int r = link_rights("ns/net", 1);
    if (r) { fail(n, "step %d: %s", r, strerror(errno)); return; }
    int go[2], up[2], s = -1;
    fflush(stdout);
    if (pipe2(go, O_CLOEXEC) || pipe2(up, O_CLOEXEC)) { fail(n, "pipe"); return; }
    pid_t c = fork();
    if (c == 0) {
        char b = unshare(CLONE_NEWNET) ? 'n' : 'y';
        close(go[1]);
        if (write(up[1], &b, 1) != 1 || read(go[0], &b, 1)) {}
        _exit(0);
    }
    close(go[0]); close(up[1]);
    char b = 0, p[96], a[64] = "", o[64] = "", want[64];
    struct stat st;
    snprintf(p, sizeof p, "/proc/%d/ns/net", (int)c);
    if (read(up[0], &b, 1) != 1) fail(n, "child");
    else if (b == 'y' && (readlink(p, a, sizeof a - 1) <= 0 || readlink("/proc/self/ns/net", o, sizeof o - 1) <= 0 || !strcmp(a, o) || stat(p, &st)
             || (snprintf(want, sizeof want, "net:[%lu]", (unsigned long)st.st_ino), strcmp(a, want)))) fail(n, "other network: '%s', own '%s'", a, o);
    else {
        pid_t w = fork();
        if (w == 0) {
            if (setgid(1000) || setuid(1000)) _exit(1);
            if (lstat(p, &st) || st.st_uid != 0 || st.st_mode != (S_IFLNK | 0777)) _exit(2);
            if (readlink(p, a, sizeof a) >= 0 || errno != EACCES) _exit(3);
            if (stat(p, &st) == 0 || errno != EACCES) _exit(4);
            if (access(p, F_OK) == 0 || errno != EACCES) _exit(8);
            *strrchr(p, '/') = 0;
            if (stat(p, &st) || st.st_mode != (S_IFDIR | 0511)) _exit(5);
            if (open(p, O_RDONLY | O_DIRECTORY) >= 0 || errno != EACCES) _exit(6);
            int d = open(p, O_PATH | O_DIRECTORY);
            if (d < 0) _exit(7);
            char l[512];
            if (syscall(SYS_getdents64, d, l, sizeof l) >= 0 || errno != EBADF) _exit(9);
            if (openat(d, ".", O_RDONLY | O_DIRECTORY) >= 0 || errno != EACCES) _exit(10);
            if (access(p, R_OK) == 0 || errno != EACCES || access(p, X_OK)) _exit(11);
            /* the mode is asked for this user, not for anybody; its own fd is open to a process that another user owns */
            snprintf(l, sizeof l, "/proc/%d/comm", (int)c);
            if (access(l, R_OK) || access(l, W_OK) == 0 || errno != EACCES) _exit(12);
            if (access("/proc/self/fd", R_OK | X_OK)) _exit(13);
            _exit(0);
        }
        waitpid(w, &s, 0);
        if (s) fail(n, "other user: step %d", WIFEXITED(s) ? WEXITSTATUS(s) : -1); else pass(n);
    }
    close(go[1]); close(up[0]);
    waitpid(c, NULL, 0);
}

/* lstat of the link `what` of this process, by every name it has: 0777, size 0, its owner, no name with something behind it. */
static int link_free(const char *n, const char *what) {
    char p[96], d[48];
    struct stat st;
    for (int i = 0; i < 4; i++) {
        if (i < 2) strcpy(d, i ? "/proc/thread-self" : "/proc/self");
        else snprintf(d, sizeof d, i == 2 ? "/proc/%d" : "/proc/self/task/%d", (int)getpid());
        snprintf(p, sizeof p, "%s/%s", d, what);
        if (lstat(p, &st) || st.st_mode != (S_IFLNK | 0777) || st.st_size != 0 || st.st_uid != geteuid() || st.st_gid != getegid()) {
            fail(n, "%s: mode %o, size %ld, owner %d: %s", p, st.st_mode, (long)st.st_size, (int)st.st_uid, strerror(errno));
            return 0;
        }
        if (!link_dirent(d, what)) { fail(n, "%s: not listed as a link with its inode", p); return 0; }
    }
    snprintf(p, sizeof p, "/proc/0%d/%s", (int)getpid(), what);
    if (!link_errno(p, ENOENT)) { fail(n, "a number with a zero in front"); return 0; }
    snprintf(p, sizeof p, "/proc/self/%s0", what);
    if (!link_errno(p, ENOENT)) { fail(n, "%s", p); return 0; }
    int r = link_ended(what);
    if (r) { fail(n, "ended process: step %d: %s", r, strerror(errno)); return 0; }
    return 1;
}

/* /proc/<pid>/exe: the link itself, and a short buffer. (What it says after a rename or a removal: exe_name.) */
static void exe_link(void) {
    const char *n = "exe_link";
    char a[PATH_MAX], b[4];
    struct stat st, to;
    if (!link_free(n, "exe")) return;
    ssize_t r = readlink("/proc/self/exe", a, sizeof a - 1), k = readlink("/proc/self/exe", b, sizeof b);
    a[r > 0 ? r : 0] = 0;
    if (r < 4 || a[0] != '/' || k != 4 || memcmp(a, b, 4)) { fail(n, "'%s', in 4 bytes %zd", a, k); return; }
    if (stat(a, &st) || stat("/proc/self/exe", &to) || st.st_ino != to.st_ino || st.st_dev != to.st_dev) { fail(n, "'%s' is not the program: %s", a, strerror(errno)); return; }
    pass(n);
}

static void link_right(const char *n, const char *what) {
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int r = link_rights(what, 1);
    if (r) fail(n, "step %d: %s", r, strerror(errno)); else pass(n);
}

/* /proc/<pid>/cwd: the link itself, its text after a chdir and a rename, and in a short buffer. */
static void cwd_link(void) {
    const char *n = "cwd_link";
    char here[PATH_MAX], a[PATH_MAX] = "", b[4], d[] = "/tmp/proctest-cwdXXXXXX", d2[64];
    if (!getcwd(here, sizeof here)) { fail(n, "getcwd"); return; }
    if (!mkdtemp(d) || chdir(d)) { fail(n, "%s: %s", d, strerror(errno)); return; }
    snprintf(d2, sizeof d2, "%s-2", d);
    ssize_t r = readlink("/proc/self/cwd", a, sizeof a - 1), k = readlink("/proc/self/cwd", b, sizeof b);
    int ok = r > 0 && !strcmp(a, d) && k == 4 && !memcmp(b, d, 4);
    if (!ok) fail(n, "'%s', want '%s'; in 4 bytes %zd", a, d, k);
    else if (rename(d, d2)) { fail(n, "rename: %s", strerror(errno)); ok = 0; }
    else {
        memset(a, 0, sizeof a);
        r = readlink("/proc/self/cwd", a, sizeof a - 1);
        /* LeandrOS keeps the folder as a path, which follows a rename with an option only. */
        if ((r <= 0 || strcmp(a, d2)) && proc_opt("vfs.cwdref=1")) { fail(n, "'%s' after a rename, want '%s'", a, d2); ok = 0; }
    }
    if (chdir(here)) {}
    rmdir(d); rmdir(d2);
    if (ok && link_free(n, "cwd")) pass(n);
}

/* The text of the link `what` of a process in another mount namespace is a path of that one, and the link leads into its tree. */
static void link_other_mntns(const char *n, const char *what) {
    if (geteuid() != 0) { skip(n, "needs root"); return; }
    int rp[2], ap[2], root = !strcmp(what, "root");
    const char *dir = "/tmp/proctest-lns";
    if (pipe(rp) || pipe(ap)) { fail(n, "pipe"); return; }
    mkdir(dir, 0755);
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        char b = 1;
        close(rp[0]); close(ap[1]);
        if (unshare(CLONE_NEWNS) || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) || mount("tmpfs", dir, "tmpfs", 0, NULL)) b = 2;
        else if (mkdir("/tmp/proctest-lns/in", 0755) || (root ? chroot("/tmp/proctest-lns/in") || chdir("/") : chdir("/tmp/proctest-lns/in"))) b = 3;
        if (write(rp[1], &b, 1) == 1 && read(ap[0], &b, 1)) {}
        _exit(0);
    }
    close(rp[1]); close(ap[0]);
    char b = 0, p[64], l[PATH_MAX] = "";
    struct stat st;
    snprintf(p, sizeof p, "/proc/%d/%s", (int)c, what);
    if (read(rp[0], &b, 1) != 1 || b != 1) { if (b == 2) skip(n, "no mount namespace"); else fail(n, "child"); }
    else if (readlink(p, l, sizeof l - 1) < 0 || strcmp(l, "/tmp/proctest-lns/in")) fail(n, "'%s': %s", l, strerror(errno));
    else if (lstat(p, &st) || st.st_mode != (S_IFLNK | 0777) || st.st_size != 0) fail(n, "lstat: mode %o: %s", st.st_mode, strerror(errno));
    else if (access(l, F_OK) == 0 || open(p, O_RDONLY | O_DIRECTORY | O_CLOEXEC) < 0) fail(n, "follow: %s", strerror(errno));
    else pass(n);
    close(ap[1]); close(rp[0]);
    waitpid(c, NULL, 0);
    rmdir(dir);
}

/* /proc/<pid>/root: the link itself; of a process in a chroot its path as the reader sees it, and "/" as that process does. */
static void root_link(void) {
    const char *n = "root_link";
    char l[PATH_MAX] = "", p[64], b = 0, top[] = "/tmp/proctest-rootXXXXXX";
    if (!link_free(n, "root")) return;
    if (geteuid() == 0) {
        int up[2], go[2];
        if (!mkdtemp(top) || pipe2(up, O_CLOEXEC) || pipe2(go, O_CLOEXEC)) { fail(n, "setup: %s", strerror(errno)); return; }
        fflush(stdout);
        pid_t c = fork();
        if (c == 0) {
            close(go[1]);
            b = chroot(top) || chdir("/") ? 'n' : 'y';
            if (write(up[1], &b, 1) != 1 || read(go[0], &b, 1)) {}
            _exit(0);
        }
        close(up[1]); close(go[0]);
        snprintf(p, sizeof p, "/proc/%d/root", (int)c);
        int bad = read(up[0], &b, 1) != 1 || b != 'y' || readlink(p, l, sizeof l - 1) <= 0 || strcmp(l, top);
        close(go[1]); close(up[0]);
        waitpid(c, NULL, 0);
        rmdir(top);
        if (bad) { fail(n, "chroot: '%s', want '%s'", l, top); return; }
    }
    memset(l, 0, sizeof l);
    if (readlink("/proc/self/root", l, sizeof l - 1) != 1 || l[0] != '/') { fail(n, "own: '%s'", l); return; }
    pass(n);
}

/* `proctest sockq PID...`: "sockq <pid> fd <n> <link> unread=<bytes, -1: none to tell> revents=0x<poll>" for each socket and
 * eventfd of the processes. It looks through pidfd_getfd and reads nothing, so it does not disturb them. */
static int sockq(int n, char **pids) {
    int bad = 0;
    for (int i = 0; i < n; i++) {
        int pid = atoi(pids[i]), pfd = (int)syscall(434 /* pidfd_open */, pid, 0);
        char dir[64], path[384], link[128];
        snprintf(dir, sizeof dir, "/proc/%d/fd", pid);
        DIR *d = pfd < 0 ? NULL : opendir(dir);
        if (!d) { printf("sockq %d: %s\n", pid, strerror(errno)); bad = 1; if (pfd >= 0) close(pfd); continue; }
        for (struct dirent *e; (e = readdir(d));) {
            if (e->d_name[0] == '.') continue;
            snprintf(path, sizeof path, "%s/%s", dir, e->d_name);
            ssize_t l = readlink(path, link, sizeof link - 1);
            if (l < 0) continue;
            link[l] = 0;
            if (strncmp(link, "socket:", 7) && !strstr(link, "eventfd")) continue;
            int fd = (int)syscall(438 /* pidfd_getfd */, pfd, atoi(e->d_name), 0), len = -1;
            if (fd < 0) { printf("sockq %d fd %s %s: %s\n", pid, e->d_name, link, strerror(errno)); bad = 1; continue; }
            if (ioctl(fd, FIONREAD, &len) != 0) len = -1;
            struct pollfd p = { .fd = fd, .events = POLLIN | POLLOUT };
            poll(&p, 1, 0);
            printf("sockq %d fd %s %s unread=%d revents=%#x\n", pid, e->d_name, link, len, p.revents);
            close(fd);
        }
        closedir(d);
        close(pfd);
    }
    return bad;
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "bench")) { bench(argc > 2 ? atoi(argv[2]) : 20000); return 0; }
    if (argc == 2 && strcmp(argv[1], "--print-faults") == 0) {
        unsigned long mi = 0, ma = 0;
        stat_faults("/proc/self/stat", &mi, &ma);
        printf("%lu %lu\n", mi, ma);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "--exec-check")) return 42;
    if (argc > 1 && !strcmp(argv[1], "--sleep")) { sleep(30); return 0; }
    if (argc == 2 && !strcmp(argv[1], "core")) { setvbuf(stdout, NULL, _IOLBF, 0); core_files(); return nfail ? 1 : 0; }
    if (argc > 2 && !strcmp(argv[1], "sockq")) return sockq(argc - 2, argv + 2);
    const char *dirs[8];
    int ndirs = 0, o;
    while ((o = getopt(argc, argv, "d:")) != -1) {
        if (o == 'd' && ndirs < 8) dirs[ndirs++] = optarg;
        else { fprintf(stderr, "usage: proctest [-d dir]...\n"); return 2; }
    }
    if (ndirs == 0) {
        dirs[ndirs++] = "/tmp";
        if (geteuid() == 0) dirs[ndirs++] = "/root";
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    printf("proctest: uid %d, %ld cpus\n", (int)geteuid(), sysconf(_SC_NPROCESSORS_ONLN));

    cpuinfo_arm64_fields();
    wait4_rusage();
    getrusage_maxrss();
    for (int i = 0; i < ndirs; i++) majflt_cache_hit(dirs[i]);
    majflt_cold();
    thread_faults();
    vfork_exec_faults("/proc/self/exe");

    random_uuid_files();
    proc_ns_dir();
    quiet_enosys();
    wchan_syscall();
    syscall_path_trace();
    for (int i = 0; i < ndirs; i++) tmpfile_link(dirs[i]);

    status_groups();
    sys_devices_cpu();
    sys_topology();
    sysstat_whole();
    sysstat_subrows();
    lstat_magic();
    proc_self_link();
    proc_root_dirino();
    proc_sys_tree();
    proc_sys_conf_netns();
    proc_sys_fd_netns();
    proc_net_netns();
    exec_proc_self_exe();
    for (int i = 0; i < ndirs; i++) { fd_rename_follow(dirs[i]); fd_deleted(dirs[i]); }

    fd_reopen_other();
    fd_reopen_pipe();
    fd_reopen_mounted();
    clone3_exit_signal();
    clone3_set_tid();
    clone_pidfd_emfile();
    close_range_unshare();
    unshare_files_thread();
    fork_unshared_socket();
    pdeathsig_thread();
    pdeathsig_process();
    pdeathsig_leader_thread();
    pdeathsig_chain();
    pdeathsig_child_thread();
    pdeathsig_once();
    pdeathsig_exec(0);
    pdeathsig_exec(1);
    core_files();
    sched_policy();
    sched_rt();
    stop_leaderless();
    stop_thread_sigchld();
    clone_fs_threads(dirs[0]);
    clone_fs_process(dirs[0]);

    task_dir();
    task_links();
    id_net_files();
    cmdline_after_exec();
    fdinfo_now();
    fd_links();
    fd_rights();
    fd_list_changes();
    fd_other_mntns();
    ns_links();
    ns_rights();
    exe_link();
    link_right("exe_rights", "exe");
    cwd_link();
    link_right("cwd_rights", "cwd");
    link_other_mntns("cwd_other_mntns", "cwd");
    root_link();
    link_right("root_rights", "root");
    link_other_mntns("root_other_mntns", "root");
    dead_pid();
    pid_miss_then_live();
    zombie();
    zombie_name();
    for (int i = 0; i < ndirs; i++) exe_name(dirs[i]);
    fd_link_dirs();
    for (int i = 0; i < ndirs; i++) deleted_fd(dirs[i]);
    for (int i = 0; i < ndirs; i++) fd_reopen_romount(dirs[i]);
    proc_stable_ino();
    proc_seq_short();
    environ_fdpass();
    proc_write_files();
    proc_write_errno();
    sysctl_files();
    sys_listings();
    maps_other_uid();
    proc_auxv();
    pagemap();
    stat_split();
    maps_vdso();
    syscall_wchan_gate();
    diag_files_root_only();
    mountinfo_dead_ns();
    mountinfo_unrelated_ns();
    environ_after_exec();
    self_fork_dirfd();
    openat2_self_nosymlinks();
    pid_reuse_dirfd();
    cred_dirfd_gen();
    cred_dirfd_exec();
    pid_dir_names();
    synth_reap();
    synth_pid_reuse_fd();
    kernel_log();
    dmesg_restrict();
    login_session();

    printf("proctest: %d passed, %d failed, %d skipped\n", npass, nfail, nskip);
    return nfail;
}
