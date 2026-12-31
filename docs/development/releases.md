# Continuous integration and releases

Two GitHub Actions workflows live in `.github/workflows/`. `ci.yml` checks every push to `main` and every pull request. `release.yml` builds the release images and puts them into a draft release. Both run on GitHub-hosted runners only; the repository is public, so no self-hosted runner is ever attached to it. Neither needs a secret.

The farm ([FleetCI](workflow.md)) remains the place where the full test suites run. The workflows cover what a public checkout can build and what a download must prove.

## What CI checks

`ci.yml` has three jobs. A newer push to the same branch or pull request stops the run that is still going.

| Job | What it does |
|---|---|
| `lint` | `scripts/doclinks.py` (every relative link and anchor of the handbook, and every `docs/...md` path named in the tree), `shellcheck` over the workflow scripts and `scripts/release/smoke.sh`, `actionlint` over the workflows |
| `hostunit` | `cargo test` of every stand-alone host test crate (`*-tests`, `kernel/memtest`) through the farm's `hostunittest.py`, warnings denied |
| `build` (x86_64 and aarch64) | the musl sysroot from the locked Alpine packages, `build-userland.sh --release`, `KMOD_ONLY=1 build-all.sh` (kernel, initrd, boot image; a compiler warning in our own code fails the build), every loadable module (`kmodbuildtest.py`), on aarch64 also `check-rpi5.sh`, then one boot in QEMU |

The boot uses `scripts/run-qemu.sh <arch> --no-gpu` and waits for the first line `init` prints (`Init PID: N`). This job builds no root file system, so there is no shell to wait for: the boot proves that the kernel comes up, finds its devices and starts `init` from the initrd. `KERNEL PANIC` on the console fails the job at once. x86_64 runs under KVM; aarch64 is cross-compiled on the same x86_64 runner and its boot is emulated.

Both architectures build on `ubuntu-24.04`. `.github/scripts/ci-deps.sh` installs the tools; clang, lld and llvm 21 come from apt.llvm.org there, with the archive key checked against a pinned fingerprint. The Alpine locks are used exactly as committed (`LEANDROS_APK_LOCKED=1`), as on the farm.

The cargo registry and the target directories are cached under a key made of `rust-toolchain.toml` and every `Cargo.lock`. Only runs on `main` save a cache; pull requests read it.

## Rules the workflows keep

- `permissions: contents: read` at the top. Only the `release` job of `release.yml` has more: `contents: write` for the draft, `id-token: write` and `attestations: write` for the provenance.
- Every action that is not part of the runner is pinned to a full commit id, with the version in a comment. Update both together.
- No `pull_request_target`. A pull request from a fork runs with a read-only token and no secret.
- A value that someone outside controls (a branch name, a title, a typed input) never stands inside a `run:` script. It goes through `env:` and is quoted there. The typed version is checked against a strict pattern before anything uses it.
- Every job has a time-out.
- A push that changes `.github/workflows/` needs ssh, or a token with the `workflow` scope.

`actionlint` in the `lint` job enforces the syntax; the rest is for the reviewer of a workflow change.

## Cutting a release

1. Make sure `main` is what you want to release and `docs/overview/release-notes.md` describes it.
2. Move the Alpine package versions to what Alpine serves today, just before the release:

   ```sh
   scripts/alpine-pins.py follow --dry-run    # what would change
   scripts/alpine-pins.py follow              # rewrite ports/alpine/*.lock
   ```

   Test and merge the new locks like any other change, then go on at once. A release is built from exactly the committed versions, and Alpine edge keeps only the newest version of each package, so locks go stale within days. There is no copy of the packages of our own. When `ports/alpine/firmware.lock` changed, bring the tables in `scripts/release/THIRD-PARTY.md` in line; `scripts/release/rpi5/image-test.sh` fails when they differ.
3. Try it first without publishing anything: **Actions → Release → Run workflow**, type the version (`0.3.0`, or `0.3.0-rc1` for a pre-release), leave **dry run** ticked. Or from a shell:

   ```sh
   gh workflow run release.yml -f version=0.3.0 -f dry_run=true
   gh run watch "$(gh run list --workflow release.yml --limit 1 --json databaseId --jq '.[0].databaseId')"
   ```

   The run builds the four images, tests them and throws them away; only the test logs stay. To try the images themselves, tick **keep images** (`-f keep_images=true`): they are then workflow artifacts (`image-pc`, and `image-rpi5` with the three Pi 5 images) for 14 days, which anyone signed in to GitHub can download.
4. When the dry run is green, tag and push:

   ```sh
   git tag -a v0.3.0 -m "LeandrOS 0.3.0" && git push origin v0.3.0
   ```

   The same run now ends with a **draft** release named after the tag.
5. Open the draft, read the notes, download one image and check it (below), then press **Publish**. Nothing is public before that.

A version is three numbers, optionally followed by `-` and a short suffix of letters and digits, at most 41 characters in all (the limit of `pc-iso.sh`). A tag that does not fit fails the first job. A version with a suffix is marked as a pre-release.

The jobs:

