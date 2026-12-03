//! wooloo-core: Herdr client core (no Tauri dependency).
pub mod api;
pub mod clients;
pub mod discover;
#[cfg(feature = "embedded-ssh")]
pub mod embedded_ssh;
pub mod error;
pub mod machines;
pub mod manager;
pub mod meta;
pub mod pairing;
#[cfg(feature = "embedded-ssh")]
pub mod peer_store;
pub mod resolve;
pub mod surface;
pub mod transport;

pub use error::{Error, Result};

// Android has no system ssh, so its ssh machines need the credential store (transport::for_machine).
#[cfg(all(target_os = "android", not(feature = "embedded-ssh")))]
compile_error!("wooloo-core on Android needs the `embedded-ssh` feature (src-tauri enables it for that target)");
