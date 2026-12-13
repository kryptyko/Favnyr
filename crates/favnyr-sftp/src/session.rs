//! Synchronous SFTP session pool and filesystem operations backed by `russh`
//! and `russh-sftp`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use favnyr_core::fs::{Entry, FileKind, classify_kind};
use russh::client::{self, AuthResult, Config, Handle, Handler};
use russh::keys::{
    PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key, load_secret_key,
};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Runtime;
use tracing::{debug, info, warn};

use crate::uri::{SftpLocation, SftpServerKey};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum SftpError {
    #[error("invalid SFTP URI: {0}")]
    InvalidUri(String),
    #[error("authentication failed for {0}")]
    AuthFailed(String),
    #[error("authentication required for {0}")]
    AuthRequired(String),
    #[error("connection failed: {0}")]
    Connection(String),
    #[error("SFTP error: {0}")]
    Protocol(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, SftpError>;

#[derive(Debug, Clone)]
pub enum SftpAuth {
    /// Try default SSH keys in `~/.ssh/`, then fail with `AuthRequired` if none work.
    Auto,
    Password(String),
    PrivateKey {
        path: PathBuf,
        passphrase: Option<String>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct SftpTransferProgress {
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

struct ClientHandler {
    host: String,
    port: u16,
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        debug!(
            host = %self.host,
            port = self.port,
            algorithm = ?server_public_key.public_key().algorithm(),
            "accepting SSH server host key"
        );
        Ok(true)
    }
}

struct ActiveSession {
    handle: Handle<ClientHandler>,
    sftp: Arc<SftpSession>,
}

enum ShellCommand {
    Input(Vec<u8>),
    Resize(u16, u16),
}

pub type ShellBytesCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;
pub type ShellCloseCallback = Arc<dyn Fn() + Send + Sync>;

/// Handle to an interactive SSH shell channel opened on an existing `russh` session.
pub struct SshShellHandle {
    tx: tokio::sync::mpsc::UnboundedSender<ShellCommand>,
}

impl SshShellHandle {
    pub fn write_bytes(&self, data: &[u8]) {
        let _ = self.tx.send(ShellCommand::Input(data.to_vec()));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.tx.send(ShellCommand::Resize(cols, rows));
    }
}

/// Thread-safe, synchronous facade over a Tokio runtime and pooled SFTP sessions.
pub struct SftpManager {
    rt: Runtime,
    sessions: Mutex<HashMap<SftpServerKey, Arc<ActiveSession>>>,
    saved_auth: Mutex<HashMap<SftpServerKey, SftpAuth>>,
}

impl SftpManager {
    pub fn new() -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("favnyr-sftp")
            .enable_all()
            .build()
            .map_err(|e| SftpError::Connection(format!("failed to start runtime: {e}")))?;
        Ok(Self {
            rt,
            sessions: Mutex::new(HashMap::new()),
            saved_auth: Mutex::new(HashMap::new()),
        })
    }

    pub fn default_username() -> String {
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "root".to_string())
    }

    pub fn has_session(&self, key: &SftpServerKey) -> bool {
        self.sessions
            .lock()
            .map(|guard| guard.contains_key(key))
            .unwrap_or(false)
    }

    pub fn disconnect(&self, key: &SftpServerKey) {
        if let Ok(mut guard) = self.sessions.lock() {
            guard.remove(key);
        }
        if let Ok(mut guard) = self.saved_auth.lock() {
            guard.remove(key);
        }
    }

    /// Connects (or replaces an existing session) with explicit authentication.
    pub fn connect(&self, key: &SftpServerKey, auth: SftpAuth) -> Result<()> {
        let session = self.rt.block_on(connect_async(key, &auth))?;
        if let Ok(mut guard) = self.sessions.lock() {
            guard.insert(key.clone(), Arc::new(session));
        }
        if let Ok(mut guard) = self.saved_auth.lock() {
            guard.insert(key.clone(), auth);
        }
        info!(server = %key.display_authority(), "SFTP session established");
        Ok(())
    }

    fn get_or_connect(&self, key: &SftpServerKey) -> Result<Arc<SftpSession>> {
        if let Ok(guard) = self.sessions.lock()
            && let Some(active) = guard.get(key)
        {
            return Ok(Arc::clone(&active.sftp));
        }

        let auth = self
            .saved_auth
            .lock()
            .ok()
            .and_then(|g| g.get(key).cloned())
            .unwrap_or(SftpAuth::Auto);

        self.connect(key, auth)?;
        self.sessions
            .lock()
            .ok()
            .and_then(|g| g.get(key).map(|a| Arc::clone(&a.sftp)))
            .ok_or_else(|| SftpError::Connection("session disappeared after connect".into()))
    }

    fn drop_session(&self, key: &SftpServerKey) {
        if let Ok(mut guard) = self.sessions.lock() {
            guard.remove(key);
        }
    }

    /// Lists a remote directory and maps entries to `favnyr_core::Entry`.
    pub fn list_dir(
        &self,
        loc: &SftpLocation,
        include_hidden: bool,
    ) -> Result<(Vec<Entry>, usize)> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;

        let dir_entries = match self.rt.block_on(sftp.read_dir(&loc.path)) {
            Ok(list) => list,
            Err(err) => {
                warn!(server = %key.display_authority(), path = %loc.path, error = %err, "SFTP read_dir failed, dropping session");
                self.drop_session(&key);
                return Err(SftpError::Protocol(err.to_string()));
            }
        };

        let mut entries = Vec::new();
        let mut hidden_count = 0usize;

        for item in dir_entries {
            let name = item.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let hidden = name.starts_with('.');
            if hidden && !include_hidden {
                hidden_count += 1;
                continue;
            }
            let attrs = item.metadata();
            let entry_loc = loc.join(&name);
            let mut is_dir = attrs.is_dir();
            let is_symlink = attrs.is_symlink();
            if is_symlink && !is_dir {
                // Follow symlink target type best-effort so folder symlinks open as folders.
                if let Ok(target_meta) = self.rt.block_on(sftp.metadata(&entry_loc.path)) {
                    is_dir = target_meta.is_dir();
                }
            }
            entries.push(attrs_to_entry(
                name, &entry_loc, attrs, is_dir, is_symlink, hidden,
            ));
        }

        Ok((entries, hidden_count))
    }

    /// Downloads a remote file to `local_dest`.
    pub fn download_file(
        &self,
        loc: &SftpLocation,
        local_dest: &Path,
        mut on_progress: impl FnMut(SftpTransferProgress),
    ) -> Result<u64> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt.block_on(async {
            let total = sftp.metadata(&loc.path).await.ok().and_then(|m| m.size);
            let mut remote = sftp
                .open(&loc.path)
                .await
                .map_err(|e| SftpError::Protocol(e.to_string()))?;
            let mut local = tokio::fs::File::create(local_dest).await?;
            let mut buf = vec![0u8; IO_CHUNK_BYTES];
            let mut done = 0u64;
            loop {
                let n = remote.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                local.write_all(&buf[..n]).await?;
                done += n as u64;
                on_progress(SftpTransferProgress {
                    bytes_done: done,
                    bytes_total: total,
                });
            }
            local.flush().await?;
            Ok(done)
        })
    }

    /// Uploads a local file to `loc`.
    pub fn upload_file(
        &self,
        local_src: &Path,
        loc: &SftpLocation,
        mut on_progress: impl FnMut(SftpTransferProgress),
    ) -> Result<u64> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt.block_on(async {
            let mut local = tokio::fs::File::open(local_src).await?;
            let total = local.metadata().await.ok().map(|m| m.len());
            let mut remote = sftp
                .create(&loc.path)
                .await
                .map_err(|e| SftpError::Protocol(e.to_string()))?;
            let mut buf = vec![0u8; IO_CHUNK_BYTES];
            let mut done = 0u64;
            loop {
                let n = local.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                remote.write_all(&buf[..n]).await?;
                done += n as u64;
                on_progress(SftpTransferProgress {
                    bytes_done: done,
                    bytes_total: total,
                });
            }
            remote.flush().await?;
            Ok(done)
        })
    }

    pub fn create_dir(&self, loc: &SftpLocation) -> Result<()> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt
            .block_on(sftp.create_dir(&loc.path))
            .map_err(|e| SftpError::Protocol(e.to_string()))
    }

    pub fn rename(&self, from: &SftpLocation, to: &SftpLocation) -> Result<()> {
        let key = from.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt
            .block_on(sftp.rename(&from.path, &to.path))
            .map_err(|e| SftpError::Protocol(e.to_string()))
    }

    pub fn remove(&self, loc: &SftpLocation, is_dir: bool) -> Result<()> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt.block_on(remove_recursive(&sftp, &loc.path, is_dir))
    }

    pub fn is_dir(&self, loc: &SftpLocation) -> Result<bool> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        let meta = self
            .rt
            .block_on(sftp.metadata(&loc.path))
            .map_err(|e| SftpError::Protocol(e.to_string()))?;
        Ok(meta.is_dir())
    }

    /// Recursively uploads a local directory to `loc`.
    pub fn upload_dir(&self, local_src: &Path, loc: &SftpLocation) -> Result<u64> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt
            .block_on(upload_dir_recursive(&sftp, local_src, &loc.path))
    }

    /// Recursively downloads a remote directory to `local_dest`.
    pub fn download_dir(&self, loc: &SftpLocation, local_dest: &Path) -> Result<u64> {
        let key = loc.server_key(&Self::default_username());
        let sftp = self.get_or_connect(&key)?;
        self.rt
            .block_on(download_dir_recursive(&sftp, &loc.path, local_dest))
    }

    /// Opens an interactive PTY shell on an active SSH session.
    pub fn open_ssh_shell(
        &self,
        key: &SftpServerKey,
        cols: u16,
        rows: u16,
        on_bytes: ShellBytesCallback,
        on_close: ShellCloseCallback,
    ) -> Result<SshShellHandle> {
        let _ = self.get_or_connect(key)?;
        let active = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| g.get(key).cloned())
            .ok_or_else(|| SftpError::Connection("session unavailable".into()))?;

        let mut channel = self
            .rt
            .block_on(active.handle.channel_open_session())
            .map_err(|e| SftpError::Connection(e.to_string()))?;
        self.rt
            .block_on(channel.request_pty(
                true,
                "xterm-256color",
                cols as u32,
                rows as u32,
                0,
                0,
                &[],
            ))
            .map_err(|e| SftpError::Connection(e.to_string()))?;
        self.rt
            .block_on(channel.request_shell(true))
            .map_err(|e| SftpError::Connection(e.to_string()))?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ShellCommand>();
        self.rt.spawn(async move {
            loop {
                tokio::select! {
                    cmd = rx.recv() => {
                        match cmd {
                            Some(ShellCommand::Input(data)) => {
                                if channel.data(&data[..]).await.is_err() {
                                    break;
                                }
                            }
                            Some(ShellCommand::Resize(c, r)) => {
                                let _ = channel.window_change(c as u32, r as u32, 0, 0).await;
                            }
                            None => {
                                let _ = channel.eof().await;
                                break;
                            }
                        }
                    }
                    msg = channel.wait() => {
                        match msg {
                            Some(russh::ChannelMsg::Data { data }) => {
                                on_bytes(&data);
                            }
                            Some(russh::ChannelMsg::ExtendedData { data, .. }) => {
                                on_bytes(&data);
                            }
                            Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => break,
                            _ => {}
                        }
                    }
                }
            }
            on_close();
        });

        Ok(SshShellHandle { tx })
    }
}

