//! A note as a CRDT, and this device's copy of them all.
//!
//! Every note's file is a Loro text, byte for byte ([`NoteDoc`]): a save
//! here, an edit made in another app and, later, an edit from another
//! device all become changes to it, so two of them made apart merge
//! instead of forking, and every version stays in its history. The files
//! are still the truth; this is what they remember (docs/SYNC.md §3, §5).
//!
//! [`Replica`] keeps those docs on this device, beside the settings and
//! never in the notes folder. It is native only: the PWA keeps its own in
//! IndexedDB.

pub mod compat;
pub mod crypto;
pub mod elo;
pub mod invite;
pub mod link;
#[cfg(all(feature = "net", not(target_arch = "wasm32")))]
pub mod http;
#[cfg(all(feature = "net", not(target_arch = "wasm32")))]
pub mod info;
#[cfg(all(feature = "net", not(target_arch = "wasm32")))]
pub mod net;
pub mod pair;
pub mod passkey;
pub mod password;
pub mod rekey;
mod note;
#[cfg(not(target_arch = "wasm32"))]
mod replica;
pub mod session;
#[cfg(all(feature = "net", not(target_arch = "wasm32")))]
pub mod signup;
pub mod vault;
pub mod wire;

/// Use the same TLS backend for native clients, the server and Postgres.
/// Rustls deprecated ring because it lacks post-quantum key exchange.
/// Keep it explicit until the cross builds can ship another provider.
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
pub fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    #[expect(deprecated, reason = "ring is the TLS backend supported by Carnet's cross builds")]
    let provider = rustls::crypto::ring::default_provider();
    std::sync::Arc::new(provider)
}

pub use note::{Error, Key, NoteDoc, Origin, Revision, Version};
#[cfg(not(target_arch = "wasm32"))]
pub use replica::{Entry, LAYOUT, Newer, Replica, text_hash};
