//! Cross-platform PTY backend and threaded terminal session.
//!
//! Wraps `portable-pty` internally behind Saltty's own types so no third-party PTY types
//! appear in public signatures.

use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::terminal::{
    Modifiers, TermKey, Terminal, TerminalSignal, encode_key, encode_paste,
};

/// Configuration for spawning a PTY shell session.
#[derive(Debug, Clone)]
pub struct PtyConfig {
    pub rows: usize,
    pub cols: usize,
    /// Optional executable path. Defaults to `$SHELL` (Unix) or `COMSPEC`/`powershell.exe` (Windows).
    pub program: Option<String>,
    /// Arguments passed to the spawned program.
    pub args: Vec<String>,
    /// Optional working directory for the child process.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables to set on the child process.
    pub env: Vec<(String, String)>,
}

impl PtyConfig {
    /// Creates a default interactive shell configuration for the given grid size.
    pub fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows: rows.max(1),
            cols: cols.max(1),
            program: None,
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
        }
    }

    fn resolve_program(&self) -> String {
        if let Some(prog) = &self.program {
            return prog.clone();
        }
        #[cfg(windows)]
        {
            std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".to_string())
        }
        #[cfg(not(windows))]
        {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
        }
    }
}

/// Errors produced by PTY creation, I/O, or resizing.
#[derive(Debug)]
pub enum PtyError {
    Open(String),
    Spawn(String),
    Io(std::io::Error),
    Resize(String),
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(msg) => write!(f, "failed to open PTY: {msg}"),
            Self::Spawn(msg) => write!(f, "failed to spawn child process: {msg}"),
            Self::Io(err) => write!(f, "PTY I/O error: {err}"),
            Self::Resize(msg) => write!(f, "failed to resize PTY: {msg}"),
        }
    }
}

impl std::error::Error for PtyError {}

impl From<std::io::Error> for PtyError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Callback invoked from the PTY reader thread whenever new output updates the terminal state.
pub type UpdateCallback = Arc<dyn Fn() + Send + Sync>;

struct PtyControl {
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Box<dyn Write + Send>,
}

/// Live terminal session pairing a `Terminal` engine with a background PTY reader thread.
pub struct TerminalSession {
    terminal: Arc<Mutex<Terminal>>,
    control: Arc<Mutex<PtyControl>>,
    child_pid: Option<u32>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    title_version: Arc<AtomicU64>,
    signal_version: Arc<AtomicU64>,
    _reader_thread: Option<JoinHandle<()>>,
}

impl TerminalSession {
    /// Spawns a new PTY process and starts reading its output into a `Terminal`.
    pub fn spawn(config: PtyConfig, on_update: Option<UpdateCallback>) -> Result<Self, PtyError> {
        let rows = config.rows.max(1);
        let cols = config.cols.max(1);

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.min(u16::MAX as usize) as u16,
                cols: cols.min(u16::MAX as usize) as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Open(e.to_string()))?;

