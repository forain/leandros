#!/usr/bin/env bash
# release-draft.sh <dir>: a DRAFT release named after the tag with the files of <dir>; notes = which file is for whom,
# how to verify it and how to write it to a stick or a card, docs/overview/release-notes.md, and GitHub's generated list of changes. Nothing is published here: a
# person opens the draft and publishes it. A draft that already exists gets the files again; a published release is
# never touched. Reads VERSION, TAG, TARGET_SHA, EVENT_NAME, GH_TOKEN, GH_REPO.
set -euo pipefail
dir="${1:?usage: release-draft.sh <dir>}"
: "${VERSION:?}" "${TAG:?}" "${TARGET_SHA:?}" "${GH_REPO:?}"
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
[[ "$TAG" == "v$VERSION" ]] || { echo "::error::tag and version do not belong together"; exit 1; }
# shellcheck source=.github/scripts/release-files.sh
. .github/scripts/release-files.sh
release_files "$dir"
files=()
for f in "${assets[@]}"; do files+=("$dir/$f" "$dir/$f.sha256"); done
files+=("$dir/SHA256SUMS")
[[ -f "$dir/SHA256SUMS" ]] || { echo "::error title=Missing file::SHA256SUMS: run release-collect.sh first"; exit 1; }

# the command that writes one image, compressed or not
write_command() {
    if [[ "$1" == *.xz ]]; then echo "xz -dc $1 | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress"
    else echo "sudo dd if=$1 of=/dev/sdX bs=4M conv=fsync status=progress"; fi
}

notes="$(mktemp)"
{
    cat <<EOF
## Which file do I need?

| You have | You want | File |
|---|---|---|
| a PC (x86_64, UEFI) | to try LeandrOS from a USB stick, and install it from there | \`$pc\` |
| a Raspberry Pi 5 | to try LeandrOS from a USB stick, and install it from there | \`$pi_usb\` |
| a Raspberry Pi 5 | LeandrOS on an SD card, already installed, with the COSMIC desktop | \`$pi_desktop\` |
| a Raspberry Pi 5 | LeandrOS on an SD card, already installed, text only, no desktop | \`$pi_text\` |

- **USB stick images** start a desktop that runs from the stick and changes nothing on your disks. The icon "Install LeandrOS" on that desktop starts the installer. The installer erases the disk you choose there.
- **SD card images** are finished systems: write the card, put it into the Pi 5, switch it on. There is nothing to install.

> **The three Raspberry Pi 5 images have not been started on a board yet.** Their files, partitions and file systems were checked, and their system was started up to the login prompt in an emulator, with another kernel. That does not show that the image starts on a real Raspberry Pi 5. Use a stick or a card that holds nothing you need.

\`$pi_source\` is not needed to use an image: it is the source code (GPL-2.0) of the device tree files that the Raspberry Pi 5 images carry.

## Check the download

\`\`\`sh
sha256sum -c SHA256SUMS --ignore-missing
gh attestation verify $pc --repo $GH_REPO    # built by this repository's release workflow
\`\`\`

## Write it to a stick or a card

**This erases the whole stick or card.** Use one of 8 GB or more.

- With a program (Windows, macOS, Linux): open the file in balenaEtcher, or in Raspberry Pi Imager with "Use custom". Both read \`.xz\` files as they are. If Raspberry Pi Imager offers to apply its own settings (user name, Wi-Fi), answer no: they are for another system.
- On the command line of Linux: find the name of the stick or card with \`lsblk\`, then put it in the place of \`sdX\`. The wrong name erases another disk.

\`\`\`sh
$(write_command "$pc")
$(write_command "$pi_usb")
$(write_command "$pi_desktop")
$(write_command "$pi_text")
\`\`\`

Copying the file onto the stick with a file manager does not work.

## Start it

- PC: switch Secure Boot off in the firmware settings, then choose the USB stick in the boot menu.
- Raspberry Pi 5 from a USB stick: take the SD card out first, because the Pi starts from the card when there is one.
- Raspberry Pi 5 from an SD card: put the card in and switch the Pi on.

EOF
    if [[ -f docs/overview/release-notes.md ]]; then
        # the page's own title would be a second headline here, and its links are relative to the page
        sed -e '1{/^# /d}' -e "s|](\.\./|](https://github.com/$GH_REPO/blob/$TAG/docs/|g" docs/overview/release-notes.md
        echo
    else
        echo "::warning::docs/overview/release-notes.md is not in this tree; the notes have only the generated part." >&2
    fi
} > "$notes"

flags=()
[[ "$VERSION" == *-* ]] && flags+=(--prerelease)
state="$(gh release view "$TAG" --json isDraft --jq .isDraft 2>/dev/null || echo none)"
case "$state" in
    none)
        # a tag run: the tag is there and must stay the one this run built; a manual run: the draft carries the
        # commit, and GitHub creates the tag from it when the draft is published
        if [[ "${EVENT_NAME:-}" == push ]]; then flags+=(--verify-tag); else flags+=(--target "$TARGET_SHA"); fi
        gh release create "$TAG" --draft --title "LeandrOS $VERSION" --notes-file "$notes" --generate-notes "${flags[@]}" "${files[@]}"
        ;;
    true)
        echo "the draft $TAG exists: replacing its files and notes"
        gh release upload "$TAG" --clobber "${files[@]}"
        # the files are from this commit now, so the tag that GitHub makes at publishing must name it too
        [[ "${EVENT_NAME:-}" == push ]] || flags+=(--target "$TARGET_SHA")
        gh release edit "$TAG" --draft --title "LeandrOS $VERSION" --notes-file "$notes" "${flags[@]}"
        ;;
    *)
        echo "::error title=Already published::the release $TAG is published; this workflow does not change a published release."
        exit 1 ;;
esac
url="$(gh release view "$TAG" --json url --jq .url)"
echo "draft release: $url"
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then echo "Draft release: $url (publish it by hand after reading it)" >> "$GITHUB_STEP_SUMMARY"; fi
