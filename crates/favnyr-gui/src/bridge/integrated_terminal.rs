//! Integrated PTY + VT100 terminal panel bridge.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use favnyr_terminal::TerminalSession;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::error;

use crate::MainWindow;
use crate::bridge::{AppState, NoticeKind, notice};

pub struct State {
    session: RefCell<Option<Arc<TerminalSession>>>,
    cols: Cell<u16>,
    rows: Cell<u16>,
    refresh_queued: Arc<AtomicBool>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            session: RefCell::new(None),
            cols: Cell::new(100),
            rows: Cell::new(12),
            refresh_queued: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub fn connect(window: &MainWindow, state: &AppState) {
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_toggle_integrated_terminal(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_iterm_open() {
                w.set_iterm_open(false);
            } else {
                open_or_focus(&w, &st, false);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_open_integrated_terminal(move || {
            let Some(w) = weak.upgrade() else { return };
            open_or_focus(&w, &st, true);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_terminal_cd_active(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Some(dir) = local_active_dir(&st)
                && let Some(session) = st.integrated_terminal.session.borrow().as_ref()
            {
                session.change_dir(&dir);
                w.set_iterm_focus_armed(true);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_terminal_restart(move || {
            let Some(w) = weak.upgrade() else { return };
            *st.integrated_terminal.session.borrow_mut() = None;
            open_or_focus(&w, &st, false);
        });
    }
    {
        let st = state.clone();
        window.on_terminal_resized(move |cols: i32, rows: i32| {
            let cols = cols.clamp(20, 400) as u16;
            let rows = rows.clamp(5, 120) as u16;
            st.integrated_terminal.cols.set(cols);
            st.integrated_terminal.rows.set(rows);
            if let Some(session) = st.integrated_terminal.session.borrow().as_ref() {
                session.resize(cols, rows);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_terminal_key_input(
            move |event: slint::private_unstable_api::re_exports::KeyEvent| -> bool {
                let Some(w) = weak.upgrade() else {
                    return false;
                };
                if event.modifiers.control && event.text.as_str() == "`" {
                    w.set_iterm_open(false);
                    return true;
                }
                if event.modifiers.control
                    && (event.text.as_str() == "v" || event.text.as_str() == "V")
                {
                    if let Ok(mut cb) = arboard::Clipboard::new()
                        && let Ok(text) = cb.get_text()
                        && let Some(session) = st.integrated_terminal.session.borrow().as_ref()
                    {
                        session.write_bytes(text.as_bytes());
                    }
                    return true;
                }
                let Some(bytes) = encode_key_event(&event) else {
                    return false;
                };
                if let Some(session) = st.integrated_terminal.session.borrow().as_ref() {
                    session.write_bytes(&bytes);
                }
                true
            },
        );
    }
}

fn open_or_focus(window: &MainWindow, state: &AppState, cd_to_active: bool) {
    let active_sftp = state
        .current_path()
        .to_str()
        .and_then(favnyr_sftp::parse_sftp_uri);

    let need_spawn = state
        .integrated_terminal
        .session
        .borrow()
        .as_ref()
        .is_none_or(|s| !s.is_alive());

    if need_spawn {
        let cols = state.integrated_terminal.cols.get();
        let rows = state.integrated_terminal.rows.get();
        let weak = window.as_weak();
        let queued = Arc::clone(&state.integrated_terminal.refresh_queued);

        let schedule_refresh = {
            let weak_ui = weak.clone();
            let queued_ui = Arc::clone(&queued);
            Arc::new(move || {
                if queued_ui
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    let weak_inner = weak_ui.clone();
                    let queued_inner = Arc::clone(&queued_ui);
                    let _ = slint::invoke_from_event_loop(move || {
                        queued_inner.store(false, Ordering::SeqCst);
                        if let Some(w) = weak_inner.upgrade() {
                            sync_screen_from_window(&w);
                        }
                    });
                }
            })
        };

        if let Some(loc) = active_sftp {
            let key = loc.server_key(&favnyr_sftp::SftpManager::default_username());
            let shell_cell: Arc<std::sync::Mutex<Option<favnyr_sftp::SshShellHandle>>> =
                Arc::new(std::sync::Mutex::new(None));
            let shell_write = Arc::clone(&shell_cell);
            let shell_resize = Arc::clone(&shell_cell);

            let session = Arc::new(TerminalSession::from_external(
                cols,
                rows,
                Arc::new(move |bytes| {
                    if let Ok(guard) = shell_write.lock()
                        && let Some(h) = guard.as_ref()
                    {
                        h.write_bytes(bytes);
                    }
                }),
                Arc::new(move |c, r| {
                    if let Ok(guard) = shell_resize.lock()
                        && let Some(h) = guard.as_ref()
                    {
                        h.resize(c, r);
                    }
                }),
            ));

            let session_out = Arc::clone(&session);
            let refresh_out = Arc::clone(&schedule_refresh);
            let session_close = Arc::clone(&session);
            let refresh_close = Arc::clone(&schedule_refresh);

            match state.sftp.open_ssh_shell(
                &key,
                cols,
                rows,
                Arc::new(move |bytes| {
                    session_out.feed_output(bytes);
                    refresh_out();
                }),
                Arc::new(move || {
                    session_close.mark_exited();
                    refresh_close();
                }),
            ) {
                Ok(handle) => {
                    if loc.path != "/" {
                        let escaped = loc.path.replace('"', "\\\"");
                        handle.write_bytes(format!("cd \"{escaped}\"\r").as_bytes());
                    }
                    if let Ok(mut guard) = shell_cell.lock() {
                        *guard = Some(handle);
                    }
                    *state.integrated_terminal.session.borrow_mut() = Some(Arc::clone(&session));
                    register_active_session(&session);
                    push_snapshot(window, &session);
                }
                Err(err) => {
                    error!(error = %err, "failed to open SSH shell");
                    notice(window, err.to_string(), NoticeKind::Error);
                    return;
                }
            }
        } else {
            let cwd = local_active_dir(state);
            let on_output: Arc<dyn Fn() + Send + Sync> = schedule_refresh;
            match TerminalSession::spawn(cwd.as_deref(), cols, rows, on_output) {
                Ok(session) => {
                    let arc = Arc::new(session);
                    *state.integrated_terminal.session.borrow_mut() = Some(Arc::clone(&arc));
                    register_active_session(&arc);
                    push_snapshot(window, &arc);
                }
                Err(err) => {
                    error!(error = %err, "failed to spawn integrated terminal");
                    notice(window, err.to_string(), NoticeKind::Error);
                    return;
                }
            }
        }
    } else if cd_to_active
        && let Some(dir) = local_active_dir(state)
        && let Some(session) = state.integrated_terminal.session.borrow().as_ref()
    {
        session.change_dir(&dir);
    }

    window.set_iterm_open(true);
    window.set_iterm_focus_armed(true);
}

static ACTIVE_TERMINAL: std::sync::Mutex<Option<std::sync::Weak<TerminalSession>>> =
    std::sync::Mutex::new(None);

fn register_active_session(session: &Arc<TerminalSession>) {
    if let Ok(mut guard) = ACTIVE_TERMINAL.lock() {
        *guard = Some(Arc::downgrade(session));
    }
}

fn sync_screen_from_window(window: &MainWindow) {
    let session = ACTIVE_TERMINAL
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(std::sync::Weak::upgrade));
    if let Some(session) = session {
        push_snapshot(window, &session);
    }
}

fn push_snapshot(window: &MainWindow, session: &TerminalSession) {
    let snap = session.snapshot();
    let lines: Vec<SharedString> = snap.lines.into_iter().map(SharedString::from).collect();
    window.set_iterm_lines(ModelRc::new(VecModel::from(lines)));
    window.set_iterm_cursor_row(snap.cursor_row as i32);
    window.set_iterm_cursor_col(snap.cursor_col as i32);
    window.set_iterm_alive(snap.alive);
}

fn local_active_dir(state: &AppState) -> Option<PathBuf> {
    let cur = state.current_path();
    if favnyr_sftp::uri::is_sftp_path(&cur) {
        None
    } else if cur.is_dir() {
        Some(cur)
    } else {
        cur.parent().map(PathBuf::from)
    }
}

fn encode_key_event(event: &slint::private_unstable_api::re_exports::KeyEvent) -> Option<Vec<u8>> {
    use slint::platform::Key;
    let text = event.text.as_str();

    if event.modifiers.control
        && text.len() == 1
        && let Some(ch) = text.chars().next()
        && ch.is_ascii_alphabetic()
    {
        let ctrl_byte = (ch.to_ascii_lowercase() as u8) - b'a' + 1;
        return Some(vec![ctrl_byte]);
    }

    let first = text.chars().next();
    let mapped: Option<&[u8]> = if first == Some(Key::Return.into()) {
        Some(b"\r")
    } else if first == Some(Key::Backspace.into()) {
        Some(b"\x7f")
    } else if first == Some(Key::Tab.into()) {
        Some(b"\t")
    } else if first == Some(Key::Escape.into()) {
        Some(b"\x1b")
    } else if first == Some(Key::UpArrow.into()) {
        Some(b"\x1b[A")
    } else if first == Some(Key::DownArrow.into()) {
        Some(b"\x1b[B")
    } else if first == Some(Key::RightArrow.into()) {
        Some(b"\x1b[C")
    } else if first == Some(Key::LeftArrow.into()) {
        Some(b"\x1b[D")
    } else if first == Some(Key::Home.into()) {
        Some(b"\x1b[H")
    } else if first == Some(Key::End.into()) {
        Some(b"\x1b[F")
    } else if first == Some(Key::Delete.into()) {
        Some(b"\x1b[3~")
    } else if first == Some(Key::PageUp.into()) {
        Some(b"\x1b[5~")
    } else if first == Some(Key::PageDown.into()) {
        Some(b"\x1b[6~")
    } else {
        None
    };

    if let Some(seq) = mapped {
        return Some(seq.to_vec());
    }

    if !text.is_empty()
        && !text
            .chars()
            .all(|c| c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c))
    {
        return Some(text.as_bytes().to_vec());
    }
    None
}
