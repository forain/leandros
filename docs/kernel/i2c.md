# I2C / SMBus core and /dev/i2c-N

Lane i2ccore (design: orch `lapsmbus-pmc.md`). Code: `drivers/src/i2c/{bus,smbus,dev,stub}.rs` (pure logic, host tests in
`drivers/i2c-tests`), `kernel/src/i2c_dev.rs` (the `/dev/i2c-N` port, user copies), `kernel/src/kmod/exports/i2c.rs` (kapi).

- Kconfig `I2C` (bool, y) and `I2C_CHARDEV` (bool, y). The core is always compiled; `I2C_CHARDEV` gates `/dev/i2c-N`.
- Adapters register with `drivers::i2c::bus::register`; `N` is never reused. Built-in: DesignWare LPSS controllers
  (`dw_i2c`, raw I2C, SMBus emulated; `i2c_hid` keeps calling `dw_i2c::xfer`, now under the adapter mutex).
  Modules: `kapi_i2c_adapter_register` (`RegKind::I2C`, unloadable), `kapi_i2c_smbus`, `kapi_i2c_client_register`,
  `kapi_i2c_claim_io` (AML `SystemIO` accesses to the claimed window take the adapter mutex and make the OS driver stand
  down with EBUSY, as Linux `i801_acpi_io_handler`).
- ABI: Linux i2c-dev (`I2C_SLAVE[_FORCE]`, `I2C_FUNCS`, `I2C_RDWR`, `I2C_SMBUS`, `I2C_PEC`, `I2C_RETRIES/TIMEOUT`, read/write).
  Node mode 0600 root:root, char major 89.
- Write policy (deliberately stricter than Linux): reads and QUICK probes pass; other writes through `/dev/i2c-N` are EPERM
  unless the command line has `i2c.dev_write=1`; on a `protect` (SMBus host) adapter writes to 0x50-0x57 and 0x08-0x0B are
  refused always, and a kernel client may only write 0x36/0x37 (ee1004 page select). QUICK writes to 0x30-0x37 and 0x50-0x5F
  are refused (i2cdetect uses read-byte there).
- Test: `i2c.stub=1` registers a fake SMBus host (EEPROMs at 0x50-0x57, scratch device at 0x20); `/bin/i2ctest` (runtests suite
  `smbus`) skips when there is no `/dev/i2c-0`.
- Not done here: `/sys/bus/i2c`, `/sys/class/i2c-dev` (no sysfs provider yet; needed for `i2cdetect -l`).