        let mut cmd = CommandBuilder::new(config.resolve_program());
        for arg in &config.args {
            cmd.arg(arg);
        }
        if let Some(cwd) = &config.cwd {
            cmd.cwd(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // Replaces what was inherited from a terminal Saltty was launched from.
        cmd.env("TERM_PROGRAM", "saltty");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        // macOS/desktop app bundles often launch without `LANG`/`LC_CTYPE`, causing shells and
        // tools like `ls` to fall back to the ASCII `C` locale and print `??` for UTF-8 text.
        #[cfg(not(windows))]
        {
            let has_utf8_locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|var| {
                std::env::var(var)
                    .map(|v| {
                        let upper = v.to_ascii_uppercase();
                        upper.contains("UTF-8") || upper.contains("UTF8")
                    })
                    .unwrap_or(false)
            });
            if !has_utf8_locale {
                cmd.env("LANG", "en_US.UTF-8");
                #[cfg(target_os = "macos")]
                cmd.env("LC_CTYPE", "UTF-8");
            }
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::Spawn(e.to_string()))?;
        let child_pid = child.process_id();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::Open(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Open(e.to_string()))?;

        let terminal = Arc::new(Mutex::new(Terminal::new(rows, cols)));
        let control = Arc::new(Mutex::new(PtyControl {
            master: Some(pair.master),
            writer,
        }));
        let running = Arc::new(AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(1));
        let title_version = Arc::new(AtomicU64::new(0));
        let signal_version = Arc::new(AtomicU64::new(0));

        let term_bg = Arc::clone(&terminal);
        let ctrl_bg = Arc::clone(&control);
        let running_bg = Arc::clone(&running);
        let gen_bg = Arc::clone(&generation);
        let title_ver_bg = Arc::clone(&title_version);
        let signal_ver_bg = Arc::clone(&signal_version);

        let reader_thread = thread::Builder::new()
            .name("saltty-pty-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let (replies, title_ver, signal_ver) = {
                                let mut term = term_bg
                                    .lock()
                                    .expect("terminal mutex poisoned in PTY reader");
                                term.feed(&buf[..n]);
                                (
                                    term.take_replies(),
                                    term.title_version(),
                                    term.signal_version(),
                                )
                            };
                            if !replies.is_empty() {
                                if let Ok(mut ctrl) = ctrl_bg.lock() {
                                    let _ = ctrl.writer.write_all(&replies);
                                    let _ = ctrl.writer.flush();
                                }
                            }
                            title_ver_bg.store(title_ver, Ordering::Release);
                            signal_ver_bg.store(signal_ver, Ordering::Release);
                            gen_bg.fetch_add(1, Ordering::Release);
                            if let Some(cb) = &on_update {
                                cb();
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = child.wait();
                running_bg.store(false, Ordering::Release);
                gen_bg.fetch_add(1, Ordering::Release);
                if let Some(cb) = &on_update {
                    cb();
                }
            })
            .map_err(|e| PtyError::Spawn(e.to_string()))?;

