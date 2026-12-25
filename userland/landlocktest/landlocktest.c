/*
 * landlocktest — Landlock ABI 1 (files), with the results Linux gives.
 * Builds for the host (cc) and LeandrOS (scripts/toolchain/<arch>-linux-musl-cc -static).
 *
 * landlocktest [directory]   (default /tmp; the test makes and removes a directory of its own there)
 * Without `landlock=on` on LeandrOS's command line it checks that the calls say so (EOPNOTSUPP); with "on" as the second
 * argument that is a failure.
 * Output: "<name>: PASS|FAIL ..." per case and a summary line.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define EXECUTE (1u << 0)
#define WRITE_FILE (1u << 1)
#define READ_FILE (1u << 2)
#define READ_DIR (1u << 3)
#define REMOVE_DIR (1u << 4)
#define REMOVE_FILE (1u << 5)
#define MAKE_DIR (1u << 7)
#define MAKE_REG (1u << 8)
#define MAKE_SYM (1u << 12)
#define ALL ((1u << 13) - 1)

struct __attribute__((packed)) beneath { uint64_t allowed; int32_t fd; };

static int create(const void *attr, size_t size, unsigned flags) { return syscall(444, attr, size, flags); }
static int add(int rs, int type, const void *attr, unsigned flags) { return syscall(445, rs, type, attr, flags); }
static int restrict_self(int rs, unsigned flags) { return syscall(446, rs, flags); }

static int bad;
static char root[256];
static const char *path(const char *name) {
    static char b[8][400];
    static int i;
    i = (i + 1) % 8;
    snprintf(b[i], sizeof b[i], "%s/%s", root, name);
    return b[i];
}

/* errno of the call, 0 for success. A descriptor is closed. */
static int err(int r) { return r < 0 ? errno : 0; }
static int err_fd(int fd) { if (fd < 0) return errno; close(fd); return 0; }
static int opens(const char *p, int flags) { return err_fd(open(p, flags, 0600)); }

static void want(const char *name, int got, int expected) {
    if (got == expected) { printf("%s: PASS\n", name); return; }
    printf("%s: FAIL got %d (%s), expected %d\n", name, got, strerror(got), expected);
    bad++;
}

static int ruleset(uint64_t handled) { return create(&handled, sizeof handled, 0); }
static int allow(int rs, const char *p, uint64_t rights) {
    struct beneath b = { rights, open(p, O_PATH | O_CLOEXEC) };
    if (b.fd < 0) return errno;
    int e = err(add(rs, 1, &b, 0));
    close(b.fd);
    return e;
}
/* Confine this process: everything handled, `rights` below `p`. */
static void confine(const char *p, uint64_t rights) {
    int rs = ruleset(ALL);
    if (rs < 0 || allow(rs, p, rights) || prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) || restrict_self(rs, 0)) {
        printf("confine: FAIL %s\n", strerror(errno));
        fflush(stdout);
        _exit(100);
    }
    close(rs);
}

/* Each group runs in a process of its own: nothing takes a domain away again. */
static void group(const char *name, void (*f)(void)) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) { bad = 0; alarm(90); f(); fflush(stdout); _exit(bad > 99 ? 99 : bad); }
    int st = 0;
    if (p < 0 || waitpid(p, &st, 0) != p || !WIFEXITED(st)) { printf("%s: FAIL ended with status %#x\n", name, st); bad++; return; }
    bad += WEXITSTATUS(st);
}

