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
# Two builds of one dirty checkout can have the same commit and date.
# Include the verified program digests and every overlay file in the release.
MANIFEST=$(
    cd "$STAGE"
    sha256sum inputs.sha256 build.env setup.sh
    find rootfs -type f | LC_ALL=C sort | while IFS= read -r file; do
        sha256sum "$file"
    done
)
PAYLOAD=$(printf '%s\n' "$MANIFEST" | sha256sum)
PAYLOAD=${PAYLOAD%% *}
[ "${#PAYLOAD}" -eq 64 ]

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

step "crun: static OCI runtime $CRUN_VERSION"
install -m 0755 -o root -g root "$STAGE/crun" /usr/local/bin/crun
CRUN_INFO=$(/usr/local/bin/crun --version)
case "$CRUN_INFO" in
    "crun version "*"+SECCOMP"*) ;;
    *)
        echo "error: expected crun with seccomp support, got $CRUN_INFO" >&2
        exit 1
        ;;
esac

if [ -n "$SLIRP4NETNS_VERSION" ]; then
    step "slirp4netns: optional fast profile egress $SLIRP4NETNS_VERSION"
    install -m 0755 -o root -g root "$STAGE/slirp4netns" /usr/local/bin/slirp4netns
    printf 'nameserver 10.0.2.3\n' > /etc/wisp-egress-resolv.conf
    chmod 0444 /etc/wisp-egress-resolv.conf
    SLIRP_INFO=$(/usr/local/bin/slirp4netns --version)
    case "$SLIRP_INFO" in
        "slirp4netns version "*"libseccomp: "*) ;;
        *)
            echo "error: expected slirp4netns with seccomp support, got $SLIRP_INFO" >&2
            exit 1
            ;;
    esac
fi

if [ "$BUILD_FAST_NFT" = 1 ]; then
    test -z "$SLIRP4NETNS_VERSION"
    test "$(uname -m)" = x86_64
    step "nft: offline Fast engine helper"
    fast_nft=/usr/local/libexec/wisp-fast/nft
    install -D -m 0755 -o root -g root "$STAGE/wisp-fast-nft" "$fast_nft"
    nft_version=$(/usr/sbin/nft --version)
    delegated_version=$("$fast_nft" --version)
    if [ -z "$nft_version" ] || [ "$delegated_version" != "$nft_version" ]; then
        echo "error: expected the Fast helper to delegate --version to nft" >&2
        exit 1
    fi
fi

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
crun_shim=/usr/local/bin/containerd-shim-wisp-crun-v2
# The Fast bundle verifier requires a separate regular file for each program.
# The current shim selects the OCI program by argv[0], older --agent pairs
# still need the wrapper to select crun.
install -m 0755 -o root -g root "$STAGE/containerd-shim-wisp-v2" "$crun_shim"
if [ "$("$crun_shim" --version)" != "containerd-shim-wisp-crun-v2 $AGENT_VERSION" ]; then
    install -m 0755 -o root -g root "$STAGE/rootfs$crun_shim" "$crun_shim"
fi
if [ "$(/usr/local/bin/containerd-shim-wisp-crun-v2 --version)" != "containerd-shim-wisp-crun-v2 $AGENT_VERSION" ]; then
    echo "error: expected the Wisp shim with crun support" >&2
    exit 1
fi
sed -i \
    -e "s|@DISTRO_VERSION@|$DISTRO_VERSION|" \
    -e "s|@ALPINE_VERSION@|$ALPINE_VERSION|" \
    -e "s|@MOBY_VERSION@|$MOBY_VERSION|" \
    -e "s|@CRUN_VERSION@|$CRUN_VERSION|" \
    -e "s|@AGENT_VERSION@|$AGENT_VERSION|" \
    -e "s|@BUILD_COMMIT@|$BUILD_COMMIT|" \
    -e "s|@BUILD_DATE@|$BUILD_DATE|" \
    -e "s|@PAYLOAD_SHA256@|$PAYLOAD|" \
    /etc/wisp-release
if [ -n "$SLIRP4NETNS_VERSION" ]; then
    printf 'SLIRP4NETNS_VERSION=%s\n' "$SLIRP4NETNS_VERSION" >> /etc/wisp-release
fi
if [ "$BUILD_FAST_NFT" = 1 ]; then
    printf 'WISP_FAST_NFT=1\n' >> /etc/wisp-release
fi

step "strip: docs, man pages, caches, WSL-generated files"
rm -rf /usr/share/man /usr/share/doc /usr/share/info /var/cache/apk/* /var/log/apk.log /tmp/moby /tmp/apk-* "$STAGE"
# WSL regenerates these on every start; reset them so the image does not carry the build host's name.
rm -f /etc/resolv.conf
printf '127.0.0.1\tlocalhost localhost.localdomain\n::1\t\tlocalhost localhost.localdomain\n' > /etc/hosts
echo localhost > /etc/hostname

step "done: $(du -xsh / | cut -f1) on disk"
cat /etc/wisp-release
