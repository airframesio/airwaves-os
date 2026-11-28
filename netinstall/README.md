# Network installer

Kernel + initramfs that Airframes Desktop network-boots to install Airwaves OS
onto a device's own disk. Built from a release image's rootfs by `build.sh`
(see `build-image-simple.yml`, step "Build network installer"); `init` is the
installer itself; `ipxe/` builds the x86_64 `ipxe.efi` from source with its
boot script built in; `test/` boots it in QEMU against a mock Desktop
(`test/qemu-x86.sh --pxe` network-boots `ipxe.efi` like a real PC, and
`--fail-files` / `--drop-image-at` check that dropped connections recover).

The boot chain, the HTTP API with Desktop, signatures and testing are in
[docs/NETBOOT.md](../docs/NETBOOT.md).
