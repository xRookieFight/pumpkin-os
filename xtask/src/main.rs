//! Build tooling for pumpkin-os. Run `cargo xtask help`.

use std::path::{Path, PathBuf};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use anyhow::{Context, Result, bail};

// Pinned upstreams. Bump deliberately, the syscall survey in docs/ is tied to the Pumpkin rev.
const PUMPKIN_REPO: &str = "https://github.com/Pumpkin-MC/Pumpkin";
const PUMPKIN_REV: &str = "07eb55c05eb492e216aeea765f2c6fd432992a6f";
const LIMINE_REPO: &str = "https://codeberg.org/Limine/Limine";
const LIMINE_BRANCH: &str = "v11.x-binary";
const LIMINE_REV: &str = "deba356b4a70ee183ec3214864f0ba2ffe510b8c";

const BUILDER_IMAGE: &str = "docker.io/library/rust:alpine";
const OVMF_CODE: &str = "/usr/share/edk2/ovmf/OVMF_CODE.fd";

// what qemu's isa-debug-exit turns the kernel's 0x10 into
const QEMU_SELFTEST_PASS: i32 = 33;

const HELP: &str = "\
cargo xtask <command> [flags]

commands:
  build     build the kernel and the bootable ISO (build/pumpkin-os.iso)
  run       build, then boot the ISO in QEMU
  test      boot a selftest kernel headless and check it passes
  pumpkin   build the pinned Pumpkin server as a static musl binary (needs podman)
  smoke     boot Pumpkin headless and check it answers a Server List Ping

flags:
  --release   optimised kernel
  --uefi      boot QEMU through OVMF instead of SeaBIOS (run, test)
  --pumpkin   boot straight into build/bin/pumpkin instead of /sbin/init (build, run)
  --server    headless server image, build/pumpkin-os-server.iso: Pumpkin as init, serial
              console, release kernel (build, run, smoke)
  --nic       network card in QEMU: virtio (default), e1000 or e1000e (run, test, smoke)
  --disk      data disk controller in QEMU: virtio (default), scsi, nvme or sata (run, test, smoke)
  --input     keyboard and pointer in QEMU: virtio (default, a virtio tablet plus PS/2 keyboard)
              or usb (an xHCI controller with a USB keyboard and tablet) (run, test, smoke)
  --cmdline   extra kernel arguments baked into the image, e.g. static networking:
              --cmdline \"ip=203.0.113.7/24 gw=203.0.113.1 dns=1.1.1.1\"
";

#[derive(Default, Clone)]
struct Flags {
    release: bool,
    uefi: bool,
    pumpkin: bool,
    server: bool,
    cmdline: String,
    /// Which controller the data disk hangs off in QEMU.
    disk: String,
    /// Which network card QEMU emulates.
    nic: String,
    /// virtio or usb keyboard and pointer.
    input: String,
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| "help".into());
    let mut flags = Flags::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--release" => flags.release = true,
            "--uefi" => flags.uefi = true,
            "--pumpkin" => flags.pumpkin = true,
            "--server" => {
                // a server image is always release and always runs Pumpkin
                flags.server = true;
                flags.pumpkin = true;
                flags.release = true;
            }
            "--cmdline" => flags.cmdline = args.next().context("--cmdline needs a value")?,
            "--nic" => flags.nic = args.next().context("--nic needs virtio, e1000 or e1000e")?,
            "--disk" => flags.disk = args.next().context("--disk needs virtio, scsi, nvme or sata")?,
            "--input" => flags.input = args.next().context("--input needs virtio or usb")?,
            other => bail!("unknown flag {other}\n\n{HELP}"),
        }
    }

    match cmd.as_str() {
        "build" => build_iso(&flags, false).map(|_| ()),
        "run" => run(&flags),
        "test" => test(&flags),
        "pumpkin" => build_pumpkin().map(|_| ()),
        "smoke" => smoke(&flags),
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(())
        }
        other => bail!("unknown command {other}\n\n{HELP}"),
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn build_dir() -> PathBuf {
    root().join("build")
}