        Ok(Self {
            terminal,
            control,
            child_pid,
            running,
            generation,
            title_version,
            signal_version,
            _reader_thread: Some(reader_thread),
        })
    }

    /// Writes raw bytes directly to the PTY input stream.
    pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), PtyError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut ctrl = self
            .control
            .lock()
            .expect("PTY control mutex poisoned on write");
        ctrl.writer.write_all(bytes)?;
        ctrl.writer.flush()?;
        Ok(())
    }

    /// Encodes a key press using the terminal's active modes and writes it to the PTY.
    pub fn send_key(&self, key: TermKey, mods: Modifiers) -> Result<(), PtyError> {
        let bytes = {
            let term = self
                .terminal
                .lock()
                .expect("terminal mutex poisoned on send_key");
            encode_key(key, mods, term.modes())
        };
        self.write_bytes(&bytes)
    }

    /// Encodes pasted text (honoring bracketed paste mode) and writes it to the PTY.
    pub fn send_paste(&self, text: &str) -> Result<(), PtyError> {
        let bytes = {
            let term = self
                .terminal
                .lock()
                .expect("terminal mutex poisoned on send_paste");
            encode_paste(text, term.modes())
        };
        self.write_bytes(&bytes)
    }

    /// Resizes both the terminal grid and the underlying PTY.
    pub fn resize(&self, rows: usize, cols: usize) -> Result<(), PtyError> {
        let rows = rows.max(1);
        let cols = cols.max(1);
        {
            let mut term = self
                .terminal
                .lock()
                .expect("terminal mutex poisoned on resize");
            term.resize(rows, cols);
        }
        let ctrl = self
            .control
            .lock()
            .expect("PTY control mutex poisoned on resize");
        self.generation.fetch_add(1, Ordering::Release);
        if let Some(master) = ctrl.master.as_ref() {
            master
                .resize(PtySize {
                    rows: rows.min(u16::MAX as usize) as u16,
                    cols: cols.min(u16::MAX as usize) as u16,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| PtyError::Resize(e.to_string()))?;
        }
        Ok(())
    }

    /// Monotonically increasing counter bumped whenever terminal output or resize changes state.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Monotonically increasing counter bumped whenever the terminal title changes via OSC 0/2.
    #[inline]
    pub fn title_version(&self) -> u64 {
        self.title_version.load(Ordering::Acquire)
    }

    /// Monotonically increasing counter bumped whenever a [`TerminalSignal`] is queued
    /// or the progress changes.
    #[inline]
    pub fn signal_version(&self) -> u64 {
        self.signal_version.load(Ordering::Acquire)
    }

    /// Drains the notifications, bells and attention requests waiting for the host.
    pub fn take_signals(&self) -> Vec<TerminalSignal> {
        self.with_terminal_mut(|t| t.take_signals())
    }

    /// Bumps the generation counter so attached widgets know to repaint.
    #[inline]
    pub fn mark_dirty(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Runs a read-only closure against the locked `Terminal`.
    pub fn with_terminal<R>(&self, f: impl FnOnce(&Terminal) -> R) -> R {
        let term = self.terminal.lock().expect("terminal mutex poisoned");
        f(&term)
    }

    /// Runs a mutable closure against the locked `Terminal`.
    pub fn with_terminal_mut<R>(&self, f: impl FnOnce(&mut Terminal) -> R) -> R {
        let mut term = self.terminal.lock().expect("terminal mutex poisoned");
        let result = f(&mut term);
        self.title_version
            .store(term.title_version(), Ordering::Release);
        self.signal_version
            .store(term.signal_version(), Ordering::Release);
        result
    }

    /// Returns `true` while the child process / PTY reader is still active.
    #[inline]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Returns `true` if a child foreground process (other than the idle shell itself)
    /// is currently attached to the PTY.
    pub fn has_running_foreground_process(&self) -> bool {
        self.foreground_process_pid().is_some()
    }

    /// Returns the name of the foreground process currently attached to the PTY,
    /// or `None` when the shell is idle or the process name cannot be resolved.
    pub fn foreground_process_name(&self) -> Option<String> {
        let pid = self.foreground_process_pid()?;
        #[cfg(unix)]
        {
            process_name_for_pid(pid)
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            None
        }
    }

    fn foreground_process_pid(&self) -> Option<i32> {
        if !self.is_running() {
            return None;
        }
        #[cfg(unix)]
        {
            let shell_pid = self.child_pid?;
            let ctrl = self.control.lock().ok()?;
            match ctrl.master.as_ref().and_then(|m| m.process_group_leader()) {
                Some(fg_pgrp) if fg_pgrp > 0 && (fg_pgrp as u32) != shell_pid => Some(fg_pgrp),
                _ => None,
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Creates an in-memory session whose PTY writes are captured into the returned buffer.
    #[cfg(test)]
    pub(crate) fn for_test_capture(rows: usize, cols: usize) -> (Arc<Self>, Arc<Mutex<Vec<u8>>>) {
        struct SharedBufWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .expect("test capture buffer poisoned")
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let session = Arc::new(Self {
            terminal: Arc::new(Mutex::new(Terminal::new(rows.max(1), cols.max(1)))),
            control: Arc::new(Mutex::new(PtyControl {
                master: None,
                writer: Box::new(SharedBufWriter(Arc::clone(&captured))),
            })),
            child_pid: None,
            running: Arc::new(AtomicBool::new(true)),
            generation: Arc::new(AtomicU64::new(0)),
            title_version: Arc::new(AtomicU64::new(0)),
            signal_version: Arc::new(AtomicU64::new(0)),
            _reader_thread: None,
        });
        (session, captured)
    }
}

fn extract_process_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    let cleaned = base.strip_prefix('-').unwrap_or(base).trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

#[cfg(unix)]
fn process_name_via_ps(pid: i32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?;
    extract_process_name(stdout)
}

#[cfg(target_os = "macos")]
fn process_name_for_pid(pid: i32) -> Option<String> {
    // `PROC_PIDPATHINFO_MAXSIZE` on macOS is `4 * MAXPATHLEN` (4096 bytes).
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
    unsafe extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut u8, buffersize: u32) -> i32;
    }
    let mut buf = [0u8; PROC_PIDPATHINFO_MAXSIZE];
    // SAFETY: `buf` is a valid writable byte array whose length matches `buffersize`.
    // `proc_pidpath` writes at most `buffersize` bytes and returns the byte count written
    // (excluding the trailing NUL) or `<= 0` on error.
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr(), buf.len() as u32) };
    if len > 0 {
        let len = (len as usize).min(buf.len());
        if let Ok(path_str) = std::str::from_utf8(&buf[..len]) {
            if let Some(name) = extract_process_name(path_str) {
                return Some(name);
            }
        }
    }
    // Fallback for processes where `proc_pidpath` fails (for example setuid tools like `sudo`).
    process_name_via_ps(pid)
}

