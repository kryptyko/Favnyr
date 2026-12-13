//! Fast recursive text search inside files for a folder.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentMatch {
    pub path: PathBuf,
    pub rel_path: String,
    pub line_no: usize,
    pub preview: String,
}

pub fn search_in_dir(root: &Path, query: &str, max_results: usize) -> Vec<ContentMatch> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() || !root.is_dir() || max_results == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    walk_dir(root, root, &needle, max_results, &mut out);
    out
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    needle: &str,
    max_results: usize,
    out: &mut Vec<ContentMatch>,
) {
    if out.len() >= max_results {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= max_results {
            return;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if matches!(
                name_str.as_ref(),
                ".git" | "target" | "node_modules" | ".venv"
            ) {
                continue;
            }
            walk_dir(root, &path, needle, max_results, out);
        } else if path.is_file() {
            search_file(root, &path, needle, max_results, out);
        }
    }
}

fn search_file(
    root: &Path,
    path: &Path,
    needle: &str,
    max_results: usize,
    out: &mut Vec<ContentMatch>,
) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() > MAX_FILE_BYTES {
        return;
    }
    let Ok(file) = File::open(path) else {
        return;
    };
    let rel_path = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    let mut reader = BufReader::new(file);
    let mut raw_line = Vec::new();
    let mut line_no = 0usize;

    loop {
        if out.len() >= max_results {
            break;
        }
        raw_line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut raw_line) else {
            break;
        };
        if n == 0 {
            break;
        }
        // Skip binary files on first NUL byte.
        if raw_line.contains(&0) {
            break;
        }
        line_no += 1;
        let text = String::from_utf8_lossy(&raw_line);
        let trimmed = text.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.to_lowercase().contains(needle) {
            let preview = if trimmed.chars().count() > 140 {
                let head: String = trimmed.chars().take(140).collect();
                format!("{head}…")
            } else {
                trimmed.to_string()
            };
            out.push(ContentMatch {
                path: path.to_path_buf(),
                rel_path: rel_path.clone(),
                line_no,
                preview,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_case_insensitive_matches_and_skips_binary() {
        let dir = std::env::temp_dir().join("favnyr_content_search_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("notes.txt"), "First line\nHello Favnyr World\n").unwrap();
        std::fs::write(dir.join("sub/app.log"), "warn: favnyr test\n").unwrap();
        std::fs::write(dir.join("bin.dat"), b"\x00\x01favnyr\x00").unwrap();

        let hits = search_in_dir(&dir, "FAVNYR", 50);
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter()
                .any(|h| h.rel_path == "notes.txt" && h.line_no == 2)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