static void t_arguments(void) {
    struct { uint64_t handled, more; } a = { READ_FILE, 0 };
    uint64_t none = 0, unknown = 1ull << 63;
    want("version", create(NULL, 0, 1) >= 1 ? 0 : errno, 0);
    want("version_with_size", err(create(NULL, 8, 1)), EINVAL);
    want("create_short", err(create(&a, 7, 0)), EINVAL);
    want("create_long", err(create(&a, 5000, 0)), E2BIG);
    want("create_fault", err(create((void *)8, 8, 0)), EFAULT);
    want("create_nothing", err(create(&none, 8, 0)), ENOMSG);
    want("create_unknown", err(create(&unknown, 8, 0)), EINVAL);
    want("create_flags", err(create(&a, 8, 1u << 31)), EINVAL);
    int rs = create(&a, 8, 0);
    want("create", rs < 0 ? errno : 0, 0);
    want("cloexec", fcntl(rs, F_GETFD), FD_CLOEXEC);
    want("rule_flags", err(add(rs, 1, &a, 1)), EINVAL);
    want("rule_type", err(add(rs, 99, &a, 0)), EINVAL);
    want("rule_fault", err(add(rs, 1, (void *)8, 0)), EFAULT);
    want("rule_not_handled", allow(rs, path("ok"), WRITE_FILE), EINVAL);
    want("rule_nothing", allow(rs, path("ok"), 0), ENOMSG);
    struct beneath b = { READ_FILE, -1 };
    want("rule_no_file", err(add(rs, 1, &b, 0)), EBADF);
    b.fd = rs;
    want("rule_ruleset", err(add(rs, 1, &b, 0)), EBADFD);
    want("rule_closed", err(add(-1, 1, &b, 0)), EBADF);
    int null = open("/dev/null", O_RDONLY | O_CLOEXEC);
    want("rule_other_fd", err(add(null, 1, &b, 0)), EBADFD);
    int dirs = ruleset(READ_DIR | READ_FILE);
    want("rule_dir_right_on_file", allow(dirs, path("ok/f"), READ_DIR), EINVAL);
    want("rule_file", allow(dirs, path("ok/f"), READ_FILE), 0);
    want("restrict_flags", err(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ? -1 : restrict_self(rs, 1u << 31)), EINVAL);
    want("restrict_other_fd", err(restrict_self(null, 0)), EBADFD);
    int i;
    for (i = 0; i < 20 && restrict_self(rs, 0) == 0; i++) {}
    int e = errno;
    want("layers", i, 16);
    want("layers_error", e, E2BIG);
}

static void t_privilege(void) {
    /* Without a privilege no_new_privs is needed. */
    if (geteuid() == 0 && setresuid(65534, 65534, 65534)) { want("setresuid", errno, 0); return; }
    int rs = ruleset(READ_FILE);
    want("restrict_no_privilege", err(restrict_self(rs, 0)), EPERM);
    want("restrict_no_new_privs", prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ? errno : err(restrict_self(rs, 0)), 0);
}

static void t_open(void) {
    int held = open(path("no/f"), O_RDONLY), held_dir = open(path("no"), O_RDONLY | O_DIRECTORY);
    int mem = syscall(SYS_memfd_create, "m", 0), pipes[2];
    char fd_name[64];
    if (pipe(pipes)) { want("pipe", errno, 0); return; }
    confine(path("ok"), ALL & ~EXECUTE);
    want("read_allowed", opens(path("ok/f"), O_RDONLY), 0);
    want("write_allowed", opens(path("ok/sub/f"), O_RDWR), 0);
    want("dir_allowed", opens(path("ok/sub"), O_RDONLY | O_DIRECTORY), 0);
    want("read_denied", opens(path("no/f"), O_RDONLY), EACCES);
    want("write_denied", opens(path("no/f"), O_WRONLY | O_TRUNC), EACCES);
    want("dir_denied", opens(path("no"), O_RDONLY | O_DIRECTORY), EACCES);
    want("parent_denied", opens(path("ok/.."), O_RDONLY | O_DIRECTORY), EACCES);
    want("dots_denied", opens(path("ok/sub/../../no/f"), O_RDONLY), EACCES);
    want("link_denied", opens(path("ok/to_no"), O_RDONLY), EACCES);
    want("link_allowed", opens(path("no/to_ok"), O_RDONLY), 0);
    want("link_nofollow", opens(path("ok/to_no"), O_RDONLY | O_NOFOLLOW), ELOOP);
    want("missing", opens(path("no/nothing"), O_RDONLY), ENOENT);
    want("path_only", opens(path("no/f"), O_PATH), 0);
    want("dirfd_denied", err_fd(openat(held_dir, "f", O_RDONLY)), EACCES);
    want("create_allowed", opens(path("ok/new"), O_CREAT | O_EXCL | O_WRONLY), 0);
    want("create_again", opens(path("ok/new"), O_CREAT | O_EXCL | O_WRONLY), EEXIST);
    want("create_denied", opens(path("no/new"), O_CREAT | O_WRONLY), EACCES);
    struct { uint64_t flags, mode, resolve; } how = { O_RDONLY, 0, 0 };
    want("openat2_denied", err_fd(syscall(437, AT_FDCWD, path("no/f"), &how, sizeof how)), EACCES);
    want("openat2_allowed", err_fd(syscall(437, AT_FDCWD, path("ok/f"), &how, sizeof how)), 0);
    /* What is open stays so, but its name is judged when it is opened again. */
    char c;
    want("held_read", read(held, &c, 1) == 1 ? 0 : errno, 0);
    snprintf(fd_name, sizeof fd_name, "/proc/self/fd/%d", held);
    want("held_again", opens(fd_name, O_RDONLY), EACCES);
    snprintf(fd_name, sizeof fd_name, "/proc/self/fd/%d/f", held_dir);
    want("held_below", opens(fd_name, O_RDONLY), EACCES);
    snprintf(fd_name, sizeof fd_name, "/proc/self/fd/%d", mem);
    want("memfd_again", opens(fd_name, O_RDWR), 0);
    snprintf(fd_name, sizeof fd_name, "/proc/self/fd/%d", pipes[0]);
    want("pipe_again", opens(fd_name, O_RDONLY | O_NONBLOCK), 0);
    int f = open(path("ok/f"), O_RDONLY);
    snprintf(fd_name, sizeof fd_name, "/proc/self/fd/%d", f);
    want("allowed_again", opens(fd_name, O_RDWR), 0);
    struct stat st;
    want("stat_free", err(stat(path("no/f"), &st)), 0);
}

