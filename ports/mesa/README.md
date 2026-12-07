# Mesa

Mesa is no longer built in this repository. The image takes it from the signed `mesa-leandros` APKs
(source package in forain/leandros-apk, `leandros/mesa-leandros`; patches 0001-0004 are carried there, 0004 is upstream
since 26.3): `ports/alpine/world` lists `mesa-leandros{,-dri-gallium,-egl,-gles,-gbm,-vulkan-virtio}`,
`world.aarch64` adds `-vulkan-broadcom`, `world.x86_64` adds `-vulkan-intel` and `-vulkan-nouveau`; the versions and
sha256 are pinned in `ports/alpine/<arch>.lock`. `mesa-gl` stays held.

What is left here: `build-libdrm.sh`, `build-libffi.sh`, `build-libwayland.sh` (feed the cross sysroot, libdrm 2.4.134
is held), `ssp_guard.c` (used by other ports' builds), and `NOTES.md` (history of the former in-repo build).
The GPU test tools live in `ports/gputests`. The old patches and build scripts are in git history before this change.
