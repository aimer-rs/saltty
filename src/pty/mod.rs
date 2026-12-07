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
    /// Optional executable path. Defaults to `$SHELL` (Unix) or PowerShell (`pwsh.exe` when
    /// available on `PATH`, otherwise `powershell.exe`) on Windows.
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
            let path = std::env::var_os("PATH");
            let dirs = path
                .as_deref()
                .map(std::env::split_paths)
                .into_iter()
                .flatten();
            resolve_windows_default_shell_in_paths(dirs)
        }
        #[cfg(not(windows))]
        {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
        }
    }
}

#[cfg(any(windows, test))]
fn resolve_windows_default_shell_in_paths(paths: impl IntoIterator<Item = PathBuf>) -> String {
    for dir in paths {
        let candidate = dir.join("pwsh.exe");
        if candidate.is_file() {
            if let Some(resolved) = candidate.to_str() {
                return resolved.to_string();
            }
        }
    }
    "powershell.exe".to_string()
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

        let resolved_program = config.resolve_program();
        let mut cmd = CommandBuilder::new(&resolved_program);
        #[cfg(windows)]
        if config.program.is_none() && config.args.is_empty() {
            // Wrap the active PowerShell prompt (preserving `$PROFILE`, `$?`, and `$LASTEXITCODE`)
            // so returning to an idle prompt clears stale program titles and reports CWD via OSC 9;9.
            const POWERSHELL_PROMPT_HOOK: &str = concat!(
                "$global:__saltty_orig_prompt = $function:prompt; ",
                "function global:prompt { ",
                "$o = & $global:__saltty_orig_prompt; ",
                "$l = $executionContext.SessionState.Path.CurrentLocation; ",
                "$t = [char]27 + ']2;' + [char]7; ",
                "if ($l.Provider.Name -eq 'FileSystem') { ",
                "$t + [char]27 + ']9;9;' + $l.ProviderPath + [char]7 + $o ",
                "} else { $t + $o } ",
                "}"
            );
            cmd.arg("-NoLogo");
            cmd.arg("-NoExit");
            cmd.arg("-Command");
            cmd.arg(POWERSHELL_PROMPT_HOOK);
        }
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
        #[cfg(windows)]
        {
            self.windows_foreground_child().is_some()
        }
        #[cfg(not(windows))]
        {
            self.foreground_process_pid().is_some()
        }
    }

    /// Returns the name of the foreground process currently attached to the PTY,
    /// or `None` when the shell is idle or the process name cannot be resolved.
    pub fn foreground_process_name(&self) -> Option<String> {
        #[cfg(windows)]
        {
            self.windows_foreground_child().map(|(_, name)| name)
        }
        #[cfg(unix)]
        {
            let pid = self.foreground_process_pid()?;
            process_name_for_pid(pid)
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }

    #[cfg(windows)]
    fn windows_foreground_child(&self) -> Option<(u32, String)> {
        if !self.is_running() {
            return None;
        }
        let shell_pid = self.child_pid?;
        windows_child_process(shell_pid)
    }

    #[cfg(not(windows))]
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

#[cfg(any(windows, test))]
fn is_windows_console_host(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "conhost.exe" | "openconsole.exe")
}

#[cfg(any(windows, test))]
fn extract_windows_process_name(raw: &str) -> Option<String> {
    let base = extract_process_name(raw)?;
    let stripped = if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base.as_str()
    };
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(any(windows, test))]
fn find_windows_child_in_snapshot(
    shell_pid: u32,
    entries: &[(u32, u32, String)],
) -> Option<(u32, String)> {
    let mut current_pid = shell_pid;
    let mut found: Option<(u32, String)> = None;
    for _ in 0..8 {
        let next = entries.iter().find(|(pid, ppid, name)| {
            *ppid == current_pid && *pid != current_pid && !is_windows_console_host(name)
        });
        let Some((child_pid, _, raw_name)) = next else {
            break;
        };
        let cleaned = extract_windows_process_name(raw_name).unwrap_or_else(|| raw_name.clone());
        found = Some((*child_pid, cleaned));
        current_pid = *child_pid;
    }
    found
}

