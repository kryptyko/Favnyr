//! In-file content search modal (Ctrl+Shift+F) and two-panel comparison (Ctrl+Shift+D).

use std::collections::HashMap;
use std::path::PathBuf;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::bridge::{
    AppState, NoticeKind, focus_entry_by_name, load_directory, notice, push_active_footer,
};
use crate::{ContentSearchHit, MainWindow};

pub fn connect(window: &MainWindow, state: &AppState) {
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_open_content_search(move || {
            let Some(w) = weak.upgrade() else { return };
            let cur = st.current_path();
            if favnyr_sftp::uri::is_sftp_path(&cur) {
                notice(
                    &w,
                    "Content search works on local folders",
                    NoticeKind::Preview,
                );
                return;
            }
            w.set_cs_searching(false);
            w.set_cs_open(true);
            w.set_cs_focus_armed(true);
        });
    }

    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_cs_search_requested(move |query: slint::SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let root = st.current_path();
            let q = query.to_string();
            if q.trim().is_empty() || !root.is_dir() {
                w.set_cs_hits(ModelRc::new(VecModel::<ContentSearchHit>::default()));
                return;
            }
            w.set_cs_searching(true);
            let weak_ui = weak.clone();
            std::thread::spawn(move || {
                let hits = favnyr_core::content_search::search_in_dir(&root, &q, 100);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak_ui.upgrade() else { return };
                    w.set_cs_searching(false);
                    let rows: Vec<ContentSearchHit> = hits
                        .into_iter()
                        .map(|h| ContentSearchHit {
                            path: h.path.display().to_string().into(),
                            rel_path: h.rel_path.into(),
                            line_no: h.line_no as i32,
                            preview: h.preview.into(),
                        })
                        .collect();
                    w.set_cs_hits(ModelRc::new(VecModel::from(rows)));
                });
            });
        });
    }

    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_cs_hit_activated(move |path_str: slint::SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let file_path = PathBuf::from(path_str.as_str());
            let Some(parent) = file_path.parent().map(PathBuf::from) else {
                return;
            };
            let name = file_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if parent != st.current_path() {
                load_directory(&w, &st, &parent, true);
            }
            if !name.is_empty() {
                focus_entry_by_name(&w, &st, &name);
            }
        });
    }

    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_compare_panels(move || {
            let Some(w) = weak.upgrade() else { return };
            let panel_count = st.panels.borrow().len();
            if panel_count < 2 {
                notice(
                    &w,
                    "Split the view (2+ panels) to compare folders",
                    NoticeKind::Preview,
                );
                return;
            }
            let active_idx = *st.active_panel.borrow();
            let other_idx = if active_idx + 1 < panel_count {
                active_idx + 1
            } else {
                0
            };

            let (active_model, other_rows) = {
                let panels = st.panels.borrow();
                let active_model = panels[active_idx].rows_model.clone();
                let other_model = &panels[other_idx].rows_model;
                let mut map: HashMap<String, (String, String, bool)> = HashMap::new();
                for i in 0..other_model.row_count() {
                    if let Some(r) = other_model.row_data(i) {
                        map.insert(
                            r.name.to_string(),
                            (r.size.to_string(), r.modified.to_string(), r.is_dir),
                        );
                    }
                }
                (active_model, map)
            };

            let mut only_here = 0usize;
            let mut different = 0usize;
            let mut selected_count = 0usize;

            for i in 0..active_model.row_count() {
                if let Some(mut row) = active_model.row_data(i) {
                    let select = match other_rows.get(row.name.as_str()) {
                        None => {
                            only_here += 1;
                            true
                        }
                        Some((sz, mtime, is_dir)) => {
                            if !row.is_dir
                                && !*is_dir
                                && (row.size.as_str() != sz.as_str()
                                    || row.modified.as_str() != mtime.as_str())
                            {
                                different += 1;
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if row.selected != select {
                        row.selected = select;
                        active_model.set_row_data(i, row);
                    }
                    if select {
                        selected_count += 1;
                    }
                }
            }

            push_active_footer(&w, &st, selected_count as i32);
            if selected_count == 0 {
                notice(&w, "Compare: panels match", NoticeKind::Success);
            } else {
                notice(
                    &w,
                    format!("Compare: {only_here} only here, {different} different (selected)"),
                    NoticeKind::Success,
                );
            }
        });
    }
}
