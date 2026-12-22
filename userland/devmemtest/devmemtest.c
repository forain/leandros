/* devmemtest: /dev/mem with Linux STRICT_DEVMEM semantics.
 *   devmemtest            self-test (QEMU: x86_64 HPET, aarch64 virtio-mmio)
 *   devmemtest pi         self-test on a Raspberry Pi 5 (GIC-600 GICD_IIDR, RAM at 0)
 *                         (also chosen automatically when the DT says bcm2712)
 *   devmemtest read ADDR  print the 32-bit register at physical ADDR (read only)
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

static int fails;
#define CHECK(c) do { if (!(c)) { printf("devmemtest: FAIL %s:%d: %s (errno %d)\n", __FILE__, __LINE__, #c, errno); fails++; } } while (0)

#if defined(__x86_64__)
/* QEMU q35 HPET: general capabilities register, vendor id 0x8086 in bits 31:16. */
#define QEMU_MMIO_ADDR 0xFED00000ULL
#define QEMU_MMIO_MASK 0xFFFF0000u
#define QEMU_MMIO_WANT 0x80860000u
#define QEMU_RAM_ADDR  0x04000000ULL
#define LOW_RAM_ADDR   0ULL   /* unused on x86_64 */
#else
/* QEMU virt virtio-mmio transport 0: magic "virt". */
#define QEMU_MMIO_ADDR 0x0A000000ULL
#define QEMU_MMIO_MASK 0xFFFFFFFFu
#define QEMU_MMIO_WANT 0x74726976u
#define QEMU_RAM_ADDR  0x50000000ULL
#define LOW_RAM_ADDR   0x40000000ULL /* lowest QEMU virt RAM */
/* Raspberry Pi 5: GIC-600 distributor GICD_IIDR (base 0x107fff9000 + 8). */
#define PI_MMIO_ADDR   0x107FFF9008ULL
#define PI_MMIO_WANT   0x0200143Bu
#endif

static uint64_t MMIO_ADDR = QEMU_MMIO_ADDR, RAM_ADDR = QEMU_RAM_ADDR;
static uint32_t MMIO_MASK = QEMU_MMIO_MASK, MMIO_WANT = QEMU_MMIO_WANT;
#if defined(__aarch64__)
static uint64_t LOWEST_RAM = LOW_RAM_ADDR;
static int is_pi;

static int dt_is_pi(void)
{
    char b[512];
    int fd = open("/proc/device-tree/compatible", O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, b, sizeof b - 1);
    close(fd);
    if (n <= 0) return 0;
    for (ssize_t i = 0; i < n; i++) if (!b[i]) b[i] = ' ';
    b[n] = 0;
    return strstr(b, "bcm2712") != NULL;
}
#endif

static int ram_refused(int fd, char *b, uint64_t a, const char *what)
{
    int ok = 1;
    errno = 0;
    if (!(pread(fd, b, 8, a) < 0 && errno == EPERM)) {
        printf("devmemtest: FAIL %s %llx: read not refused (errno %d); write skipped\n", what, (unsigned long long)a, errno);
        fails++;
        return 0;
    }
    errno = 0; if (!(pwrite(fd, b, 8, a) < 0 && errno == EPERM)) { printf("devmemtest: FAIL %s %llx: write not refused\n", what, (unsigned long long)a); fails++; ok = 0; }
    errno = 0; if (!(mmap(0, 4096, PROT_READ, MAP_SHARED, fd, a) == MAP_FAILED && errno == EPERM)) { printf("devmemtest: FAIL %s %llx: mmap not refused (errno %d)\n", what, (unsigned long long)a, errno); fails++; ok = 0; }
    return ok;
}

static int as_user(void)
{
    int fd = open("/dev/mem", O_RDONLY);
    int e = errno;
    if (fd >= 0) close(fd);
    return fd >= 0 ? 0 : e;
}

