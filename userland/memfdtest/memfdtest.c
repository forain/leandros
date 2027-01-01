// memfdtest: the sequence crun's cloned-binary protection performs at startup.
// Prints "<step>: PASS" / "<step>: FAIL (errno N)" and "memfdtest: ALL PASS".
// With argument "child" it is the re-exec'd image: it checks /proc/self/exe
// names a memfd and the seals, then exits 0 ("MEMFD-CHILD-OK").
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#define F_GET_SEALS 1034
#endif
#define SEAL_SEAL 1
#define SEAL_SHRINK 2
#define SEAL_GROW 4
#define SEAL_WRITE 8
#define ALL_SEALS (SEAL_SEAL | SEAL_SHRINK | SEAL_GROW | SEAL_WRITE)

static int fails;
static void ok(const char *s, int cond)
{
    if (cond) printf("%s: PASS\n", s);
    else { printf("%s: FAIL (errno %d)\n", s, errno); fails++; }
    fflush(stdout);
}

static int child(void)
{
    char buf[256] = {0};
    ssize_t n = readlink("/proc/self/exe", buf, sizeof buf - 1);
    printf("child /proc/self/exe -> %s\n", n > 0 ? buf : "(readlink failed)");
    int good = n > 0 && strncmp(buf, "/memfd:", 7) == 0;
    int fd = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
    int seals = fd >= 0 ? fcntl(fd, F_GET_SEALS) : -1;
    printf("child seals=%d\n", seals);
    if (good && seals == ALL_SEALS) { printf("MEMFD-CHILD-OK\n"); return 0; }
    printf("MEMFD-CHILD-BAD\n");
    return 1;
}

/* The exe pin must follow a fork: the forked copy of the memfd image still
 * sees its own /proc/self/exe as the sealed memfd (Linux: same mm exe_file). */
