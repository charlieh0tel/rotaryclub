#!/bin/bash
# Refuse a release tag that does not name the version it builds, is not on
# main, or was published before.
#
#   scripts/check_release_tag.sh v1.2.3

set -o errexit
set -o nounset
set -o pipefail

tag=$1
commit=$(git rev-parse "refs/tags/$tag^{commit}")

fail() {
  echo "Not releasing $tag: $1" >&2
  exit 1
}

version=$(git show "$commit:Cargo.toml" | sed -n 's/^version = "\(.*\)"$/\1/p' | head -n 1)
[ "$tag" = "v$version" ] || fail "Cargo.toml says version $version"

git merge-base --is-ancestor "$commit" origin/main || fail "its commit is not on main"

# Listed rather than looked up, so that a failure to ask is not taken for no.
published=$(gh release list --limit 1000 --json tagName --jq '.[].tagName')
if grep -qxF -- "$tag" <<< "$published"; then
  fail "that version is already published; release the next one"
fi

echo "$tag is ready to release"
