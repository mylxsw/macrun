#!/bin/bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  bash chrome-shot.sh screenshot URL OUTPUT.png [WIDTH,HEIGHT]
  bash chrome-shot.sh cdp COMMAND [ARG ...]

Run from a macOS task directory. MACRUN_CHROME_BIN can select a Chrome binary.
In cdp mode, COMMAND receives MACRUN_CHROME_CDP_URL and MACRUN_CHROME_CDP_WS.
EOF
}

fail() {
  printf 'chrome-shot: %s\n' "$*" >&2
  exit 1
}

mode=${1:-}
case "$mode" in
  -h|--help) usage; exit 0 ;;
  screenshot) [[ $# -ge 3 && $# -le 4 ]] || fail 'expected URL OUTPUT.png [WIDTH,HEIGHT]' ;;
  cdp) [[ $# -ge 2 ]] || fail 'expected a CDP client command' ;;
  *) usage >&2; exit 2 ;;
esac
shift

[[ $(/usr/bin/uname -s) == Darwin ]] || fail 'requires macOS'
chrome=${MACRUN_CHROME_BIN:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}
[[ "$chrome" = /* && -f "$chrome" && -x "$chrome" ]] || fail 'set MACRUN_CHROME_BIN to an absolute path to Google Chrome'

workspace=$(CDPATH= cd -P -- "${MACRUN_WORKSPACE:-.}" && pwd -P) || fail 'cannot resolve the task directory'
if [[ "$mode" == screenshot ]]; then
  url=$1
  case "$url" in
    http://*|https://*|file://*|data:*|about:blank) ;;
    *) fail 'expected an HTTP(S), file, or data URL, or about:blank' ;;
  esac
  size=${3:-1280,900}
  [[ "$size" =~ ^[1-9][0-9]{0,4},[1-9][0-9]{0,4}$ ]] || fail 'window size must be WIDTH,HEIGHT'
  output=$2
  [[ "$output" = /* ]] || output=$PWD/$output
  output_dir=$(CDPATH= cd -P -- "${output%/*}/" && pwd -P) || fail 'output parent directory must exist'
  case "$output_dir/" in
    "${workspace%/}/"*) ;;
    *) fail 'output must be inside the task directory' ;;
  esac
  output=$output_dir/${output##*/}
  [[ ! -L "$output" && ( ! -e "$output" || -f "$output" ) ]] || fail 'output must be a regular file path'
fi

session=''
chrome_pid=''
client_pid=''
interrupted=0

stop_job() {
  local pid=$1
  [[ -n "$pid" ]] || return 0
  # Each background job has its own group. Chrome helpers share its group.
  if kill -TERM -- "-$pid" 2>/dev/null; then
    for _ in {1..10}; do
      kill -0 -- "-$pid" 2>/dev/null || break
      /bin/sleep 0.1
    done
    kill -KILL -- "-$pid" 2>/dev/null || true
  fi
  wait "$pid" 2>/dev/null || true
}

remove_session() {
  # macOS services can finish creating Chrome's home directories just after exit.
  for _ in {1..3}; do
    /bin/rm -rf -- "$session" 2>/dev/null || true
    /bin/sleep 0.15
    [[ ! -e "$session" ]] && return 0
  done
  return 1
}

cleanup() {
  local status=$?
  trap '' HUP INT TERM
  stop_job "$client_pid"
  stop_job "$chrome_pid"
  if [[ -n "$session" ]] && ! remove_session; then
    printf 'chrome-shot: could not clean %s\n' "$session" >&2
    [[ "$status" != 0 ]] || status=1
  fi
  exit "$status"
}

# Defer signals until a newly created directory or child PID is recorded.
defer_interrupts() {
  trap 'interrupted=129' HUP
  trap 'interrupted=130' INT
  trap 'interrupted=143' TERM
}

exit_on_interrupt() {
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  [[ "$interrupted" == 0 ]] || exit "$interrupted"
}

trap cleanup EXIT
defer_interrupts
session=$(/usr/bin/mktemp -d "${workspace%/}/.chrome.XXXXXXXX")
/bin/mkdir "$session/home" "$session/tmp"
set -m

chrome_args=(
  --headless=new
  --use-mock-keychain
  "--user-data-dir=$session/profile"
  --no-first-run
  --no-default-browser-check
  --disable-sync
  --disable-background-networking
  --disable-crashpad-for-testing
)
if [[ "$mode" == screenshot ]]; then
  chrome_args+=("--window-size=$size" "--screenshot=$session/capture.png" -- "$url")
else
  chrome_args+=(--remote-debugging-port=0 about:blank)
fi

[[ "$interrupted" == 0 ]] || exit "$interrupted"
HOME=$session/home CFFIXED_USER_HOME=$session/home \
  TMPDIR=$session/tmp TMP=$session/tmp TEMP=$session/tmp \
  "$chrome" "${chrome_args[@]}" </dev/null &
chrome_pid=$!
printf 'chrome-shot: Chrome PID %s\n' "$chrome_pid" >&2
exit_on_interrupt

if [[ "$mode" == screenshot ]]; then
  wait "$chrome_pid"
  [[ -s "$session/capture.png" ]] || fail 'Chrome did not produce a PNG'
  /bin/mv -fh -- "$session/capture.png" "$output"
  printf '%s\n' "$output"
  exit 0
fi

port_file=$session/profile/DevToolsActivePort
port=''
browser_path=''
for _ in {1..150}; do
  kill -0 "$chrome_pid" 2>/dev/null || fail 'Chrome exited before CDP was ready'
  if [[ -f "$port_file" ]]; then
    # Chrome's second line may have no terminating newline.
    { read -r port || true; read -r browser_path || true; } <"$port_file"
    if [[ "$port" =~ ^[0-9]{1,5}$ && "$browser_path" == /devtools/browser/* ]]; then
      break
    fi
  fi
  /bin/sleep 0.1
done
[[ "$port" =~ ^[0-9]{1,5}$ && "$browser_path" == /devtools/browser/* ]] ||
  fail 'Chrome did not publish a CDP endpoint within 15 seconds'

defer_interrupts
MACRUN_CHROME_CDP_URL=http://localhost:$port MACRUN_CHROME_CDP_WS=ws://localhost:$port$browser_path \
  "$@" </dev/null &
client_pid=$!
exit_on_interrupt
wait "$client_pid"