static int forkchild(void)
{
    pid_t q = fork();
    if (q == 0) _exit(child());
    int st = 0;
    waitpid(q, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 1;
}

/* The image for `image_rights`: writes 'y' to fd `out` when its own exe opens for reading and not for writing, then waits. */
static int waitchild(int out)
{
    int fd = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
    int good = fd >= 0;
    errno = 0;
    int w = open("/proc/self/exe", O_RDWR | O_CLOEXEC);
    good = good && w < 0 && errno == ETXTBSY;
    errno = 0;
    w = open("/proc/self/exe", O_WRONLY | O_CLOEXEC);
    good = good && w < 0 && errno == ETXTBSY;
    if (write(out, good ? "y" : "n", 1) != 1) return 1;
    for (;;) pause();
}

/* 0 when no name of the image of process p opens, for reading or writing. */
static int no_name_opens(pid_t p)
{
    static const char *const names[] = {"/proc/%d/exe", "/proc/.memfd-exe/%d"};
    static const int modes[] = {O_RDONLY, O_WRONLY, O_RDWR};
    for (int i = 0; i < 2; i++) for (int k = 0; k < 3; k++) {
        char path[64];
        snprintf(path, sizeof path, names[i], (int)p);
        errno = 0;
        if (open(path, modes[k] | O_CLOEXEC) >= 0 || (errno != EACCES && errno != ENOENT)) return 1 + i * 3 + k;
    }
    return 0;
}

/* The memfd image of a running process: its exe link has the rights of the process, and nobody writes to it. */
static void image_rights(int m, char **envp)
{
    int pp[2];
    if (pipe(pp) != 0) { ok("image_rights_pipe", 0); return; }
    pid_t p = fork();
    if (p == 0) {
        char num[16];
        snprintf(num, sizeof num, "%d", pp[1]);
        char *av[] = {"memfdtest", "waitchild", num, NULL};
        syscall(SYS_execveat, m, "", av, envp, AT_EMPTY_PATH);
        _exit(111);
    }
    close(pp[1]);
    char c = 0;
    ssize_t n = read(pp[0], &c, 1);
    close(pp[0]);
    ok("image_opens_for_reading_only", n == 1 && c == 'y');
    if (n == 1 && geteuid() == 0) {
        pid_t q = fork();
        if (q == 0) {
            if (setresgid(1000, 1000, 1000) != 0 || setresuid(1000, 1000, 1000) != 0) _exit(99);
            _exit(no_name_opens(p));
        }
        int st = 0;
        waitpid(q, &st, 0);
        errno = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
        ok("image_of_other_user_refused", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    }
    kill(p, SIGKILL);
    waitpid(p, NULL, 0);
}

// The first stores to a new memfd: one fault makes 32 pages, all of them writable, and each holds what was stored.
static void first_touch(void)
{
    enum { N = 256 };
    int m = syscall(SYS_memfd_create, "touch", 0);
    char *p = m >= 0 && !ftruncate(m, N * 4096L) ? mmap(0, N * 4096L, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0) : MAP_FAILED;
    ok("touch_map", p != MAP_FAILED);
    if (p == MAP_FAILED) return;
    struct rusage a, b;
    getrusage(RUSAGE_SELF, &a);
    for (int i = 0; i < N; i++) p[i * 4096L] = i + 1;
    getrusage(RUSAGE_SELF, &b);
    long f = b.ru_minflt - a.ru_minflt;
    printf("touch: %d pages, %ld faults\n", N, f);
    ok("touch_32_pages_a_fault", f >= 1 && f <= 12); // 8 windows, one more if the map is not aligned to them
    int bad = 0;
    char c;
    for (int i = 0; i < N; i++) bad += pread(m, &c, 1, i * 4096L) != 1 || c != (char)(i + 1);
    ok("touch_stores_are_in_the_file", !bad);
    munmap(p, N * 4096L);
    close(m);
}

// 10: fallocate and the seals: a hole needs no write seal, the size stays under F_SEAL_GROW.
static void falloc_seals(void)
{
    int m = syscall(SYS_memfd_create, "falloc", 2 /*MFD_ALLOW_SEALING*/);
    struct stat st;
    ok("falloc_setup", m >= 0 && ftruncate(m, 8192) == 0 && pwrite(m, "abcd", 4, 0) == 4);
    ok("falloc_seal_grow", fcntl(m, F_ADD_SEALS, SEAL_GROW) == 0);
    errno = 0;
    ok("falloc_grow_EPERM", fallocate(m, 0, 0, 16384) < 0 && errno == EPERM);
    errno = 0;
    ok("falloc_grow_keep_size_EPERM", fallocate(m, 1 /*KEEP_SIZE*/, 8192, 4096) < 0 && errno == EPERM);
    ok("falloc_size_kept", fstat(m, &st) == 0 && st.st_size == 8192);
    ok("falloc_inside_ok", fallocate(m, 0, 0, 8192) == 0);
    ok("falloc_punch_grow_sealed_ok", fallocate(m, 3 /*KEEP_SIZE | PUNCH_HOLE*/, 4096, 8192) == 0);
    ok("falloc_seal_future", fcntl(m, F_ADD_SEALS, 0x10 /*F_SEAL_FUTURE_WRITE*/) == 0);
    char c[4] = {0};
    errno = 0;
    ok("falloc_punch_future_EPERM", fallocate(m, 3, 0, 4096) < 0 && errno == EPERM);
    ok("falloc_punch_future_kept", pread(m, c, 4, 0) == 4 && !memcmp(c, "abcd", 4));
    ok("falloc_future_inside_ok", fallocate(m, 0, 0, 4096) == 0);
    close(m);
    m = syscall(SYS_memfd_create, "falloc", 2);
    ok("falloc_write_setup", m >= 0 && pwrite(m, "abcd", 4, 0) == 4 && fcntl(m, F_ADD_SEALS, SEAL_WRITE) == 0);
    errno = 0;
    ok("falloc_punch_write_EPERM", fallocate(m, 3, 0, 4096) < 0 && errno == EPERM);
    ok("falloc_punch_write_kept", pread(m, c, 4, 0) == 4 && !memcmp(c, "abcd", 4));
    close(m);
}

// Is there a line in /proc/self/maps for the mapping at p that ends with `name`?
// A write whose source ends early counts only the pages that landed, also in a file that was mapped before.
static void short_write(void)
{
    enum { LEN = 64 << 20 };
    char *src = mmap(0, LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok("short_write_source", src != MAP_FAILED);
    if (src == MAP_FAILED) return;
    memset(src, 's', 4096);
    mprotect(src + 4096, LEN - 4096, PROT_NONE); // not unmapped: a later mmap could land there
    for (int append = 0; append < 2; append++) {
        int m = syscall(SYS_memfd_create, "short", 0);
        char *p = m >= 0 && ftruncate(m, 4096) == 0 ? mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0) : MAP_FAILED;
        ok("short_write_setup", p != MAP_FAILED);
        if (p == MAP_FAILED) { close(m); continue; }
        p[0] = 'm';
        if (append) ok("short_write_append_flag", fcntl(m, F_SETFL, O_APPEND) == 0);
        else munmap(p, 4096); // the append case keeps it mapped
        long n = write(m, src, LEN);
        struct stat st;
        int r = fstat(m, &st);
        ok(append ? "short_write_append_len" : "short_write_len", n == 4096);
        ok(append ? "short_write_append_size" : "short_write_size", r == 0 && st.st_size == (append ? 8192 : 4096));
        ok(append ? "short_write_append_blocks" : "short_write_blocks", r == 0 && st.st_blocks <= 4 * 8);
        if (st.st_blocks > 4 * 8 || n != 4096) printf("memfdtest: short write %ld, size %ld, blocks %ld\n", n, (long)st.st_size, (long)st.st_blocks);
        if (append) munmap(p, 4096);
        close(m);
    }
    munmap(src, LEN);
}

static int maps_names(const void *p, const char *name)
{
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f) return 0;
    char line[512];
    int found = 0;
    while (fgets(line, sizeof line, f)) {
        size_t n = strcspn(line, "\n"), k = strlen(name);
        line[n] = 0;
        if (strtoul(line, 0, 16) == (unsigned long)p) { found = n > k && !strcmp(line + n - k, name) && line[n - k - 1] == ' '; break; }
    }
    fclose(f);
    return found;
}

// 11: the whole name, up to 249 bytes, in /proc/<pid>/fd and maps.
static void names(int self, char **envp)
{
    char name[251], want[300], got[300], link[64];
    for (int i = 0; i < 250; i++) name[i] = 'a' + i % 26;
    name[250] = 0;
    errno = 0;
    ok("name_250_EINVAL", syscall(SYS_memfd_create, name, 0) < 0 && errno == EINVAL);
    name[249] = 0;
    const char *const all[] = {name, name, "dir/a b", ""};
    static const char *const what[] = {"name_249", "name_249_again", "name_slash", "name_empty"};
    for (int i = 0; i < 4; i++) {
        char id[64];
        int m = syscall(SYS_memfd_create, all[i], 0);
        snprintf(want, sizeof want, "/memfd:%s (deleted)", all[i]);
        snprintf(link, sizeof link, "/proc/self/fd/%d", m);
        ssize_t n = m >= 0 ? readlink(link, got, sizeof got - 1) : -1;
        got[n > 0 ? n : 0] = 0;
        snprintf(id, sizeof id, "%s_fd", what[i]);
        ok(id, !strcmp(got, want));
        char *p = m >= 0 && !ftruncate(m, 4096) ? mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0) : MAP_FAILED;
        snprintf(id, sizeof id, "%s_maps", what[i]);
        ok(id, p != MAP_FAILED && maps_names(p, want));
        close(m);
        snprintf(id, sizeof id, "%s_maps_closed", what[i]);
        ok(id, p != MAP_FAILED && maps_names(p, want));
        if (p != MAP_FAILED) munmap(p, 4096);
    }
    // The image of an exec'd memfd.
    int m = syscall(SYS_memfd_create, name, 0);
    struct stat st;
    off_t off = 0;
    ssize_t n;
    if (m >= 0 && !fstat(self, &st))
        while (off < st.st_size && (n = sendfile(m, self, &off, st.st_size - off)) > 0) ;
    pid_t p = fork();
    if (p == 0) {
        char *av[] = {"memfdtest", "namechild", name, NULL};
        syscall(SYS_execveat, m, "", av, envp, AT_EMPTY_PATH);
        _exit(111);
    }
    int stt = 0;
    waitpid(p, &stt, 0);
    errno = WIFEXITED(stt) ? WEXITSTATUS(stt) : -1;
    ok("name_249_exe", WIFEXITED(stt) && WEXITSTATUS(stt) == 0);
    close(m);
}

