"""Copy an Alpine build root to /rootfs without a shell or package manager.

The apk database stays so scanners still see every installed OS package.
"""
import os
import shutil
import stat
import sys

DEST = "/rootfs"
TOP_LEVEL = ("bin", "etc", "lib", "sbin", "usr", "var")
REMOVE = ("bin/busybox", "sbin/apk", "usr/bin/ssl_client")


def main():
    for top in TOP_LEVEL:
        shutil.copytree(f"/{top}", f"{DEST}/{top}", symlinks=True)
    for relative in REMOVE:
        path = os.path.join(DEST, relative)
        if os.path.lexists(path):
            os.remove(path)
    for root, dirs, files in os.walk(DEST):
        for name in dirs + files:
            path = os.path.join(root, name)
            if os.path.islink(path) and os.readlink(path).rstrip("/").endswith("busybox"):
                os.remove(path)
    tmp = os.path.join(DEST, "tmp")
    os.makedirs(tmp, exist_ok=True)
    os.chmod(tmp, stat.S_IRWXU | stat.S_IRWXG | stat.S_IRWXO | stat.S_ISVTX)
    for shell in ("bin/sh", "bin/ash", "bin/busybox", "sbin/apk"):
        if os.path.lexists(os.path.join(DEST, shell)):
            sys.exit(f"strip_rootfs: {shell} still present")


if __name__ == "__main__":
    main()
