#!/bin/sh
# Only in the disposable build guest, after its rootfs has been exported.
set -eu
cd "$(dirname "$0")"
{
    test "$(stat -f -c %T .)" = ext2/ext3
    sha256sum -c -s inputs.sha256
    mkdir tree tools
    tar -xzf rootfs.tar.gz -C tree
    grep -qx WISP_FAST_PROFILE=1 tree/etc/wisp-release
    test -f tree/usr/local/bin/wisp-agent
    test ! -e tree/usr/local/bin/slirp4netns
    for package in ./*.apk; do
        tar -xzf "$package" -C tools
    done

    # Create a sparse 128 GiB regular file in this new private directory.
    # Keep ordered data and the ext4 journal. No mounts or loop devices.
    test ! -e image.raw
    test ! -L image.raw
    test ! -e image.vhdx
    test ! -L image.vhdx
    mkfs.ext4 -F -q -t ext4 -m 0 -b 4096 -O fast_commit \
        -E lazy_itable_init=1,nodiscard -d tree image.raw 33554432
    e2fsck -fn image.raw

    export LD_LIBRARY_PATH=$PWD/tools/lib:$PWD/tools/usr/lib
    ./tools/usr/bin/qemu-img convert -m 1 -f raw -O vhdx \
        -o subformat=dynamic,block_size=1048576 image.raw image.vhdx
    ./tools/usr/bin/qemu-img compare -T none -f raw -F vhdx image.raw image.vhdx
    unset LD_LIBRARY_PATH
} >&2
sha256sum image.vhdx
