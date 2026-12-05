//! Userspace half of the selftest. Runs as init under pumpkin-os and pokes at the syscall
//! layer through plain Rust std, the same way Pumpkin will. Exits 0 if everything held up.

use std::collections::HashMap;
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

    println!("usertest: all passed");
}

fn check(name: &str, f: impl FnOnce()) {
    print!("usertest: {name} ... ");
    f();
    println!("ok");
}