fn build_iso(flags: &Flags, selftest: bool) -> Result<PathBuf> {
    let kernel = build_kernel(flags, selftest)?;
    let limine = ensure_limine()?;

    let iso_root = build_dir().join("iso_root");
    if iso_root.exists() {
        fs::remove_dir_all(&iso_root)?;
    }
    let boot = iso_root.join("boot");
    let limine_dir = boot.join("limine");
    let efi = iso_root.join("EFI/BOOT");
    fs::create_dir_all(&limine_dir)?;
    fs::create_dir_all(&efi)?;

    fs::copy(&kernel, boot.join("kernel"))?;
    let desktop = flags.pumpkin && !flags.server && !selftest;
    fs::write(boot.join("initramfs.cpio"), initramfs(selftest, flags.pumpkin, desktop)?)?;
    // headless servers run Pumpkin as init; the desktop starts the shell from /sbin/init
    let mut cmdline = String::from(if flags.pumpkin && flags.server { "init=/bin/pumpkin cwd=/data" } else { "" });
    if !flags.cmdline.is_empty() {
        cmdline = format!("{cmdline} {}", flags.cmdline).trim().to_string();
    }
    // servers are usually reached over a serial console, so the boot menu goes there too
    let serial = if flags.server { "serial: yes\n" } else { "" };
    fs::write(limine_dir.join("limine.conf"), format!("{serial}{}", LIMINE_CONF.replace("{cmdline}", &cmdline)))?;
    for f in ["limine-bios.sys", "limine-bios-cd.bin", "limine-uefi-cd.bin"] {
        fs::copy(limine.join(f), limine_dir.join(f))?;
    }
    fs::copy(limine.join("BOOTX64.EFI"), efi.join("BOOTX64.EFI"))?;

    let name = match (selftest, flags.server) {
        (true, _) => "pumpkin-os-selftest.iso",
        (false, true) => "pumpkin-os-server.iso",
        (false, false) => "pumpkin-os.iso",
    };
    let iso = build_dir().join(name);
    quiet(Command::new("xorriso")
        .args(["-as", "mkisofs", "-R", "-r", "-J"])
        .args(["-b", "boot/limine/limine-bios-cd.bin"])
        .args(["-no-emul-boot", "-boot-load-size", "4", "-boot-info-table"])
        .args(["-hfsplus", "-apm-block-size", "2048"])
        .args(["--efi-boot", "boot/limine/limine-uefi-cd.bin"])
        .args(["-efi-boot-part", "--efi-boot-image", "--protective-msdos-label"])
        .arg(&iso_root)
        .arg("-o")
        .arg(&iso))
    .context("xorriso failed, is it installed?")?;
    quiet(Command::new(limine.join("limine")).arg("bios-install").arg(&iso))?;

    println!("built {}", iso.display());
    Ok(iso)
}

const LIMINE_CONF: &str = "\
timeout: 0

/pumpkin-os
    protocol: limine
    path: boot():/boot/kernel
    cmdline: {cmdline}
    module_path: boot():/boot/initramfs.cpio
    module_string: initramfs
";

/// Root filesystem contents. The selftest image boots the usertest program as init.
/// The desktop image (pumpkin without --server) boots the shell as init, which runs Pumpkin.
fn initramfs(selftest: bool, pumpkin: bool, desktop: bool) -> Result<Vec<u8>> {
    let mut cpio = Cpio::default();
    cpio.dir("sbin");
    cpio.dir("bin");
    cpio.dir("etc");
    cpio.file("etc/hostname", b"pumpkin-os\n", 0o644);
    cpio.file("etc/os-release", OS_RELEASE.as_bytes(), 0o644);
    // Pumpkin's HTTPS client (Mojang session check on login) panics without a CA store
    cpio.dir("etc/ssl");
    cpio.dir("etc/ssl/certs");
    cpio.file("etc/ssl/certs/ca-certificates.crt", &host_ca_bundle()?, 0o644);
    if selftest {
        cpio.file("sbin/init", &fs::read(build_usertest()?)?, 0o755);
    }
    if pumpkin {
        let bin = build_dir().join("bin/pumpkin");
        let data = fs::read(&bin).with_context(|| format!("{} missing, run `cargo xtask pumpkin` first", bin.display()))?;
        cpio.file("bin/pumpkin", &data, 0o755);
    }
    if desktop {
        cpio.file("sbin/init", &fs::read(build_shell()?)?, 0o755);
    }
    Ok(cpio.finish())
}

