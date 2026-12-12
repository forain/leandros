/* forkbench: fork/exec cost microbench. usage: forkbench <mode> <iters> [exe]
 * modes: fork (fork+_exit+wait), vfork (vfork+_exit+wait), spawn (posix_spawn exe), exec (fork+execv exe+wait)
 * With FB_PAD=<kib> compiled in (-DPAD_KIB=2048) the binary carries that much touched rodata (the "big static" case).
 * Prints median and mean us/op over 5 chunks. */
#define _GNU_SOURCE
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/wait.h>
extern char **environ;
#ifdef PAD_KIB
static const volatile char pad[PAD_KIB * 1024] = {1};
#endif
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e6 + t.tv_nsec / 1e3; }
static int cmp(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }
int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "nop")) {
#ifdef PAD_KIB
        volatile char s = 0; for (int i = 0; i < PAD_KIB * 1024; i += 4096) s += pad[i]; (void)s;
#endif
        return 0;
    }
    if (argc < 3) return 2;
    const char *mode = argv[1]; long n = atol(argv[2]); char *exe = argc > 3 ? argv[3] : argv[0];
    double ch[5]; long per = n / 5;
    for (int c = 0; c < 5; c++) {
        double t0 = now();
        for (long i = 0; i < per; i++) {
            pid_t p; int st;
            if (!strcmp(mode, "spawn")) { char *av[] = {exe, "nop", 0}; if (posix_spawn(&p, exe, 0, 0, av, environ)) return 3; }
            else if (!strcmp(mode, "vfork")) { p = vfork(); if (p == 0) _exit(0); }
            else { p = fork(); if (p == 0) { if (!strcmp(mode, "exec")) { char *av[] = {exe, "nop", 0}; execv(exe, av); } _exit(0); } }
            if (p < 0) return 4;
            waitpid(p, &st, 0);
            if (strcmp(mode, "fork") && strcmp(mode, "vfork") && (!WIFEXITED(st) || WEXITSTATUS(st))) { puts("child failed"); return 5; }
        }
        ch[c] = (now() - t0) / per;
    }
    double s = 0; for (int i = 0; i < 5; i++) s += ch[i];
    qsort(ch, 5, sizeof *ch, cmp);
    printf("%s %s n=%ld median_us=%.1f mean_us=%.1f\n", mode, argc > 3 ? exe : "self", n, ch[2], s / 5);
    return 0;
}
