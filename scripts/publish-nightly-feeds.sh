#!/usr/bin/env bash
# Called under the existing release-assets concurrency lock.
# Publish a single signed manifest to the new and legacy fixed feeds.
set -euo pipefail
repo=${GITHUB_REPOSITORY:?}
sha=${GITHUB_SHA:?}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$1" "$work/candidate.json"
best="$work/candidate.json"
version() { jq -er '.version | select(test("^[0-9]+\\.[0-9]+\\.[0-9]+$"))' "$1"; }
platforms() { jq -er '.platforms | objects | length' "$1"; }
# A validated manifest with at least one updater package is required.
version "$best" >/dev/null
test "$(platforms "$best")" -gt 0

for tag in nightly testing; do
  title="Nightly channel"
  notes="Updater feed for the Nightly channel (Settings → Updates). This is not a build release."
  if [[ "$tag" == testing ]]; then
    title="Legacy Testing updater feed"
    notes="Compatibility alias for older Argonaut clients. Identical to the Nightly updater feed; this is not a build release."
  fi
  if ! gh release view "$tag" -R "$repo" --json assets,name > "$work/$tag.release.json"; then
    gh release create "$tag" -R "$repo" --prerelease --latest=false --target "$sha" --title "$title" --notes "$notes"
    gh release view "$tag" -R "$repo" --json assets,name > "$work/$tag.release.json"
  elif [[ "$(jq -r '.name' "$work/$tag.release.json")" != "$title" ]]; then
    gh release edit "$tag" -R "$repo" --title "$title" --notes "$notes"
  fi
  if jq -e 'any(.assets[]; .name == "latest.json")' "$work/$tag.release.json" >/dev/null; then
    # If the existing asset cannot be read, stop rather than overwriting a
    # potentially newer feed. A late Mac job must never move either backwards.
    gh release download "$tag" -R "$repo" -p latest.json -O "$work/$tag.json"
    previous=$(version "$work/$tag.json")
    current=$(version "$best")
    test "$(platforms "$work/$tag.json")" -gt 0
    if [[ "$previous" != "$current" ]]; then
      if [[ "$(printf '%s\n%s\n' "$previous" "$current" | sort -V | tail -1)" == "$previous" ]]; then
        best="$work/$tag.json"
      fi
    elif (( $(platforms "$work/$tag.json") > $(platforms "$best") )); then
      # Do not replace a complete same-version manifest with a partial one.
      best="$work/$tag.json"
    fi
  fi
done

cp "$best" "$work/latest.json"
for tag in nightly testing; do
  if ! cmp -s "$work/$tag.json" "$work/latest.json"; then
    gh release upload "$tag" -R "$repo" --clobber "$work/latest.json"
  fi
done
echo "Nightly and legacy Testing feeds: v$(version "$work/latest.json")"
