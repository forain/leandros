#!/usr/bin/env bash
# release-draft.sh <dir>: a DRAFT release named after the tag with the files of <dir>; notes = how to verify a
# download, docs/overview/release-notes.md, and GitHub's generated list of changes. Nothing is published here: a
# person opens the draft and publishes it. A draft that already exists gets the files again; a published release is
# never touched. Reads VERSION, TAG, TARGET_SHA, EVENT_NAME, GH_TOKEN, GH_REPO.
set -euo pipefail
dir="${1:?usage: release-draft.sh <dir>}"
: "${VERSION:?}" "${TAG:?}" "${TARGET_SHA:?}" "${GH_REPO:?}"
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
[[ "$TAG" == "v$VERSION" ]] || { echo "::error::tag and version do not belong together"; exit 1; }
pc="leandros-$VERSION-pc-x86_64.iso.xz"
pi="leandros-$VERSION-rpi5-aarch64.img.xz"
files=("$dir/$pc" "$dir/$pc.sha256" "$dir/$pi" "$dir/$pi.sha256" "$dir/SHA256SUMS")
for f in "${files[@]}"; do [[ -f "$f" ]] || { echo "::error title=Missing file::$f"; exit 1; }; done

notes="$(mktemp)"
{
    echo "## Downloads"
    echo
    echo "| File | For | SHA-256 |"
    echo "|---|---|---|"
    echo "| \`$pc\` | PC (x86_64, UEFI): live system and installer | \`$(awk 'NR==1{print $1}' "$dir/$pc.sha256")\` |"
    echo "| \`$pi\` | Raspberry Pi 5 | \`$(awk 'NR==1{print $1}' "$dir/$pi.sha256")\` |"
    echo
    echo "Check a download before you write it to a stick or a card:"
    echo
    echo '```sh'
    echo "sha256sum -c SHA256SUMS --ignore-missing"
    echo "gh attestation verify $pc --repo $GH_REPO    # built by this repository's release workflow"
    echo '```'
    echo
    echo "Both files are compressed. An imaging tool that reads .xz takes them as they are; for any other, unpack first: \`xz -d <file>\`."
    echo
    if [[ -f docs/overview/release-notes.md ]]; then
        # the page's own title would be a second headline here
        sed '1{/^# /d}' docs/overview/release-notes.md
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
