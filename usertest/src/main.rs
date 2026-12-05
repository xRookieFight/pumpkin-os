//! Userspace half of the selftest. Runs as init under pumpkin-os and pokes at the syscall
//! layer through plain Rust std, the same way Pumpkin will. Exits 0 if everything held up.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn main() {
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

    println!("usertest: all passed");
}

fn check(name: &str, f: impl FnOnce()) {
    print!("usertest: {name} ... ");
    f();
    println!("ok");
}