static void t_rights(void) {
    confine(path("ok"), READ_FILE);
    want("read_only_read", opens(path("ok/f"), O_RDONLY), 0);
    want("read_only_write", opens(path("ok/f"), O_WRONLY), EACCES);
    want("read_only_both", opens(path("ok/f"), O_RDWR), EACCES);
    want("read_only_list", opens(path("ok/sub"), O_RDONLY | O_DIRECTORY), EACCES);
    want("read_only_create", opens(path("ok/n1"), O_CREAT | O_RDONLY), EACCES);
    want("read_only_o_creat", opens(path("ok/f"), O_CREAT | O_RDONLY), 0);
    want("read_only_mkdir", err(mkdir(path("ok/n2"), 0700)), EACCES);
    want("read_only_mkdir_there", err(mkdir(path("ok/sub"), 0700)), EEXIST);
    want("read_only_symlink", err(symlink("f", path("ok/n3"))), EACCES);
    want("read_only_mkfifo", err(mkfifo(path("ok/n4"), 0600)), EACCES);
    want("read_only_unlink", err(unlink(path("ok/f"))), EACCES);
    want("read_only_rmdir", err(rmdir(path("ok/empty"))), EACCES);
    want("read_only_rename", err(rename(path("ok/f"), path("ok/g"))), EACCES);
    want("read_only_link", err(link(path("ok/f"), path("ok/g"))), EACCES);
    want("read_only_missing", err(unlink(path("ok/nothing"))), ENOENT);
    struct sockaddr_un a = { .sun_family = AF_UNIX };
    snprintf(a.sun_path, sizeof a.sun_path, "%s/ok/s", root);
    want("read_only_bind", err(bind(socket(AF_UNIX, SOCK_STREAM, 0), (void *)&a, sizeof a)), EACCES);
}

