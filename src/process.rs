//! Running the daemon in the background: `start`, `stop`, `status`, `restart`.
//!
//! A running daemon holds an exclusive lock on its PID file (in
//! `$XDG_RUNTIME_DIR`) until it exits. So a file left behind by a crash never
//! counts as running, and the PID in a locked file is always the daemon's.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Config;

/// How long `start` waits for the API to answer, and `stop` for the exit.
const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);
/// Log files are `echo-music-daemon.YYYY-MM-DD.log` in `log_dir`.
pub const LOG_PREFIX: &str = "echo-music-daemon";

/// One daemon per config file: the default config gets `echo-music-daemon.pid`,
/// any other a name derived from its path.
pub fn pid_path(config_path: &Path) -> PathBuf {
    let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    if config_path == Config::default_path() {
        return dir.join("echo-music-daemon.pid");
    }
    // FNV-1a: stable across builds, unlike std's hasher.
    let path = std::path::absolute(config_path).unwrap_or_else(|_| config_path.into());
    let hash = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3));
    dir.join(format!("echo-music-daemon-{hash:016x}.pid"))
}

/// The running daemon's claim on its PID file; released when the process exits.
pub struct PidFile(#[allow(dead_code)] File);

impl PidFile {
    pub fn acquire(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => match read_pid(&mut file) {
                Some(pid) => bail!("already running (pid {pid})"),
                None => bail!("already running"),
            },
            Err(TryLockError::Error(e)) => return Err(e).with_context(|| format!("locking {}", path.display())),
        }
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self(file))
    }
}

fn read_pid(file: &mut File) -> Option<u32> {
    let mut s = String::new();
    file.read_to_string(&mut s).ok()?;
    s.trim().parse().ok()
}

/// The PID of the daemon using this PID file, if one is running.
pub fn running(pid_file: &Path) -> Option<u32> {
    let mut file = File::open(pid_file).ok()?;
    match file.try_lock_shared() {
        Err(TryLockError::WouldBlock) => read_pid(&mut file),
        _ => None,
    }
}

/// The newest log file in `dir`.
pub fn latest_log(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("{LOG_PREFIX}.")) && n.ends_with(".log"))
        })
        .max()
}

fn log_hint(config: &Config) -> String {
    match latest_log(&config.log_dir) {
        Some(p) => format!("log: {}", p.display()),
        None => format!("logs: {}", config.log_dir.display()),
    }
}

/// Whether the daemon's API answers on its port (any HTTP reply counts).
async fn answers(config: &Config) -> bool {
    let port = config.bind.rsplit(':').next().unwrap_or("6681");
    let mut req = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/api/info"))
        .timeout(Duration::from_secs(1));
    if let Some(t) = &config.auth_token {
        req = req.bearer_auth(t);
    }
    req.send().await.is_ok()
}

/// Starts `run` as a detached process: its own session (closing the terminal
/// doesn't stop it), no terminal I/O (everything goes to the log file).
pub async fn start(config_path: &Path, config: &Config) -> Result<()> {
    let pid_file = pid_path(config_path);
    if let Some(pid) = running(&pid_file) {
        println!("already running (pid {pid})");
        return Ok(());
    }
    let mut cmd = Command::new(std::env::current_exe().context("finding own executable")?);
    cmd.arg("--config")
        .arg(config_path)
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, so it may run between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the daemon")?;
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait()? {
            if let Some(log) = latest_log(&config.log_dir) {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                for line in &lines[lines.len().saturating_sub(10)..] {
                    eprintln!("{line}");
                }
            }
            bail!("failed to start ({status}); {}", log_hint(config));
        }
        if running(&pid_file) == Some(child.id()) && answers(config).await {
            println!("started (pid {}), {}", child.id(), log_hint(config));
            return Ok(());
        }
        if Instant::now() >= deadline {
            println!("started (pid {}) but not answering yet; {}", child.id(), log_hint(config));
            return Ok(());
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Stops the daemon (SIGTERM, a clean shutdown) and waits for it to exit.
/// Returns whether one was running.
pub async fn stop(config_path: &Path) -> Result<bool> {
    let pid_file = pid_path(config_path);
    let Some(pid) = running(&pid_file) else {
        println!("not running");
        return Ok(false);
    };
    // SAFETY: a plain syscall; the locked PID file guarantees the PID is the daemon's.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("signalling pid {pid}"));
    }
    let deadline = Instant::now() + WAIT;
    while running(&pid_file).is_some() {
        if Instant::now() >= deadline {
            bail!("pid {pid} is still shutting down after {}s", WAIT.as_secs());
        }
        tokio::time::sleep(POLL).await;
    }
    println!("stopped (pid {pid})");
    Ok(true)
}

/// Prints whether the daemon runs. Returns whether it does.
pub fn status(config_path: &Path, config: &Config) -> bool {
    match running(&pid_path(config_path)) {
        Some(pid) => {
            println!("running (pid {pid})\napi: http://{}\n{}", config.bind, log_hint(config));
            true
        }
        None => {
            println!("not running\n{}", log_hint(config));
            false
        }
    }
}