/// The host's CA bundle, wherever this distro keeps it.
fn host_ca_bundle() -> Result<Vec<u8>> {
    const PLACES: [&str; 4] = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    ];
    PLACES
        .iter()
        .find_map(|p| fs::read(p).ok())
        .context("no CA certificate bundle found on the host, install ca-certificates")
}

const OS_RELEASE: &str = concat!(
    "NAME=\"pumpkin-os\"\nID=pumpkin-os\nPRETTY_NAME=\"pumpkin-os ",
    env!("CARGO_PKG_VERSION"),
    "\"\nVERSION_ID=",
    env!("CARGO_PKG_VERSION"),
    "\n"
);

/// Minimal newc cpio writer, enough for the kernel's initramfs reader.
#[derive(Default)]
struct Cpio {
    out: Vec<u8>,
    ino: u32,
}

impl Cpio {
    fn dir(&mut self, path: &str) {
        self.entry(path, 0o040755, &[]);
    }

    fn file(&mut self, path: &str, data: &[u8], perm: u32) {
        self.entry(path, 0o100000 | perm, data);
    }

    fn entry(&mut self, name: &str, mode: u32, data: &[u8]) {
        self.ino += 1;
        let fields = [self.ino, mode, 0, 0, 1, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
        self.out.extend_from_slice(b"070701");
        for f in fields {
            self.out.extend_from_slice(format!("{f:08X}").as_bytes());
        }
        self.out.extend_from_slice(name.as_bytes());
        self.out.push(0);
        self.pad();
        self.out.extend_from_slice(data);
        self.pad();
    }

    fn pad(&mut self) {
        while self.out.len() % 4 != 0 {
            self.out.push(0);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.entry("TRAILER!!!", 0, &[]);
        self.out
    }
}

fn build_kernel(flags: &Flags, selftest: bool) -> Result<PathBuf> {
    let mut cmd = cargo();
    cmd.current_dir(root()).args(["build", "-p", "kernel", "--target", "x86_64-unknown-none"]);
    if flags.release {
        cmd.arg("--release");
    }
    if selftest {
        // separate target dir so selftest and normal builds don't keep invalidating each other
        cmd.args(["--features", "selftest", "--target-dir"]).arg(root().join("target/selftest"));
    }
    sh(&mut cmd)?;

    let profile = if flags.release { "release" } else { "debug" };
    let target = if selftest { root().join("target/selftest") } else { root().join("target") };
    Ok(target.join("x86_64-unknown-none").join(profile).join("kernel"))
}

/// The userspace selftest, a static musl binary that runs as init.
fn build_usertest() -> Result<PathBuf> {
    sh(cargo().current_dir(root()).args([
        "build",
        "-q",
        "-p",
        "usertest",
        "--release",
        "--target",
        "x86_64-unknown-linux-musl",
    ]))?;
    Ok(root().join("target/x86_64-unknown-linux-musl/release/usertest"))
}

fn build_shell() -> Result<PathBuf> {
    sh(cargo().current_dir(root()).args([
        "build",
        "-q",
        "-p",
        "pumpkin-shell",
        "--release",
        "--target",
        "x86_64-unknown-linux-musl",
    ]))?;
    Ok(root().join("target/x86_64-unknown-linux-musl/release/pumpkin-shell"))
}

/// Clones Limine at the pinned commit and builds its host side `limine` tool.
fn ensure_limine() -> Result<PathBuf> {
    let dir = build_dir().join("limine");
    ensure_checkout(&dir, LIMINE_REPO, Some(LIMINE_BRANCH), LIMINE_REV)?;
    if !dir.join("limine").exists() {
        quiet(Command::new("make").arg("-C").arg(&dir))?;
    }
    Ok(dir)
}

/// Makes `dir` a checkout of `rev`, cloning or fetching only when it isn't already there.
fn ensure_checkout(dir: &Path, repo: &str, branch: Option<&str>, rev: &str) -> Result<()> {
    if dir.join(".git").exists() && git_head(dir)? == rev {
        return Ok(());
    }
    if !dir.join(".git").exists() {
        fs::create_dir_all(dir)?;
        sh(Command::new("git").arg("-C").arg(dir).args(["init", "-q"]))?;
        sh(Command::new("git").arg("-C").arg(dir).args(["remote", "add", "origin", repo]))?;
    }
    // fetching a bare sha works on github, codeberg wants the branch, so try the sha first
    let by_sha = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["fetch", "-q", "--depth", "1", "origin", rev])
        .status()?;
    if !by_sha.success() {
        let branch = branch.context("fetch by sha refused and no branch to fall back to")?;
        sh(Command::new("git").arg("-C").arg(dir).args(["fetch", "-q", "origin", branch]))?;
    }
    sh(Command::new("git").arg("-C").arg(dir).args(["checkout", "-q", "--detach", rev]))?;
    Ok(())
}

fn git_head(dir: &Path) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "HEAD"]).output()?;
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

