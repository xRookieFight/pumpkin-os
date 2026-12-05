# pumpkin-os

A tiny single purpose operating system. It boots, shows a GUI, and runs
[Pumpkin](https://github.com/Pumpkin-MC/Pumpkin), the Rust Minecraft Java Edition server. Nothing else.

The kernel is written from scratch in Rust. It speaks a subset of the Linux x86_64 syscall ABI, so
Pumpkin and the GUI are plain static `x86_64-unknown-linux-musl` binaries that run unmodified. No Linux
code is involved, the ABI is just the contract.

## Status

Pumpkin boots and serves players on the pumpkin-os kernel in QEMU and KVM based servers, using every
CPU core. The desktop image boots into pumpkin-shell, a Slint GUI that runs Pumpkin and shows its state,
console, settings and power controls. `cargo xtask smoke` boots the real server on a blank disk, gets
its status over the network, drives the GUI with mouse and keyboard (typing `list` into the console
page), powers off from the console and checks the saved world on the disk.

| Milestone | What | State |
|---|---|---|
| M0 | Syscall survey of Pumpkin on the host | done ([docs/syscalls.md](docs/syscalls.md)) |
| M1 | Boot: Limine, serial, GDT/IDT, paging, heap, timer | done |
| M2 | Userspace: ELF loader, ring 3, scheduler, threads, SMP, child processes | done |
| M3 | Linux ABI subset driven by the M0 list | done for Pumpkin |
| M4 | Drivers: PCI, virtio, framebuffer, PS/2, AHCI, NVMe, e1000, r8169 | done |
| M5 | Network: smoltcp, sockets, epoll, DHCP | done (TCP/UDP v4) |
| M6 | Storage: initramfs, tmpfs, FAT32 data disk | done |
| M7 | GUI: pumpkin-shell (Slint, software renderer on /dev/fb0) | done |
| M8 | Image and tooling: ISO, QEMU runner, smoke test | done |

What runs where:

* CPUs: x86_64, all cores. User code runs in parallel; kernel code runs under one big lock.
* Disks: virtio-blk, virtio-scsi, NVMe and AHCI (SATA). The data disk is the first one that is FAT or blank.
* Network cards: virtio-net, Intel e1000 and e1000e (82540 through I219), Realtek r8169 family.
* Input: PS/2 keyboard and mouse, virtio keyboards and tablets.
* Power: ACPI power off and reset.

Everything but the Realtek driver is tested in QEMU (`--disk virtio|scsi|nvme|sata`,
`--nic virtio|e1000|e1000e` on `test`, `smoke` and `run`). QEMU has no r8169 model, so that driver
has only been checked against the datasheet. USB input (xHCI) is not there yet, so a real PC needs
a PS/2 keyboard or a firmware that emulates one.

## Building

Needs a stable Rust toolchain, `xorriso`, `make`, a C compiler (for Limine's host tool) and QEMU.
Building Pumpkin itself needs `podman`.

```
cargo xtask build      # build/pumpkin-os.iso (add --pumpkin for the desktop with the server in it)
cargo xtask run        # boot it in QEMU (add --uefi for OVMF)
cargo xtask test       # headless selftest kernel, exits with pass/fail
cargo xtask pumpkin    # static musl Pumpkin at the pinned commit, build/bin/pumpkin
cargo xtask smoke      # boot Pumpkin headless and check it answers a Server List Ping
```

To play on it: `cargo xtask pumpkin`, then `cargo xtask run --release --pumpkin` and join
`localhost:25565` from a Minecraft client on the host. The QEMU window shows the desktop: the
dashboard, the server console (type commands there), the config editor and power off.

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

* A KVM based VM (Proxmox, libvirt, most VPS hosts) or a PC. Any of the disks and network cards
  listed above works; BIOS and UEFI both boot, and every core is used.
* A second, blank disk for the data. On first boot it is formatted FAT32 and mounted at /data, which
  holds the world, config and logs. Since it is plain FAT you can take it out and read it anywhere. A
  disk that already holds something other than FAT is never touched; Pumpkin then runs from RAM.
* Networking comes from DHCP. Without DHCP, give a static address either baked into the image:

  ```
  cargo xtask build --server --cmdline "ip=203.0.113.7/24 gw=203.0.113.1 dns=1.1.1.1"
  ```

  or in a network.conf at the root of the data disk, with the same keys one per line.
* Type `stop` on the console to shut down: Pumpkin saves the world, the disk is unmounted cleanly
  and the machine powers itself off through ACPI.

The desktop image takes console commands over serial as well: `poweroff` and `reboot` save the world
and shut down, anything else goes to Pumpkin.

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