#[cfg(windows)]
fn windows_child_process(shell_pid: u32) -> Option<(u32, String)> {
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; MAX_PATH],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    struct SnapshotGuard(*mut c_void);
    impl Drop for SnapshotGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid non-null, non-INVALID_HANDLE_VALUE snapshot handle
            // obtained from `CreateToolhelp32Snapshot`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    // SAFETY: `CreateToolhelp32Snapshot` with `TH32CS_SNAPPROCESS` takes no pointers and returns
    // `INVALID_HANDLE_VALUE` on failure.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let _guard = SnapshotGuard(handle);

    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0; MAX_PATH],
    };

    // SAFETY: `handle` is a valid Toolhelp32 process snapshot and `entry.dw_size` is initialized
    // to `size_of::<ProcessEntry32W>()`.
    let mut ok = unsafe { Process32FirstW(handle, &mut entry) };
    let mut processes = Vec::new();
    while ok != 0 {
        let nul = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(MAX_PATH);
        let name = String::from_utf16_lossy(&entry.sz_exe_file[..nul]);
        processes.push((entry.th32_process_id, entry.th32_parent_process_id, name));
        // SAFETY: Same valid snapshot handle and properly sized `ProcessEntry32W` buffer.
        ok = unsafe { Process32NextW(handle, &mut entry) };
    }

    find_windows_child_in_snapshot(shell_pid, &processes)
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

    #[cfg(windows)]
    #[test]
    fn default_windows_shell_uses_powershell_instead_of_comspec() {
        let resolved = PtyConfig::new(24, 80).resolve_program();
        let file_name = Path::new(&resolved)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&resolved)
            .to_ascii_lowercase();
        assert!(
            file_name == "pwsh.exe" || file_name == "powershell.exe",
            "expected PowerShell (pwsh.exe or powershell.exe) as Windows default shell, got {resolved:?}"
        );

        let mut custom = PtyConfig::new(24, 80);
        custom.program = Some("cmd.exe".to_string());
        assert_eq!(custom.resolve_program(), "cmd.exe");
    }

    #[test]
    fn windows_default_shell_prefers_pwsh_on_path_and_falls_back_to_powershell() {
        let base = std::env::temp_dir().join(format!(
            "saltty-shell-resolve-{}",
            std::process::id()
        ));
        let empty_dir = base.join("empty");
        let pwsh_dir = base.join("pwsh");
        let dir_named_pwsh = base.join("fake").join("pwsh.exe");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&empty_dir).expect("create empty_dir");
        std::fs::create_dir_all(&pwsh_dir).expect("create pwsh_dir");
        std::fs::create_dir_all(&dir_named_pwsh).expect("create fake pwsh.exe dir");

        // Without pwsh.exe (or with only a directory named pwsh.exe), fall back to powershell.exe.
        assert_eq!(
            resolve_windows_default_shell_in_paths([empty_dir.clone(), base.join("fake")]),
            "powershell.exe"
        );

        // When a pwsh.exe file exists on PATH, prefer it.
        let pwsh_file = pwsh_dir.join("pwsh.exe");
        std::fs::write(&pwsh_file, b"").expect("create pwsh.exe stub");
        assert_eq!(
            resolve_windows_default_shell_in_paths([empty_dir, pwsh_dir]),
            pwsh_file.to_string_lossy()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn finds_windows_foreground_child_and_ignores_console_hosts() {
        let idle = vec![
            (100, 10, "pwsh.exe".to_string()),
            (101, 100, "conhost.exe".to_string()),
            (102, 100, "OpenConsole.exe".to_string()),
        ];
        assert_eq!(find_windows_child_in_snapshot(100, &idle), None);

        let running = vec![
            (100, 10, "pwsh.exe".to_string()),
            (101, 100, "conhost.exe".to_string()),
            (200, 100, "cmd.exe".to_string()),
            (201, 200, "ping.EXE".to_string()),
        ];
        assert_eq!(
            find_windows_child_in_snapshot(100, &running),
            Some((201, "ping".to_string()))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_toolhelp_snapshot_detects_running_child_process() {
        let mut child = std::process::Command::new("pwsh.exe")
            .args(["-NoLogo", "-NoProfile", "-Command", "Start-Sleep -Seconds 3"])
            .spawn()
            .expect("spawn child pwsh");
        let child_pid = child.id();
        let found = windows_child_process(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(
            found,
            Some((child_pid, "pwsh".to_string())),
            "expected Toolhelp32 snapshot to find spawned child process"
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
