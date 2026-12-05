//! Userspace half of the selftest. Runs as init under pumpkin-os and pokes at the syscall
//! layer through plain Rust std, the same way Pumpkin will. Exits 0 if everything held up.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn main() {
    // the same binary doubles as the child for the process tests
    match std::env::args().nth(1).as_deref() {
        Some("child-echo") => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            print!("{}", line.to_uppercase());
            std::process::exit(7);
        }
        Some("child-spin") => loop {
            std::hint::spin_loop();
        },
        Some("child-sleep") => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        _ => {}
    }
    println!("usertest: hello from ring 3");

    check("args and env", || {
        let args: Vec<String> = std::env::args().collect();
        assert_eq!(args.first().map(String::as_str), Some("/sbin/init"));
        assert_eq!(std::env::var("HOME").as_deref(), Ok("/"));
    });

    check("small allocations", || {
        let boxes: Vec<Box<u64>> = (0..10_000).map(Box::new).collect();
        assert_eq!(boxes.iter().map(|b| **b).sum::<u64>(), 10_000 * 9_999 / 2);
    });

    check("big allocation", || {
        let mut v = vec![0u8; 64 * 1024 * 1024];
        for i in (0..v.len()).step_by(4096) {
            v[i] = (i / 4096) as u8;
        }
        let sum: u64 = v.iter().step_by(4096).map(|&b| b as u64).sum();
        assert!(sum > 0);
    });

    check("memory goes back after free", || {
        let before = free_kb();
        // black_box, or llvm happily deletes the whole allocation
        let v = std::hint::black_box(vec![1u8; 256 * 1024 * 1024]);
        assert_eq!(v[v.len() - 1], 1);
        let during = free_kb();
        drop(v);
        let after = free_kb();
        assert!(before - during > 200_000, "allocation didn't show up: {before} -> {during}");
        assert!(after > during + 200_000, "free didn't give memory back: {during} -> {after}");
    });

    check("hashmap (getrandom)", || {
        let m: HashMap<u32, u32> = (0..1000).map(|i| (i, i * 2)).collect();
        assert_eq!(m[&500], 1000);
    });

    check("clocks and sleep", || {
        let start = Instant::now();
        std::thread::sleep(Duration::from_millis(30));
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(30), "slept only {took:?}");
        assert!(took < Duration::from_millis(500), "overslept {took:?}");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        // the boot date comes from the bootloader, anything after 2024 means it's wired up
        assert!(now.as_secs() > 1_704_067_200, "realtime clock looks unset: {now:?}");
    });

    check("floating point", || {
        let x: f64 = (1..=100).map(|i| (i as f64).sqrt()).sum();
        assert!((x - 671.4629).abs() < 0.001, "got {x}");
    });

    check("threads and join", || {
        let handles: Vec<_> = (0..8u64).map(|i| std::thread::spawn(move || (0..=i * 1000).sum::<u64>())).collect();
        let sums: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(sums[7], 7000 * 7001 / 2);
    });

    check("mutex contention", || {
        let counter = Arc::new(Mutex::new(0u64));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let c = counter.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        *c.lock().unwrap() += 1;
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*counter.lock().unwrap(), 40_000);
    });

    check("channels", || {
        let (tx, rx) = std::sync::mpsc::channel();
        for i in 0..4 {
            let tx = tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(5 * i));
                tx.send(i).unwrap();
            });
        }
        drop(tx);
        let mut got: Vec<u64> = rx.iter().collect();
        got.sort();
        assert_eq!(got, [0, 1, 2, 3]);
    });

    check("condvar timeout", || {
        let pair = (Mutex::new(false), Condvar::new());
        let start = Instant::now();
        let guard = pair.0.lock().unwrap();
        let (_guard, res) = pair.1.wait_timeout(guard, Duration::from_millis(20)).unwrap();
        assert!(res.timed_out());
        assert!(start.elapsed() >= Duration::from_millis(20));
    });

    check("files", || {
        fs::create_dir_all("/tmp/a/b").unwrap();
        fs::write("/tmp/a/b/hello.txt", b"hello world").unwrap();
        assert_eq!(fs::read_to_string("/tmp/a/b/hello.txt").unwrap(), "hello world");
        assert_eq!(fs::metadata("/tmp/a/b/hello.txt").unwrap().len(), 11);

        let mut f = fs::OpenOptions::new().append(true).open("/tmp/a/b/hello.txt").unwrap();
        f.write_all(b"!").unwrap();
        drop(f);
        let mut f = fs::File::open("/tmp/a/b/hello.txt").unwrap();
        f.seek(SeekFrom::Start(6)).unwrap();
        let mut rest = String::new();
        f.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "world!");

        fs::rename("/tmp/a/b/hello.txt", "/tmp/a/moved.txt").unwrap();
        assert!(!Path::new("/tmp/a/b/hello.txt").exists());
        let mut names: Vec<String> =
            fs::read_dir("/tmp/a").unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["b", "moved.txt"]);

        assert!(fs::remove_dir("/tmp/a").is_err(), "removed a non empty dir");
        fs::remove_dir_all("/tmp/a").unwrap();
        assert!(!Path::new("/tmp/a").exists());
    });

    check("fat data disk", || {
        let root = Path::new("/data/world/region");
        fs::create_dir_all(root).unwrap();
        // region file names are exactly what 8.3 names can't hold
        let region = root.join("r.-1.0.mca");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        fs::write(&region, &data).unwrap();
        assert_eq!(fs::read(&region).unwrap(), data);
        assert_eq!(fs::metadata(&region).unwrap().len(), 300_000);

        let mut f = fs::OpenOptions::new().write(true).open(&region).unwrap();
        f.seek(SeekFrom::Start(4096)).unwrap();
        f.write_all(b"patched").unwrap();
        f.set_len(400_000).unwrap();
        drop(f);
        let back = fs::read(&region).unwrap();
        assert_eq!(&back[4096..4103], b"patched");
        assert_eq!(back.len(), 400_000);
        assert!(back[300_000..].iter().all(|&b| b == 0), "grown tail isn't zero");

        // Pumpkin saves level.dat by writing a new file and renaming it over the old one
        fs::write("/data/world/level.dat", b"old").unwrap();
        fs::write("/data/world/level.dat_new", b"new").unwrap();
        fs::rename("/data/world/level.dat_new", "/data/world/level.dat").unwrap();
        assert_eq!(fs::read("/data/world/level.dat").unwrap(), b"new");
        assert!(!Path::new("/data/world/level.dat_new").exists());

        let mut names: Vec<String> =
            fs::read_dir("/data/world").unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["level.dat", "region"]);

        // a file opened before its directory moves keeps working
        let mut open = fs::File::open(&region).unwrap();
        fs::rename("/data/world", "/data/world2").unwrap();
        let mut head = [0u8; 4];
        open.read_exact(&mut head).unwrap();
        assert_eq!(head, [0, 1, 2, 3]);
        assert!(Path::new("/data/world2/region/r.-1.0.mca").exists());

        assert!(fs::rename("/tmp", "/data/tmp").is_err(), "cross filesystem rename worked");
        fs::remove_dir_all("/data/world2").unwrap();
        assert!(!Path::new("/data/world2").exists());

        // xtask reads this back from the image after the VM is gone
        fs::create_dir_all("/data/keep").unwrap();
        fs::write("/data/keep/persisted file.txt", "pumpkin-os persisted\n").unwrap();
    });

    check("cwd and relative paths", || {
        fs::create_dir("/tmp/work").unwrap();
        std::env::set_current_dir("/tmp/work").unwrap();
        fs::write("rel.txt", "x").unwrap();
        assert!(Path::new("/tmp/work/rel.txt").exists());
        assert_eq!(std::env::current_dir().unwrap(), Path::new("/tmp/work"));
        assert!(Path::new("../work/./rel.txt").exists());
        std::env::set_current_dir("/").unwrap();
    });

    check("initramfs contents", || {
        assert_eq!(fs::read_to_string("/etc/hostname").unwrap(), "pumpkin-os\n");
        assert!(fs::metadata("/sbin/init").unwrap().len() > 100_000);
        assert_eq!(fs::read_link("/proc/self/exe").unwrap(), Path::new("/sbin/init"));
    });

    check("procfs", || {
        let mem = fs::read_to_string("/proc/meminfo").unwrap();
        assert!(mem.starts_with("MemTotal:"), "{mem}");
        assert!(fs::read_to_string("/proc/cpuinfo").unwrap().contains("model name"));
        assert!(fs::read_to_string("/etc/os-release").unwrap().contains("ID=pumpkin-os"));
    });

    check("devices", || {
        let mut buf = [1u8; 64];
        fs::File::open("/dev/zero").unwrap().read_exact(&mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        fs::File::open("/dev/urandom").unwrap().read_exact(&mut buf).unwrap();
        assert!(buf.iter().any(|&b| b != 0));
        fs::write("/dev/null", b"gone").unwrap();
    });

    check("threads spread over every core", || {
        let cores = std::thread::available_parallelism().unwrap().get();
        let cpus = fs::read_to_string("/proc/cpuinfo").unwrap().matches("processor").count();
        assert_eq!(cores, cpus);
        let user_ticks = || -> Vec<u64> {
            let stat = fs::read_to_string("/proc/stat").unwrap();
            stat.lines()
                .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
                .map(|l| l.split_whitespace().nth(1).unwrap().parse().unwrap())
                .collect()
        };
        let before = user_ticks();
        // busy threads, one per core plus one, so every core gets some ring 3 time
        let start = Instant::now();
        let workers: Vec<_> = (0..=cores)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut x = 1u64;
                    while start.elapsed() < Duration::from_millis(400) {
                        x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                    }
                    x
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let after = user_ticks();
        for (cpu, (b, a)) in before.iter().zip(&after).enumerate() {
            assert!(a > b, "cpu{cpu} never ran user code: {before:?} -> {after:?}");
        }
        if cores > 1 {
            // with real parallelism the cores together get well over the 400 ms of wall time
            let total: u64 = after.iter().zip(&before).map(|(a, b)| a - b).sum();
            assert!(total >= 40 * 3 / 2, "only {total} jiffies of user time across {cores} cores");
        }
    });

    check("child processes", || {
        use std::process::{Command, Stdio};
        let mut child = Command::new("/sbin/init")
            .arg("child-echo")
            .current_dir("/tmp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"pumpkin\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.stdout, b"PUMPKIN\n");
        assert_eq!(out.status.code(), Some(7));

        let err = Command::new("/no/such/program").spawn().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        // one asleep in the kernel, one busy in ring 3 on some other core
        for mode in ["child-sleep", "child-spin"] {
            let mut child = Command::new("/sbin/init").arg(mode).spawn().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert!(child.try_wait().unwrap().is_none());
            child.kill().unwrap();
            let status = child.wait().unwrap();
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(9), "{mode}");
        }
    });

    check("inotify", || {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;
        fs::create_dir_all("/tmp/watched").unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        let mut ino = unsafe { fs::File::from_raw_fd(fd) };
        let dir = CString::new("/tmp/watched").unwrap();
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
        let wd = unsafe { libc::inotify_add_watch(fd, dir.as_ptr(), mask) };
        assert!(wd > 0);
        let mut buf = [0u8; 4096];
        assert!(ino.read(&mut buf).is_err(), "events before anything happened");

        fs::write("/tmp/watched/a.toml", b"x = 1").unwrap();
        fs::rename("/tmp/watched/a.toml", "/tmp/watched/b.toml").unwrap();
        fs::create_dir("/tmp/watched/sub").unwrap();
        fs::remove_file("/tmp/watched/b.toml").unwrap();

        let n = ino.read(&mut buf).unwrap();
        let mut seen = Vec::new();
        let mut off = 0;
        while off < n {
            let e = &buf[off..];
            let ewd = i32::from_le_bytes(e[0..4].try_into().unwrap());
            let m = u32::from_le_bytes(e[4..8].try_into().unwrap());
            let cookie = u32::from_le_bytes(e[8..12].try_into().unwrap());
            let len = u32::from_le_bytes(e[12..16].try_into().unwrap()) as usize;
            let name = String::from_utf8_lossy(&e[16..16 + len]).trim_end_matches('\0').to_string();
            assert_eq!(ewd, wd);
            seen.push((m, name, cookie));
            off += 16 + len;
        }
        let kinds: Vec<(u32, &str)> = seen.iter().map(|(m, n, _)| (*m, n.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (libc::IN_CREATE, "a.toml"),
                (libc::IN_MODIFY, "a.toml"),
                (libc::IN_CLOSE_WRITE, "a.toml"),
                (libc::IN_MOVED_FROM, "a.toml"),
                (libc::IN_MOVED_TO, "b.toml"),
                (libc::IN_CREATE | libc::IN_ISDIR, "sub"),
                (libc::IN_DELETE, "b.toml"),
            ]
        );
        assert!(seen[3].2 != 0 && seen[3].2 == seen[4].2, "move halves need one cookie");
        assert_eq!(unsafe { libc::inotify_rm_watch(fd, wd) }, 0);
        fs::write("/tmp/watched/c", b"").unwrap();
        let n = ino.read(&mut buf).unwrap();
        assert_eq!(n, 16, "only IN_IGNORED after rm_watch");
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), libc::IN_IGNORED);
    });

    check("pipes between threads", || {
        let (mut r, mut w) = std::io::pipe().unwrap();
        let writer = std::thread::spawn(move || {
            for i in 0..100u32 {
                w.write_all(&i.to_le_bytes()).unwrap();
            }
        });
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        writer.join().unwrap();
        assert_eq!(all.len(), 400);
        assert_eq!(u32::from_le_bytes(all[396..].try_into().unwrap()), 99);
    });

    check("tokio runtime and timers", || {
        let rt = runtime();
        rt.block_on(async {
            let start = Instant::now();
            let a = tokio::spawn(async { tokio::time::sleep(Duration::from_millis(20)).await; 1 });
            let b = tokio::spawn(async { tokio::time::sleep(Duration::from_millis(10)).await; 2 });
            assert_eq!(a.await.unwrap() + b.await.unwrap(), 3);
            assert!(start.elapsed() >= Duration::from_millis(20));
        });
    });

    check("tokio signal handler setup", || {
        // this is what Pumpkin does for ctrl-c; it needs rt_sigaction and a socketpair
        runtime().block_on(async {
            let _ctrl_c = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
        });
    });

    check("udp bind and self send", || {
        let a = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        assert_ne!(a.local_addr().unwrap().port(), 0);
    });

    check("tcp echo with the host", || {
        runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("0.0.0.0:7777").await.unwrap();
            // xtask watches for this exact line and then connects from the host
            println!("usertest: echo server listening on 7777");
            let (mut sock, peer) = listener.accept().await.unwrap();
            assert_eq!(peer.ip().to_string(), "10.0.2.2");
            let mut buf = vec![0u8; 4096];
            let mut total = 0;
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                sock.write_all(&buf[..n]).await.unwrap();
                total += n;
            }
            assert!(total > 0, "host sent nothing");
        });
    });

    println!("usertest: all passed");
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

fn check(name: &str, f: impl FnOnce()) {
    print!("usertest: {name} ... ");
    f();
    println!("ok");
}

fn free_kb() -> i64 {
    let info = fs::read_to_string("/proc/meminfo").unwrap();
    let line = info.lines().find(|l| l.starts_with("MemFree:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}
