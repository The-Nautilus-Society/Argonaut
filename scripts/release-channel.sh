# Sourced by the Build workflow's version step.
is_nightly_ref() {
  [[ "$1" == refs/heads/nightly || "$1" == refs/heads/feature/testing ]]
}

# The already-published commit remains a single release after branch rename.
# Preserve the existing main synchronization skip as well. A failed query
# is distinguishable from "not published".
already_published_sha() {
  local refs
  refs=$(git ls-remote origin refs/heads/main 'refs/tags/v*') || return 2
  awk -v sha="$1" '$1 == sha && ($2 == "refs/heads/main" || $2 ~ /^refs\/tags\/v[0-9]+\.[0-9]+\.[0-9]+$/) { found=1 } END { exit !found }' <<< "$refs"
}