static int namechild(const char *name)
{
    char want[300], got[300];
    snprintf(want, sizeof want, "/memfd:%s (deleted)", name);
    ssize_t n = readlink("/proc/self/exe", got, sizeof got - 1);
    got[n > 0 ? n : 0] = 0;
    return strcmp(got, want) != 0;
}

/* The number in the line `key N` of a /proc file, -1 without one. */
static long proc_num(const char *file, const char *key)
{
    char line[256];
    long v = -1;
    size_t k = strlen(key);
    FILE *f = fopen(file, "re");
    while (f && fgets(line, sizeof line, f))
        if (!strncmp(line, key, k) && line[k] == ' ') { v = atol(line + k + 1); break; }
    if (f) fclose(f);
    return v;
}

/* The last `key=value` of the kernel command line as a switch, or `dflt`. */
static int knob(const char *key, int dflt)
{
    static char buf[4096];
    int fd = open("/proc/cmdline", O_RDONLY | O_CLOEXEC);
    ssize_t n = fd >= 0 ? read(fd, buf, sizeof buf - 1) : -1;
    if (fd >= 0) close(fd);
    buf[n > 0 ? n : 0] = 0;
    size_t k = strlen(key);
    for (char *w = strtok(buf, " \n"); w; w = strtok(NULL, " \n"))
        if (!strncmp(w, key, k) && w[k] == '=') dflt = strcmp(w + k + 1, "0") && strcmp(w + k + 1, "off");
    return dflt;
}