fn qemu(iso: &Path, flags: &Flags) -> Result<Command> {
    let mut cmd = Command::new("qemu-system-x86_64");
    // Pumpkin wants room for its worlds; the selftest doesn't care either way
    cmd.args(["-M", "q35", "-m", "4G", "-smp", "4", "-no-reboot"])
        .arg("-cdrom")
        .arg(iso)
        .args(["-serial", "stdio"])
        .arg("-device")
        .arg(format!("{},netdev=net0", match flags.nic.as_str() {
            "" | "virtio" => "virtio-net-pci",
            "e1000" => "e1000",
            "e1000e" => "e1000e",
            other => bail!("unknown network card {other}, want virtio, e1000 or e1000e"),
        }));
    if Path::new("/dev/kvm").exists() {
        cmd.args(["-enable-kvm", "-cpu", "host"]);
    }
    match flags.input.as_str() {
        // absolute pointer for the shell, no mouse grab needed in the QEMU window
        "" | "virtio" if !flags.server => {
            cmd.args(["-device", "virtio-tablet-pci"]);
        }
        "" | "virtio" => {}
        "usb" => {
            // no PS/2 controller at all, like a legacy free PC, so the keyboard can only be USB
            cmd.args(["-M", "q35,i8042=off"]);
            cmd.args(["-device", "qemu-xhci,id=xhci", "-device", "usb-kbd,bus=xhci.0", "-device", "usb-tablet,bus=xhci.0"]);
        }
        other => bail!("unknown input {other}, want virtio or usb"),
    }
    if flags.uefi {
        if !Path::new(OVMF_CODE).exists() {
            bail!("--uefi needs OVMF at {OVMF_CODE}");
        }
        cmd.arg("-drive").arg(format!("if=pflash,format=raw,readonly=on,file={OVMF_CODE}"));
    }
    Ok(cmd)
}

fn run(flags: &Flags) -> Result<()> {
    let iso = build_iso(flags, false)?;
    // the world and configs live here between runs; it's FAT, loop mount it to poke around
    let disk = build_dir().join(if flags.server { "server-data.img" } else { "data.img" });
    if !disk.exists() {
        blank_disk(&disk, 4 << 30)?;
    }
    let mut cmd = qemu(&iso, flags)?;
    if flags.server {
        // like a headless box: no screen, the terminal is the serial console
        cmd.args(["-display", "none"]);
    }
    // forward the Minecraft port so a client on the host can join localhost:25565
    sh(cmd.args(data_disk(&disk, &flags)?).args(["-netdev", "user,id=net0,hostfwd=tcp::25565-:25565"]))
}

