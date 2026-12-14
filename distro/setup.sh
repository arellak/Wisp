#!/bin/sh
# Runs as root inside a throwaway wisp-test-build-* distro.
# xtask stages the binaries, build.env, inputs.sha256, moby.tgz and rootfs/ here.
set -eu

STAGE=$(cd "$(dirname "$0")" && pwd)
. "$STAGE/build.env"

step() {
    printf '==> %s\n' "$*"
}

step "verify staged inputs"
(cd "$STAGE" && sha256sum -c inputs.sha256)

step "apk: pinned packages from Alpine $ALPINE_VERSION"
printf '%s\n' $APK_REPOSITORIES > /etc/apk/repositories
apk info -v | sort > /tmp/apk-base
apk add --no-cache $APK_PACKAGES
apk info -v | sort > /tmp/apk-installed
comm -13 /tmp/apk-base /tmp/apk-installed > /tmp/apk-added
printf '%s\n' $APK_EXPECTED | sort > /tmp/apk-expected
if ! cmp -s /tmp/apk-expected /tmp/apk-added; then
    echo "error: apk resolved other packages than the distro/versions.toml pins (- pinned, + resolved):" >&2
    diff /tmp/apk-expected /tmp/apk-added >&2 || true
    exit 1
fi

step "moby: static binaries $MOBY_VERSION"
mkdir -p /tmp/moby
tar -xzf "$STAGE/moby.tgz" -C /tmp/moby
for bin in $MOBY_BINARIES; do
    install -m 0755 -o root -g root "/tmp/moby/docker/$bin" "/usr/local/bin/$bin"
done

step "agent: /usr/local/bin/wisp-agent"
install -m 0755 -o root -g root "$STAGE/wisp-agent" /usr/local/bin/wisp-agent
AGENT_VERSION=$(/usr/local/bin/wisp-agent --version | awk 'NR == 1 { print $NF }')
if [ -z "$AGENT_VERSION" ]; then
    echo "error: wisp-agent --version printed no version" >&2
    exit 1
fi

step "runtime: /usr/local/bin/containerd-shim-wisp-v2"
install -m 0755 -o root -g root "$STAGE/containerd-shim-wisp-v2" /usr/local/bin/containerd-shim-wisp-v2
if [ "$(/usr/local/bin/containerd-shim-wisp-v2 --version)" != "containerd-shim-wisp-v2 $AGENT_VERSION" ]; then
    echo "error: agent and runtime versions must match" >&2
    exit 1
fi

step "overlay: distro/rootfs"
cd "$STAGE/rootfs"
find . -type f | sort | while IFS= read -r file; do
    install -D -m 0644 -o root -g root "$file" "/${file#./}"
done
cd /
sed -i \
    -e "s|@DISTRO_VERSION@|$DISTRO_VERSION|" \
    -e "s|@ALPINE_VERSION@|$ALPINE_VERSION|" \
    -e "s|@MOBY_VERSION@|$MOBY_VERSION|" \
    -e "s|@AGENT_VERSION@|$AGENT_VERSION|" \
    -e "s|@BUILD_COMMIT@|$BUILD_COMMIT|" \
    -e "s|@BUILD_DATE@|$BUILD_DATE|" \
    /etc/wisp-release

step "strip: docs, man pages, caches, WSL-generated files"
rm -rf /usr/share/man /usr/share/doc /usr/share/info /var/cache/apk/* /var/log/apk.log /tmp/moby /tmp/apk-* "$STAGE"
# WSL regenerates these on every start; reset them so the image does not carry the build host's name.
rm -f /etc/resolv.conf
printf '127.0.0.1\tlocalhost localhost.localdomain\n::1\t\tlocalhost localhost.localdomain\n' > /etc/hosts
echo localhost > /etc/hostname

step "done: $(du -xsh / | cut -f1) on disk"
cat /etc/wisp-release