/* Which implementation makes memfds (`memfd.memfs=`): what /proc says is what the command line asked for, a memfd is really
 * made there, and none went to the other one for want of it. */
static void route(void)
{
    const size_t len = 4 << 20;
    long on = proc_num("/proc/kobjcount", "memfd_memfs");
    errno = 0;
    ok("route_in_proc", on == 0 || on == 1);
    if (on < 0) return;
    printf("memfds are made %s\n", on ? "on memfs" : "in the pool");
    ok("route_is_the_one_asked_for", on == (knob("tmpfs.memfs", 1) && knob("memfd.memfs", on)));
    int fd = syscall(SYS_memfd_create, "route", 0);
    char *b = malloc(len);
    if (b) memset(b, 1, len);
    long was = proc_num("/proc/pcache", "memory_file_pages");
    ok("route_setup", fd >= 0 && b && was >= 0 && write(fd, b, len) == (ssize_t)len);
    long grown = proc_num("/proc/pcache", "memory_file_pages") - was;
    if ((grown > (long)(len / 4096 / 2)) != on) printf("route: %ld more pages of memfs files\n", grown);
    errno = 0;
    ok("route_is_the_one_used", (grown > (long)(len / 4096 / 2)) == on);
    long fell = proc_num("/proc/kobjcount", "memfd_fallbacks");
    if (fell) printf("route: %ld memfds fell back to the pool\n", fell);
    ok("route_no_fallback", fell == 0);
    free(b);
    close(fd);
}

/// Is there anything in /tmp whose name begins with "memfd:"?
static int in_tmp(void)
{
    DIR *d = opendir("/tmp");
    struct dirent *e;
    int found = 0;
    while (d && (e = readdir(d))) found |= !strncmp(e->d_name, "memfd:", 6);
    if (d) closedir(d);
    return !d || found;
}

