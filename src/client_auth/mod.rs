//! The device's client certificate, for mutual TLS.
//!
//! NervesHub accepts a device that presents a certificate it can trace to a
//! CA the organization registered, or one it has been told about directly. The
//! certificate says who the device is, in its common name, and proving
//! possession of the matching private key is the authentication. Nothing else
//! is sent: no key, no secret, no signature header.
//!
//! The two halves come from wherever the device keeps them:
//!
//! ```toml
//! [identity]
//! certificate = "/data/nerves-hub/device-cert.pem"
//! private_key = "/data/nerves-hub/device-key.pem"
//! ```
//!
//! or, with the key in an HSM, as PKCS #11 URIs:
//!
//! ```toml
//! [identity]
//! certificate = "pkcs11:token=device;object=nerves-hub"
//! private_key = "pkcs11:token=device;object=nerves-hub"
//!
//! [identity.pkcs11]
//! module = "/usr/lib/libtpm2_pkcs11.so"
//! pin_file = "/data/nerves-hub/pin"
//! ```
//!
//! Either may be either. A certificate is public, so a file for it beside a
//! key in a token is as good as any other arrangement, and usually easier to
//! provision.
//!
//! A key in a file is only as private as the file. One in an HSM cannot be
//! copied off the device by anything that gets in, which is the reason to want
//! one: a stolen shared secret or key file is a device someone else can be, and
//! a stolen PIN is only that for as long as they are still on the device.

mod der;
#[cfg(feature = "pkcs11")]
mod pkcs11;
pub mod uri;

use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::{CertifiedKey, SigningKey};

use crate::config::{Identity, Pkcs11Config};
use crate::error::Error;

/// A certificate chain and the means to sign with its key.
#[derive(Debug, Clone)]
pub struct ClientIdentity {
    certified: Arc<CertifiedKey>,
    common_name: String,
}

impl ClientIdentity {
    /// Load what `[identity]` describes, if it describes a certificate.
    ///
    /// `Ok(None)` for a shared secret. Everything that can be wrong with a
    /// certificate identity is an error from here, at startup: a missing file,
    /// a token that is not there, a PIN it will not take. The alternative is a
    /// device that starts and then fails every connection with a TLS alert.
    pub fn load(identity: &Identity) -> Result<Option<Self>, Error> {
        let Identity::Certificate {
            certificate,
            private_key,
            pkcs11,
        } = identity
        else {
            return Ok(None);
        };

        let chain = certificates(certificate, pkcs11)?;
        let key = signing_key(private_key, pkcs11)?;

        // The setting as it may be printed. A `pkcs11:` URI can carry the PIN,
        // and an error from here goes to the log.
        let certificate = crate::config::without_pin(certificate);

        let leaf = chain
            .first()
            .ok_or_else(|| Error::Identity(format!("{certificate} holds no certificate")))?;

        // The identifier NervesHub will know this device by. Read from the
        // certificate so that it cannot be configured to something else.
        let common_name = der::common_name(leaf).ok_or_else(|| {
            Error::Identity(format!(
                "the certificate in {certificate} has no common name, and NervesHub takes \
                 the device identifier from it"
            ))
        })?;

        let certified = CertifiedKey::new(chain, key);

        // A key that does not belong to the certificate fails every handshake
        // with an alert that says nothing useful. Checked here for a key in a
        // file; a token does not hand over enough to check, and is trusted to
        // hold what it was asked for.
        match certified.keys_match() {
            Ok(()) | Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => {}
            Err(e) => {
                return Err(Error::Identity(format!(
                    "the private key does not match the certificate: {e}"
                )))
            }
        }

        Ok(Some(Self {
            certified: Arc::new(certified),
            common_name,
        }))
    }

    /// The certificate's common name, which is the device identifier.
    pub fn common_name(&self) -> &str {
        &self.common_name
    }

    /// What rustls needs to answer a certificate request.
    pub fn resolver(&self) -> Arc<dyn rustls::client::ResolvesClientCert> {
        Arc::new(rustls::sign::SingleCertAndKey::from(Arc::clone(
            &self.certified,
        )))
    }
}

/// The certificate chain, leaf first.
fn certificates(
    source: &str,
    pkcs11: &Pkcs11Config,
) -> Result<Vec<CertificateDer<'static>>, Error> {
    if uri::is_uri(source) {
        return token_certificate(source, pkcs11).map(|certificate| vec![certificate]);
    }

    // A path by here, so there is no PIN in it to keep out of the message.
    let refuse = |why: String| Error::Identity(format!("certificate {source}: {why}"));

    let pem = std::fs::read(source).map_err(|e| refuse(e.to_string()))?;

    let chain = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| refuse(e.to_string()))?;

    if chain.is_empty() {
        return Err(refuse("no PEM certificate in the file".into()));
    }

    Ok(chain)
}

fn signing_key(source: &str, pkcs11: &Pkcs11Config) -> Result<Arc<dyn SigningKey>, Error> {
    if uri::is_uri(source) {
        return token_key(source, pkcs11);
    }

    let refuse = |why: String| Error::Identity(format!("private key {source}: {why}"));

    warn_if_exposed(Path::new(source));

    let key = PrivateKeyDer::from_pem_file(source).map_err(|e| refuse(e.to_string()))?;

    rustls::crypto::ring::default_provider()
        .key_provider
        .load_private_key(key)
        .map_err(|e| refuse(e.to_string()))
}

/// Say so when a key file can be read by more than its owner.
fn warn_if_exposed(path: &Path) {
    warn_if_readable_by_others(path, "private key");
}

/// Say so when a secret on disk can be read by more than its owner.
///
/// A warning and not a refusal, for the reason the config file gets one: a
/// device that stops connecting over a file mode is worse off than one that
/// has been told. The group is included here, where it is not for the config,
/// because nothing but the agent has a reason to read these.
pub(crate) fn warn_if_readable_by_others(path: &Path, what: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let Ok(metadata) = std::fs::metadata(path) else {
            return;
        };

        if metadata.permissions().mode() & 0o077 != 0 {
            log::warn!(
                "{} is this device's {what} and is readable by more than its owner \
                 (mode {:o}); make it 0600",
                path.display(),
                metadata.permissions().mode() & 0o777
            );
        }
    }

    #[cfg(not(unix))]
    let _ = (path, what);
}

#[cfg(feature = "pkcs11")]
fn token_certificate(
    source: &str,
    config: &Pkcs11Config,
) -> Result<CertificateDer<'static>, Error> {
    pkcs11::certificate(&uri::Uri::parse(source)?, config)
}

#[cfg(feature = "pkcs11")]
fn token_key(source: &str, config: &Pkcs11Config) -> Result<Arc<dyn SigningKey>, Error> {
    pkcs11::signing_key(&uri::Uri::parse(source)?, config)
}

#[cfg(not(feature = "pkcs11"))]
fn token_certificate(source: &str, _: &Pkcs11Config) -> Result<CertificateDer<'static>, Error> {
    Err(not_built(source))
}

#[cfg(not(feature = "pkcs11"))]
fn token_key(source: &str, _: &Pkcs11Config) -> Result<Arc<dyn SigningKey>, Error> {
    Err(not_built(source))
}

/// The URI is still parsed, so a mistake in it is reported as one and not
/// hidden behind the missing feature.
#[cfg(not(feature = "pkcs11"))]
fn not_built(source: &str) -> Error {
    match uri::Uri::parse(source) {
        Err(e) => e,
        Ok(_) => Error::Identity(
            "a pkcs11: uri is configured, but this binary was built without the `pkcs11` \
             feature"
                .into(),
        ),
    }
}
