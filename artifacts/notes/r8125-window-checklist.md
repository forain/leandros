# RTL8125B bare-metal window checklist (desktop, 10ec:8125 rev 05)

Code: lane/r8125 (`drivers/src/r8169.rs`, `r8169_hw.rs`). Everything below needs the real NIC; QEMU has no RTL8125.
Rules: do not touch the ESP/partitions/NVRAM except as the window plan allows; no MAC addresses or LAN IPs in committed logs (redact before pasting into the repo).

Before the window
1. Kernel built from lane/r8125 (x86_64 release), root image built with `scripts/alpine_firmware.py stage x86_64` done, so `/lib/firmware/rtl_nic/rtl8125b-2.fw` is in the image (check: `ls -l /lib/firmware/rtl_nic/rtl8125b-2.fw`, 3328 bytes).
2. Cable the 8125 port to the switch (2.5G capable port if available; a 1G port still tests the 1000 path).

Boot and capture `dmesg | grep '\[r8169\]'`. Expected, in order:
1. `found 10ec:8125 at ... (rev 05 ...)`, then `chip RTL8125B XID 641 MAC version 63`. If it says "UNKNOWN revision", the XID differs: record TxConfig and stop.
2. `MAC xx:.. (from IDR)` valid (or `MAC0_BKP`).
3. `interrupt: MSI vector ...`. If it says none/polled, note it and continue (polled works).
4. `firmware: /lib/firmware/rtl_nic/rtl8125b-2.fw loaded (3328 bytes, version 'rtl8125b-2_0.0.2 07/13/20', 800 actions)`.
5. `PHY configured in N ms; PHY id 001cc840` style id (RTL8125B internal PHY; write down the real value).
6. `autonegotiation started (10/100/1000/2500)`.
7. `eth0: link up 2500 Mbps full-duplex ...` on a 2.5G port (1000 on a gigabit port).

Functional checks (stop at the first failure and dump `r8169.debug=1` output: add `r8169.debug=1` to the kernel command line for the first try)
1. Link: speed matches the switch port (2500 on 2.5G, 1000 on 1G); unplug/replug gives `link down` then `link up` again; `LINK_GEN` bump restarts DHCP.
2. Address: DHCP lease on eth0, or static (`ip addr add ... dev eth0`) if the LAN has no DHCP.
3. Ping the gateway: 100 pings, 0% loss; `ping -s 1400`.
4. ssh into the box from another LAN host and back out (sshd, then `ssh` to a LAN host).
5. `nettest` (the guest net self-test) full pass.
6. Throughput smoke: `iperf3 -c <lan host>` both directions, 30 s each; watch for `RX stall`, `RX backlog`, `TX timeout` lines in the log. 2.5G should show well above 1G speed, otherwise check the negotiated speed first.
7. 10 minutes idle then ping again (watchdog, link monitor).

Knobs if something is off: `r8169.fw=0` (skip the PHY patch), `r8169.speed=100` (no 1G/2.5G advertise), `r8169.msi=0` (polled), `r8169.eee=1`, `r8169.debug=1`.

Known unported (not expected to matter): ASPM/L1.2 + LTR (kept off), RSS, WoL, checksum/TSO offload, EEE (off by default; `r8169.eee=1` is untested).
Record the outcome in TODO.md and amdgpu.md section for A0b.
