#!/bin/sh
# Run from the opted-in WSL distribution. Keep the system Docker socket untouched.
set -eu
umask 077

fail() {
    printf 'wisp-wsl: %s\n' "$1" >&2
    exit 1
}

case ${HOME:-} in
    /*) ;;
    *) fail 'Set HOME to an absolute path in your Linux distribution.' ;;
esac
dir=$HOME/.wisp-bridge
socket=$dir/docker.sock
agent=$dir/wisp-agent

status() {
    if [ -S "$socket" ] && [ -r /proc/net/unix ]; then
        while read -r num refs proto flags kind state inode path; do
            if [ "$path" = "$socket" ] && [ "$kind" = 0001 ] && [ "$flags" = 00010000 ]; then
                printf 'Listening on unix://%s\n' "$socket"
                return 0
            fi
        done < /proc/net/unix
    fi
    printf 'No listening Wisp bridge at %s\n' "$socket"
    return 1
}

[ "$#" -eq 1 ] || fail 'Usage: sh wisp-wsl.sh start|status'
case "$1" in
    status) status; exit ;;
    start) ;;
    *) fail 'Usage: sh wisp-wsl.sh start|status' ;;
esac

bin=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd -P)
archive=$bin/wisp-distro.tar.gz
docker=$bin/docker.exe
[ -f "$archive" ] && [ -f "$docker" ] || fail 'Run the launcher from the installed Wisp bin directory.'
command -v tar >/dev/null 2>&1 || fail 'Install tar in this distribution first.'
command -v stat >/dev/null 2>&1 || fail 'Install stat in this distribution first.'

# mkdir reserves this run. Do not reuse a pre-existing directory or socket.
mkdir -m 700 -- "$dir" 2>/dev/null || fail 'Cannot reserve ~/.wisp-bridge. Check status and inspect the directory before retrying.'
child=
identity=
cleanup() {
    if [ -n "$child" ]; then
        kill -TERM "$child" 2>/dev/null || :
        wait "$child" 2>/dev/null || :
    fi
    if [ -n "$identity" ] && [ ! -L "$agent" ] && [ -f "$agent" ] &&
        [ "$(stat -c '%d:%i' "$agent" 2>/dev/null)" = "$identity" ]; then
        rm -f -- "$agent"
    fi
    # The agent removes only its original socket. Leave unrelated files alone.
    rmdir -- "$dir" 2>/dev/null || :
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# WSL exports can use either spelling. Only stream this one member to a file.
member=usr/local/bin/wisp-agent
: > "$agent"
identity=$(stat -c '%d:%i' "$agent")
if ! tar -xOzf "$archive" "$member" > "$agent" 2>/dev/null; then
    tar -xOzf "$archive" "./$member" > "$agent" 2>/dev/null || fail 'Cannot read the bundled Linux agent. Check the Wisp installation.'
fi
[ -s "$agent" ] || fail 'The bundled Linux agent is empty.'
chmod 700 "$agent"
"$agent" wsl-bridge --socket "$socket" --docker-exe "$docker" &
child=$!
result=0
wait "$child" || result=$?
child=
exit "$result"
