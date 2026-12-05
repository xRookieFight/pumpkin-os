//! pumpkin-shell, PID 1 on the desktop image. Draws a Slint UI on /dev/fb0, reads input from
//! /dev/input/event0, and runs Pumpkin as a child it can start, stop and talk to.

mod fb;
mod input;
mod server;

use std::cell::{Cell, RefCell};
use std::os::unix::process::CommandExt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ModelRc, PhysicalSize, SharedString, VecModel};

use server::{Server, State};

slint::include_modules!();

const CONSOLE_LINES: usize = 2000;
const CONFIG_FILES: [&str; 3] = ["/data/pumpkin.toml", "/data/data/ops.json", "/data/data/whitelist.json"];

struct FbPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
}

impl Platform for FbPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

#[derive(Clone, Copy)]
enum Power {
    Off,
    Reboot,
}

fn main() {
    println!("pumpkin-shell: starting");
    let mut screen = match fb::Framebuffer::open("/dev/fb0") {
        Ok(fb) => fb,
        Err(e) => {
            // no screen worth drawing on: be a plain server instead of a dead box
            println!("pumpkin-shell: no usable framebuffer ({e}), running pumpkin directly");
            let err = std::process::Command::new(server::PUMPKIN).current_dir(server::DATA_DIR).exec();
            println!("pumpkin-shell: {err}");
            std::process::exit(1);
        }
    };
    let mut input = input::Input::open("/dev/input/event0", screen.width, screen.height)
        .map_err(|e| println!("pumpkin-shell: no input device: {e}"))
        .ok();

    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(FbPlatform { window: window.clone(), start: Instant::now() }))
        .expect("platform already set");
    window.set_size(PhysicalSize::new(screen.width as u32, screen.height as u32));

    let ui = AppWindow::new().expect("ui");
    let console = Rc::new(VecModel::<SharedString>::default());
    ui.set_console(ModelRc::from(console.clone()));
    ui.set_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    ui.set_cores(std::thread::available_parallelism().map_or(1, |n| n.get()) as i32);

    let server = Rc::new(RefCell::new(Server::new()));
    let power: Rc<Cell<Option<Power>>> = Rc::new(Cell::new(None));
    let restart = Rc::new(Cell::new(false));
    wire_callbacks(&ui, &server, &console, &power, &restart);

    // the serial console works too: poweroff and reboot are ours, anything else goes to Pumpkin
    let (console_tx, console_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if console_tx.send(line).is_err() {
                break;
            }
        }
    });

    ui.show().expect("show");
    println!("pumpkin-shell: ui up on a {}x{} screen", screen.width, screen.height);
    start_server(&server, &console);

    let mut last_stats = Instant::now() - Duration::from_secs(10);
    loop {
        slint::platform::update_timers_and_animations();
        if let Some(input) = &mut input {
            for ev in input.drain() {
                window.dispatch_event(ev);
            }
            ui.set_cursor_visible(input.has_pointer);
            ui.set_cursor_x(input.x);
            ui.set_cursor_y(input.y);
        }

        while let Ok(line) = console_rx.try_recv() {
            match line.trim() {
                "" => {}
                "poweroff" => ui.invoke_power_off(),
                "reboot" => ui.invoke_reboot(),
                cmd => server.borrow_mut().command(cmd),
            }
        }

        let (lines, exited) = server.borrow_mut().poll();
        for line in lines.into_iter().chain(exited) {
            println!("{line}");
            push_line(&console, line);
        }
        let state = server.borrow().state;
        if state == State::Stopped {
            if restart.take() {
                start_server(&server, &console);
            } else if let Some(p) = power.take() {
                shut_down(p);
            }
        }

        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            update_stats(&ui, &server.borrow());
        }
        let s = server.borrow();
        ui.set_state(SharedString::from(s.state.label()));
        ui.set_players(s.players.len() as i32);
        ui.set_player_names(SharedString::from(if s.players.is_empty() { "nobody yet".into() } else { s.players.join(", ") }));
        ui.set_busy(power.get().is_some() || s.state == State::Stopping);
        drop(s);

        window.draw_if_needed(|renderer| {
            renderer.render_by_line(&mut screen);
        });

        let wait = if window.has_active_animations() {
            Duration::from_millis(16)
        } else {
            slint::platform::duration_until_next_timer_update().unwrap_or(Duration::MAX).min(Duration::from_millis(50))
        };
        let mut fds = [libc::pollfd { fd: input.as_ref().map_or(-1, |i| i.fd()), events: libc::POLLIN, revents: 0 }];
        unsafe { libc::poll(fds.as_mut_ptr(), 1, wait.as_millis() as i32) };
    }
}

