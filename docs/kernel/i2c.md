# I2C and SMBus

The kernel has an I2C core with a registry of adapters, SMBus emulation over raw I2C, and `/dev/i2c-N` with the Linux i2c-dev ABI, so that `i2cdetect`, `i2cget` and `decode-dimms` work. Two kinds of adapter exist: the DesignWare controllers of Intel laptops (built in, used by the I2C touchpad) and the Intel i801 SMBus host. Writes from user space are restricted more than on Linux, because a stray SMBus write can damage memory modules.

| Piece | Where |
|---|---|
| Core: adapters, SMBus emulation, write policy, test adapter (pure logic, host tests in `drivers/i2c-tests`) | [drivers/src/i2c/](../../drivers/src/i2c) |
| `/dev/i2c-N` | [kernel/src/i2c_dev.rs](../../kernel/src/i2c_dev.rs) |
| Exports for modules | [kernel/src/kmod/exports/i2c.rs](../../kernel/src/kmod/exports/i2c.rs) |
| i801 host | [drivers/src/i2c_i801_hw.rs](../../drivers/src/i2c_i801_hw.rs) (hardware), `drivers/src/i2c_i801.rs` (built in), [modules/i2c-i801](../../modules/i2c-i801) (module) |

## Configuration

| Kconfig | Default | |
|---|---|---|
| `I2C` (bool) | `y` | the core; no hardware access by itself |
| `I2C_CHARDEV` (bool) | `y` | `/dev/i2c-N` |
| `I2C_I801` (tristate, x86-64) | `m` | the i801 host; built in when `CONFIG_MODULES` is unset |
| `I2C_HID` (bool, x86-64) | `y` | DesignWare I2C, ACPI I2C and the precision touchpad |

| Command-line option | Effect |
|---|---|
| `i2c.dev_write=1` | allow writes through `/dev/i2c-N` (see the write policy) |
| `i2c.stub=1` | register a test adapter: EEPROMs at 0x50 to 0x57, a scratch device at 0x20 |
| `i2c_i801.disable=1` | do not use the i801 host |
| `i2c_i801.block=0` | no block transfers on the i801 host |

## `/dev/i2c-N`

Character device 89:N, mode 0600, owner root. Adapter numbers are never used again. The ioctls are `I2C_SLAVE`, `I2C_SLAVE_FORCE`, `I2C_FUNCS`, `I2C_RDWR`, `I2C_SMBUS`, `I2C_PEC`, `I2C_RETRIES` and `I2C_TIMEOUT`, plus `read` and `write`.

**Write policy.**

- Reads and QUICK probes pass.
- Other writes through `/dev/i2c-N` are `EPERM` unless the command line has `i2c.dev_write=1`.
- On an SMBus host adapter (`protect` set) writes to 0x50 to 0x57 (memory-module EEPROMs) and 0x08 to 0x0B are always refused, also with the option. A driver in the kernel may write only 0x36 and 0x37 there (the page select of DDR4 EEPROMs).
- QUICK writes to 0x30 to 0x37 and 0x50 to 0x5F are refused; `i2cdetect` uses a read there.

There is no `/sys/bus/i2c` and no `/sys/class/i2c-dev`, so `i2cdetect -l` lists nothing.

## Adapters

- **Built in:** the DesignWare LPSS controllers (`dw_i2c`): raw I2C, with SMBus emulated. The touchpad driver (`i2c_hid`) uses the same controller under the adapter's lock.
- **From a module:** `kapi_i2c_adapter_register` (the module can be unloaded), `kapi_i2c_smbus`, `kapi_i2c_client_register` and `kapi_i2c_claim_io`. The last one covers firmware that uses the same registers: an ACPI access to the claimed I/O range takes the adapter's lock and makes the driver stand down with `EBUSY`, as Linux's i801 driver does.

## The i801 SMBus host

The adapter registers as `SMBus I801 adapter` with `protect` set.

- **Devices:** PCI 8086:2930 (QEMU q35), 9d23 (Sunrise Point-LP), a123, a2a3, 9da3, a323, 02a3, 06a3, 34a3, a0a3, 43a3, 7aa3, 51a3, 54a3.
- **Transfers:** QUICK, BYTE, BYTE_DATA, WORD_DATA, PROC_CALL, BLOCK_DATA and I2C block read (with the 32-byte buffer; byte by byte on 8086:2930, whose QEMU model has nothing else).
- **Not implemented:** I2C block write, BLOCK_PROC_CALL, PEC, host notify, interrupts.
- **How a transfer runs.** The host is polled, 200 ms at most per transfer. The driver takes the host's in-use bit (which firmware honours too; `EBUSY` after 100 ms), refuses a busy host, clears old status flags, runs the transfer and releases the bit.
- **Probe.** A host that firmware has set up for SMI or for I2C mode is left alone. I/O decoding and the host enable are switched on if firmware left them off, and the old value is restored at unload and before a kexec. The TCO registers are never touched.

## Tests

| Suite | What it does |
|---|---|
| `smbus` | `/bin/i2ctest` against the test adapter (`i2c.stub=1`) |
| `smbus801` | `/bin/i801test` on QEMU q35; the kernel variant `smbusmod` builds the host as a module |

## See also

- [modules.md](modules.md): how the i801 module is loaded
- [../hardware/pc.md](../hardware/pc.md): the laptop's touchpad and sensors