/// A memfd is a file without a name from the start: what its maker asked for, and nothing of /tmp.
static void anonymous(void)
{
    struct stat a, b;
    mode_t um = umask(077);
    int w = inotify_init1(IN_NONBLOCK);
    ok("anon_watch_tmp", w >= 0 && inotify_add_watch(w, "/tmp", IN_ALL_EVENTS & ~IN_ACCESS & ~IN_OPEN & ~IN_CLOSE) >= 0);
    int x = syscall(SYS_memfd_create, "same/name", 0), y = syscall(SYS_memfd_create, "same/name", 1 | 8 /*NOEXEC_SEAL*/);
    ok("anon_same_name_twice", x >= 0 && y >= 0 && fstat(x, &a) == 0 && fstat(y, &b) == 0 && a.st_ino != b.st_ino);
    ok("anon_mode_is_not_masked", (a.st_mode & 07777) == 0777 && (b.st_mode & 07777) == 0666);
    ok("anon_is_an_empty_file", S_ISREG(a.st_mode) && a.st_size == 0 && a.st_blocks == 0 && a.st_nlink == 0);
    ok("anon_owner", a.st_uid == geteuid() && a.st_gid == getegid());
    ok("anon_cloexec", fcntl(x, F_GETFD) == 0 && fcntl(y, F_GETFD) == FD_CLOEXEC);
    ok("anon_open_mode", (fcntl(x, F_GETFL) & O_ACCMODE) == O_RDWR);
    ok("anon_noexec_seal", fcntl(y, F_GET_SEALS) == 0x20);
    errno = 0;
    ok("anon_noexec_stays", fchmod(y, 0777) == -1 && errno == EPERM);
    ok("anon_write_one", write(x, "one", 3) == 3 && fstat(y, &b) == 0 && b.st_size == 0);
    char ev[4096] __attribute__((aligned(8)));
    int seen = 0;
    ssize_t n = w >= 0 ? read(w, ev, sizeof ev) : 0;
    for (ssize_t at = 0; at < n; ) {
        struct inotify_event *e = (void *)(ev + at);
        if (e->len && !strncmp(e->name, "memfd:", 6)) seen++;
        at += sizeof *e + e->len;
    }
    ok("anon_nothing_seen_in_tmp", !seen && !in_tmp());
    close(w); close(x); close(y);
    umask(um);

    // A user without rights in /tmp makes its own as well.
    pid_t p = fork();
    if (p == 0) {
        struct stat st;
        if (geteuid() == 0 && (setgid(1234) || setuid(1234))) _exit(2);
        int f = syscall(SYS_memfd_create, "user", 1);
        _exit(!(f >= 0 && fstat(f, &st) == 0 && st.st_uid == geteuid() && st.st_gid == getegid() && ftruncate(f, 8192) == 0));
    }
    int st = -1;
    ok("anon_other_user", p > 0 && waitpid(p, &st, 0) == p && st == 0);

    // No descriptor left: the call fails, and what it had taken is given back (more rounds than the pool has files).
    p = fork();
    if (p == 0) {
        struct rlimit rl = { 0, 0 };
        int top = dup(0);
        if (top < 0) _exit(2);
        rl.rlim_cur = rl.rlim_max = top; // none free
        if (setrlimit(RLIMIT_NOFILE, &rl)) _exit(3);
        for (int i = 0; i < 40000; i++) {
            errno = 0;
            if (syscall(SYS_memfd_create, "none", 0) != -1 || errno != EMFILE) _exit(4);
        }
        close(top);
        _exit(0);
    }
    st = -1;
    ok("anon_no_descriptor", p > 0 && waitpid(p, &st, 0) == p && st == 0);
    int good = 0;
    for (int i = 0; i < 40000; i++) {
        int f = syscall(SYS_memfd_create, "many", 1);
        if (f < 0) break;
        good += close(f) == 0;
    }
    if (good != 40000) printf("anon: %d of 40000, errno %d\n", good, errno);
    ok("anon_made_and_closed", good == 40000);
}