fn wire_callbacks(
    ui: &AppWindow,
    server: &Rc<RefCell<Server>>,
    console: &Rc<VecModel<SharedString>>,
    power: &Rc<Cell<Option<Power>>>,
    restart: &Rc<Cell<bool>>,
) {
    let (s, c) = (server.clone(), console.clone());
    ui.on_start_server(move || start_server(&s, &c));
    let s = server.clone();
    ui.on_stop_server(move || s.borrow_mut().stop());
    let (s, r) = (server.clone(), restart.clone());
    ui.on_restart_server(move || {
        r.set(true);
        s.borrow_mut().stop();
    });
    let (s, c) = (server.clone(), console.clone());
    ui.on_send_command(move |cmd| {
        if cmd.trim().is_empty() {
            return;
        }
        push_line(&c, format!("> {cmd}"));
        s.borrow_mut().command(&cmd);
    });
    for (p, which) in [(power.clone(), Power::Off), (power.clone(), Power::Reboot)] {
        let s = server.clone();
        let go = move || {
            p.set(Some(which));
            // the main loop finishes the job once the server is down
            s.borrow_mut().stop();
        };
        match which {
            Power::Off => ui.on_power_off(go),
            Power::Reboot => ui.on_reboot(go),
        }
    }
    let weak = ui.as_weak();
    ui.on_open_config(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let path = CONFIG_FILES[i.clamp(0, 2) as usize];
        ui.set_config_file(i);
        match std::fs::read_to_string(path) {
            Ok(text) => {
                ui.set_config_text(text.into());
                ui.set_config_status(SharedString::from(path));
            }
            Err(e) => {
                ui.set_config_text(SharedString::default());
                ui.set_config_status(format!("{path}: {e}. Start the server once to create it.").into());
            }
        }
    });
    let weak = ui.as_weak();
    ui.on_save_config(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        let path = CONFIG_FILES[ui.get_config_file().clamp(0, 2) as usize];
        let msg = match std::fs::write(path, text.as_str()) {
            Ok(()) => format!("Saved {path}. Restart the server to apply it."),
            Err(e) => format!("Couldn't save {path}: {e}"),
        };
        ui.set_config_status(msg.into());
    });
}

fn start_server(server: &Rc<RefCell<Server>>, console: &Rc<VecModel<SharedString>>) {
    if let Err(e) = server.borrow_mut().start() {
        println!("pumpkin-shell: {e}");
        push_line(console, e);
    }
}

fn push_line(console: &VecModel<SharedString>, line: String) {
    use slint::Model;
    if console.row_count() >= CONSOLE_LINES {
        console.remove(0);
    }
    console.push(line.into());
}

fn update_stats(ui: &AppWindow, server: &Server) {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let secs = |s: &str| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) as u64;
    ui.set_uptime(human(secs(&read("/proc/uptime"))).into());
    ui.set_server_uptime(match server.started {
        Some(t) => format!("up {}", human(t.elapsed().as_secs())),
        None => "not running".into(),
    }.into());

    let addr = read("/proc/ipaddr");
    let ip = addr.trim().split('/').next().unwrap_or("");
    ui.set_address(if ip.is_empty() { "no network yet".into() } else { format!("{ip}:25565") }.into());

    let meminfo = read("/proc/meminfo");
    let field = |name: &str| {
        meminfo
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let (total, avail) = (field("MemTotal:"), field("MemAvailable:"));
    if total > 0 {
        let used = total.saturating_sub(avail);
        ui.set_memory(format!("{} MiB used of {} MiB", used / 1024, total / 1024).into());
        ui.set_memory_fraction(used as f32 / total as f32);
    }
}

fn human(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

fn shut_down(how: Power) -> ! {
    println!("pumpkin-shell: {}", match how {
        Power::Off => "powering off",
        Power::Reboot => "rebooting",
    });
    let cmd = match how {
        Power::Off => libc::RB_POWER_OFF,
        Power::Reboot => libc::RB_AUTOBOOT,
    };
    unsafe { libc::reboot(cmd) };
    // only gets here if the kernel said no
    std::process::exit(0);
}
