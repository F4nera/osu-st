use std::io::{self, Write};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    fn rank(self) -> u8 {
        match self {
            Level::Error => 0,
            Level::Warn => 1,
            Level::Info => 2,
            Level::Debug => 3,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Level::Error => "ERR",
            Level::Warn => "WRN",
            Level::Info => "INF",
            Level::Debug => "DBG",
        }
    }
}

/// Minimal line logger: the manager reads these lines from the child process
/// stdout and shows them in the journal.
#[derive(Clone, Debug)]
pub struct Logger {
    level: Level,
    started: Instant,
}

impl Logger {
    pub fn new(spec: &str) -> Self {
        let level = match spec.trim().to_ascii_lowercase().as_str() {
            "error" => Level::Error,
            "warn" | "warning" => Level::Warn,
            "debug" | "trace" => Level::Debug,
            _ => Level::Info,
        };
        Self {
            level,
            started: Instant::now(),
        }
    }

    pub fn log(&self, level: Level, message: impl AsRef<str>) {
        if level.rank() > self.level.rank() {
            return;
        }
        let elapsed = self.started.elapsed().as_secs_f32();
        println!("[{:>9.3}] [{}] {}", elapsed, level.tag(), message.as_ref());
        let _ = io::stdout().flush();
    }

    pub fn error(&self, message: impl AsRef<str>) {
        self.log(Level::Error, message);
    }

    pub fn warn(&self, message: impl AsRef<str>) {
        self.log(Level::Warn, message);
    }

    pub fn info(&self, message: impl AsRef<str>) {
        self.log(Level::Info, message);
    }

    pub fn debug(&self, message: impl AsRef<str>) {
        self.log(Level::Debug, message);
    }
}