#[cfg(target_os = "linux")]
fn process_name_for_pid(pid: i32) -> Option<String> {
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        if let Some(name) = extract_process_name(&comm) {
            return Some(name);
        }
    }
    process_name_via_ps(pid)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn process_name_for_pid(pid: i32) -> Option<String> {
    process_name_via_ps(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    #[cfg(not(windows))]
    #[test]
    fn spawns_command_and_captures_output_into_terminal() {
        let updates = Arc::new(AtomicUsize::new(0));
        let updates_cb = Arc::clone(&updates);

        let mut cfg = PtyConfig::new(6, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "printf 'hello saltty\\n'".to_string()];

        let session = TerminalSession::spawn(
            cfg,
            Some(Arc::new(move || {
                updates_cb.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .expect("spawn /bin/sh");

        let deadline = Instant::now() + Duration::from_secs(3);
        while session.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        assert!(!session.is_running(), "child process should have exited");
        assert!(updates.load(Ordering::Relaxed) >= 1);

        let first_line = session.with_terminal(|t| {
            t.screen_row(0).expect("row 0").text_trimmed()
        });
        assert_eq!(first_line, "hello saltty");
        assert!(!session.has_running_foreground_process());
        assert_eq!(session.foreground_process_name(), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn the_child_is_told_it_runs_in_saltty_unless_the_config_says_otherwise() {
        let first_line = |env: Vec<(String, String)>| {
            let mut cfg = PtyConfig::new(4, 60);
            cfg.program = Some("/bin/sh".to_string());
            cfg.args = vec![
                "-c".to_string(),
                "printf '%s %s' \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\"".to_string(),
            ];
            cfg.env = env;
            let session = TerminalSession::spawn(cfg, None).expect("spawn /bin/sh");
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.is_running() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            session.with_terminal(|t| t.screen_row(0).expect("row 0").text_trimmed())
        };

        assert_eq!(first_line(Vec::new()), format!("saltty {}", env!("CARGO_PKG_VERSION")));
        assert_eq!(
            first_line(vec![("TERM_PROGRAM".to_string(), "host".to_string())]),
            format!("host {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn extracts_process_name_from_paths_login_shells_and_edge_cases() {
        assert_eq!(extract_process_name(""), None);
        assert_eq!(extract_process_name("   \r\n"), None);
        assert_eq!(extract_process_name("/bin/sleep\n"), Some("sleep".to_string()));
        assert_eq!(extract_process_name("vim"), Some("vim".to_string()));
        assert_eq!(extract_process_name("-zsh\r\n"), Some("zsh".to_string()));
        assert_eq!(
            extract_process_name("/usr/local/bin/测试进程"),
            Some("测试进程".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolves_current_process_name_by_pid() {
        let name = process_name_for_pid(std::process::id() as i32);
        assert!(
            name.as_deref().is_some_and(|n| !n.is_empty()),
            "expected non-empty process name for current test binary, got {name:?}"
        );
    }
}
