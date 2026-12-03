//! A private key that stays in an HSM.
//!
//! The device's PKCS #11 module is loaded at run time and asked to sign; the
//! key never enters this process. That is the point of the hardware, and it is
//! also why this is a `SigningKey` and not a key file: rustls hands over the
//! handshake transcript and takes back a signature, and what happens between
//! is the token's business.
//!
//! # What is asked of the token
//!
//! The raw mechanisms, `CKM_ECDSA`, `CKM_RSA_PKCS` and `CKM_RSA_PKCS_PSS`,
//! with the hash computed here. Every token that can sign at all has those. The
//! combined ones (`CKM_ECDSA_SHA256` and friends) are optional, and a TPM or a
//! secure element is exactly where they tend to be missing.
//!
//! # One session, kept
//!
//! Logging in is per token, not per session, and a login costs a round trip to
//! hardware that may be on a slow bus. So one session is opened at startup and
//! kept for the life of the process. If a signature fails, the session is
//! opened again and the signature tried once more: a token that was reset, or
//! unplugged and put back, invalidates the session and nothing else.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use cryptoki::context::{CInitializeArgs, CInitializeFlags, Pkcs11};
use cryptoki::error::{Error as P11Error, RvError};
use cryptoki::mechanism::rsa::{PkcsMgfType, PkcsPssParams};
use cryptoki::mechanism::{Mechanism, MechanismType};
use cryptoki::object::{Attribute, AttributeType, KeyType, ObjectClass, ObjectHandle};
use cryptoki::session::{Session, UserType};
use cryptoki::slot::Slot;
use cryptoki::types::AuthPin;
use rustls::pki_types::CertificateDer;
use rustls::sign::{Signer, SigningKey};
use rustls::{SignatureAlgorithm, SignatureScheme};
use sha2::Digest;

use super::der;
use super::uri::Uri;
use crate::config::Pkcs11Config;
use crate::error::Error;

/// Where p11-kit's proxy module is installed, on the distributions that have
/// it. It presents every module the system is configured with as one, so it is
/// the right thing to load when the configuration names none.
const PROXY_MODULES: &[&str] = &[
    "/usr/lib/pkcs11/p11-kit-proxy.so",
    "/usr/lib64/pkcs11/p11-kit-proxy.so",
    "/usr/lib/p11-kit-proxy.so",
    "/usr/lib64/p11-kit-proxy.so",
    "/usr/lib/aarch64-linux-gnu/p11-kit-proxy.so",
    "/usr/lib/arm-linux-gnueabihf/p11-kit-proxy.so",
    "/usr/lib/x86_64-linux-gnu/p11-kit-proxy.so",
    "/usr/lib/riscv64-linux-gnu/p11-kit-proxy.so",
];

fn refuse(why: impl std::fmt::Display) -> Error {
    Error::Identity(format!("pkcs11: {why}"))
}

/// The module to load: the URI's, else the config's, else p11-kit's proxy.
fn module_path(uri: &Uri, config: &Pkcs11Config) -> Result<PathBuf, Error> {
    if let Some(path) = uri.module_path.as_ref().or(config.module.as_ref()) {
        return Ok(path.clone());
    }

    PROXY_MODULES
        .iter()
        .map(Path::new)
        .find(|path| path.exists())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            refuse(
                "no module configured and p11-kit-proxy.so was not found; set \
                 [identity.pkcs11] module to the device's PKCS #11 library",
            )
        })
}

/// The user PIN: the URI's, else the config's. `None` for a token that needs
/// no login, or one whose keys are not private objects.
fn pin(uri: &Uri, config: &Pkcs11Config) -> Result<Option<AuthPin>, Error> {
    Ok(pin_text(uri, config)?.map(AuthPin::from))
}

