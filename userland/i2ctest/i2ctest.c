/* i2ctest: /dev/i2c-N (Linux i2c-dev ABI) against the kernel's test adapter (boot with i2c.stub=1).
 * Without an adapter it prints SKIP and exits 0. Checks the read paths, the write policy (SPD and the
 * default dev_write=0 refuse writes with EPERM, the byte stays unchanged) and the error codes. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

#define I2C_SLAVE 0x0703
#define I2C_FUNCS 0x0705
#define I2C_SLAVE_FORCE 0x0706
#define I2C_RDWR 0x0707
#define I2C_SMBUS 0x0720
#define F_I2C 0x1
#define F_QUICK 0x10000
#define WR 0
#define RD 1

union sdata { uint8_t byte; uint16_t word; uint8_t block[34]; };
struct sioctl { uint8_t rw; uint8_t cmd; uint32_t size; union sdata *data; };
struct rdwr { void *msgs; uint32_t n; };

static int fails;
#define CHECK(c) do { if (!(c)) { printf("i2ctest: FAIL %s:%d: %s (errno %d)\n", __FILE__, __LINE__, #c, errno); fails++; } } while (0)

static int xfer(int fd, uint8_t rw, uint8_t cmd, uint32_t size, union sdata *d)
{
	struct sioctl a = { rw, cmd, size, d };
	return ioctl(fd, I2C_SMBUS, &a);
}
static int slave(int fd, int addr) { return ioctl(fd, I2C_SLAVE_FORCE, addr); }

int main(void)
{
	int fd = open("/dev/i2c-0", O_RDWR);
	if (fd < 0) { printf("i2ctest: SKIP (no /dev/i2c-0: boot with i2c.stub=1)\n"); return 0; }
	struct stat st;
	CHECK(fstat(fd, &st) == 0 && S_ISCHR(st.st_mode) && (st.st_mode & 0777) == 0600);
	unsigned long funcs = 0;
	CHECK(ioctl(fd, I2C_FUNCS, &funcs) == 0);
	CHECK((funcs & F_QUICK) && !(funcs & F_I2C));

	union sdata d;
	/* reads: device 0x50 holds i, 0x51 holds i ^ 0x10 */
	CHECK(slave(fd, 0x50) == 0);
	memset(&d, 0, sizeof d);
	CHECK(xfer(fd, RD, 5, 2, &d) == 0 && d.byte == 5);
	memset(&d, 0, sizeof d);
	CHECK(xfer(fd, RD, 6, 3, &d) == 0 && d.word == 0x0706);
	memset(&d, 0, sizeof d); d.block[0] = 4;
	CHECK(xfer(fd, RD, 8, 8, &d) == 0 && d.block[0] == 4 && d.block[1] == 8 && d.block[4] == 11);
	CHECK(slave(fd, 0x51) == 0);
	memset(&d, 0, sizeof d);
	CHECK(xfer(fd, RD, 5, 2, &d) == 0 && d.byte == (5 ^ 0x10));
	CHECK(xfer(fd, RD, 0, 0, NULL) == 0);                       /* QUICK read probe */

	/* writes: SPD is never written, the rest needs i2c.dev_write=1 */
	CHECK(slave(fd, 0x50) == 0);
	d.byte = 0xAA;
	CHECK(xfer(fd, WR, 5, 2, &d) == -1 && errno == EPERM);
	CHECK(xfer(fd, WR, 0, 0, NULL) == -1 && errno == EPERM);   /* QUICK write to an SPD address */
	memset(&d, 0, sizeof d);
	CHECK(xfer(fd, RD, 5, 2, &d) == 0 && d.byte == 5);           /* unchanged */
	CHECK(slave(fd, 0x20) == 0);
	d.byte = 0x77;
	CHECK(xfer(fd, WR, 3, 2, &d) == -1 && errno == EPERM);
	CHECK(xfer(fd, WR, 0, 0, NULL) == 0);                       /* QUICK write probe elsewhere is allowed */

	/* errors */
	CHECK(slave(fd, 0x41) == 0);
	CHECK(xfer(fd, RD, 0, 2, &d) == -1 && errno == ENXIO);
	CHECK(ioctl(fd, I2C_SLAVE, 0x80) == -1 && errno == EINVAL);
	CHECK(ioctl(fd, 0x7777, 0) == -1 && errno == ENOTTY);
	struct rdwr r = { NULL, 1 };
	CHECK(ioctl(fd, I2C_RDWR, &r) == -1 && errno == EOPNOTSUPP);
	char b[4];
	CHECK(read(fd, b, 4) == -1 && errno == EOPNOTSUPP);
	close(fd);
	CHECK(open("/dev/i2c-9", O_RDWR) < 0);
	if (fails) { printf("i2ctest: %d FAILED\n", fails); return 1; }
	printf("i2ctest: PASS\n");
	return 0;
}
