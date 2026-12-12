# All file data arrives on stdin. The command in Docker events is fixed.
set -eu
read -r expected owner mode size digest
IFS= read -r file
dir=${file%/*}
check() {
    parent=$dir
    while [ -n "$parent" ]; do
        [ ! -L "$parent" ] || exit 42
        parent=${parent%/*}
    done
    [ -f "$file" ] && [ ! -L "$file" ] || exit 41
    [ -w "$file" ] || exit 42
    meta=$(stat -c '%u:%g:%a:%h' "$file")
    [ "$meta" = "$owner:$mode:1" ] || exit 41
    [ "$(stat -c '%s' "$file")" -le 65536 ] || exit 41
    hash=$(sha256sum < "$file")
    [ "${hash%% *}" = "$expected" ] || exit 41
}
check
if [ "$size" = delete ]; then
    rm -- "$file"
    exit 0
fi
umask 077
tmp=$(mktemp "$dir/.wisp-edit.XXXXXX")
trap 'rm -f -- "$tmp"' EXIT
head -c "$size" > "$tmp"
hash=$(sha256sum < "$tmp")
[ "${hash%% *}" = "$digest" ] || exit 43
[ "$(stat -c '%u:%g' "$tmp")" = "$owner" ] || exit 42
chmod "$mode" "$tmp"
check
mv -fT -- "$tmp" "$file"
trap - EXIT
