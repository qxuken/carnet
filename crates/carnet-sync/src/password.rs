//! Email and password (docs/SYNC.md §7), for a hosted service: one more
//! way in, beside a code from another device and the recovery words.
//!
//! OPAQUE (RFC 9807, `opaque-ke`): the password never reaches the server,
//! not even hashed, and a stolen database allows no precomputed guessing:
//! each guess needs the server's own key and Argon2id, one account at a
//! time. What OPAQUE gives the device, its `export_key`, the server never
//! sees; from it comes a secret that works as the recovery words do
//! ([`RecoveryCode::from_secret`]): it wraps a copy of the vault key kept
//! on the server, signs the login that lets a new device in, and is what
//! a new epoch's key is sealed to when a device is removed. A slot of its
//! own on the server ([`SLOT`]), beside the words'.
//!
//! The server only relays OPAQUE's messages and keeps its record; whether
//! the password was right is proved by the signature that follows, as a
//! recovery's is.

use argon2::{Algorithm, Argon2, Params, Version};
use opaque_ke::errors::InternalError;
use opaque_ke::generic_array::typenum::Unsigned;
use opaque_ke::hybrid_array::{Array, ArraySize};
use opaque_ke::key_exchange::group::Group;
use opaque_ke::keypair::PrivateKey;
use opaque_ke::ksf::Ksf;
use opaque_ke::{
    CipherSuite, ClientLogin, ClientLoginFinishParameters, ClientRegistration, ClientRegistrationFinishParameters, CredentialFinalization,
    CredentialRequest, CredentialResponse, Identifiers, RegistrationRequest, RegistrationResponse, RegistrationUpload, ServerLogin,
    Ristretto255, ServerLoginParameters, ServerRegistration, ServerSetup, TripleDh,
};
use zeroize::Zeroizing;

use crate::crypto::{Random, RecoveryCode};
use crate::pair::Rng;

/// Where a password's keys are kept on the server, as a device id the
/// devices' own can't be (they are at most 64 bytes).
pub const SLOT: &[u8] = &[0xff; 65];

/// The fewest letters a password may have. It is what a server would
/// guess at (§7), so more than a phone's PIN.
pub const MIN_LEN: usize = 10;

/// What the server knows itself by, in every OPAQUE exchange.
const SERVER: &[u8] = b"carnet";

pub struct Suite;

impl CipherSuite for Suite {
    type OprfCs = Ristretto255;
    type KeyExchange = TripleDh<Ristretto255, sha2::Sha512>;
    type Ksf = Stretch;
}

/// Argon2id's memory, in KiB: 64 MiB.
pub const MEMORY_KIB: u32 = 64 * 1024;
/// Argon2id's passes over that memory.
pub const PASSES: u32 = 3;
/// Argon2id's lanes: one, as a browser's wasm has one thread.
pub const LANES: u32 = 1;

