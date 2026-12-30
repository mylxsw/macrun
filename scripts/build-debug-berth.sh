#!/bin/sh
set -eu
project_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$project_root"

if ! command -v buildberth >/dev/null 2>&1; then
    echo 'BuildBerth is required. For a native build, run: make build PROFILE=debug' >&2
    exit 1
fi

# Resolve project-local Rust before moving into the slot, where .local is absent.
. "$project_root/scripts/rust-env.sh"
for dir in "${MACRUN_TOOLS_ROOT:-}" "${CARGO_HOME:-}" "${RUSTUP_HOME:-}"; do
    case "$dir" in
        ''|/*) ;;
        *) echo 'Use absolute paths for MACRUN_TOOLS_ROOT, CARGO_HOME and RUSTUP_HOME.' >&2
           exit 1 ;;
    esac
done
if ! command -v cargo >/dev/null 2>&1; then
    echo 'Rust is not installed. Run: make deps' >&2
    exit 1
fi

exec buildberth run --project macrun --profile native-cli-debug --keep target -- sh -ec '
    # The slot has its own output paths and Make runs outside the parent jobserver.
    unset MAKEFLAGS MFLAGS MAKEOVERRIDES GNUMAKEFLAGS MAKEFILES
    make build PROFILE=debug TARGET_DIR=target DIST_DIR=dist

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
