# Release notes

Changes that can need an action on a system that is updated. The newest entry is first.

## Package changes in the COSMIC Store ask for the password

Installing, updating and removing Alpine packages in the store (or with `pkcon`) shows the password dialog, for the account's own password; the account must be in `wheel` and have a password. Each change asks. Without a desktop session use `sudo apk add NAME`. A system that keeps an edited `/etc/sudoers` needs the new last line of the shipped file, or the store cannot refresh its package lists. Flatpak applications are not affected.

## SSH server: stricter `sshd_config`, development passwords only in virtual machines

Before you update a machine you reach only over the network:

- **An edited `/etc/ssh/sshd_config`.** Keywords the server did not implement used to be ignored. Now a keyword that restricts access and is not implemented (`ChrootDirectory`, `AuthenticationMethods`, `PermitTTY no`, an `Include` that names a file, ...), and one that is not known at all, makes the server refuse the logins it could concern: all of them, or inside a `Match` block those the block applies to. Remove or replace such lines first. After the update `sshd -t` lists them; keep a session open while you check, a changed file counts from the next connection on. The file of the image is not affected.
- **Repeated keywords.** The first value counts, as in OpenSSH; it used to be the last one. The shipped file sets `PasswordAuthentication yes`: a `PasswordAuthentication no` you added at its end has no effect any more, so passwords are accepted again. Change the line that is there, and check every other keyword you added below the shipped lines (`sshd -t` names the lines that do not count).
- **`AllowUsers`, `DenyUsers`, `AllowGroups`, `DenyGroups` and `DisableForwarding`** were ignored and now take effect.
- **The development passwords** (password equal to the user name) are accepted over SSH only in the disk image built for virtual machines. On a laptop, a Raspberry Pi, EC2 or an installed system use a key, or set a password. Root's login with a key does not change.
- **Key files** must be readable for the user they belong to, regular files of at most 1 MiB.

See [the SSH server](../userland/programs.md) and [development passwords](../servers/security.md).

## Memory guard: programs started over SSH count

When memory runs out in a desktop session, the memory guard ends the largest program. It now also looks at programs started over SSH, so a large build or test started that way can be ended; the SSH server and the login's shell are spared. See [the memory guard](../getting-started/logging-in.md).

## Installed systems have their own host key

A system installed from a stick makes its own SSH host key and machine id at its first boot. A client that knows the stick's key under the same address must forget it (`scripts/remote.py forget-host`).