int main(int argc, char **argv)
{
    if (argc == 3 && !strcmp(argv[1], "read")) {
        uint64_t a = strtoull(argv[2], 0, 0);
        uint32_t v = 0;
        int fd = open("/dev/mem", O_RDONLY);
        if (fd < 0 || pread(fd, &v, 4, a) != 4) { printf("devmemtest: read %llx failed errno %d\n", (unsigned long long)a, errno); return 1; }
        printf("devmemtest: read %llx = 0x%08x\n", (unsigned long long)a, v);
        return 0;
    }
#if defined(__aarch64__)
    if ((argc == 2 && !strcmp(argv[1], "pi")) || dt_is_pi()) {
        is_pi = 1;
        MMIO_ADDR = PI_MMIO_ADDR; MMIO_MASK = 0xFFFFFFFFu; MMIO_WANT = PI_MMIO_WANT;
        LOWEST_RAM = 0; /* Pi 5 RAM starts at 0; firmware/armstub lives there */
    }
#endif
    struct stat st;
    CHECK(stat("/dev/mem", &st) == 0 && S_ISCHR(st.st_mode) && major(st.st_rdev) == 1 && minor(st.st_rdev) == 1);
    CHECK(access("/dev/kmem", F_OK) != 0);

    int fd = open("/dev/mem", O_RDWR);
    CHECK(fd >= 0);
    if (fd < 0) { printf("devmemtest: %d failures\n", fails); return 1; }
    uint32_t v = 0;
    CHECK(pread(fd, &v, 4, MMIO_ADDR) == 4);
    CHECK((v & MMIO_MASK) == MMIO_WANT);
    printf("devmemtest: mmio %llx = 0x%08x\n", (unsigned long long)MMIO_ADDR, v);
    uint32_t v2 = 0;
    CHECK(lseek(fd, MMIO_ADDR, SEEK_SET) == (off_t)MMIO_ADDR);
    CHECK(read(fd, &v2, 4) == 4 && v2 == v);
    CHECK(lseek(fd, 0, SEEK_CUR) == (off_t)(MMIO_ADDR + 4));

    /* RAM is refused (EPERM) for read, write and mmap. The read is checked
     * first; if it was NOT refused the write is skipped (never write to RAM
     * the read showed is unprotected). Returns 1 if every access was refused. */
    char b[8];
    int ram_ok = ram_refused(fd, b, RAM_ADDR, "ram");
#if defined(__aarch64__)
    /* The lowest RAM address (firmware-reserved bottom of RAM on a Pi) is RAM
     * too: Linux page_is_ram follows the DT /memory ranges, not what is free. */
    int low_ok = ram_refused(fd, b, LOWEST_RAM, "lowest ram");
    int zero_ok = 1;
    if (is_pi) {
        zero_ok = ram_refused(fd, b, 0, "phys 0");
        if (zero_ok && ram_ok && low_ok)
            printf("devmemtest: pi: phys 0 and %llx refused\n", (unsigned long long)RAM_ADDR);
        else
            printf("devmemtest: pi: RAM NOT refused (phys0 %s, %llx %s)\n", zero_ok ? "ok" : "BAD",
                   (unsigned long long)RAM_ADDR, ram_ok ? "ok" : "BAD");
    }
#endif
    (void)ram_ok;

    /* mmap of the device page reads the same value. */
    volatile uint32_t *p = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, MMIO_ADDR & ~0xFFFULL);
    CHECK(p != MAP_FAILED);
    if (p != MAP_FAILED) {
        CHECK(p[(MMIO_ADDR & 0xFFF) / 4] == v);
        munmap((void *)p, 4096);
    }
    close(fd);

    /* Non-root: open is EPERM. */
    pid_t c = fork();
    if (c == 0) {
        if (setresuid(1000, 1000, 1000) != 0) _exit(2);
        _exit(as_user() == EPERM ? 0 : 3);
    }
    int ws = 0;
    CHECK(waitpid(c, &ws, 0) == c && WIFEXITED(ws) && WEXITSTATUS(ws) == 0);

    printf("devmemtest: %s\n", fails ? "FAIL" : "PASS");
    return fails ? 1 : 0;
}