static void t_names(void) {
    confine(path("ok"), ALL & ~EXECUTE);
    want("mkdir", err(mkdir(path("ok/d1"), 0700)), 0);
    want("mkfifo", err(mkfifo(path("ok/d1/p"), 0600)), 0);
    want("symlink", err(symlink("p", path("ok/d1/l"))), 0);
    want("make_file", opens(path("ok/d1/a"), O_CREAT | O_WRONLY), 0);
    want("link_same_dir", err(link(path("ok/d1/a"), path("ok/d1/b"))), 0);
    want("rename_same_dir", err(rename(path("ok/d1/b"), path("ok/d1/c"))), 0);
    want("rename_over", err(rename(path("ok/d1/c"), path("ok/d1/l"))), 0);
    want("rename_other_dir", err(rename(path("ok/d1/a"), path("ok/a"))), EXDEV);
    want("link_other_dir", err(link(path("ok/d1/a"), path("ok/a"))), EXDEV);
    want("rename_out", err(rename(path("ok/d1/a"), path("no/a"))), EACCES);
    want("rename_in", err(rename(path("no/f"), path("ok/a"))), EACCES);
    want("rename_dir", err(rename(path("ok/d1"), path("ok/d2"))), 0);
    want("rename_dots", err(rename(path("ok/d2/."), path("ok/d3"))), EBUSY);
    want("mkdir_denied", err(mkdir(path("no/d"), 0700)), EACCES);
    want("unlink_denied", err(unlink(path("no/f"))), EACCES);
    want("rmdir_denied", err(rmdir(path("no/empty"))), EACCES);
    struct sockaddr_un a = { .sun_family = AF_UNIX };
    snprintf(a.sun_path, sizeof a.sun_path, "%s/ok/d2/s", root);
    want("bind", err(bind(socket(AF_UNIX, SOCK_STREAM, 0), (void *)&a, sizeof a)), 0);
    want("bind_again", err(bind(socket(AF_UNIX, SOCK_STREAM, 0), (void *)&a, sizeof a)), EADDRINUSE);
    want("unlink_socket", err(unlink(path("ok/d2/s"))), 0);
    want("unlink_1", err(unlink(path("ok/d2/a"))), 0);
    want("unlink_2", err(unlink(path("ok/d2/l"))), 0);
    want("unlink_3", err(unlink(path("ok/d2/p"))), 0);
    want("rmdir", err(rmdir(path("ok/d2"))), 0);
    want("mount", err(mount("none", path("ok/empty"), "tmpfs", 0, NULL)), EPERM);
}

/* A rule for a file follows the file; every layer must allow. */
static void t_layers(void) {
    int rs = ruleset(READ_FILE | WRITE_FILE);
    want("rule_one_file", allow(rs, path("no/f"), READ_FILE), 0);
    want("rule_dir", allow(rs, path("ok"), READ_FILE | WRITE_FILE), 0);
    want("no_new_privs", err(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)), 0);
    want("layer_1", err(restrict_self(rs, 0)), 0);
    want("rule_later", allow(rs, path("no"), READ_FILE), 0);
    want("one_file", opens(path("no/f"), O_RDONLY), 0);
    want("one_file_write", opens(path("no/f"), O_WRONLY), EACCES);
    want("rule_later_no_effect", opens(path("no/g"), O_RDONLY), EACCES);
    want("not_handled", err(mkdir(path("no/d"), 0700)), 0);
    want("not_handled_2", err(rmdir(path("no/d"))), 0);
    int second = ruleset(READ_FILE);
    want("rule_all", allow(second, path("ok/sub"), READ_FILE) | allow(second, path("no"), READ_FILE), 0);
    want("layer_2", err(restrict_self(second, 0)), 0);
    want("both_layers", opens(path("ok/sub/f"), O_RDWR), 0);
    want("only_first", opens(path("ok/f"), O_RDONLY), EACCES);
    want("only_second", opens(path("no/g"), O_RDONLY), EACCES);
    want("first_write", opens(path("ok/f"), O_WRONLY), 0);
}

static void *in_thread(void *arg) { *(int *)arg = opens(path("no/f"), O_RDONLY); return NULL; }