fn pin_text(uri: &Uri, config: &Pkcs11Config) -> Result<Option<String>, Error> {
    let read = |path: &Path| {
        // With the key in the token, this is the one secret left on disk.
        super::warn_if_readable_by_others(path, "HSM PIN");

        std::fs::read_to_string(path)
            .map(|pin| pin.trim_end_matches(['\n', '\r']).to_string())
            .map_err(|e| refuse(format!("reading the PIN from {}: {e}", path.display())))
    };

    if let Some(pin) = &uri.pin_value {
        Ok(Some(pin.clone()))
    } else if let Some(path) = &uri.pin_source {
        read(path).map(Some)
    } else if let Some(pin) = &config.pin {
        Ok(Some(pin.clone()))
    } else if let Some(path) = &config.pin_file {
        read(path).map(Some)
    } else {
        Ok(None)
    }
}

/// The modules this process has loaded.
///
/// `C_Initialize` may be called once per module per process, and the
/// certificate and the key are usually two URIs naming the same one.
fn load(path: &Path) -> Result<Pkcs11, Error> {
    static LOADED: OnceLock<Mutex<HashMap<PathBuf, Pkcs11>>> = OnceLock::new();

    let mut loaded = LOADED
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| refuse("the module table was poisoned"))?;

    if let Some(module) = loaded.get(path) {
        return Ok(module.clone());
    }

    let module =
        Pkcs11::new(path).map_err(|e| refuse(format!("loading {}: {e}", path.display())))?;

    match module.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK)) {
        Ok(()) => {}
        // Something else in the process got there first, which is fine.
        Err(P11Error::Pkcs11(RvError::CryptokiAlreadyInitialized, _)) => {}
        Err(e) => return Err(refuse(format!("initializing {}: {e}", path.display()))),
    }

    log::info!("pkcs11: loaded {}", path.display());
    loaded.insert(path.to_path_buf(), module.clone());

    Ok(module)
}

/// The one slot whose token the URI describes.
fn find_slot(module: &Pkcs11, uri: &Uri) -> Result<Slot, Error> {
    let slots = module
        .get_slots_with_initialized_token()
        .map_err(|e| refuse(format!("listing tokens: {e}")))?;

    let mut matching = Vec::new();
    let mut seen = Vec::new();

    for slot in slots {
        let Ok(info) = module.get_token_info(slot) else {
            continue;
        };

        seen.push(format!("{:?}", info.label()));

        let wanted = uri.slot_id.is_none_or(|id| id == slot.id())
            && uri
                .token
                .as_deref()
                .is_none_or(|label| label == info.label())
            && uri
                .serial
                .as_deref()
                .is_none_or(|serial| serial == info.serial_number());

        if wanted {
            matching.push(slot);
        }
    }

    match matching.as_slice() {
        [slot] => Ok(*slot),
        [] => Err(refuse(format!(
            "no token matches {uri:?}; the module has {}",
            if seen.is_empty() {
                "no initialized tokens".to_string()
            } else {
                seen.join(", ")
            }
        ))),
        // Picking one would mean signing with whichever enumerated first,
        // which changes with what is plugged in.
        _ => Err(refuse(format!(
            "{} tokens match {uri:?}; add token=, serial= or slot-id= to choose one",
            matching.len()
        ))),
    }
}

/// A logged-in session on the token.
fn open_session(module: &Pkcs11, slot: Slot, pin: Option<&AuthPin>) -> Result<Session, Error> {
    let session = module
        .open_ro_session(slot)
        .map_err(|e| refuse(format!("opening a session: {e}")))?;

    if let Some(pin) = pin {
        match session.login(UserType::User, Some(pin)) {
            Ok(()) => {}
            // Login is per token. Another session already did it.
            Err(P11Error::Pkcs11(RvError::UserAlreadyLoggedIn, _)) => {}
            Err(e) => return Err(refuse(format!("logging in to the token: {e}"))),
        }
    }

    Ok(session)
}

/// The one object of `class` the URI describes.
fn find_object(session: &Session, uri: &Uri, class: ObjectClass) -> Result<ObjectHandle, Error> {
    let mut template = vec![Attribute::Class(class)];

    if let Some(label) = &uri.object {
        template.push(Attribute::Label(label.clone().into_bytes()));
    }

    if let Some(id) = &uri.id {
        template.push(Attribute::Id(id.clone()));
    }

    let what = if class == ObjectClass::CERTIFICATE {
        "certificate"
    } else {
        "private key"
    };

    let found = session
        .find_objects(&template)
        .map_err(|e| refuse(format!("looking for the {what}: {e}")))?;

    match found.as_slice() {
        [object] => Ok(*object),
        [] => Err(refuse(format!(
            "no {what} matches {uri:?}{}",
            if class == ObjectClass::PRIVATE_KEY {
                "; a private key is only visible after login, so check the PIN as well"
            } else {
                ""
            }
        ))),
        _ => Err(refuse(format!(
            "{} {what}s match {uri:?}; add object= or id= to choose one",
            found.len()
        ))),
    }
}

