use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("toml: {0}")]
    Toml(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("api error {code}: {message}")]
    Api { code: String, message: String },
    #[error("timeout: {0}")]
    Timeout(&'static str),
    /// The machine reached is not the paired peer: its SSH host key differs from the one pinned at pairing.
    /// A security refusal, not a network failure; this device's key was never offered to it.
    /// `peer` names the paired alias and the address dialled, e.g. `wooloo-peer-pc at 100.64.0.1:22`.
    #[error("SECURITY: the machine reached as {peer} is not the PC this device paired with: its SSH host key is {offered}, expected {expected}. Connection refused; this device's key was not sent. If the PC was reinstalled or its SSH keys changed, pair again; otherwise something may be intercepting the connection.")]
    HostKeyMismatch { peer: String, expected: String, offered: String },
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn protocol(s: impl Into<String>) -> Self {
        Error::Protocol(s.into())
    }
}