fn test(flags: &Flags) -> Result<()> {
    let iso = build_iso(flags, true)?;
    // a free host port for the guest's echo server, so parallel runs don't collide
    let host_port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    // a blank disk every run, so the kernel's format path gets exercised too
    let disk = build_dir().join("test-data.img");
    blank_disk(&disk, 128 << 20)?;
    let mut child = qemu(&iso, flags)?
        .args(data_disk(&disk, &flags)?)
        .args(["-display", "none"])
        .arg("-netdev")
        .arg(format!("user,id=net0,hostfwd=tcp:127.0.0.1:{host_port}-:{USERTEST_ECHO_PORT}"))
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
        .stdout(Stdio::piped())
        .spawn()?;

    // echo the serial log and play the host side of the network test when the guest is ready
    let stdout = child.stdout.take().unwrap();
    let echo = thread::spawn(move || -> Result<()> {
        let mut net_result = Err(anyhow::anyhow!("guest never started its echo server"));
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            println!("{line}");
            if line.contains("echo server listening") {
                net_result = echo_roundtrip(host_port);
                if let Err(e) = &net_result {
                    println!("xtask: host side of the echo test failed: {e:#}");
                }
            }
        }
        net_result
    });

    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() > deadline {
            child.kill()?;
            bail!("selftest timed out after 120s");
        }
        thread::sleep(Duration::from_millis(100));
    };
    let net = echo.join().unwrap();
    match status.code() {
        Some(QEMU_SELFTEST_PASS) => {
            net.context("network test")?;
            check_data_disk(&disk)?;
            println!("selftest passed");
            Ok(())
        }
        other => bail!("selftest failed, qemu exit code {other:?}"),
    }
}

const USERTEST_ECHO_PORT: u16 = 7777;

/// A sparse all zero image; the kernel formats it on first boot.
fn blank_disk(path: &Path, size: u64) -> Result<()> {
    let f = fs::File::create(path)?;
    f.set_len(size)?;
    Ok(())
}

fn data_disk(path: &Path, flags: &Flags) -> Result<Vec<String>> {
    let mut args = vec!["-drive".into(), format!("file={},if=none,id=data,format=raw", path.display())];
    let devices: &[&str] = match flags.disk.as_str() {
        "" | "virtio" => &["virtio-blk-pci,drive=data"],
        "scsi" => &["virtio-scsi-pci,id=scsi", "scsi-hd,drive=data,bus=scsi.0"],
        "nvme" => &["nvme,serial=pumpkin-data,drive=data"],
        // q35's built in AHCI; the CD sits on another port
        "sata" => &["ide-hd,drive=data,bus=ide.4"],
        other => bail!("unknown disk type {other}, want virtio, scsi, nvme or sata"),
    };
    for d in devices {
        args.push("-device".into());
        args.push((*d).into());
    }
    Ok(args)
}

/// After a selftest run: the image must pass fsck and hold the file usertest left behind.
/// Uses dosfstools and mtools from the host, skipped with a note when they're missing.
fn check_data_disk(img: &Path) -> Result<()> {
    let has = |tool: &str| Command::new(tool).arg("--version").output().is_ok();
    if !has("fsck.fat") || !has("mtype") {
        println!("xtask: dosfstools or mtools missing, not checking the data disk from the host");
        return Ok(());
    }
    let fsck = Command::new("fsck.fat").arg("-n").arg(img).output()?;
    if !fsck.status.success() {
        bail!("fsck.fat found problems on the data disk:\n{}", String::from_utf8_lossy(&fsck.stdout));
    }
    let out = Command::new("mtype").arg("-i").arg(img).arg("::keep/persisted file.txt").output()?;
    if out.stdout != b"pumpkin-os persisted\n" {
        bail!("data disk doesn't hold what the guest wrote: {:?}", String::from_utf8_lossy(&out.stdout));
    }
    println!("xtask: data disk is clean and kept its contents");
    Ok(())
}

