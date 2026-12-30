#!/usr/bin/env bash
# release-version.sh: the version this run releases, from the tag (v1.2.3) or from the typed input, checked against
# a strict pattern before anything uses it. Reads EVENT_NAME, REF_TYPE, REF_NAME, INPUT_VERSION, INPUT_DRY_RUN;
# writes version, tag and publish (true: make the draft release) to $GITHUB_OUTPUT.
set -euo pipefail
# 1.2.3, optionally -rc1 / -beta.2: digits, letters and single dots or dashes inside the suffix, nothing else;
# at most 41 characters, which is what the image scripts take
PATTERN='^(0|[1-9][0-9]{0,4})\.(0|[1-9][0-9]{0,4})\.(0|[1-9][0-9]{0,4})(-[0-9A-Za-z]{1,16}([.-][0-9A-Za-z]{1,16}){0,3})?$'
fail() { echo "::error title=Version::$1"; exit 1; }

case "${EVENT_NAME:-}" in
    push)
        [[ "${REF_TYPE:-}" == tag ]] || fail "a push run must come from a tag"
        [[ "${REF_NAME:-}" == v* ]] || fail "the tag does not start with v"
        version="${REF_NAME#v}"
        publish=true ;;
    workflow_dispatch)
        version="${INPUT_VERSION:-}"
        publish=true; [[ "${INPUT_DRY_RUN:-true}" != false ]] && publish=false
        # a manual run from a tag must be for that tag
        if [[ "${REF_TYPE:-}" == tag && "${REF_NAME:-}" != "v$version" ]]; then
            fail "this run was started from another tag than v<version>"
        fi ;;
    *) fail "unexpected event" ;;
esac
# the value itself is not printed when it is refused: it is not trusted yet
[[ "$version" =~ $PATTERN ]] || fail "the version does not look like 1.2.3 or 1.2.3-rc1 (digits, an optional -suffix of letters and digits)"
(( ${#version} <= 41 )) || fail "the version is longer than 41 characters"
tag="v$version"
echo "version $version, tag $tag, draft release: $publish"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    { echo "version=$version"; echo "tag=$tag"; echo "publish=$publish"; } >> "$GITHUB_OUTPUT"
fi
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    if [[ "$publish" == true ]]; then echo "Release **$tag**: the images go into a draft release." >> "$GITHUB_STEP_SUMMARY"
    else echo "Dry run for **$version**: the images are kept as workflow artifacts only." >> "$GITHUB_STEP_SUMMARY"; fi
fi
