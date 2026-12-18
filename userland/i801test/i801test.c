/* i801test: the real i801 SMBus host (QEMU q35 ICH9 with its SPD EEPROMs at 0x50-0x57) through /dev/i2c-N.
 * Picks the first /dev/i2c-N that offers SMBus I2C-block read but no raw I2C (the i801 profile); prints SKIP and
 * exits 0 when there is none. Checks FUNCS, read paths agreeing with each other, and the write policy:
 * SPD (0x50-0x57) and 0x08-0x0B are refused with EPERM whatever i2c.dev_write says, other writes are EPERM by
 * default, and the SPD bytes are unchanged afterwards. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define I2C_SLAVE_FORCE 0x0706
#define I2C_FUNCS 0x0705
#define I2C_RDWR 0x0707
#define I2C_SMBUS 0x0720
#define F_I2C 0x1
#define F_QUICK 0x10000
#define F_BYTE_DATA 0x180000
#define F_WORD_DATA 0x600000
#define F_I2C_BLOCK_RD 0x4000000
#define WR 0
#define RD 1

union sdata { uint8_t byte; uint16_t word; uint8_t block[34]; };
struct sioctl { uint8_t rw; uint8_t cmd; uint32_t size; union sdata *data; };
struct rdwr { void *msgs; uint32_t n; };

static int fails;
#define CHECK(c) do { if (!(c)) { printf("i801test: FAIL %s:%d: %s (errno %d)\n", __FILE__, __LINE__, #c, errno); fails++; } } while (0)

static int xfer(int fd, uint8_t rw, uint8_t cmd, uint32_t size, union sdata *d)
{
	struct sioctl a = { rw, cmd, size, d };
	return ioctl(fd, I2C_SMBUS, &a);
}
static int slave(int fd, int addr) { return ioctl(fd, I2C_SLAVE_FORCE, addr); }

int main(void)
{
	int fd = -1;
	char path[32];
	unsigned long funcs = 0;
	for (int n = 0; n < 128 && fd < 0; n++) {
		snprintf(path, sizeof path, "/dev/i2c-%d", n);
		int f = open(path, O_RDWR);
		if (f < 0) continue;
		if (ioctl(f, I2C_FUNCS, &funcs) == 0 && (funcs & F_I2C_BLOCK_RD) && !(funcs & F_I2C)) fd = f; else close(f);
	}
	if (fd < 0) { printf("i801test: SKIP (no i801-like /dev/i2c-N)\n"); return 0; }
	printf("i801test: using %s funcs %#lx\n", path, funcs);
	CHECK((funcs & F_QUICK) && (funcs & F_BYTE_DATA) && (funcs & F_WORD_DATA));

	/* SPD of DIMM 0: read paths must agree */
	union sdata d;
	uint8_t spd[16];
	CHECK(slave(fd, 0x50) == 0);
	for (int i = 0; i < 16; i++) {
		memset(&d, 0, sizeof d);
		CHECK(xfer(fd, RD, i, 2, &d) == 0);
		spd[i] = d.byte;
	}
	printf("i801test: SPD[0..7] = %02x %02x %02x %02x %02x %02x %02x %02x\n", spd[0], spd[1], spd[2], spd[3], spd[4], spd[5], spd[6], spd[7]);
	memset(&d, 0, sizeof d);
	CHECK(xfer(fd, RD, 2, 3, &d) == 0 && d.word == (uint16_t)(spd[2] | spd[3] << 8));
	memset(&d, 0, sizeof d); d.block[0] = 8;
	CHECK(xfer(fd, RD, 0, 8, &d) == 0 && d.block[0] == 8 && memcmp(d.block + 1, spd, 8) == 0);
	memset(&d, 0, sizeof d); d.block[0] = 16;
	CHECK(xfer(fd, RD, 0, 8, &d) == 0 && d.block[0] == 16 && memcmp(d.block + 1, spd, 16) == 0);
	memset(&d, 0, sizeof d); d.block[0] = 32;
	CHECK(xfer(fd, RD, 0, 8, &d) == 0 && d.block[0] == 32 && memcmp(d.block + 1, spd, 16) == 0);
	CHECK(xfer(fd, RD, 0, 0, NULL) == 0);                       /* QUICK read probe at 0x50 */

	/* writes */
	d.byte = 0xAA;
	CHECK(xfer(fd, WR, 3, 2, &d) == -1 && errno == EPERM);       /* SPD: always refused */
	CHECK(xfer(fd, WR, 0, 0, NULL) == -1 && errno == EPERM);    /* QUICK write to an SPD address */
	d.block[0] = 4; d.block[1] = 1;
	CHECK(xfer(fd, WR, 0, 8, &d) == -1 && errno == EPERM);
	CHECK(slave(fd, 0x09) == 0);
	CHECK(xfer(fd, WR, 0, 2, &d) == -1 && errno == EPERM);       /* 0x08-0x0B: always refused */
	CHECK(slave(fd, 0x20) == 0);
	CHECK(xfer(fd, WR, 0, 2, &d) == -1 && errno == EPERM);       /* default dev_write=0 */
	CHECK(slave(fd, 0x50) == 0);
	for (int i = 0; i < 16; i++) {
		memset(&d, 0, sizeof d);
		CHECK(xfer(fd, RD, i, 2, &d) == 0 && d.byte == spd[i]);   /* unchanged */
	}

	/* errors */
	CHECK(slave(fd, 0x41) == 0);
	CHECK(xfer(fd, RD, 0, 2, &d) == -1 && errno == ENXIO);       /* nothing there: NAK */
	/* raw I2C is not offered: a well-formed one-byte read message answers EOPNOTSUPP */
	uint8_t rb[1];
	struct { uint16_t addr, flags, len, pad; void *buf; } m = { 0x50, RD, 1, 0, rb };
	struct rdwr r = { &m, 1 };
	CHECK(ioctl(fd, I2C_RDWR, &r) == -1 && errno == EOPNOTSUPP);
	/* repeat many times: the semaphore must come back every time */
	CHECK(slave(fd, 0x50) == 0);
	for (int i = 0; i < 200; i++) { memset(&d, 0, sizeof d); if (xfer(fd, RD, 0, 2, &d) != 0 || d.byte != spd[0]) { CHECK(0); break; } }
	close(fd);
	if (fails) { printf("i801test: %d FAILED\n", fails); return 1; }
	printf("i801test: PASS\n");
	return 0;
}