/// Connects to the guest's echo server through QEMU's port forward and checks a round trip.
fn echo_roundtrip(port: u16) -> Result<()> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    // big enough to need several segments and window updates both ways
    let msg: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let mut w = s.try_clone()?;
    let to_send = msg.clone();
    let writer = thread::spawn(move || -> std::io::Result<()> {
        w.write_all(&to_send)?;
        w.shutdown(Shutdown::Write)
    });
    let mut back = Vec::new();
    s.read_to_end(&mut back)?;
    writer.join().unwrap()?;
    if back != msg {
        bail!("echo mismatch: sent {} bytes, got {} back", msg.len(), back.len());
    }
    println!("xtask: echoed {} bytes through the guest", back.len());
    Ok(())
}

/// Boots the real server and plays a Minecraft client just far enough to get the status JSON.
fn smoke(flags: &Flags) -> Result<()> {
    let flags = Flags { pumpkin: true, ..flags.clone() };
    let iso = build_iso(&flags, false)?;
    let host_port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let disk = build_dir().join("smoke-data.img");
    blank_disk(&disk, 1 << 30)?;
    let monitor = build_dir().join("smoke-monitor.sock");
    let qmp = build_dir().join("smoke-qmp.sock");
    let _ = fs::remove_file(&monitor);
    let _ = fs::remove_file(&qmp);
    let mut child = qemu(&iso, &flags)?
        .arg("-monitor")
        .arg(format!("unix:{},server,nowait", monitor.display()))
        .arg("-qmp")
        .arg(format!("unix:{},server,nowait", qmp.display()))
        .args(data_disk(&disk, &flags)?)
        .args(["-display", "none"])
        .arg("-netdev")
        .arg(format!("user,id=net0,hostfwd=tcp:127.0.0.1:{host_port}-:25565"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let mut console = child.stdin.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            println!("{line}");
            if line.contains("Server is now running") {
                let _ = tx.send("running");
            }
            // the reply to `list` typed into the desktop's console page
            if line.contains("players online") || line.contains("There are ") {
                let _ = tx.send("listed");
            }
            if line.contains("init is gone") || line.contains("pumpkin-shell: powering off") {
                let _ = tx.send("stopped");
            }
        }
    });
    let wait_for = |what: &str, secs| -> Result<()> {
        loop {
            match rx.recv_timeout(Duration::from_secs(secs)) {
                Ok(got) if got == what => return Ok(()),
                Ok(_) => {}
                Err(_) => bail!("gave up waiting for the server to be {what}"),
            }
        }
    };
    let result = (|| -> Result<()> {
        wait_for("running", 120)?;
        let status = server_list_ping(host_port)?;
        if !status.contains("\"version\"") {
            bail!("odd status reply: {status}");
        }
        println!("xtask: status reply {status:.120}...");
        if !flags.server {
            let shot = build_dir().join("smoke-screen.ppm");
            screendump(&monitor, &shot)?;
            println!("xtask: desktop screenshot in {}", shot.display());
            // drive the UI like a person: open the console page, type a command into it
            let mut q = Qmp::connect(&qmp)?;
            q.click(60, 133)?;
            thread::sleep(Duration::from_millis(500));
            q.click(700, 752)?;
            for key in ["l", "i", "s", "t", "ret"] {
                q.key(key)?;
            }
            wait_for("listed", 20).context("typing into the console page didn't reach the server")?;
            let shot = build_dir().join("smoke-console.ppm");
            screendump(&monitor, &shot)?;
            println!("xtask: console page screenshot in {}", shot.display());
        }
        // type on the serial console, the same way an admin would stop it; the desktop shell
        // stops the server itself before powering off
        console.write_all(if flags.server { b"stop\r" } else { b"poweroff\r" })?;
        console.flush()?;
        wait_for("stopped", 60)
    })();
    // the guest powers itself off after init exits; give ACPI a moment before pulling the plug
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait()?.is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    let powered_off = child.try_wait()?.is_some();
    let _ = child.kill();
    child.wait()?;
    result?;
    if !powered_off {
        bail!("the guest didn't power off after the server stopped");
    }
    println!("xtask: guest powered itself off");
    check_world_saved(&disk)?;
    println!("smoke test passed");
    Ok(())
}