static void t_inherit(const char *self) {
    static int start[2];
    pthread_t t;
    int e = -1, st;
    if (pipe(start)) return;
    /* A process outside the sandbox, for it to look at. */
    pid_t outside = fork();
    if (outside == 0) { char c; close(start[1]); if (read(start[0], &c, 1)) {} _exit(0); }
    int rs = ruleset(READ_FILE | WRITE_FILE | EXECUTE | READ_DIR);
    char prog[400], proc[64];
    ssize_t n = readlink(self, prog, sizeof prog - 1);
    prog[n > 0 ? n : 0] = 0;
    want("rules", allow(rs, path("ok"), READ_FILE | WRITE_FILE) | allow(rs, prog, READ_FILE | EXECUTE)
         | allow(rs, "/proc", READ_FILE | READ_DIR), 0);
    want("confined", err(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ? -1 : restrict_self(rs, 0)), 0);
    pthread_create(&t, NULL, in_thread, &e);
    pthread_join(t, NULL);
    want("thread_inherits", e, EACCES);
    pid_t p = fork();
    if (p == 0) _exit(opens(path("no/f"), O_RDONLY));
    waitpid(p, &st, 0);
    want("fork_inherits", WEXITSTATUS(st), EACCES);
    p = fork();
    if (p == 0) { execl(prog, prog, "--probe", path("no/f"), NULL); _exit(111); }
    waitpid(p, &st, 0);
    want("exec_keeps", WEXITSTATUS(st), EACCES);
    execl(path("ok/prog"), "prog", "--probe", path("ok/f"), NULL);
    want("exec_denied", errno, EACCES);
    execl(path("ok/script"), "script", NULL);
    want("exec_script_denied", errno, EACCES);
    int fd = open(path("ok/prog"), O_PATH);
    char *none[] = { "x", NULL };
    syscall(SYS_execveat, fd, "", none, none, AT_EMPTY_PATH);
    want("exec_fd_denied", errno, EACCES);
    /* Who is less confined is not to be looked into. */
    snprintf(proc, sizeof proc, "/proc/%d/environ", outside);
    want("look_outside", opens(proc, O_RDONLY), EACCES);
    p = fork();
    if (p == 0) { pause(); _exit(0); }
    snprintf(proc, sizeof proc, "/proc/%d/environ", p);
    want("look_at_child", opens(proc, O_RDONLY), 0);
    kill(p, SIGKILL);
    waitpid(p, &st, 0);
    close(start[1]);
    waitpid(outside, &st, 0);
}

/* A thread swaps what a name leads to; the other one must never read what no rule allows. */
static volatile int stop;
static void *swap(void *arg) {
    (void)arg;
    while (!stop) {
        syscall(SYS_renameat2, AT_FDCWD, path("ok/swap/a"), AT_FDCWD, path("ok/swap/b"), 2 /* EXCHANGE */);
    }
    return NULL;
}
static void t_race(void) {
    pthread_t t;
    int rs = ruleset(READ_FILE);
    /* Reading is allowed below a; b beside it is not. */
    want("race_rule", allow(rs, path("ok/swap/a"), READ_FILE), 0);
    want("race_confined", err(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ? -1 : restrict_self(rs, 0)), 0);
    pthread_create(&t, NULL, swap, NULL);
    int leaked = 0, good = 0, odd = 0;
    for (int i = 0; i < 3000; i++) {
        char p[400], c = 0;
        snprintf(p, sizeof p, "%s/ok/swap/a/f", root);
        int fd = open(p, O_RDONLY);
        if (fd < 0) { if (errno != EACCES && errno != ENOENT) odd = errno; continue; }
        if (read(fd, &c, 1) == 1 && c == 'A') good++; else leaked++;
        close(fd);
    }
    stop = 1;
    pthread_join(t, NULL);
    want("race_leaks", leaked, 0);
    want("race_errors", odd, 0);
    want("race_reads", good > 0 ? 0 : 1, 0);
}

/*
 * Two sandboxes that know nothing of each other. One exchanges <by>/x, a directory, with <by>/l, a link to <away>; the other works
 * below <dir>/x, the same directory, and must never touch or read anything in <away>. <dir> and <by> differ for a bind mount.
 */