/// The password's stretch, Argon2id at parameters of Carnet's own: the
/// password is the one secret a server could guess at offline, from its
/// record, so each guess is made to cost. Pinned here, not left to the
/// crate's defaults, which an upgrade could change and so make every
/// password set before sign in to nothing.
pub struct Stretch(Argon2<'static>);

impl Default for Stretch {
    fn default() -> Self {
        let params = Params::new(MEMORY_KIB, PASSES, LANES, None).expect("Argon2id's parameters are in range");
        Stretch(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
    }
}

impl Ksf for Stretch {
    fn hash<L: ArraySize>(&self, input: Array<u8, L>) -> Result<Array<u8, L>, InternalError> {
        self.0.hash(input)
    }
}

/// An email as it's kept and looked up: trimmed, lowercased.
pub fn id(email: &str) -> String {
    email.trim().to_lowercase()
}

fn identifiers(id: &str) -> Identifiers<'_> {
    Identifiers { client: Some(id.as_bytes()), server: Some(SERVER) }
}

// opaque-ke 5 can decode a prefix of a larger buffer. Each wire field
// and stored password record must still contain exactly one message.
fn exact<L: Unsigned>(bytes: &[u8]) -> Result<&[u8], String> {
    if bytes.len() != L::USIZE { return Err("Wrong OPAQUE message length".into()); }
    Ok(bytes)
}

/// The device setting a password: its first message, and what it keeps
/// for the answer.
pub fn register_start(password: &str, rng: &mut impl Random) -> Result<(Vec<u8>, ClientRegistration<Suite>), String> {
    let r = ClientRegistration::<Suite>::start(&mut Rng(rng), password.as_bytes()).map_err(|e| e.to_string())?;
    Ok((r.message.serialize().to_vec(), r.state))
}

/// The server's answer taken: the record for the server to keep, and the
/// secret the password comes to.
pub fn register_finish(state: ClientRegistration<Suite>, id: &str, password: &str, response: &[u8], rng: &mut impl Random) -> Result<(Vec<u8>, RecoveryCode), String> {
    let response = exact::<opaque_ke::RegistrationResponseLen<Suite>>(response)?;
    let response = RegistrationResponse::<Suite>::deserialize(response).map_err(|e| e.to_string())?;
    let params = ClientRegistrationFinishParameters::new(identifiers(id), None);
    let r = state.finish(&mut Rng(rng), password.as_bytes(), response, params).map_err(|e| e.to_string())?;
    Ok((r.message.serialize().to_vec(), RecoveryCode::from_secret(&r.export_key)))
}

/// A new device signing in: its first message, and what it keeps.
pub fn login_start(password: &str, rng: &mut impl Random) -> Result<(Vec<u8>, ClientLogin<Suite>), String> {
    let r = ClientLogin::<Suite>::start(&mut Rng(rng), password.as_bytes()).map_err(|e| e.to_string())?;
    Ok((r.message.serialize().to_vec(), r.state))
}

/// The server's answer taken: the secret, if the password was the one
/// set (and the record this email's: an unknown email's answer is made
/// up, and fails here alike).
pub fn login_finish(state: ClientLogin<Suite>, id: &str, password: &str, response: &[u8], rng: &mut impl Random) -> Result<RecoveryCode, String> {
    let response = exact::<opaque_ke::CredentialResponseLen<Suite>>(response).map_err(|_| WRONG.to_string())?;
    let response = CredentialResponse::<Suite>::deserialize(response).map_err(|_| WRONG.to_string())?;
    let params = ClientLoginFinishParameters::new(None, identifiers(id), None);
    let r = state.finish(&mut Rng(rng), password.as_bytes(), response, params).map_err(|_| WRONG.to_string())?;
    // OPAQUE's own last message isn't needed: the signature that follows
    // proves the secret.
    let _: CredentialFinalization<Suite> = r.message;
    Ok(RecoveryCode::from_secret(&r.export_key))
}

/// A device's half of setting a password, while the server answers.
pub struct Pending(pub(crate) ClientRegistration<Suite>);

/// What a device is told when the email or the password isn't right.
pub const WRONG: &str = "That email and password don't match: check both, and try again";

/// The server's side: its key, made once and kept (`data/opaque.key`).
pub struct Server {
    setup: ServerSetup<Suite>,
    dummy: PrivateKey<Ristretto255>,
}

// Keep opaque.key in the opaque-ke 3 format for backups and rollbacks.
// After the 64-byte seed and 32-byte server key it stores a dummy private
// key for unknown accounts. Newer opaque-ke takes its public half instead.
const DUMMY: usize = 64 + 32;
const SETUP_LEN: usize = DUMMY + 32;

impl Server {
    pub fn generate(rng: &mut impl Random) -> Self {
        let mut rng = Rng(rng);
        let mut bytes = Zeroizing::new(ServerSetup::<Suite>::new(&mut rng).serialize().to_vec());
        let dummy = Ristretto255::random_sk(&mut rng);
        bytes[DUMMY..].copy_from_slice(&Ristretto255::serialize_sk(&dummy));
        Self::from_bytes(&bytes).expect("fresh OPAQUE setup")
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let mut bytes = Zeroizing::new(<[u8; SETUP_LEN]>::try_from(b).ok()?);
        let dummy = PrivateKey::<Ristretto255>::deserialize(&bytes[DUMMY..]).ok()?;
        bytes[DUMMY..].copy_from_slice(&dummy.public_key().serialize());
        let setup = ServerSetup::<Suite>::deserialize(&bytes[..]).ok()?;
        Some(Server { setup, dummy })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = self.setup.serialize().to_vec();
        bytes[DUMMY..].copy_from_slice(&self.dummy.serialize());
        bytes
    }

    /// The answer to a device setting a password for `id`.
    pub fn register(&self, id: &str, request: &[u8]) -> Result<Vec<u8>, String> {
        let request = exact::<opaque_ke::RegistrationRequestLen<Suite>>(request)?;
        let request = RegistrationRequest::<Suite>::deserialize(request).map_err(|e| e.to_string())?;
        let r = ServerRegistration::<Suite>::start(&self.setup, request, id.as_bytes()).map_err(|e| e.to_string())?;
        Ok(r.message.serialize().to_vec())
    }

    /// The record to keep from a device's upload: what a sign-in is
    /// answered from.
    pub fn record(upload: &[u8]) -> Result<Vec<u8>, String> {
        let upload = exact::<opaque_ke::RegistrationUploadLen<Suite>>(upload)?;
        let upload = RegistrationUpload::<Suite>::deserialize(upload).map_err(|e| e.to_string())?;
        Ok(ServerRegistration::<Suite>::finish(upload).serialize().to_vec())
    }

    /// The answer to a device signing in as `id`, from its `record` (none:
    /// an answer made up, that looks the same and fails on the device).
    pub fn login(&self, id: &str, record: Option<&[u8]>, request: &[u8], rng: &mut impl Random) -> Result<Vec<u8>, String> {
        let request = exact::<opaque_ke::CredentialRequestLen<Suite>>(request)?;
        let request = CredentialRequest::<Suite>::deserialize(request).map_err(|e| e.to_string())?;
        let record = match record.map(exact::<opaque_ke::ServerRegistrationLen<Suite>>).transpose()? {
            Some(r) => Some(ServerRegistration::<Suite>::deserialize(r).map_err(|e| e.to_string())?),
            None => None,
        };
        let params = ServerLoginParameters { context: None, identifiers: identifiers(id) };
        let r = ServerLogin::start(&mut Rng(rng), &self.setup, record, request, id.as_bytes(), params).map_err(|e| e.to_string())?;
        Ok(r.message.serialize().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::tests::Seeded;

    #[test]
    fn existing_passwords_and_login_replies_still_work() {
        let fixture = |name: &str| {
            let hex = include_str!("../protocol/password-v3.txt").lines()
                .filter_map(|line| line.split_once(' ')).find(|(key, _)| *key == name).unwrap().1;
            (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect::<Vec<_>>()
        };
        let setup = fixture("setup");
        let server = Server::from_bytes(&setup).unwrap();
        assert_eq!(server.to_bytes(), setup);
        let email = "test@example.org";
        let pass = "fixture password";
        let mut rng = Seeded(935);
        // The two clients consume randomness differently. Replay each
        // one's exchange with the other version of the server.
        let (_, state) = login_start(pass, &mut rng).unwrap();
        let new_reply = server.login(email, Some(&fixture("record")), &fixture("old-request"), &mut Seeded(454)).unwrap();
        assert_eq!(new_reply, fixture("new-reply"));
        let code = login_finish(state, email, pass, &fixture("old-reply"), &mut rng).unwrap();
        assert_eq!(code.signing_key().public().as_slice(), fixture("public"));

        let (request, state) = login_start(pass, &mut rng).unwrap();
        let reply = server.login(email, Some(&fixture("record")), &request, &mut rng).unwrap();
        let code = login_finish(state, email, pass, &reply, &mut rng).unwrap();
        assert_eq!(code.signing_key().public().as_slice(), fixture("public"));

        let mut extra = fixture("record");
        extra.push(0);
        assert!(server.login(email, Some(&extra), &request, &mut rng).is_err());
        assert!(Server::record(&extra).is_err());
        assert!(Server::from_bytes(&setup[..setup.len() - 1]).is_none());
        assert!(Server::from_bytes(&[setup, vec![0]].concat()).is_none());
    }

    /// Set, then signed in with: the same secret both times; a wrong
    /// password, an unknown email or another server's key, no secret at
    /// all, and nothing on the server tells which.
    #[test]
    fn a_password_set_signs_in_and_a_wrong_one_does_not() {
        let mut rng = Seeded(31);
        let server = Server::generate(&mut rng);
        let server = Server::from_bytes(&server.to_bytes()).unwrap();
        let ann = id(" Ann@Example.com ");
        assert_eq!(ann, "ann@example.com");

        let (request, state) = register_start("correct horse", &mut rng).unwrap();
        let response = server.register(&ann, &request).unwrap();
        let (upload, set) = register_finish(state, &ann, "correct horse", &response, &mut rng).unwrap();
        let record = Server::record(&upload).unwrap();
        assert!(!record.windows(13).any(|w| w == b"correct horse"), "the password isn't in the record");

        let sign_in = |password: &str, email: &str, record: Option<&[u8]>, server: &Server, rng: &mut Seeded| {
            let (request, state) = login_start(password, rng).unwrap();
            let response = server.login(email, record, &request, rng).unwrap();
            login_finish(state, email, password, &response, rng)
        };
        let got = sign_in("correct horse", &ann, Some(&record), &server, &mut rng).unwrap();
        assert_eq!(got.signing_key().public(), set.signing_key().public(), "the same secret");
        assert_eq!(got.wrapping_key(), set.wrapping_key());
        assert_eq!(sign_in("wrong horse", &ann, Some(&record), &server, &mut rng).unwrap_err(), WRONG);
        assert_eq!(sign_in("correct horse", "bob@example.com", None, &server, &mut rng).unwrap_err(), WRONG, "no such email: the same");
        let other = Server::generate(&mut rng);
        assert!(sign_in("correct horse", &ann, Some(&record), &other, &mut rng).is_err(), "another server's key");
    }

    /// What the stretch made of sixteen zero bytes when its parameters
    /// were chosen.
    const PINNED: [u8; 16] = [195, 175, 175, 68, 143, 157, 80, 240, 185, 41, 240, 153, 84, 127, 172, 48];

    /// The stretch is Argon2id at the parameters pinned, not the crate's
    /// defaults: one input always gives the output it gave when they were
    /// chosen, so a password set once signs in after any upgrade.
    #[test]
    fn the_stretch_is_pinned() {
        let Stretch(a) = Stretch::default();
        let p = a.params();
        assert_eq!((p.m_cost(), p.t_cost(), p.p_cost()), (65536, 3, 1));
        let out = Stretch::default().hash(opaque_ke::hybrid_array::ArrayN::<u8, 16>::default()).unwrap();
        assert_eq!(out.as_slice(), &PINNED[..]);
    }
}