int main(int argc, char **argv, char **envp)
{
    if (argc > 2 && !strcmp(argv[1], "namechild")) return namechild(argv[2]);
    if (argc > 2 && !strcmp(argv[1], "waitchild")) return waitchild(atoi(argv[2]));
    if (argc > 1 && !strcmp(argv[1], "child")) return child();
    if (argc > 1 && !strcmp(argv[1], "forkchild")) return forkchild();

    // 1: not already sealed
    int self = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
    ok("open_self_exe", self >= 0);
    errno = 0;
    int s0 = fcntl(self, F_GET_SEALS);
    ok("get_seals_on_regular_is_not_all", s0 != ALL_SEALS);

    // 2: memfd_create
    int m = syscall(SYS_memfd_create, "crun", 1 /*CLOEXEC*/ | 2 /*ALLOW_SEALING*/);
    ok("memfd_create", m >= 0);
    errno = 0;
    ok("get_seals_fresh_is_0", fcntl(m, F_GET_SEALS) == 0);

    // 3: copy self into it
    struct stat st;
    ok("fstat_self", fstat(self, &st) == 0);
    off_t off = 0; ssize_t tot = 0, n;
    while (tot < st.st_size && (n = sendfile(m, self, &off, st.st_size - tot)) > 0) tot += n;
    ok("sendfile_regular_to_memfd", tot == st.st_size);
    struct stat ms;
    ok("fstat_memfd_size", fstat(m, &ms) == 0 && ms.st_size == st.st_size);
    lseek(self, 0, SEEK_SET);
    off_t o2 = 0; ssize_t cf = copy_file_range(self, &o2, m, NULL, 0, 0);
    // size 0 copy is a noop, just must not fail with ENOSYS-ish weirdness
    ok("copy_file_range_zero", cf == 0);
    char a[64], b[64];
    ok("pread_matches", pread(self, a, 64, 0) == 64 && pread(m, b, 64, 0) == 64 && !memcmp(a, b, 64));

    // 4: seal
    ok("add_seals", fcntl(m, F_ADD_SEALS, ALL_SEALS) == 0);
    ok("get_seals_all", fcntl(m, F_GET_SEALS) == ALL_SEALS);
    errno = 0;
    int r = fcntl(m, F_ADD_SEALS, SEAL_WRITE);
    ok("add_seals_after_seal_seal_EPERM", r < 0 && errno == EPERM);
    errno = 0;
    r = write(m, "x", 1);
    ok("write_sealed_EPERM", r < 0 && errno == EPERM);
    errno = 0;
    r = ftruncate(m, 1);
    ok("ftruncate_sealed_EPERM", r < 0 && errno == EPERM);
    errno = 0;
    r = ftruncate(m, ms.st_size + 4096);
    ok("grow_sealed_EPERM", r < 0 && errno == EPERM);

    // 5: fexecve
    pid_t p = fork();
    if (p == 0) {
        char *av[] = {"memfdtest", "child", NULL};
        syscall(SYS_execveat, m, "", av, envp, AT_EMPTY_PATH);
        printf("execveat memfd: errno %d\n", errno);
        fflush(stdout);
        _exit(111);
    }
    int stt = 0;
    waitpid(p, &stt, 0);
    errno = WIFEXITED(stt) ? WEXITSTATUS(stt) : -1;
    ok("fexecve_memfd_child_ok", WIFEXITED(stt) && WEXITSTATUS(stt) == 0);

    // 5b: a fork of the memfd image keeps the exe pin
    p = fork();
    if (p == 0) {
        char *av[] = {"memfdtest", "forkchild", NULL};
        syscall(SYS_execveat, m, "", av, envp, AT_EMPTY_PATH);
        _exit(111);
    }
    waitpid(p, &stt, 0);
    errno = WIFEXITED(stt) ? WEXITSTATUS(stt) : -1;
    ok("memfd_exe_pin_inherited_by_fork", WIFEXITED(stt) && WEXITSTATUS(stt) == 0);

    // 5c: who may open the image, and how
    image_rights(m, envp);

    // 6: exec via /proc/self/fd/N
    char path[64];
    snprintf(path, sizeof path, "/proc/self/fd/%d", m);
    p = fork();
    if (p == 0) {
        char *av[] = {"memfdtest", "child", NULL};
        execve(path, av, envp);
        printf("execve %s: errno %d\n", path, errno);
        fflush(stdout);
        _exit(111);
    }
    waitpid(p, &stt, 0);
    errno = WIFEXITED(stt) ? WEXITSTATUS(stt) : -1;
    ok("exec_proc_self_fd_child_ok", WIFEXITED(stt) && WEXITSTATUS(stt) == 0);

    // 7: crun mknod_and_set_attrs: mknodat, openat O_PATH|O_NOFOLLOW, then
    // fchmodat(procfd, "self/fd/N") through a /proc dirfd (O_PATH fds cannot fchmod),
    // then fchownat(fd, "", AT_EMPTY_PATH).  Failure was "fchmod `/dev/null`: ENOENT".
    {
        const char *dirs[] = {"/tmp", "/dev/shm"};  // tmpfs: where a container /dev lives
        for (int i = 0; i < 2; i++) {
            char nm[64], what[96];
            snprintf(nm, sizeof nm, ".devnode-%d", (int)getpid());
            int dfd = open(dirs[i], O_DIRECTORY | O_RDONLY);
            if (dfd < 0) continue;
            unlinkat(dfd, nm, 0);
            int r = mknodat(dfd, nm, S_IFCHR | 0666, makedev(1, 3));
            snprintf(what, sizeof what, "devnode_mknod_%s", dirs[i]);
            ok(what, r == 0);
            int pf = open("/proc", O_DIRECTORY | O_CLOEXEC);
            int nf = openat(dfd, nm, O_PATH | O_NOFOLLOW | O_CLOEXEC);
            snprintf(what, sizeof what, "devnode_open_opath_%s", dirs[i]);
            ok(what, nf >= 0);
            struct stat dst;
            snprintf(what, sizeof what, "devnode_fstat_rdev_%s", dirs[i]);
            ok(what, nf >= 0 && fstat(nf, &dst) == 0 && S_ISCHR(dst.st_mode) && dst.st_rdev == makedev(1, 3));
            char fp[64];
            snprintf(fp, sizeof fp, "self/fd/%d", nf);
            errno = 0;
            r = fchmodat(pf, fp, 0620, 0);
            snprintf(what, sizeof what, "devnode_fchmodat_procfd_%s", dirs[i]);
            ok(what, r == 0);
            struct stat ast;
            snprintf(what, sizeof what, "devnode_mode_applied_%s", dirs[i]);
            ok(what, fstatat(dfd, nm, &ast, AT_SYMLINK_NOFOLLOW) == 0 && (ast.st_mode & 07777) == 0620);
            errno = 0;
            r = fchownat(nf, "", 0, 0, AT_EMPTY_PATH);
            snprintf(what, sizeof what, "devnode_fchownat_empty_%s", dirs[i]);
            ok(what, r == 0);
            unlinkat(dfd, nm, 0);
            close(nf); close(pf); close(dfd);
        }
    }

    // 8: per-seal enforcement on a fresh memfd, and shared mappings.
    {
        int m = syscall(SYS_memfd_create, "seals", 2 /*MFD_ALLOW_SEALING*/);
        ok("seal_memfd_create", m >= 0);
        ok("seal_ftruncate", ftruncate(m, 8192) == 0);
        ok("seal_write_ok_before", pwrite(m, "abcd", 4, 0) == 4);
        ok("seal_add_shrink_grow", fcntl(m, F_ADD_SEALS, SEAL_SHRINK | SEAL_GROW) == 0);
        ok("seal_get_shrink_grow", fcntl(m, F_GET_SEALS) == (SEAL_SHRINK | SEAL_GROW));
        errno = 0; int r = ftruncate(m, 4096);
        ok("seal_shrink_EPERM", r < 0 && errno == EPERM);
        errno = 0; r = ftruncate(m, 16384);
        ok("seal_grow_EPERM", r < 0 && errno == EPERM);
        errno = 0; r = pwrite(m, "x", 1, 8192);
        ok("seal_write_past_end_EPERM", r < 0 && errno == EPERM);
        ok("seal_write_inside_ok", pwrite(m, "wxyz", 4, 4) == 4);
        char *p = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0);
        ok("seal_mmap_shared_rw_ok", p != MAP_FAILED);
        char *q = mmap(0, 8192, PROT_READ, MAP_SHARED, m, 0);
        ok("seal_mmap_second_reads", q != MAP_FAILED && !memcmp(q, "abcdwxyz", 8));
        if (p != MAP_FAILED) { p[10] = 'Q'; ok("seal_mapping_coherent", q != MAP_FAILED && q[10] == 'Q'); }
        if (p != MAP_FAILED) munmap(p, 8192);
        // q cannot be written, but m can: mprotect may still make q writable.
        errno = 0;
        ok("seal_add_write_mapped_EBUSY", fcntl(m, F_ADD_SEALS, SEAL_WRITE) < 0 && errno == EBUSY);
        if (q != MAP_FAILED) munmap(q, 8192);
        ok("seal_add_write", fcntl(m, F_ADD_SEALS, SEAL_WRITE) == 0);
        errno = 0; r = pwrite(m, "z", 1, 0);
        ok("seal_write_EPERM", r < 0 && errno == EPERM);
        errno = 0; void *w = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0);
        ok("seal_mmap_shared_w_EPERM", w == MAP_FAILED && errno == EPERM);
        void *rd = mmap(0, 4096, PROT_READ, MAP_SHARED, m, 0);
        ok("seal_mmap_shared_r_ok", rd != MAP_FAILED);
        errno = 0;
        ok("seal_unknown_bit_EINVAL", fcntl(m, F_ADD_SEALS, 0x4000) < 0 && errno == EINVAL);
        close(m);
        int n = syscall(SYS_memfd_create, "nosealfd", 0);
        ok("seal_nonsealing_create", n >= 0);
        close(n);
    }

    // 9: holes, by the descriptor and by a mapping, and the seal that forbids them.
    {
        int m = syscall(SYS_memfd_create, "hole", 2 /*MFD_ALLOW_SEALING*/);
        ok("hole_setup", m >= 0 && ftruncate(m, 4 * 4096) == 0);
        char link[64], name[128] = "";
        snprintf(link, sizeof link, "/proc/self/fd/%d", m);
        ok("hole_fd_name", readlink(link, name, sizeof name - 1) > 0 && strstr(name, "memfd:hole"));
        char *p = mmap(0, 4 * 4096, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0);
        ok("hole_mmap", p != MAP_FAILED);
        if (p != MAP_FAILED) {
            for (int i = 0; i < 4; i++) p[i * 4096] = 'a' + i;
            ok("hole_by_fd", fallocate(m, 3 /*KEEP_SIZE | PUNCH_HOLE*/, 0, 4096) == 0 && p[0] == 0 && p[4096] == 'b');
            ok("hole_by_mapping", madvise(p + 4096, 4096, 9 /*MADV_REMOVE*/) == 0 && p[4096] == 0 && p[8192] == 'c');
            char c = 'x';
            ok("hole_read", pread(m, &c, 1, 4096) == 1 && c == 0);
            p[4096] = 'n';
            ok("hole_filled_again", pread(m, &c, 1, 4096) == 1 && c == 'n');
            ok("hole_seal", fcntl(m, F_ADD_SEALS, 0x10 /*F_SEAL_FUTURE_WRITE*/) == 0);
            errno = 0;
            ok("hole_sealed_EPERM", madvise(p + 8192, 4096, 9) < 0 && errno == EPERM && p[8192] == 'c');
            munmap(p, 4 * 4096);
        }
        close(m);
    }

    falloc_seals();
    short_write();
    names(self, envp);

    first_touch();
    anonymous();
    route();

    printf(fails ? "memfdtest: %d FAILED\n" : "memfdtest: ALL PASS\n", fails);
    return fails != 0;
}
