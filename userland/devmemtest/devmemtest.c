/* devmemtest: /dev/mem with Linux STRICT_DEVMEM semantics.
 *   devmemtest            self-test (QEMU: x86_64 HPET, aarch64 virtio-mmio)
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
#define MMIO_ADDR 0xFED00000ULL
#define MMIO_MASK 0xFFFF0000u
#define MMIO_WANT 0x80860000u
#define RAM_ADDR  0x04000000ULL
#else
/* QEMU virt virtio-mmio transport 0: magic "virt". */
#define MMIO_ADDR 0x0A000000ULL
#define MMIO_MASK 0xFFFFFFFFu
#define MMIO_WANT 0x74726976u
#define RAM_ADDR  0x50000000ULL
#endif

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

    /* RAM is refused (EPERM) for read, write and mmap. */
    char b[8];
    errno = 0; CHECK(pread(fd, b, 8, RAM_ADDR) < 0 && errno == EPERM);
    errno = 0; CHECK(pwrite(fd, b, 8, RAM_ADDR) < 0 && errno == EPERM);
    errno = 0; CHECK(mmap(0, 4096, PROT_READ, MAP_SHARED, fd, RAM_ADDR) == MAP_FAILED && errno == EPERM);

    /* mmap of the device page reads the same value. */
    volatile uint32_t *p = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, MMIO_ADDR);
    CHECK(p != MAP_FAILED);
    if (p != MAP_FAILED) {
        CHECK(p[0] == v);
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