/// A certificate held on the token.
pub fn certificate(uri: &Uri, config: &Pkcs11Config) -> Result<CertificateDer<'static>, Error> {
    let module = load(&module_path(uri, config)?)?;
    let slot = find_slot(&module, uri)?;

    // Certificates are public objects on nearly every token, so this does not
    // need the PIN. It is given anyway when there is one, for the tokens that
    // mark theirs private.
    let session = open_session(&module, slot, pin(uri, config)?.as_ref())?;
    let object = find_object(&session, uri, ObjectClass::CERTIFICATE)?;

    let attributes = session
        .get_attributes(object, &[AttributeType::Value])
        .map_err(|e| refuse(format!("reading the certificate: {e}")))?;

    attributes
        .into_iter()
        .find_map(|attribute| match attribute {
            Attribute::Value(der) if !der.is_empty() => Some(CertificateDer::from(der)),
            _ => None,
        })
        .ok_or_else(|| refuse("the certificate object has no value"))
}

/// A private key held on the token, as something rustls can sign with.
pub fn signing_key(uri: &Uri, config: &Pkcs11Config) -> Result<Arc<dyn SigningKey>, Error> {
    let module = load(&module_path(uri, config)?)?;
    let slot = find_slot(&module, uri)?;
    let pin = pin(uri, config)?;

    let session = open_session(&module, slot, pin.as_ref())?;
    let key = find_object(&session, uri, ObjectClass::PRIVATE_KEY)?;
    let kind = key_kind(&session, key)?;

    log::info!("pkcs11: using a {kind:?} private key on slot {slot}");

    Ok(Arc::new(TokenKey {
        token: Arc::new(Token {
            module,
            slot,
            pin,
            uri: uri.clone(),
            session: Mutex::new((session, key)),
        }),
        kind,
    }))
}

/// What kind of key it is, which decides what it can be asked to sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Rsa,
    P256,
    P384,
}

/// `prime256v1` and `secp384r1`, as the bodies of their object identifiers.
const P256_OID: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const P384_OID: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];

fn key_kind(session: &Session, key: ObjectHandle) -> Result<KeyKind, Error> {
    let attributes = session
        .get_attributes(key, &[AttributeType::KeyType, AttributeType::EcParams])
        .map_err(|e| refuse(format!("reading the key's type: {e}")))?;

    let mut key_type = None;
    let mut curve = None;

    for attribute in attributes {
        match attribute {
            Attribute::KeyType(found) => key_type = Some(found),
            Attribute::EcParams(found) => curve = Some(found),
            _ => {}
        }
    }

    match key_type {
        Some(KeyType::RSA) => Ok(KeyKind::Rsa),
        Some(KeyType::EC) => {
            let curve = curve.unwrap_or_default();

            match der::object_identifier(&curve) {
                Some(P256_OID) => Ok(KeyKind::P256),
                Some(P384_OID) => Ok(KeyKind::P384),
                _ => Err(refuse(
                    "the key is on a curve TLS does not use here; P-256 and P-384 are supported",
                )),
            }
        }
        Some(other) => Err(refuse(format!(
            "{other} keys are not supported; use RSA, P-256 or P-384"
        ))),
        None => Err(refuse("the key does not say what type it is")),
    }
}

/// The token, and the session on it.
struct Token {
    module: Pkcs11,
    /// Where the token was at startup, for the log. A new session looks it
    /// up again.
    slot: Slot,
    pin: Option<AuthPin>,
    uri: Uri,
    /// A `Session` is `Send` and not `Sync`, and a handshake signs from
    /// whichever thread the runtime put it on. The key handle lives with the
    /// session because it is only good for as long as the session is.
    session: Mutex<(Session, ObjectHandle)>,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("slot", &self.slot.id())
            .field("uri", &self.uri)
            .finish()
    }
}

