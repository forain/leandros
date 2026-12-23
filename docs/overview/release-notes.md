# Release notes

Changes that can need an action on a system that is updated. The newest entry is first.

## SSH server: stricter `sshd_config`, development passwords only in virtual machines

Before you update a machine you reach only over the network:

- **An edited `/etc/ssh/sshd_config`.** Keywords the server did not implement used to be ignored. Now a keyword that restricts access and is not implemented (`ChrootDirectory`, `AuthenticationMethods`, `PermitTTY no`, an `Include` that names a file, ...), and one that is not known at all, makes the server refuse the logins it could concern: all of them, or inside a `Match` block those the block applies to. Remove or replace such lines first. After the update `sshd -t` lists them; keep a session open while you check, a changed file counts from the next connection on. The file of the image is not affected.
- **Repeated keywords.** The first value counts, as in OpenSSH; it used to be the last one.
- **`AllowUsers`, `DenyUsers`, `AllowGroups`, `DenyGroups` and `DisableForwarding`** were ignored and now take effect.
- **The development passwords** (password equal to the user name) are accepted over SSH only in the disk image built for virtual machines. On a laptop, a Raspberry Pi, EC2 or an installed system use a key, or set a password. Root's login with a key does not change.
- **Key files** must be readable for the user they belong to, regular files of at most 1 MiB.

See [the SSH server](../userland/programs.md) and [development passwords](../servers/security.md).

## Installed systems have their own host key

A system installed from a stick makes its own SSH host key and machine id at its first boot. A client that knows the stick's key under the same address must forget it (`scripts/remote.py forget-host`).
