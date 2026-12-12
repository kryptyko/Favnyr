//! Parsing, normalization, and breadcrumb helpers for `sftp://` URIs.

use std::path::Path;

/// Uniquely identifies an SFTP server endpoint + user for session pooling.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SftpServerKey {
    pub user: String,
    pub host: String,
    pub port: u16,
}

impl SftpServerKey {
    pub fn display_authority(&self) -> String {
        if self.port == 22 {
            format!("{}@{}", self.user, self.host)
        } else {
            format!("{}@{}:{}", self.user, self.host, self.port)
        }
    }
}

/// Parsed SFTP location (`sftp://[user@]host[:port][/path]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpLocation {
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
    /// Normalized POSIX remote path, always starting with `/` (or `/~` / `~` resolved on connect).
    pub path: String,
}

/// Returns `true` when `raw` starts with `sftp://` (case-insensitive).
pub fn is_sftp_uri(raw: &str) -> bool {
    raw.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sftp://"))
}

/// Convenience helper for `std::path::Path` values carrying an `sftp://` URI.
pub fn is_sftp_path(path: &Path) -> bool {
    path.to_str().is_some_and(is_sftp_uri)
}

/// Parses an `sftp://[user@]host[:port][/path]` URI.
pub fn parse_sftp_uri(raw: &str) -> Option<SftpLocation> {
    let trimmed = raw.trim();
    if !is_sftp_uri(trimmed) {
        return None;
    }
    let rest = &trimmed[7..];
    if rest.is_empty() {
        return None;
    }

    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    if authority.is_empty() {
        return None;
    }

    let (user, host_port) = match authority.rsplit_once('@') {
        Some((u, hp)) => {
            if u.is_empty() || hp.is_empty() {
                return None;
            }
            (Some(u.to_string()), hp)
        }
        None => (None, authority),
    };

    let (host, port) = parse_host_port(host_port)?;
    let path = normalize_remote_path(raw_path);

    Some(SftpLocation {
        user,
        host,
        port,
        path,
    })
}

fn parse_host_port(host_port: &str) -> Option<(String, u16)> {
    if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        let host = &host_port[1..end];
        if host.is_empty() {
            return None;
        }
        let tail = &host_port[end + 1..];
        let port = if tail.is_empty() {
            22
        } else {
            let p = tail.strip_prefix(':')?;
            p.parse::<u16>().ok()?
        };
        return Some((host.to_string(), port));
    }

    match host_port.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => {
            let port = p.parse::<u16>().ok()?;
            Some((h.to_string(), port))
        }
        Some(_) => None,
        None => Some((host_port.to_string(), 22)),
    }
}

/// Normalizes a POSIX remote path: collapses duplicate `/` and resolves `.` / `..`.
pub fn normalize_remote_path(raw: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

impl SftpLocation {
    pub fn authority(&self) -> String {
        let host_part = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let with_user = match &self.user {
            Some(u) => format!("{u}@{host_part}"),
            None => host_part,
        };
        if self.port == 22 {
            with_user
        } else {
            format!("{with_user}:{}", self.port)
        }
    }

    pub fn to_uri(&self) -> String {
        format!("sftp://{}{}", self.authority(), self.path)
    }

    pub fn with_path(&self, remote_path: &str) -> Self {
        Self {
            user: self.user.clone(),
            host: self.host.clone(),
            port: self.port,
            path: normalize_remote_path(remote_path),
        }
    }

    pub fn join(&self, name: &str) -> Self {
        let joined = if self.path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{}", self.path, name)
        };
        self.with_path(&joined)
    }

    pub fn parent(&self) -> Option<Self> {
        if self.path == "/" {
            return None;
        }
        let parent = match self.path.rsplit_once('/') {
            Some(("", _)) | None => "/",
            Some((prefix, _)) => prefix,
        };
        Some(self.with_path(parent))
    }

    pub fn file_name(&self) -> Option<&str> {
        if self.path == "/" {
            return None;
        }
        self.path.rsplit('/').next().filter(|s| !s.is_empty())
    }

    pub fn server_key(&self, default_user: &str) -> SftpServerKey {
        SftpServerKey {
            user: self
                .user
                .clone()
                .unwrap_or_else(|| default_user.to_string()),
            host: self.host.clone(),
            port: self.port,
        }
    }

    /// Breadcrumb `(label, full_sftp_uri)` pairs for the path bar.
    pub fn breadcrumbs(&self) -> Vec<(String, String)> {
        let root_uri = format!("sftp://{}/", self.authority());
        let mut out = vec![(format!("sftp://{}", self.authority()), root_uri)];
        if self.path == "/" {
            return out;
        }
        let mut acc = String::new();
        for seg in self.path.trim_start_matches('/').split('/') {
            if seg.is_empty() {
                continue;
            }
            acc.push('/');
            acc.push_str(seg);
            out.push((
                seg.to_string(),
                format!("sftp://{}{}", self.authority(), acc),
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_and_custom_port_uris() {
        let loc = parse_sftp_uri("sftp://alice@192.168.1.10/var/log").unwrap();
        assert_eq!(loc.user.as_deref(), Some("alice"));
        assert_eq!(loc.host, "192.168.1.10");
        assert_eq!(loc.port, 22);
        assert_eq!(loc.path, "/var/log");
        assert_eq!(loc.to_uri(), "sftp://alice@192.168.1.10/var/log");

        let custom = parse_sftp_uri("sftp://bob@example.com:2222").unwrap();
        assert_eq!(custom.port, 2222);
        assert_eq!(custom.path, "/");
        assert_eq!(custom.to_uri(), "sftp://bob@example.com:2222/");
    }

    #[test]
    fn join_parent_and_breadcrumbs_behave_posix() {
        let loc = parse_sftp_uri("sftp://root@srv/etc/nginx/").unwrap();
        assert_eq!(loc.path, "/etc/nginx");
        assert_eq!(
            loc.join("conf.d").to_uri(),
            "sftp://root@srv/etc/nginx/conf.d"
        );
        assert_eq!(loc.parent().unwrap().to_uri(), "sftp://root@srv/etc");
        assert_eq!(
            loc.parent().unwrap().parent().unwrap().to_uri(),
            "sftp://root@srv/"
        );
        assert!(loc.parent().unwrap().parent().unwrap().parent().is_none());

        let crumbs = loc.breadcrumbs();
        assert_eq!(
            crumbs,
            vec![
                ("sftp://root@srv".into(), "sftp://root@srv/".into()),
                ("etc".into(), "sftp://root@srv/etc".into()),
                ("nginx".into(), "sftp://root@srv/etc/nginx".into()),
            ]
        );
    }

    #[test]
    fn rejects_invalid_uris() {
        assert!(parse_sftp_uri("sftp://").is_none());
        assert!(parse_sftp_uri("sftp://@host/").is_none());
        assert!(parse_sftp_uri("sftp://host:abc/").is_none());
        assert!(parse_sftp_uri("smb://host/share").is_none());
    }
}
