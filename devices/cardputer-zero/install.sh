#!/usr/bin/env bash
# Install ASM Deck on an M5Stack Cardputer Zero and enroll it with this host's
# ASM daemon. Run it on the ASM host:
#
#   devices/cardputer-zero/install.sh [--daemon URL] [--name NAME] [user@]HOST
#
#   HOST           the Cardputer, e.g. pi@192.168.0.219
#   --daemon URL   the daemon as the Cardputer reaches it. Default:
#                  http://<this host's address toward HOST>:4600
#   --name NAME    label for this daemon on the device (default: hostname)
#
# It builds the .deb, copies it over, installs it with sudo (you are asked for
# the Cardputer's password), and enrolls the device. The enrollment token comes
# from the daemon over loopback and goes to the device on stdin, never on a
# command line. Re-running it upgrades the app and keeps a working enrollment.
# Remove with:  ssh HOST sudo dpkg -r asm-deck
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DAEMON_URL=""
NAME="$(hostname)"
HOST=""
while [ $# -gt 0 ]; do
  case "$1" in
    --daemon) DAEMON_URL="${2:?--daemon needs a URL}"; shift 2 ;;
    --name) NAME="${2:?--name needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) HOST="$1"; shift ;;
  esac
done
[ -n "$HOST" ] || { echo "usage: $0 [--daemon URL] [--name NAME] [user@]HOST" >&2; exit 2; }

if [ -z "$DAEMON_URL" ]; then
  target="$(getent ahostsv4 "${HOST#*@}" | awk 'NR==1 {print $1}')"
  [ -n "$target" ] || { echo "can't resolve ${HOST#*@}" >&2; exit 1; }
  src="$(ip -4 route get "$target" | sed -n 's/.* src \([0-9.]*\).*/\1/p')"
  [ -n "$src" ] || { echo "no route to $target; pass --daemon URL" >&2; exit 1; }
  DAEMON_URL="http://$src:4600"
fi
DAEMON_URL="${DAEMON_URL%/}"
port="$(echo "$DAEMON_URL" | sed -n 's#^[a-z]*://[^/]*:\([0-9]*\).*#\1#p')"
port="${port:-4600}"

# The enrollment token is served only on loopback.
token="$(curl -sf "http://127.0.0.1:$port/api/auth/enrollment-token" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["enrollment_token"])')" || {
  echo "no ASM daemon answering on 127.0.0.1:$port (is it running here?)" >&2; exit 1; }
if ! curl -s -o /dev/null --max-time 5 "$DAEMON_URL/health"; then
  echo "warning: $DAEMON_URL does not answer from this host. The daemon must be" >&2
  echo "bound off-loopback (e.g. scripts/start.sh --bind 0.0.0.0:$port) for the device to reach it." >&2
fi

work="$(mktemp -d /tmp/asm-deck.XXXXXX)"
trap 'ssh -o ControlPath="$work/cm" -O exit "$HOST" 2>/dev/null || true; rm -rf "$work"' EXIT
deb="$("$HERE/build-deb.sh" "$work")"
# One connection for every step, so the password is asked for once.
ssh_() { ssh -o ControlMaster=auto -o ControlPath="$work/cm" -o ControlPersist=120 "$@"; }

echo "copying $(basename "$deb") to $HOST"
ssh_ "$HOST" 'cat > /tmp/asm-deck.deb' < "$deb"
echo "installing (sudo on the device)"
ssh_ -t "$HOST" 'sudo dpkg -i /tmp/asm-deck.deb && rm -f /tmp/asm-deck.deb'
echo "enrolling with $DAEMON_URL as \"$NAME\""
printf '%s\n' "$token" | ssh_ "$HOST" "/usr/share/APPLaunch/bin/asm-deck enroll '$DAEMON_URL' - '$NAME'"
echo "done: open \"ASM Deck\" from the Cardputer's launcher."