/// Just enough QMP to poke the guest's tablet and keyboard. The desktop screen is 1280x800 in
/// QEMU, the tablet speaks 0..=32767 on both axes.
struct Qmp {
    out: std::os::unix::net::UnixStream,
    lines: std::io::Lines<BufReader<std::os::unix::net::UnixStream>>,
}

impl Qmp {
    fn connect(path: &Path) -> Result<Self> {
        let out = std::os::unix::net::UnixStream::connect(path).context("can't reach QMP")?;
        let lines = BufReader::new(out.try_clone()?).lines();
        let mut q = Self { out, lines };
        q.reply()?; // greeting
        q.send(r#"{"execute":"qmp_capabilities"}"#)?;
        Ok(q)
    }

    /// Waits for the answer to the last command, skipping async events.
    fn reply(&mut self) -> Result<String> {
        loop {
            let line = self.lines.next().context("QMP hung up")??;
            if !line.contains("\"event\"") {
                if line.contains("\"error\"") {
                    bail!("QMP said {line}");
                }
                return Ok(line);
            }
        }
    }

    fn send(&mut self, cmd: &str) -> Result<()> {
        writeln!(self.out, "{cmd}")?;
        self.reply().map(drop)
    }

    fn events(&mut self, events: &str) -> Result<()> {
        self.send(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{events}]}}}}"#))?;
        thread::sleep(Duration::from_millis(80));
        Ok(())
    }

    fn click(&mut self, x: u32, y: u32) -> Result<()> {
        let (x, y) = (x * 32767 / 1279, y * 32767 / 799);
        self.events(&format!(
            r#"{{"type":"abs","data":{{"axis":"x","value":{x}}}}},{{"type":"abs","data":{{"axis":"y","value":{y}}}}}"#
        ))?;
        for down in [true, false] {
            self.events(&format!(r#"{{"type":"btn","data":{{"down":{down},"button":"left"}}}}"#))?;
        }
        Ok(())
    }

    fn key(&mut self, qcode: &str) -> Result<()> {
        for down in [true, false] {
            self.events(&format!(
                r#"{{"type":"key","data":{{"down":{down},"key":{{"type":"qcode","data":"{qcode}"}}}}}}"#
            ))?;
        }
        Ok(())
    }
}

/// Asks QEMU's monitor for a picture of the screen.
fn screendump(monitor: &Path, out: &Path) -> Result<()> {
    use std::os::unix::net::UnixStream;
    let _ = fs::remove_file(out);
    let mut sock = UnixStream::connect(monitor).context("can't reach the QEMU monitor")?;
    writeln!(sock, "screendump {}", out.display())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !out.exists() || fs::metadata(out)?.len() == 0 {
        if Instant::now() > deadline {
            bail!("QEMU never wrote the screenshot");
        }
        thread::sleep(Duration::from_millis(100));
    }
    // let it finish writing
    thread::sleep(Duration::from_millis(500));
    Ok(())
}

/// The disk must be clean and hold a saved world after Pumpkin stopped.
fn check_world_saved(img: &Path) -> Result<()> {
    let has = |tool: &str| Command::new(tool).arg("--version").output().is_ok();
    if !has("fsck.fat") || !has("mdir") {
        println!("xtask: dosfstools or mtools missing, not checking the saved world");
        return Ok(());
    }
    let fsck = Command::new("fsck.fat").arg("-n").arg(img).output()?;
    if !fsck.status.success() {
        bail!("fsck.fat found problems after Pumpkin stopped:\n{}", String::from_utf8_lossy(&fsck.stdout));
    }
    let dir = Command::new("mdir").args(["-b", "-i"]).arg(img).arg("::world").output()?;
    let listing = String::from_utf8_lossy(&dir.stdout);
    if !listing.contains("level.dat") {
        bail!("no level.dat on the disk after stop, world dir has:\n{listing}");
    }
    println!("xtask: world saved to a clean disk");
    Ok(())
}

/// Handshake with next state = status, then a status request. Returns the JSON.
fn server_list_ping(port: u16) -> Result<String> {
    fn varint(mut n: u32, out: &mut Vec<u8>) {
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            out.push(if n != 0 { b | 0x80 } else { b });
            if n == 0 {
                break;
            }
        }
    }
    fn packet(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint(body.len() as u32, &mut out);
        out.extend_from_slice(body);
        out
    }
    fn read_varint(r: &mut impl Read) -> Result<u32> {
        let mut n = 0;
        for i in 0..5 {
            let mut b = [0];
            r.read_exact(&mut b)?;
            n |= u32::from(b[0] & 0x7f) << (7 * i);
            if b[0] & 0x80 == 0 {
                return Ok(n);
            }
        }
        bail!("varint too long")
    }

    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut hs = vec![0x00];
    // protocol version doesn't matter for status, any server answers
    varint(767, &mut hs);
    varint(9, &mut hs);
    hs.extend_from_slice(b"localhost");
    hs.extend_from_slice(&25565u16.to_be_bytes());
    varint(1, &mut hs);
    s.write_all(&packet(&hs))?;
    s.write_all(&packet(&[0x00]))?;

    let len = read_varint(&mut s)? as usize;
    let mut body = vec![0; len];
    s.read_exact(&mut body)?;
    let mut r = &body[..];
    if read_varint(&mut r)? != 0 {
        bail!("expected a status response packet");
    }
    let json_len = read_varint(&mut r)? as usize;
    Ok(String::from_utf8_lossy(r.get(..json_len).context("status JSON cut short")?).into_owned())
}

