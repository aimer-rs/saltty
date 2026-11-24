//! Cross-platform PTY backend and threaded terminal session.
//!
//! Wraps `portable-pty` internally behind Saltty's own types so no third-party PTY types
//! appear in public signatures.

use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::terminal::{Modifiers, TermKey, Terminal, encode_key, encode_paste};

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
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
}

/// Live terminal session pairing a `Terminal` engine with a background PTY reader thread.
pub struct TerminalSession {
    terminal: Arc<Mutex<Terminal>>,
    control: Arc<Mutex<PtyControl>>,
    child_pid: Option<u32>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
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
            master: pair.master,
            writer,
        }));
        let running = Arc::new(AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(1));

        let term_bg = Arc::clone(&terminal);
        let ctrl_bg = Arc::clone(&control);
        let running_bg = Arc::clone(&running);
        let gen_bg = Arc::clone(&generation);

        let reader_thread = thread::Builder::new()
            .name("saltty-pty-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let replies = {
                                let mut term = term_bg
                                    .lock()
                                    .expect("terminal mutex poisoned in PTY reader");
                                term.feed(&buf[..n]);
                                term.take_replies()
                            };
                            if !replies.is_empty() {
                                if let Ok(mut ctrl) = ctrl_bg.lock() {
                                    let _ = ctrl.writer.write_all(&replies);
                                    let _ = ctrl.writer.flush();
                                }
                            }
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
        ctrl.master
            .resize(PtySize {
                rows: rows.min(u16::MAX as usize) as u16,
                cols: cols.min(u16::MAX as usize) as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Resize(e.to_string()))
    }

    /// Monotonically increasing counter bumped whenever terminal output or resize changes state.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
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
        f(&mut term)
    }

    /// Returns `true` while the child process / PTY reader is still active.
    #[inline]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Returns `true` if a child foreground process (other than the idle shell itself)
    /// is currently attached to the PTY.
    pub fn has_running_foreground_process(&self) -> bool {
        if !self.is_running() {
            return false;
        }
        #[cfg(unix)]
        {
            let Some(shell_pid) = self.child_pid else {
                return false;
            };
            let Ok(ctrl) = self.control.lock() else {
                return false;
            };
            match ctrl.master.process_group_leader() {
                Some(fg_pgrp) if fg_pgrp > 0 => (fg_pgrp as u32) != shell_pid,
                _ => false,
            }
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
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
    }
}
