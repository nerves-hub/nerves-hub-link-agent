//! PKCS #11 URIs, RFC 7512.
//!
//! ```text
//! pkcs11:token=NervesHub;object=device;type=private?module-path=/usr/lib/softhsm/libsofthsm2.so&pin-source=/data/pin
//! ```
//!
//! The form every other PKCS #11 consumer on a device takes (OpenSSL's
//! provider, GnuTLS, `p11tool`, wpa_supplicant), so the string that works there
//! works here. Parsed whether or not the `pkcs11` feature is built, so that a
//! build without it can say so instead of treating the URI as a file name.

use std::path::PathBuf;

use crate::error::Error;

pub const SCHEME: &str = "pkcs11:";

/// Whether a configured value is a PKCS #11 URI and not a file.
pub fn is_uri(value: &str) -> bool {
    value
        .get(..SCHEME.len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(SCHEME))
}

/// What a URI says about where an object is and how to reach it.
///
/// Every field is optional in the URI. What is left out matches anything, and
/// more than one match is an error when the object is looked up.
#[derive(Clone, Default, PartialEq)]
pub struct Uri {
    /// `token`: the token's label.
    pub token: Option<String>,
    /// `serial`: the token's serial number.
    pub serial: Option<String>,
    /// `slot-id`.
    pub slot_id: Option<u64>,
    /// `object`: the object's `CKA_LABEL`.
    pub object: Option<String>,
    /// `id`: the object's `CKA_ID`, which is bytes and not text.
    pub id: Option<Vec<u8>>,
    /// `type`: `private`, `cert`, `public`. Only checked for sense; what is
    /// looked for is decided by which setting the URI was given in.
    pub kind: Option<String>,
    /// `module-path`: the PKCS #11 module to load.
    pub module_path: Option<PathBuf>,
    /// `pin-value`: the user PIN, in the URI itself.
    pub pin_value: Option<String>,
    /// `pin-source`: a file holding the PIN.
    pub pin_source: Option<PathBuf>,
}

/// Without the PIN. A URI is the kind of thing that ends up in an error.
impl std::fmt::Debug for Uri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uri")
            .field("token", &self.token)
            .field("serial", &self.serial)
            .field("slot_id", &self.slot_id)
            .field("object", &self.object)
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("module_path", &self.module_path)
            .field("pin_value", &self.pin_value.as_ref().map(|_| "[redacted]"))
            .field("pin_source", &self.pin_source)
            .finish()
    }
}

impl Uri {
    pub fn parse(uri: &str) -> Result<Self, Error> {
        let refuse = |why: String| Error::Identity(format!("pkcs11 uri: {why}"));

        if !is_uri(uri) {
            return Err(refuse("does not start with pkcs11:".into()));
        }

        let rest = &uri[SCHEME.len()..];
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));

        let mut parsed = Uri::default();

        for attribute in path.split(';').filter(|part| !part.is_empty()) {
            let (name, value) = attribute
                .split_once('=')
                .ok_or_else(|| refuse(format!("{attribute:?} has no value")))?;

            let bytes = percent_decode(value)
                .ok_or_else(|| refuse(format!("{name} has a malformed percent-escape")))?;

            let text = || {
                String::from_utf8(bytes.clone()).map_err(|_| refuse(format!("{name} is not UTF-8")))
            };

            match name {
                "token" => parsed.token = Some(text()?),
                "serial" => parsed.serial = Some(text()?),
                "object" => parsed.object = Some(text()?),
                "type" => parsed.kind = Some(text()?),
                "id" => parsed.id = Some(bytes),
                "slot-id" => {
                    parsed.slot_id = Some(
                        text()?
                            .parse()
                            .map_err(|_| refuse("slot-id is not a number".into()))?,
                    )
                }
                // Describing the library or the slot, which are accepted and
                // not matched on: a URI copied from `p11tool --list-tokens`
                // carries several, and refusing it for that would be unkind.
                "manufacturer"
                | "model"
                | "library-manufacturer"
                | "library-description"
                | "library-version"
                | "slot-description"
                | "slot-manufacturer" => {}
                other => return Err(refuse(format!("unknown attribute {other:?}"))),
            }
        }

        for attribute in query.split('&').filter(|part| !part.is_empty()) {
            let (name, value) = attribute
                .split_once('=')
                .ok_or_else(|| refuse(format!("{attribute:?} has no value")))?;

            let bytes = percent_decode(value)
                .ok_or_else(|| refuse(format!("{name} has a malformed percent-escape")))?;

            let text =
                String::from_utf8(bytes).map_err(|_| refuse(format!("{name} is not UTF-8")))?;

            match name {
                "module-path" => parsed.module_path = Some(PathBuf::from(text)),
                "pin-value" => parsed.pin_value = Some(text),
                "pin-source" => {
                    // RFC 7512 allows a `file:` URI here and most tools take a
                    // bare path. Anything else (`|command`, another scheme)
                    // is not something to guess at.
                    let path = text.strip_prefix("file:").unwrap_or(&text);

                    if path.is_empty() || !path.starts_with('/') {
                        return Err(refuse(
                            "pin-source must be an absolute path or a file: uri".into(),
                        ));
                    }

                    parsed.pin_source = Some(PathBuf::from(path.trim_start_matches("//")));
                }
                // `module-name` needs a search of the system's module
                // directories, which is p11-kit's job. Say so, rather than
                // ignore it and load something else.
                "module-name" => return Err(refuse(
                    "module-name is not supported; give module-path, or [identity.pkcs11] module"
                        .into(),
                )),
                other => return Err(refuse(format!("unknown query attribute {other:?}"))),
            }
        }

        Ok(parsed)
    }
}

