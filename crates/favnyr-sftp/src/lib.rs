//! Native SFTP support for Favnyr: URI parsing, connection pool, and remote
//! filesystem operations exposed through a synchronous API.

pub mod session;
pub mod uri;

pub use session::{SftpAuth, SftpError, SftpManager, SftpTransferProgress, SshShellHandle};
pub use uri::{SftpLocation, SftpServerKey, is_sftp_uri, parse_sftp_uri};
