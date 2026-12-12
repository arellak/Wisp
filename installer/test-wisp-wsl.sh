#!/bin/sh
# Run with sh from a source checkout. The fixture never invokes Docker or WSL.
set -eu
umask 077
here=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd -P)
work=$(mktemp -d)
export HOME="$work/test home"
bin="$work/Wisp bin"
member=usr/local/bin/wisp-agent
archive=$bin/wisp-distro.tar.gz
dir=$HOME/.wisp-bridge
cleanup() {
    rm -f -- "$bin/wisp-wsl.sh" "$bin/docker.exe" "$archive" "$dir/keep" \
        "$work/$member" "$work/log" "$work/unrelated" "$dir/original" "$dir/wisp-agent"
    rmdir -- "$dir" 2>/dev/null || :
    rmdir -- "$work/usr/local/bin" "$work/usr/local" "$work/usr" "$HOME" "$bin" "$work"
}
mkdir -p "$bin" "$HOME" "$work/usr/local/bin"
trap cleanup EXIT
cp "$here/wisp-wsl.sh" "$bin/wisp-wsl.sh"
launcher() { sh "$bin/wisp-wsl.sh" "$@"; }
reject() {
    if launcher "$@" > "$work/log" 2>&1; then
        echo "Unexpected success for $*" >&2
        exit 1
    fi
}

reject status
reject start
reject unknown
: > "$bin/docker.exe"
echo invalid > "$archive"
reject start
test ! -e "$dir"
mkdir "$dir"
echo keep > "$dir/keep"
reject start
test "$(cat "$dir/keep")" = keep
rm "$dir/keep"
rmdir "$dir"

cat > "$work/$member" <<'AGENT'
#!/bin/sh
set -eu
test "$#" -eq 5
test "$1" = wsl-bridge
test "$2" = --socket
test "$3" = "$HOME/.wisp-bridge/docker.sock"
test "$4" = --docker-exe
test "$5" = "$EXPECTED_DOCKER"
test ! -e "$HOME/.wisp-bridge/unrelated"
if [ "${REPLACE_AGENT:-}" = yes ]; then
    mv "$0" "$HOME/.wisp-bridge/original"
    echo replacement > "$0"
fi
exit "$AGENT_RESULT"
AGENT
export EXPECTED_DOCKER="$bin/docker.exe"
export AGENT_RESULT=0
echo unrelated > "$work/unrelated"
for name in "$member" "./$member"; do
    tar -czf "$archive" -C "$work" "$name" unrelated
    launcher start
    test ! -e "$dir"
done
export AGENT_RESULT=35
code=0
launcher start || code=$?
test "$code" -eq 35
test ! -e "$dir"
export AGENT_RESULT=0 REPLACE_AGENT=yes
launcher start
test "$(cat "$dir/wisp-agent")" = replacement
echo 'WSL launcher fixtures passed'