async fn upload_dir_recursive(
    sftp: &SftpSession,
    local_dir: &Path,
    remote_dir: &str,
) -> Result<u64> {
    let _ = sftp.create_dir(remote_dir).await;
    let mut total = 0u64;
    let mut entries = tokio::fs::read_dir(local_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let file_type = entry.file_type().await?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let remote_child = if remote_dir == "/" {
            format!("/{name}")
        } else {
            format!("{remote_dir}/{name}")
        };
        if file_type.is_dir() {
            total += Box::pin(upload_dir_recursive(sftp, &entry.path(), &remote_child)).await?;
        } else if file_type.is_file() {
            let mut local = tokio::fs::File::open(entry.path()).await?;
            let mut remote = sftp
                .create(&remote_child)
                .await
                .map_err(|e| SftpError::Protocol(e.to_string()))?;
            let mut buf = vec![0u8; IO_CHUNK_BYTES];
            loop {
                let n = local.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                remote.write_all(&buf[..n]).await?;
                total += n as u64;
            }
            remote.flush().await?;
        }
    }
    Ok(total)
}

async fn download_dir_recursive(
    sftp: &SftpSession,
    remote_dir: &str,
    local_dir: &Path,
) -> Result<u64> {
    tokio::fs::create_dir_all(local_dir).await?;
    let mut total = 0u64;
    let children = sftp
        .read_dir(remote_dir)
        .await
        .map_err(|e| SftpError::Protocol(e.to_string()))?;
    for child in children {
        let name = child.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let remote_child = if remote_dir == "/" {
            format!("/{name}")
        } else {
            format!("{remote_dir}/{name}")
        };
        let local_child = local_dir.join(&name);
        if child.metadata().is_dir() {
            total += Box::pin(download_dir_recursive(sftp, &remote_child, &local_child)).await?;
        } else {
            let mut remote = sftp
                .open(&remote_child)
                .await
                .map_err(|e| SftpError::Protocol(e.to_string()))?;
            let mut local = tokio::fs::File::create(&local_child).await?;
            let mut buf = vec![0u8; IO_CHUNK_BYTES];
            loop {
                let n = remote.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                local.write_all(&buf[..n]).await?;
                total += n as u64;
            }
            local.flush().await?;
        }
    }
    Ok(total)
}

