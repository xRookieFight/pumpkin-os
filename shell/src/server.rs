//! Pumpkin as a child process: stdin for commands, stdout and stderr read on threads.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

pub const PUMPKIN: &str = "/bin/pumpkin";
pub const DATA_DIR: &str = "/data";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Stopped,
    Starting,
    Running,
    Stopping,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Stopped => "Stopped",
            State::Starting => "Starting",
            State::Running => "Running",
            State::Stopping => "Stopping",
        }
    }
}

pub struct Server {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    pub state: State,
    pub started: Option<Instant>,
    pub players: Vec<String>,
    tx: Sender<String>,
    rx: Receiver<String>,
}

impl Server {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        Self { child: None, stdin: None, state: State::Stopped, started: None, players: Vec::new(), tx, rx }
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.child.is_some() {
            return Ok(());
        }
        let _ = std::fs::create_dir_all(DATA_DIR);
        let mut child = Command::new(PUMPKIN)
            .current_dir(DATA_DIR)
            .env("TERM", "dumb")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't start {PUMPKIN}: {e}"))?;
        for out in [child.stdout.take().map(|o| Box::new(o) as Box<dyn std::io::Read + Send>), child.stderr.take().map(|e| Box::new(e) as _)]
            .into_iter()
            .flatten()
        {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(out).lines() {
                    let Ok(line) = line else { break };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
        }
        self.stdin = child.stdin.take();
        self.child = Some(child);
        self.state = State::Starting;
        self.started = Some(Instant::now());
        self.players.clear();
        Ok(())
    }

    /// Asks Pumpkin to save and quit, the same as typing stop.
    pub fn stop(&mut self) {
        if self.child.is_some() && self.state != State::Stopping {
            self.command("stop");
            self.state = State::Stopping;
        }
    }

    pub fn command(&mut self, cmd: &str) {
        if let Some(stdin) = &mut self.stdin {
            let _ = writeln!(stdin, "{}", cmd.trim().trim_start_matches('/'));
        }
    }

    /// New output lines since the last call, ANSI stripped. Also notices the child exiting.
    pub fn poll(&mut self) -> (Vec<String>, Option<String>) {
        let mut lines = Vec::new();
        while let Ok(raw) = self.rx.try_recv() {
            let line = strip_ansi(&raw);
            self.watch(&line);
            lines.push(line);
        }
        let mut exited = None;
        if let Some(child) = &mut self.child
            && let Ok(Some(status)) = child.try_wait()
        {
            exited = Some(format!("pumpkin exited ({status})"));
            self.child = None;
            self.stdin = None;
            self.state = State::Stopped;
            self.started = None;
            self.players.clear();
        }
        (lines, exited)
    }

    fn watch(&mut self, line: &str) {
        if line.contains("Server is now running") {
            self.state = State::Running;
        } else if let Some(name) = line.find(" joined the game").map(|i| last_word(&line[..i])) {
            if !self.players.contains(&name) {
                self.players.push(name);
            }
        } else if let Some(name) = line.find(" left the game").map(|i| last_word(&line[..i])) {
            self.players.retain(|p| *p != name);
        }
    }
}

fn last_word(s: &str) -> String {
    s.rsplit(' ').next().unwrap_or("").to_string()
}

pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ params final, where final is a letter
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}
