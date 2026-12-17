#!/usr/bin/env bash
#
# Build the notes published with a GitHub release.
#
#   scripts/release_notes.sh <label> [<commit-ish>] [<previous-tag>]
#
# `<label>` is the release tag (`v0.6.9`). `<commit-ish>` overrides the upper
# bound (CI runs before the tag exists locally, so it passes the release SHA);
# it defaults to the tag itself. `<previous-tag>` defaults to the highest `v*`
# tag reachable from the upper bound; pass `none` for a first release.
#
# A hand-written file wins when it exists: `docs/release-notes/<label>.md` is
# printed verbatim. Otherwise the notes are derived from the commits in the
# range, grouped by conventional-commit prefix (`feat` → Features, `fix` →
# Fixes, `perf` → Performance, `refactor` → Improvements, `docs` →
# Documentation, anything unrecognised → Other). Test / chore / CI / style
# commits go under Internal so they stay out of the way but are still
# accounted for. Inside a group entries sort by scope, then by subject.
#
# The repository needs its history and tags (`git fetch --tags`, or
# `actions/checkout` with `fetch-depth: 0`).
set -euo pipefail

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

case "${1:-}" in
    -h|--help|'')
        sed -n '/^# /,/^$/p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
esac

label=$1
upper=${2:-$label}
previous=${3:-}

git rev-parse --verify --quiet "$upper^{commit}" >/dev/null || die "unknown commit: $upper"
root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
repository=${GITHUB_REPOSITORY:-}

if [ -z "$repository" ]; then
    origin=$(git remote get-url origin 2>/dev/null || true)
    repository=$(printf '%s' "$origin" | sed -E 's#^git@github\.com:#https://github.com/#; s#^https://github\.com/##; s#\.git$##')
fi
case "$repository" in
    */*) ;;
    *) repository='' ;;
esac
compare_url() {
    if [ -n "$repository" ]; then
        printf 'https://github.com/%s/compare/%s...%s' "$repository" "$1" "$label"
    else
        printf '%s...%s' "$1" "$label"
    fi
}

if [ "$previous" = "none" ]; then
    # First release: the whole history is the range.
    previous=''
elif [ -z "$previous" ]; then
    # Highest tag in version order that is an ancestor of what we are
    # releasing. Falling back to the whole history here would silently publish
    # every commit ever made as this release's notes, so a missing tag is an
    # error with the fix in it.
    previous=$(git tag --merged "$upper^" --list 'v*' --sort=-v:refname 2>/dev/null | head -n 1 || true)
    if [ -z "$previous" ]; then
        die "no v* tag is reachable from $upper — fetch tags (git fetch --tags, or actions/checkout with fetch-depth: 0), or pass the previous tag explicitly (use 'none' for a first release)"
    fi
fi
if [ "$previous" = "$upper" ]; then
    previous=''
fi

notes_file="$root/docs/release-notes/$label.md"
if [ -f "$notes_file" ]; then
    cat "$notes_file"
    if [ -n "$previous" ]; then
        printf '\n**Full Changelog**: %s\n' "$(compare_url "$previous")"
    fi
    exit 0
fi

range=$upper
[ -n "$previous" ] && range="$previous..$upper"

# Conventional-commit header: `type(scope)!: subject`. Held in a variable
# because a bare `=~` pattern containing `(` does not parse.
conventional='^([a-z]+)(\(([^)]*)\))?(!)?:[[:space:]]+(.*)$'

declare -a breaking=() features=() fixes=() performance=() improvements=() documentation=() internal=() other=()

# One Markdown bullet: drop a trailing period, escape the pipe.
clean() {
    printf '%s' "$1" | sed -e 's/[[:space:]]*$//' -e 's/\.$//' -e 's/|/\\|/g'
}

while IFS=$'\t' read -r sha subject; do
    [ -n "${sha:-}" ] || continue

    type=other
    scope=''
    bang=''
    rest=$subject
    if [[ $subject =~ $conventional ]]; then
        type=${BASH_REMATCH[1]}
        scope=${BASH_REMATCH[3]}
        bang=${BASH_REMATCH[4]}
        rest=${BASH_REMATCH[5]}
    fi

    # The version bump is release machinery, not a change to describe.
    if [ "$type" = chore ] && [[ $subject == *bump\ version* ]]; then
        continue
    fi

    short=$(git rev-parse --short "$sha")
    link=''
    if [ -n "$repository" ]; then
        link=" ([$short](https://github.com/$repository/commit/$sha))"
    fi

    entry="- ${scope:+**$scope**: }$(clean "$rest")${link}"

    if printf '%s' "$(git log -1 --format='%B' "$sha")" | grep -qE '^BREAKING[ -]CHANGE:'; then
        bang='!'
    fi
    [ -n "$bang" ] && breaking+=("$entry")

    case "$type" in
        feat) features+=("$entry") ;;
        fix) fixes+=("$entry") ;;
        perf) performance+=("$entry") ;;
        refactor) improvements+=("$entry") ;;
        docs) documentation+=("$entry") ;;
        test|chore|ci|style|build) internal+=("$entry") ;;
        *) other+=("$entry") ;;
    esac
done < <(git log --no-merges --format='%H%x09%s' "$range")

emit() {
    local title=$1
    shift
    [ "$#" -gt 0 ] || return 0
    printf '### %s\n\n' "$title"
    # Bullets start with `- **scope**: subject`, so sorting the whole line
    # groups by scope and then by subject.
    printf '%s\n' "$@" | LC_ALL=C sort
    printf '\n'
}

printf '## %s\n\n' "$label"
emit 'Breaking changes' "${breaking[@]+"${breaking[@]}"}"
emit 'Features' "${features[@]+"${features[@]}"}"
emit 'Fixes' "${fixes[@]+"${fixes[@]}"}"
emit 'Performance' "${performance[@]+"${performance[@]}"}"
emit 'Improvements' "${improvements[@]+"${improvements[@]}"}"
emit 'Documentation' "${documentation[@]+"${documentation[@]}"}"
emit 'Other' "${other[@]+"${other[@]}"}"
emit 'Internal' "${internal[@]+"${internal[@]}"}"

if [ -n "$previous" ]; then
    printf '**Full Changelog**: %s\n' "$(compare_url "$previous")"
fi