async fn remove_recursive(sftp: &SftpSession, path: &str, is_dir: bool) -> Result<()> {
    if !is_dir {
        return sftp
            .remove_file(path)
            .await
            .map_err(|e| SftpError::Protocol(e.to_string()));
    }
    let children = sftp
        .read_dir(path)
        .await
        .map_err(|e| SftpError::Protocol(e.to_string()))?;
    for child in children {
        let name = child.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let child_path = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        let child_is_dir = child.metadata().is_dir();
        Box::pin(remove_recursive(sftp, &child_path, child_is_dir)).await?;
    }
    sftp.remove_dir(path)
        .await
        .map_err(|e| SftpError::Protocol(e.to_string()))
}

async fn connect_async(key: &SftpServerKey, auth: &SftpAuth) -> Result<ActiveSession> {
    let config = Arc::new(Config {
        inactivity_timeout: Some(Duration::from_secs(600)),
        ..Default::default()
    });
    let handler = ClientHandler {
        host: key.host.clone(),
        port: key.port,
    };

    let mut handle = tokio::time::timeout(
        CONNECT_TIMEOUT,
        client::connect(config, (key.host.as_str(), key.port), handler),
    )
    .await
    .map_err(|_| {
        SftpError::Connection(format!(
            "timed out connecting to {}",
            key.display_authority()
        ))
    })?
    .map_err(|e| SftpError::Connection(e.to_string()))?;

    authenticate(&mut handle, key, auth).await?;

    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| SftpError::Connection(e.to_string()))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| SftpError::Connection(e.to_string()))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| SftpError::Protocol(e.to_string()))?;

    Ok(ActiveSession {
        handle,
        sftp: Arc::new(sftp),
    })
}