/// Builds Pumpkin inside an Alpine container. Alpine is musl native, so the C bits (ring, zstd)
/// build without a cross toolchain on the host and the result is fully static.
fn build_pumpkin() -> Result<PathBuf> {
    let src = build_dir().join("pumpkin");
    ensure_checkout(&src, PUMPKIN_REPO, None, PUMPKIN_REV)?;
    let registry = build_dir().join("cargo-home");
    fs::create_dir_all(&registry)?;

    sh(Command::new("podman")
        .args(["run", "--rm"])
        .arg("-v")
        .arg(format!("{}:/src:Z", src.display()))
        .arg("-v")
        .arg(format!("{}:/usr/local/cargo/registry:Z", registry.display()))
        .args(["-w", "/src", BUILDER_IMAGE, "sh", "-c"])
        .arg("apk add -q musl-dev cmake make perl clang && cargo build --release --bin pumpkin"))
    .context("container build failed, is podman installed?")?;

    let out = build_dir().join("bin");
    fs::create_dir_all(&out)?;
    let bin = out.join("pumpkin");
    // debug info is most of the 140 MiB and the whole file goes into the initramfs
    quiet(Command::new("strip").arg("-o").arg(&bin).arg(src.join("target/release/pumpkin")))?;
    println!("built {}", bin.display());
    Ok(bin)
}

fn cargo() -> Command {
    Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

/// Like `sh`, but only shows the tool's output when it fails.
fn quiet(cmd: &mut Command) -> Result<()> {
    let out = cmd.output().with_context(|| format!("couldn't start {cmd:?}"))?;
    if !out.status.success() {
        eprint!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        bail!("{cmd:?} failed with {}", out.status);
    }
    Ok(())
}

fn sh(cmd: &mut Command) -> Result<()> {
    let status: ExitStatus = cmd.status().with_context(|| format!("couldn't start {cmd:?}"))?;
    if !status.success() {
        bail!("{cmd:?} failed with {status}");
    }
    Ok(())
}
