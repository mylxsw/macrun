#!/bin/sh
set -eu
project_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$project_root"

native() {
    if [ "$#" -gt 0 ]; then
        printf 'Macrun: %s Building in the current checkout.\n' "$1" >&2
    fi
    exec make build-native PROFILE=debug
}

if [ -n "${CI:-}" ] || [ "${MACRUN_BUILDBERTH:-}" = 0 ] || [ -d target/debug ]; then
    native
fi
if ! command -v buildberth >/dev/null 2>&1; then
    native 'BuildBerth is unavailable on PATH.'
fi
if ! changes=$(git --no-optional-locks status --porcelain --untracked-files=normal); then
    native 'Git status is unavailable.'
fi
if [ "$(git config --bool core.sparseCheckout)" = true ]; then
    native 'Sparse checkouts require a native build.'
fi
if printf '%s\n' "$changes" | LC_ALL=C grep -qE '^(\?\?|DD|AU|UD|UA|DU|AA|UU) '; then
    native 'Untracked files or unresolved conflicts detected.'
fi
if ! indexed=$(LC_ALL=C git ls-files -v) ||
   printf '%s\n' "$indexed" | LC_ALL=C grep -qE '^[a-zS] '; then
    native 'Git index hides local changes or cannot be inspected.'
fi
if ! help=$(buildberth run --help 2>&1) ||
   ! printf '%s\n' "$help" | grep -qE '^[[:blank:]]+-{1,2}worktree([[:blank:]]|$)'; then
    native 'BuildBerth does not support worktree snapshots.'
fi

# Resolve project-local Rust before moving into the slot, where .local is absent.
. "$project_root/scripts/rust-env.sh"
for dir in "${MACRUN_TOOLS_ROOT:-}" "${CARGO_HOME:-}" "${RUSTUP_HOME:-}"; do
    case "$dir" in
        ''|/*) ;;
        *) native 'Rust uses checkout-relative tool paths.' ;;
    esac
done
if ! command -v cargo >/dev/null 2>&1; then
    native
fi

exec buildberth run --project macrun --profile native-cli-debug --worktree --keep target -- sh -ec '
    # The slot has its own output paths and Make runs outside the parent jobserver.
    unset MAKEFLAGS MFLAGS MAKEOVERRIDES GNUMAKEFLAGS MAKEFILES
    make build-native PROFILE=debug TARGET_DIR=target DIST_DIR=dist

    # Only this build can create dist in the slot. Publish under the slot lease.
    set -- "$1" dist/debug/*/macrun
    [ "$#" -eq 2 ] && [ -x "$2" ] || {
        echo "Expected one native debug binary in the slot." >&2
        exit 1
    }
    destination="$1/$2"
    output_dir=${destination%/*}
    for dir in "$1/dist" "$1/dist/debug" "$output_dir"; do
        if [ -L "$dir" ]; then
            echo "Cannot publish through a symlink: $dir" >&2
            exit 1
        fi
    done
    mkdir -p "$output_dir"
    if [ -d "$destination" ]; then
        echo "Cannot replace directory: $destination" >&2
        exit 1
    fi
    staged=$(mktemp "$output_dir/.macrun.XXXXXXXX")
    trap '\''rm -f "$staged"'\'' 0
    trap "exit 1" HUP INT TERM
    install -m 755 "$2" "$staged"
    rm "$2"
    mv -f "$staged" "$destination"
    printf "Built with BuildBerth: %s\n" "$destination"
' sh "$project_root"