static int exchange(const char *dir) {
    char a[400], b[400];
    snprintf(a, sizeof a, "%s/%s/x", root, dir);
    snprintf(b, sizeof b, "%s/%s/l", root, dir);
    return syscall(SYS_renameat2, AT_FDCWD, a, AT_FDCWD, b, 2 /* EXCHANGE */);
}
static int odd_error;
static int link_secs = 4;
static int race_try(int r) {
    /* ("sub" is a link or a directory, whichever the last round could not remove. EXDEV: "x" changed between the two names of a call.) */
    if (r < 0 && errno != EACCES && errno != ENOENT && errno != EEXIST && errno != ENOTDIR && errno != EISDIR && errno != EXDEV) odd_error = errno;
    return r;
}
static void race_work(const char *dir) {
    char x[300], f[320], g[320], h[320], made[320], sub[320], sock[320];
    snprintf(x, sizeof x, "%s/%s/x", root, dir);
    snprintf(f, sizeof f, "%s/f", x);
    snprintf(g, sizeof g, "%s/g", x);        /* only <away> has this one */
    snprintf(h, sizeof h, "%s/h", x);
    snprintf(made, sizeof made, "%s/made", x);
    snprintf(sub, sizeof sub, "%s/sub", x);
    snprintf(sock, sizeof sock, "%s/sock", x);
    int reads = 0, truncs = 0, renames = 0, unlinks = 0, links = 0, good = 0;
    time_t end = time(NULL) + 20;
    for (int i = 0; i < 1000 && time(NULL) < end; i++) {
        char c = 0;
        int fd = race_try(open(f, O_RDONLY));
        if (fd >= 0) { if (read(fd, &c, 1) == 1 && c == 'X') good++; else reads++; close(fd); }
        fd = race_try(open(g, O_WRONLY | O_TRUNC));
        if (fd >= 0) { truncs++; close(fd); }
        fd = race_try(open(made, O_CREAT | O_EXCL | O_WRONLY, 0600));
        if (fd >= 0) close(fd);
        race_try(unlink(made));
        if (race_try(rename(g, h)) == 0) renames++;
        if (race_try(unlink(g)) == 0) unlinks++;
        if (race_try(link(g, h)) == 0) links++;
        race_try(symlink("f", sub));
        race_try(unlink(sub));
        race_try(mkdir(sub, 0700));
        race_try(rmdir(sub));
        if (i % 50 == 0) {
            struct sockaddr_un a = { .sun_family = AF_UNIX };
            int s = socket(AF_UNIX, SOCK_STREAM, 0);
            snprintf(a.sun_path, sizeof a.sun_path, "%s", sock);
            if (bind(s, (void *)&a, sizeof a) && errno != EACCES && errno != ENOENT && errno != EADDRINUSE && errno != ENOTDIR) odd_error = errno;
            close(s);
            race_try(unlink(sock));
        }
    }
    want("two_read", reads, 0);
    want("two_open_trunc", truncs, 0);
    want("two_rename", renames, 0);
    want("two_unlink", unlinks, 0);
    want("two_link", links, 0);
    /* The same for link alone, whose two names are looked up one after the other. */
    links = 0;
    for (int i = 0; i < 1000; i++) unlink(h);  /* (ENOENT also says that "x" was the link just then) */
    end = time(NULL) + link_secs;
    while (time(NULL) < end) {
        for (int i = 0; i < 100; i++) if (race_try(link(g, h)) == 0) { links++; for (int n = 0; n < 1000 && unlink(h); n++) {} }
    }
    want("two_links", links, 0);
    want("two_errors", odd_error, 0);
    want("two_reads", good > 0 ? 0 : 1, 0);
}
static void *exchange_more(void *by) { for (;;) exchange(by); return NULL; }
static void race_two(const char *dir, const char *by, const char *away) {
    int st = 0;
    fflush(stdout);
    pid_t swapper = fork();
    if (swapper == 0) {
        confine(path(by), ALL);
        /* More than one: the name changes more often within one call. */
        pthread_t t;
        for (int i = 0; i < 2; i++) pthread_create(&t, NULL, exchange_more, (void *)by);
        while (exchange(by) == 0) {}
        _exit(errno);
    }
    pid_t worker = fork();
    if (worker == 0) { bad = 0; alarm(50); confine(path(dir), ALL & ~EXECUTE); race_work(dir); fflush(stdout); _exit(bad); }
    waitpid(worker, &st, 0);
    if (WIFEXITED(st)) bad += WEXITSTATUS(st); else want("two_worker", WTERMSIG(st), 0);
    kill(swapper, SIGKILL);
    waitpid(swapper, &st, 0);
    want("two_swapper", WIFEXITED(st) ? WEXITSTATUS(st) : 0, 0);
    /* Nothing came to <away>, nothing went, and what is there is whole. */
    struct stat s;
    const char *none[] = { "h", "made", "sub", "sock" };
    char p[320];
    for (int i = 0; i < 4; i++) { snprintf(p, sizeof p, "%s/%s", away, none[i]); want("two_outside", err(lstat(path(p), &s)), ENOENT); }
    snprintf(p, sizeof p, "%s/g", away);
    want("two_outside_kept", stat(path(p), &s) ? errno : s.st_size == 6 && s.st_nlink == 1 ? 0 : 1, 0);
    snprintf(p, sizeof p, "%s/x", by);
    if (lstat(path(p), &s) == 0 && S_ISLNK(s.st_mode)) want("two_back", err(exchange(by)), 0);
    const char *left[] = { "made", "sub", "sock", "h" };
    for (int i = 0; i < 4; i++) { snprintf(p, sizeof p, "%s/x/%s", by, left[i]); if (unlink(path(p))) rmdir(path(p)); }
}
static void t_race_two(void) { race_two("ok/swap", "ok/swap", "no"); }

