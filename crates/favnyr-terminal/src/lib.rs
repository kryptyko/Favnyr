//! Cross-platform integrated terminal backend using `portable-pty` and `vt100`.

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use thiserror::Error;
use tracing::{debug, error, warn};

#[derive(Debug, Error)]
pub enum TerminalError {
    #[error("failed to open PTY: {0}")]
    Pty(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, TerminalError>;

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub lines: Vec<String>,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
}

pub type WriteCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;
pub type ResizeCallback = Arc<dyn Fn(u16, u16) + Send + Sync>;

enum Backend {
    LocalPty {
        master: Mutex<Box<dyn MasterPty + Send>>,
        writer: Arc<Mutex<Box<dyn Write + Send>>>,
        child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    },
    External {
        on_write: WriteCallback,
        on_resize: ResizeCallback,
    },
}

pub struct TerminalSession {
    backend: Backend,
    parser: Arc<Mutex<vt100::Parser>>,
    alive: Arc<AtomicBool>,
}

impl TerminalSession {
    pub fn spawn(
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
        on_output: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let cols = cols.max(20);
        let rows = rows.max(5);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| TerminalError::Pty(e.to_string()))?;

        let mut cmd = default_shell_command();
        if let Some(dir) = cwd
            && dir.is_dir()
        {
            cmd.cwd(dir);
        }
        cmd.env("TERM", "xterm-256color");

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| TerminalError::Pty(e.to_string()))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TerminalError::Pty(e.to_string()))?;
        let writer = Arc::new(Mutex::new(
            pair.master
                .take_writer()
                .map_err(|e| TerminalError::Pty(e.to_string()))?,
        ));

        let nz_rows = NonZeroU16::new(rows).unwrap();
        let nz_cols = NonZeroU16::new(cols).unwrap();
        let parser = Arc::new(Mutex::new(vt100::Parser::new(nz_rows, nz_cols, 1000)));
        let alive = Arc::new(AtomicBool::new(true));

        let parser_bg = Arc::clone(&parser);
        let writer_bg = Arc::clone(&writer);
        let alive_bg = Arc::clone(&alive);
        std::thread::Builder::new()
            .name("favnyr-pty-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                let mut tail = Vec::new();
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = &buf[..n];
                            let (cursor_row, cursor_col) = if let Ok(mut p) = parser_bg.lock() {
                                p.process(chunk);
                                p.screen().cursor_position()
                            } else {
                                (0, 0)
                            };
                            respond_to_terminal_queries(
                                &mut tail, chunk, cursor_row, cursor_col, &writer_bg,
                            );
                            on_output();
                        }
                        Err(err) => {
                            debug!(error = %err, "PTY reader ended");
                            break;
                        }
                    }
                }
                alive_bg.store(false, Ordering::SeqCst);
                on_output();
            })
            .map_err(|e| TerminalError::Pty(e.to_string()))?;

        Ok(Self {
            backend: Backend::LocalPty {
                master: Mutex::new(pair.master),
                writer,
                child: Mutex::new(child),
            },
            parser,
            alive,
        })
    }

    /// Creates a terminal session backed by an external byte stream (e.g. an SSH shell).
    pub fn from_external(
        cols: u16,
        rows: u16,
        on_write: WriteCallback,
        on_resize: ResizeCallback,
    ) -> Self {
        let cols = cols.max(20);
        let rows = rows.max(5);
        let nz_rows = NonZeroU16::new(rows).unwrap();
        let nz_cols = NonZeroU16::new(cols).unwrap();
        Self {
            backend: Backend::External {
                on_write,
                on_resize,
            },
            parser: Arc::new(Mutex::new(vt100::Parser::new(nz_rows, nz_cols, 1000))),
            alive: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn feed_output(&self, bytes: &[u8]) {
        if let Ok(mut p) = self.parser.lock() {
            p.process(bytes);
        }
    }

    pub fn mark_exited(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    pub fn write_bytes(&self, data: &[u8]) {
        if !self.alive.load(Ordering::SeqCst) {
            return;
        }
        match &self.backend {
            Backend::LocalPty { writer, .. } => {
                if let Ok(mut w) = writer.lock() {
                    if let Err(err) = w.write_all(data) {
                        warn!(error = %err, "PTY write failed");
                    }
                    let _ = w.flush();
                }
            }
            Backend::External { on_write, .. } => {
                on_write(data);
            }
        }
    }

    pub fn change_dir(&self, dir: &Path) {
        if !dir.is_dir() {
            return;
        }
        let escaped = dir.to_string_lossy().replace('"', "\\\"");
        let cmd = format!("cd \"{escaped}\"\r");
        self.write_bytes(cmd.as_bytes());
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let cols = cols.max(20);
        let rows = rows.max(5);
        match &self.backend {
            Backend::LocalPty { master, .. } => {
                if let Ok(m) = master.lock()
                    && let Err(err) = m.resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                {
                    error!(error = %err, "PTY resize failed");
                }
            }
            Backend::External { on_resize, .. } => {
                on_resize(cols, rows);
            }
        }
        if let Ok(mut p) = self.parser.lock() {
            let nz_rows = NonZeroU16::new(rows).unwrap();
            let nz_cols = NonZeroU16::new(cols).unwrap();
            p.screen_mut().set_size(nz_rows, nz_cols);
        }
    }

    pub fn snapshot(&self) -> TerminalSnapshot {
        let alive = self.alive.load(Ordering::SeqCst);
        let Ok(p) = self.parser.lock() else {
            return TerminalSnapshot {
                lines: Vec::new(),
                cursor_row: 0,
                cursor_col: 0,
                cols: 80,
                rows: 24,
                alive,
            };
        };
        let screen = p.screen();
        let (rows, cols) = screen.size();
        let cols_u16: u16 = cols.into();
        let rows_u16: u16 = rows.into();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let lines = screen.rows(0, cols_u16).collect();
        TerminalSnapshot {
            lines,
            cursor_row,
            cursor_col,
            cols: cols_u16,
            rows: rows_u16,
            alive,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if let Backend::LocalPty { child, .. } = &self.backend
            && let Ok(mut child) = child.lock()
        {
            let _ = child.kill();
        }
    }
}

fn respond_to_terminal_queries(
    tail: &mut Vec<u8>,
    chunk: &[u8],
    cursor_row: u16,
    cursor_col: u16,
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
) {
    tail.extend_from_slice(chunk);
    let mut replies: Vec<Vec<u8>> = Vec::new();
    if tail.windows(4).any(|w| w == b"\x1b[6n") {
        replies.push(format!("\x1b[{};{}R", cursor_row + 1, cursor_col + 1).into_bytes());
    }
    if tail.windows(4).any(|w| w == b"\x1b[5n") {
        replies.push(b"\x1b[0n".to_vec());
    }
    if tail.windows(3).any(|w| w == b"\x1b[c") || tail.windows(4).any(|w| w == b"\x1b[0c") {
        replies.push(b"\x1b[?1;2c".to_vec());
    }
    if !replies.is_empty() {
        if let Ok(mut w) = writer.lock() {
            for reply in replies {
                let _ = w.write_all(&reply);
            }
            let _ = w.flush();
        }
        tail.clear();
    } else if tail.len() > 8 {
        let keep_from = tail.len() - 8;
        tail.drain(..keep_from);
    }
}

fn default_shell_command() -> CommandBuilder {
    #[cfg(windows)]
    {
        if let Some(pwsh) = find_in_path("pwsh.exe") {
            return CommandBuilder::new(pwsh);
        }
        if let Some(powershell) = find_in_path("powershell.exe") {
            return CommandBuilder::new(powershell);
        }
        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        CommandBuilder::new(comspec)
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        CommandBuilder::new(shell)
    }
}

#[cfg(windows)]
fn find_in_path(exe: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vt100_parser_tracks_lines_and_cursor() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(10).unwrap(),
            NonZeroU16::new(40).unwrap(),
            100,
        );
        parser.process(b"hello favnyr\r\nsecond line");
        let screen = parser.screen();
        let rows: Vec<String> = screen.rows(0, 40).collect();
        assert!(rows[0].starts_with("hello favnyr"));
        assert!(rows[1].starts_with("second line"));
        assert_eq!(screen.cursor_position(), (1, 11));
    }

    #[test]
    fn pty_spawn_produces_prompt_output() {
        let notified = Arc::new(AtomicBool::new(false));
        let notified_cb = Arc::clone(&notified);
        let session = TerminalSession::spawn(
            None,
            80,
            24,
            Arc::new(move || {
                notified_cb.store(true, Ordering::SeqCst);
            }),
        )
        .expect("spawn PTY");

        for _ in 0..40 {
            if notified.load(Ordering::SeqCst) {
                let snap = session.snapshot();
                let non_empty = snap.lines.iter().any(|l| !l.trim().is_empty());
                if non_empty {
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let snap = session.snapshot();
        panic!(
            "PTY produced no visible lines after 4s (alive={}, cursor=({}, {}), lines={:?})",
            snap.alive, snap.cursor_row, snap.cursor_col, snap.lines
        );
    }
}