| Job | Runner | Steps |
|---|---|---|
| `version` | x86_64 | takes the version from the tag or the input and validates it; `release-pins.sh` stops the run when Alpine no longer serves a pinned package version |
| `pc` | x86_64 | frees disk space and stops when less than 32 GiB are free, `scripts/release/deps-ubuntu.sh` and `xorriso`, `inputs.sh x86_64`, `pc-iso.sh --version V --out out`, size limit and SHA-256, `smoke.sh` |
| `rpi5` | arm64 | the same preparation with `f2fs-tools`, `mtools` and `inputs.sh aarch64`, `dts-source.sh` for the source of the device tree files, then the three Pi 5 images in turn: `rpi5-image.sh --variant sd-desktop` builds the tree, `sd-text` and `usb` reuse that build with `--skip-build`. Then an aarch64 kernel for QEMU, and `smoke.sh` on each image. One job, because a matrix would fetch and build the same inputs three times. A native arm64 runner, because some ports are staged in a container of the target architecture |
| `release` | x86_64 | downloads the images and the source archive, stops when one of the five files is missing or another file is there, checks them against their `.sha256` again, writes `SHA256SUMS`, signs the build provenance, creates the draft |

A release has four images and one source archive, each with a `.sha256`:

| File | For |
|---|---|
| `leandros-V-pc-x86_64.iso` or `.iso.xz` | a PC: USB stick with the live desktop and the installer |
| `leandros-V-rpi5-usb-installer.img.xz` | a Raspberry Pi 5: USB stick with the live desktop and the installer |
| `leandros-V-rpi5-sdcard-desktop.img.xz` | a Raspberry Pi 5: SD card, installed system with the COSMIC desktop |
| `leandros-V-rpi5-sdcard-text.img.xz` | a Raspberry Pi 5: SD card, installed system, text only |
| `leandros-V-rpi5-device-tree-source.tar.xz` | nobody who only wants to use an image: the source (GPL-2.0) of the device tree files in the Pi 5 images |

A release file must be smaller than 2 GiB. The PC image goes out as the plain `.iso` when it is below that, otherwise as `.iso.xz`. A larger file fails its job with a clear message; nothing is uploaded.

The notes of the draft say which file is for whom, how to write it to a stick or a card, and that the Pi 5 images have not been started on a board. Once they have been, change that paragraph in `.github/scripts/release-draft.sh`.

Running the workflow again for the same version replaces the files of the draft. A release that is already published is never changed: the job stops.

### The smoke test

`scripts/release/smoke.sh <image>` decides whether an image is worth publishing. You can run it on any Linux machine with QEMU.

- **PC image** (`.iso.xz` or `.iso`): checks the `.sha256` beside it and the archive, unpacks it, checks the ISO 9660 and El Torito structures, then boots the image in QEMU (q35, UEFI, KVM where available) as a USB stick and waits for `login: ` on the serial console. `--media usb,cdrom` boots it once for each way of attaching it; `cdrom` is a CD drive on USB. A kernel panic or a root file system that cannot be mounted fails the test at once.
- **With `--install`**: boots again with a blank NVMe disk, logs in on the serial console as the live user, runs `leandros-install install` onto the one disk the installer offers, with a throwaway account, powers off, and boots the installed disk alone. The workflow runs this when **install test** is ticked on a manual run, or on tag runs once the repository variable `RELEASE_INSTALL_TEST` is `1`.
- **Raspberry Pi 5 images**: the file name tells the variant. The test checks the `.sha256` and the archive, unpacks the image, and runs `scripts/release/rpi5/check-image.py` on it (partitions, boot files against their pinned checksums, `config.txt`, kernel command line, F2FS check, no private data). It needs `mtools` and `f2fs-tools`.
- **With `--pi-boot leandros-limine-aarch64.img`** (made by `KMOD_ONLY=1 scripts/build-all.sh --arch aarch64`): QEMU has no Pi 5, so the image's own kernel cannot start there. Instead its initrd, its kernel command line and its root file system start in QEMU's `virt` machine on a kernel of the same source built for that machine, the USB image as a USB stick, up to `login: `. For the USB image the test also requires that `init` mounts the root as a live system, for an SD image that it does not. This shows that the system in the image is complete enough to start. It does **not** show anything about the Pi 5 kernel, the firmware, `config.txt`, the device tree, or the SD, USB and graphics drivers of the board.

When the boot loader itself cannot read the medium, before any LeandrOS code runs, the boot is tried again, at most three times in all, and each retry is printed as `smoke: note:`. QEMU 11.1's emulated USB drives show this in a few boots of a hundred; the QEMU 8.2 of the hosted runner did not in 40 boots.

The deeper test of the PC image is [`iso-test.py`](testing.md#release-images). The logs of every boot are kept as the artifacts `smoke-logs-pc` and `smoke-logs-rpi5`.

## Verifying a download

Each file comes with a `.sha256` file, and the release has one `SHA256SUMS` for all of them:

```sh
sha256sum -c SHA256SUMS --ignore-missing
```

That proves the download is complete. `xz -d` unpacks an image; the checksum is that of the compressed file. To prove that the file was built by this repository's release workflow from the tagged commit, and not uploaded by hand, check its signed build provenance with the GitHub CLI:

```sh
gh attestation verify leandros-0.3.0-pc-x86_64.iso.xz --repo forain/leandros
```

The command prints the workflow, the commit and the runner that produced the file, and fails when no matching attestation exists.

## See also

- [Prerequisites](../getting-started/prerequisites.md)
- [Kernel modules](../kernel/modules.md)
- [The installer](../userland/installer.md)