static void put(const char *name, const char *text, int mode) {
    int fd = open(path(name), O_CREAT | O_TRUNC | O_WRONLY, mode);
    if (fd < 0 || write(fd, text, strlen(text)) < 0 || fchmod(fd, mode)) { printf("setup %s: FAIL %s\n", name, strerror(errno)); bad++; }
    close(fd);
}

/* "no/src" is mounted on "ok/mnt": a file counts with what is above the way it is reached by. */
static void bound_rules(void) {
    confine(path("ok"), READ_FILE);
    want("bind_above_mount", opens(path("ok/mnt/f"), O_RDONLY), 0);
    want("bind_above_mount_below", opens(path("ok/mnt/x/f"), O_RDONLY), 0);
    want("bind_source_denied", opens(path("no/src/f"), O_RDONLY), EACCES);
    want("bind_link_denied", opens(path("ok/mnt/l/f"), O_RDONLY), EACCES);
    want("bind_up_denied", opens(path("ok/mnt/../../no/f"), O_RDONLY), EACCES);
}
static void bound_source(void) {
    confine(path("no/src/x"), READ_FILE);
    want("bind_rule_on_source", opens(path("ok/mnt/x/f"), O_RDONLY), 0);
    want("bind_rule_on_source_there", opens(path("no/src/x/f"), O_RDONLY), 0);
    want("bind_rule_on_source_beside", opens(path("ok/mnt/f"), O_RDONLY), EACCES);
}
static void bound_race(void) { race_two("ok/mnt", "no/src", "no"); }
static void bound_race_top(void) { race_two("ok/mnt", "no/src", "no/top"); }
static void bound(void) {
    if (mount(path("no/src"), path("ok/mnt"), NULL, MS_BIND, NULL)) { printf("bind_mount: SKIP %s\n", strerror(errno)); return; }
    group("bind_rules", bound_rules);
    group("bind_source", bound_source);
    group("bind_race", bound_race);
    /* The same with a link to the root of another file system. */
    if (mount("none", path("no/top"), "tmpfs", 0, NULL)) printf("bind_race_top: SKIP %s\n", strerror(errno));
    else {
        put("no/top/f", "secret", 0644);
        put("no/top/g", "secret", 0644);
        want("top_link", err(unlink(path("no/src/l")) ? -1 : symlink("../../no/top", path("no/src/l"))), 0);
        group("bind_race_top", bound_race_top);
        want("top_link_back", err(unlink(path("no/src/l")) ? -1 : symlink("../../no", path("no/src/l"))), 0);
        want("top_umount", err(umount2(path("no/top"), 0)), 0);
    }
    want("bind_umount", err(umount2(path("ok/mnt"), 0)), 0);
}
static void t_bound_ns(void) {
    if (unshare(CLONE_NEWNS) || mount("none", "/", NULL, MS_REC | MS_PRIVATE, NULL)) { printf("bind_namespace: SKIP %s\n", strerror(errno)); return; }
    bound();
}