impl Token {
    fn sign(&self, mechanism: &Mechanism, data: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let mut held = self
            .session
            .lock()
            .map_err(|_| rustls::Error::General("pkcs11: the session was poisoned".into()))?;

        let first = match held.0.sign(mechanism, held.1, data) {
            Ok(signature) => return Ok(signature),
            Err(e) => e,
        };

        // Once more, on a fresh session. A token that was reset or replugged
        // invalidates the session and its handles and nothing else, and the
        // alternative is an agent that cannot reconnect until it is restarted.
        log::warn!("pkcs11: signing failed ({first}); opening a new session");

        // The slot is looked for again, not remembered. A token that was
        // unplugged and put back often comes back on a different one.
        let reopened = find_slot(&self.module, &self.uri)
            .and_then(|slot| open_session(&self.module, slot, self.pin.as_ref()))
            .and_then(|session| {
                let key = find_object(&session, &self.uri, ObjectClass::PRIVATE_KEY)?;
                Ok((session, key))
            })
            .map_err(|e| rustls::Error::General(format!("{e}, after signing failed: {first}")))?;

        *held = reopened;

        held.0
            .sign(mechanism, held.1, data)
            .map_err(|e| rustls::Error::General(format!("pkcs11: signing: {e}")))
    }
}

#[derive(Debug)]
struct TokenKey {
    token: Arc<Token>,
    kind: KeyKind,
}

impl SigningKey for TokenKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        // In order of preference. PSS first for RSA: TLS 1.3 accepts nothing
        // else, and a server that offers both prefers it.
        let able: &[SignatureScheme] = match self.kind {
            KeyKind::P256 => &[SignatureScheme::ECDSA_NISTP256_SHA256],
            KeyKind::P384 => &[SignatureScheme::ECDSA_NISTP384_SHA384],
            KeyKind::Rsa => &[
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::RSA_PSS_SHA384,
                SignatureScheme::RSA_PSS_SHA512,
                SignatureScheme::RSA_PKCS1_SHA256,
                SignatureScheme::RSA_PKCS1_SHA384,
                SignatureScheme::RSA_PKCS1_SHA512,
            ],
        };

        let scheme = *able.iter().find(|scheme| offered.contains(scheme))?;

        Some(Box::new(TokenSigner {
            token: Arc::clone(&self.token),
            scheme,
        }))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        match self.kind {
            KeyKind::Rsa => SignatureAlgorithm::RSA,
            KeyKind::P256 | KeyKind::P384 => SignatureAlgorithm::ECDSA,
        }
    }
}

#[derive(Debug)]
struct TokenSigner {
    token: Arc<Token>,
    scheme: SignatureScheme,
}

/// A hash, by the names PKCS #11 and PKCS #1 each give it.
struct Hash {
    digest: Vec<u8>,
    mechanism: MechanismType,
    mgf: PkcsMgfType,
    /// The DER that goes in front of the digest in a PKCS #1 v1.5 signature:
    /// `DigestInfo` up to the digest itself. RFC 8017, section 9.2.
    digest_info: &'static [u8],
}

fn sha256(message: &[u8]) -> Hash {
    Hash {
        digest: sha2::Sha256::digest(message).to_vec(),
        mechanism: MechanismType::SHA256,
        mgf: PkcsMgfType::MGF1_SHA256,
        digest_info: &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ],
    }
}

fn sha384(message: &[u8]) -> Hash {
    Hash {
        digest: sha2::Sha384::digest(message).to_vec(),
        mechanism: MechanismType::SHA384,
        mgf: PkcsMgfType::MGF1_SHA384,
        digest_info: &[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x02, 0x05, 0x00, 0x04, 0x30,
        ],
    }
}

fn sha512(message: &[u8]) -> Hash {
    Hash {
        digest: sha2::Sha512::digest(message).to_vec(),
        mechanism: MechanismType::SHA512,
        mgf: PkcsMgfType::MGF1_SHA512,
        digest_info: &[
            0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x03, 0x05, 0x00, 0x04, 0x40,
        ],
    }
}