async fn authenticate(
    handle: &mut Handle<ClientHandler>,
    key: &SftpServerKey,
    auth: &SftpAuth,
) -> Result<()> {
    match auth {
        SftpAuth::Password(password) => {
            let res = handle
                .authenticate_password(&key.user, password)
                .await
                .map_err(|e| SftpError::AuthFailed(e.to_string()))?;
            if matches!(res, AuthResult::Success) {
                Ok(())
            } else {
                Err(SftpError::AuthFailed(key.display_authority()))
            }
        }
        SftpAuth::PrivateKey { path, passphrase } => {
            let key_pair = load_secret_key(path, passphrase.as_deref())
                .map_err(|e| SftpError::AuthFailed(format!("{}: {e}", path.display())))?;
            let hash_alg = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|e| SftpError::AuthFailed(e.to_string()))?
                .flatten();
            let res = handle
                .authenticate_publickey(
                    &key.user,
                    PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg),
                )
                .await
                .map_err(|e| SftpError::AuthFailed(e.to_string()))?;
            if matches!(res, AuthResult::Success) {
                Ok(())
            } else {
                Err(SftpError::AuthFailed(key.display_authority()))
            }
        }
        SftpAuth::Auto => {
            for candidate in default_ssh_key_paths() {
                if !candidate.is_file() {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&candidate) else {
                    continue;
                };
                let Ok(key_pair) = decode_secret_key(&raw, None) else {
                    continue;
                };
                let hash_alg = handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                if let Ok(AuthResult::Success) = handle
                    .authenticate_publickey(
                        &key.user,
                        PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg),
                    )
                    .await
                {
                    return Ok(());
                }
            }
            Err(SftpError::AuthRequired(key.display_authority()))
        }
    }
}

fn default_ssh_key_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .into_iter()
        .map(|name| ssh_dir.join(name))
        .collect()
}

fn attrs_to_entry(
    name: String,
    loc: &SftpLocation,
    attrs: FileAttributes,
    is_dir: bool,
    is_symlink: bool,
    hidden: bool,
) -> Entry {
    let ext = if is_dir {
        None
    } else {
        name.rsplit_once('.').map(|(_, e)| e)
    };
    let kind: FileKind = classify_kind(ext, is_dir);
    let executable = !is_dir && attrs.permissions.is_some_and(|mode| (mode & 0o111) != 0);

    Entry {
        name,
        path: PathBuf::from(loc.to_uri()),
        size_bytes: if is_dir { None } else { attrs.size },
        mtime_unix: attrs.mtime.map(i64::from),
        created_unix: None,
        is_dir,
        kind,
        hidden,
        is_symlink,
        content_remote: true,
        is_share: false,
        executable,
    }
}