static void copy_self(const char *name) {
    static char b[65536];
    int in = open("/proc/self/exe", O_RDONLY), out = open(path(name), O_CREAT | O_TRUNC | O_WRONLY, 0755);
    ssize_t n;
    while ((n = read(in, b, sizeof b)) > 0) if (write(out, b, n) != n) break;
    if (n) { printf("setup %s: FAIL\n", name); bad++; }
    close(in);
    close(out);
}
static void run_inherit(void) { t_inherit("/proc/self/exe"); }

int main(int argc, char **argv) {
    if (argc == 3 && !strcmp(argv[1], "--probe")) return opens(argv[2], O_RDONLY);
    if (create(NULL, 0, 1) < 0) {
        int e = errno;
        want("off_version", e, EOPNOTSUPP);
        want("off_create", err(create(&(uint64_t){ READ_FILE }, 8, 0)), EOPNOTSUPP);
        want("off_restrict", err(restrict_self(0, 0)), EOPNOTSUPP);
        if (argc > 2 && !strcmp(argv[2], "on")) { printf("landlock is off: FAIL\n"); bad++; }
        printf("LANDLOCKTEST: %s (off)\n", bad ? "FAIL" : "PASS");
        return bad != 0;
    }
    if (argc > 3) link_secs = atoi(argv[3]);
    snprintf(root, sizeof root, "%s/landlock.XXXXXX", argc > 1 ? argv[1] : "/tmp");
    if (!mkdtemp(root) || chmod(root, 0755)) { perror("mkdtemp"); return 1; }
    char *real = realpath(root, NULL);
    if (real) { snprintf(root, sizeof root, "%s", real); free(real); }
    const char *dirs[] = { "ok", "ok/sub", "ok/empty", "ok/swap", "ok/swap/a", "ok/swap/b", "ok/swap/x", "ok/mnt",
                           "no", "no/empty", "no/top", "no/src", "no/src/x" };
    for (size_t i = 0; i < sizeof dirs / sizeof *dirs; i++) if (mkdir(path(dirs[i]), 0755)) { perror(dirs[i]); bad++; }
    put("ok/f", "f", 0644);
    put("ok/sub/f", "f", 0644);
    put("ok/swap/a/f", "A", 0644);
    put("ok/swap/b/f", "B", 0644);
    put("ok/swap/x/f", "X", 0644);
    put("no/src/f", "f", 0644);
    put("no/src/x/f", "X", 0644);
    put("ok/script", "#!/bin/sh\nexit 0\n", 0755);
    put("no/f", "secret", 0644);
    put("no/g", "secret", 0644);
    copy_self("ok/prog");
    if (symlink("../no/f", path("ok/to_no")) || symlink("../ok/f", path("no/to_ok"))
        || symlink("../../no", path("ok/swap/l")) || symlink("../../no", path("no/src/l"))) { perror("symlink"); bad++; }
    group("arguments", t_arguments);
    group("privilege", t_privilege);
    group("open", t_open);
    group("rights", t_rights);
    group("names", t_names);
    group("layers", t_layers);
    group("inherit", run_inherit);
    group("race", t_race);
    group("race_two", t_race_two);
    bound();
    group("bind_namespace", t_bound_ns);
    const char *files[] = { "ok/f", "ok/new", "ok/sub/f", "ok/swap/a/f", "ok/swap/b/f", "ok/swap/x/f", "ok/swap/l", "no/src/f", "no/src/x/f", "no/src/l",
                            "ok/script", "ok/prog", "ok/to_no", "no/f", "no/g", "no/to_ok" };
    for (size_t i = 0; i < sizeof files / sizeof *files; i++) unlink(path(files[i]));
    for (size_t i = sizeof dirs / sizeof *dirs; i-- > 0;) rmdir(path(dirs[i]));
    want("cleanup", err(rmdir(root)), 0);
    printf("LANDLOCKTEST: %s\n", bad ? "FAIL" : "PASS");
    return bad != 0;
}
