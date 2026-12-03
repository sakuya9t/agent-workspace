#!/usr/bin/env bash
# Install ASM Deck on an M5Stack Cardputer Zero.
#
#   devices/cardputer-zero/install.sh [--daemon ADDRESS] [--name NAME] [user@]HOST
#
#   HOST              the Cardputer, e.g. pi@192.168.0.219
#   --daemon ADDRESS  also log the device in to this daemon: its ip:port as the
#                     Cardputer reaches it. You are asked for the daemon's
#                     enrollment token (`asm-daemon token` on the daemon's
#                     host). Piped in, it is read from stdin instead.
#   --name NAME       label for that daemon on the device (default: its address)
#
# Without --daemon it only installs: open "ASM Deck" on the Cardputer and log in
# there with the daemon's ip:port and enrollment token. Either way the token
# reaches the device on stdin, never on a command line, and the device keeps
# only the device token it is exchanged for. Re-running upgrades the app and
# keeps a working login. Remove with:  ssh HOST sudo dpkg -r asm-deck
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DAEMON=""
NAME=""
HOST=""
usage() { echo "usage: $0 [--daemon ADDRESS] [--name NAME] [user@]HOST" >&2; exit 2; }
while [ $# -gt 0 ]; do
  case "$1" in
    --daemon) DAEMON="${2:?--daemon needs an address (ip:port)}"; shift 2 ;;
    --name) NAME="${2:?--name needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option: $1" >&2; usage ;;
    *) HOST="$1"; shift ;;
  esac
done
[ -n "$HOST" ] || usage
case "$DAEMON$NAME" in *"'"*) echo "quotes are not allowed in --daemon or --name" >&2; exit 2 ;; esac

token=""
if [ -n "$DAEMON" ]; then
  if [ -t 0 ]; then
    read -rsp "Enrollment token for $DAEMON (asm-daemon token on its host): " token
    echo
  else
    IFS= read -r token || true
    # The rest (sudo's password prompt) needs the terminal back.
    { exec </dev/tty; } 2>/dev/null || true
  fi
  [ -n "$token" ] || { echo "no enrollment token given" >&2; exit 2; }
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
if [ -n "$DAEMON" ]; then
  echo "logging in to $DAEMON"
  printf '%s\n' "$token" | ssh_ "$HOST" "/usr/share/APPLaunch/bin/asm-deck enroll '$DAEMON' - '$NAME'"
  echo "done: open \"ASM Deck\" from the Cardputer's launcher."
else
  echo "done: open \"ASM Deck\" on the Cardputer and log in with the daemon's ip:port"
  echo "and its enrollment token (asm-daemon token on the daemon's host)."
fi
