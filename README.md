# pumpkin-os

A tiny single purpose operating system. It boots, shows a GUI, and runs
[Pumpkin](https://github.com/Pumpkin-MC/Pumpkin), the Rust Minecraft Java Edition server. Nothing else.

The kernel is written from scratch in Rust. It speaks a subset of the Linux x86_64 syscall ABI, so
Pumpkin and the GUI are plain static `x86_64-unknown-linux-musl` binaries that run unmodified. No Linux
code is involved, the ABI is just the contract.

## Status

Pumpkin boots and serves players on the pumpkin-os kernel in QEMU and KVM based servers.
`cargo xtask smoke` boots the real server on a blank disk, gets its status over the network, stops it
from the console and checks the saved world on the disk. No GUI yet. See the roadmap below.

| Milestone | What | State |
|---|---|---|
| M0 | Syscall survey of Pumpkin on the host | done ([docs/syscalls.md](docs/syscalls.md)) |
| M1 | Boot: Limine, serial, GDT/IDT, paging, heap, timer | done |
| M2 | Userspace: ELF loader, ring 3, scheduler, threads, SMP | in progress |
| M3 | Linux ABI subset driven by the M0 list | done for Pumpkin |
| M4 | Drivers: PCI, virtio net/blk/input, framebuffer | todo |
| M5 | Network: smoltcp, sockets, epoll, DHCP | done (TCP/UDP v4, QEMU virtio-net) |
| M6 | Storage: initramfs, tmpfs, FAT32 data disk | done (virtio-blk) |
| M7 | GUI: pumpkin-shell (Slint, software renderer on /dev/fb0) | todo |
| M8 | Image and tooling: ISO, QEMU runner, smoke test | in progress |

First target is QEMU with virtio devices. Real hardware drivers come later.

## Building

Needs a stable Rust toolchain, `xorriso`, `make`, a C compiler (for Limine's host tool) and QEMU.
Building Pumpkin itself needs `podman`.

```
cargo xtask build      # build/pumpkin-os.iso
cargo xtask run        # boot it in QEMU (add --uefi for OVMF)
cargo xtask test       # headless selftest kernel, exits with pass/fail
cargo xtask pumpkin    # static musl Pumpkin at the pinned commit, build/bin/pumpkin
cargo xtask smoke      # boot Pumpkin headless and check it answers a Server List Ping
```

To play on it: `cargo xtask pumpkin`, then `cargo xtask run --release --pumpkin` and join
`localhost:25565` from a Minecraft client on the host.

## Running on a server

There are two images. pumpkin-os.iso is the desktop one with the GUI, for a PC with a screen.
pumpkin-os-server.iso is headless: Pumpkin runs as init, the serial console doubles as the server
console, and the boot menu shows up on serial too.

```
cargo xtask pumpkin
cargo xtask build --server     # build/pumpkin-os-server.iso
cargo xtask run --server       # try it locally, your terminal is the serial console
```

What the server needs:

* A KVM based VM (Proxmox, libvirt, most VPS hosts) with a virtio network card and a virtio-blk disk.
  BIOS and UEFI both boot.
* A second, blank disk for the data. On first boot it is formatted FAT32 and mounted at /data, which
  holds the world, config and logs. Since it is plain FAT you can take it out and read it anywhere. A
  disk that already holds something other than FAT is never touched; Pumpkin then runs from RAM.
* Networking comes from DHCP. Without DHCP, give a static address either baked into the image:

  ```
  cargo xtask build --server --cmdline "ip=203.0.113.7/24 gw=203.0.113.1 dns=1.1.1.1"
  ```

  or in a network.conf at the root of the data disk, with the same keys one per line.
* Type `stop` on the console to shut down: Pumpkin saves the world and the disk is unmounted cleanly.
  Then it is safe to power the VM off.

Not there yet: virtio-scsi, NVMe and AHCI disks, Intel and Realtek NICs, more than one CPU core, and
ACPI power off.

## Layout

```
kernel/   no_std kernel, target x86_64-unknown-none
shell/    pumpkin-shell, the Slint GUI (PID 1)
xtask/    build, image, QEMU and test tooling
docs/     design notes and the syscall survey
```

## License

MIT for this repository. Pumpkin is GPL-3.0 and is fetched at build time, not vendored here.
Images that bundle the Pumpkin binary are subject to its license.
