#!/usr/bin/env bash
# Publishes the archives in the working directory as the release of a tag, with the tag's
# message as its notes. A run that stopped partway can be repeated: the release is found,
# every file is uploaded again, and a draft left behind is published.
#
# Usage: publish-release.sh <owner/repo> <tag> <notes-file>
set -euo pipefail
shopt -s nullglob

repository="$1"
tag="$2"
notes="$3"

archives=(*.tar.gz *.zip)
test "${#archives[@]}" -eq 12
test -s "$notes"
sha256sum "${archives[@]}" > checksums.txt

if ! gh release view "$tag" --repo "$repository" > /dev/null 2>&1; then
  gh release create "$tag" --repo "$repository" --draft --verify-tag --title "$tag" --notes-file "$notes"
fi
gh release upload "$tag" "${archives[@]}" checksums.txt --repo "$repository" --clobber
gh release edit "$tag" --repo "$repository" --draft=false --title "$tag" --notes-file "$notes"