/// `%41` to `A`. `None` for an escape that is cut short or is not hex.
fn percent_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;

    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = value.get(at + 1..at + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }

    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_uri_is_taken_apart() {
        let uri = Uri::parse(
            "pkcs11:token=Nerves%20Hub;object=device-key;id=%01%ab;type=private;slot-id=3\
             ?module-path=/usr/lib/softhsm/libsofthsm2.so&pin-value=12%3434",
        )
        .unwrap();

        assert_eq!(uri.token.as_deref(), Some("Nerves Hub"));
        assert_eq!(uri.object.as_deref(), Some("device-key"));
        assert_eq!(uri.id.as_deref(), Some(&[0x01, 0xab][..]));
        assert_eq!(uri.kind.as_deref(), Some("private"));
        assert_eq!(uri.slot_id, Some(3));
        assert_eq!(
            uri.module_path.as_deref(),
            Some(std::path::Path::new("/usr/lib/softhsm/libsofthsm2.so"))
        );
        assert_eq!(uri.pin_value.as_deref(), Some("12434"));
    }

    #[test]
    fn the_shortest_uri_matches_anything() {
        assert_eq!(Uri::parse("pkcs11:").unwrap(), Uri::default());
        assert_eq!(
            Uri::parse("PKCS11:object=k").unwrap().object.as_deref(),
            Some("k")
        );
    }

    #[test]
    fn a_pin_source_is_a_file() {
        let path = |uri: &str| Uri::parse(uri).unwrap().pin_source.unwrap();

        assert_eq!(
            path("pkcs11:?pin-source=/data/pin"),
            PathBuf::from("/data/pin")
        );
        assert_eq!(
            path("pkcs11:?pin-source=file:/data/pin"),
            PathBuf::from("/data/pin")
        );
        assert_eq!(
            path("pkcs11:?pin-source=file:///data/pin"),
            PathBuf::from("/data/pin")
        );

        assert!(Uri::parse("pkcs11:?pin-source=%7Ccat%20/data/pin").is_err());
        assert!(Uri::parse("pkcs11:?pin-source=relative").is_err());
    }

    #[test]
    fn what_is_not_understood_is_refused() {
        for uri in [
            "file:/etc/key.pem",
            "pkcs11:object",
            "pkcs11:object=%4",
            "pkcs11:object=%zz",
            "pkcs11:colour=blue",
            "pkcs11:slot-id=first",
            "pkcs11:?module-name=softhsm2",
            "pkcs11:?pin=1234",
        ] {
            assert!(Uri::parse(uri).is_err(), "{uri} was accepted");
        }
    }

    /// A URI is quoted in errors, and errors are logged and shipped.
    #[test]
    fn the_pin_is_not_in_debug_output() {
        let uri = Uri::parse("pkcs11:object=k?pin-value=hunter2").unwrap();
        let printed = format!("{uri:?}");

        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("[redacted]"), "{printed}");
    }

    #[test]
    fn a_path_is_not_a_uri() {
        assert!(!is_uri("/data/pkcs11:key.pem"));
        assert!(!is_uri("pkcs"));
        assert!(is_uri("pkcs11:object=k"));
    }
}
