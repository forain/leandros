# Alpine's index signing keys

`scripts/alpine-lock.py` accepts an Alpine `APKINDEX.tar.gz` for an architecture only when it is signed with a key in `<arch>/` here.
One key per architecture: the one Alpine signs edge with today.

Both files are byte-identical in these places (compared 2026-12-22):

- `main/alpine-keys/` in Alpine's aports repository (gitlab.alpinelinux.org), matching the `sha512sums` in its `APKBUILD`; the GitHub mirror has the same `APKBUILD`;
- the `alpine-keys` package;
- `/etc/apk/keys` and `/usr/share/apk/keys` of the Alpine container image.

When Alpine changes its key, builds stop with "signed by ..., which is not a trusted key". Compare the new key in the same places before adding it.
These keys are for the build only: the image gets its keys from the `alpine-keys` package.