impl Signer for TokenSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        use SignatureScheme as S;

        let hash = match self.scheme {
            S::ECDSA_NISTP256_SHA256 | S::RSA_PSS_SHA256 | S::RSA_PKCS1_SHA256 => sha256(message),
            S::ECDSA_NISTP384_SHA384 | S::RSA_PSS_SHA384 | S::RSA_PKCS1_SHA384 => sha384(message),
            S::RSA_PSS_SHA512 | S::RSA_PKCS1_SHA512 => sha512(message),
            other => {
                return Err(rustls::Error::General(format!(
                    "pkcs11: asked to sign with {other:?}, which was never offered"
                )))
            }
        };

        match self.scheme {
            S::ECDSA_NISTP256_SHA256 | S::ECDSA_NISTP384_SHA384 => {
                let raw = self.token.sign(&Mechanism::Ecdsa, &hash.digest)?;

                // The token gives r and s end to end; TLS wants them as DER.
                der::ecdsa_signature(&raw).ok_or_else(|| {
                    rustls::Error::General(format!(
                        "pkcs11: the token returned a {} byte ECDSA signature",
                        raw.len()
                    ))
                })
            }

            S::RSA_PSS_SHA256 | S::RSA_PSS_SHA384 | S::RSA_PSS_SHA512 => {
                // TLS fixes the salt at the length of the hash. Converted
                // with a check, because the width of `CK_ULONG` depends on
                // the target: 32 bits on a 32-bit device.
                let salt = cryptoki::types::Ulong::try_from(hash.digest.len())
                    .map_err(|e| rustls::Error::General(format!("pkcs11: salt length: {e}")))?;

                let parameters = PkcsPssParams {
                    hash_alg: hash.mechanism,
                    mgf: hash.mgf,
                    s_len: salt,
                };

                self.token
                    .sign(&Mechanism::RsaPkcsPss(parameters), &hash.digest)
            }

            _ => {
                let mut encoded = hash.digest_info.to_vec();
                encoded.extend_from_slice(&hash.digest);

                self.token.sign(&Mechanism::RsaPkcs, &encoded)
            }
        }
    }

    fn scheme(&self) -> SignatureScheme {
        self.scheme
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The prefixes are typed in from the RFC, and each ends with the length
    /// of the digest that follows it. A wrong one produces a signature the
    /// server rejects with nothing to go on.
    #[test]
    fn each_digest_info_is_for_its_own_hash() {
        for hash in [sha256(b"x"), sha384(b"x"), sha512(b"x")] {
            let prefix = hash.digest_info;

            assert_eq!(*prefix.last().unwrap() as usize, hash.digest.len());
            assert_eq!(prefix[1] as usize, prefix.len() - 2 + hash.digest.len());
        }
    }

    #[test]
    fn the_uri_wins_over_the_config() {
        let config = Pkcs11Config {
            module: Some("/config.so".into()),
            pin: Some("from-config".into()),
            pin_file: None,
        };

        let uri = Uri::parse("pkcs11:?module-path=/uri.so&pin-value=from-uri").unwrap();
        assert_eq!(
            module_path(&uri, &config).unwrap(),
            PathBuf::from("/uri.so")
        );

        let bare = Uri::parse("pkcs11:object=k").unwrap();
        assert_eq!(
            module_path(&bare, &config).unwrap(),
            PathBuf::from("/config.so")
        );

        assert_eq!(
            pin_text(&uri, &config).unwrap().as_deref(),
            Some("from-uri")
        );
        assert_eq!(
            pin_text(&bare, &config).unwrap().as_deref(),
            Some("from-config")
        );
        assert_eq!(pin_text(&bare, &Pkcs11Config::default()).unwrap(), None);
    }

    #[test]
    fn a_pin_file_loses_its_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pin");
        std::fs::write(&path, "1234\n").unwrap();

        let config = Pkcs11Config {
            module: None,
            pin: None,
            pin_file: Some(path),
        };

        assert_eq!(
            pin_text(&Uri::default(), &config).unwrap().as_deref(),
            Some("1234")
        );
    }
}
