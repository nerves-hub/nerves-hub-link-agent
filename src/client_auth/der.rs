//! Just enough DER for two jobs: reading the common name out of a
//! certificate, and writing an ECDSA signature the way TLS wants it.
//!
//! Not a general parser. An X.509 library would do the first and bring a
//! dependency tree several times the size of the agent's with it; the second
//! is twenty lines.

/// One DER element: its tag, and the bytes of its value.
#[derive(Debug, Clone, Copy)]
struct Element<'a> {
    tag: u8,
    value: &'a [u8],
}

/// Read the element at the start of `input`, returning it and what follows.
fn element(input: &[u8]) -> Option<(Element<'_>, &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;

    let (length, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        // Long form: the low bits say how many length bytes follow. More than
        // four would be a certificate over 4 GiB.
        let count = (first & 0x7f) as usize;

        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }

        let length = rest[..count]
            .iter()
            .fold(0usize, |length, byte| (length << 8) | *byte as usize);

        (length, &rest[count..])
    };

    if rest.len() < length {
        return None;
    }

    Some((
        Element {
            tag,
            value: &rest[..length],
        },
        &rest[length..],
    ))
}

/// The elements inside a constructed value, in order.
fn children(mut input: &[u8]) -> Option<Vec<Element<'_>>> {
    let mut found = Vec::new();

    while !input.is_empty() {
        let (next, rest) = element(input)?;
        found.push(next);
        input = rest;
    }

    Some(found)
}

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
#[cfg(any(feature = "pkcs11", test))]
const INTEGER: u8 = 0x02;
const OBJECT_IDENTIFIER: u8 = 0x06;
/// `[0]`, constructed: the optional version at the front of a certificate.
const VERSION: u8 = 0xa0;

/// 2.5.4.3, `commonName`.
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

/// The subject's common name from a DER certificate.
///
/// `None` if the certificate cannot be read or has no common name. With more
/// than one, the last is returned, which is the most specific by the usual
/// ordering and what OpenSSL and Erlang's `public_key` report.
pub fn common_name(certificate: &[u8]) -> Option<String> {
    let (certificate, _) = element(certificate)?;
    let tbs = children(certificate.value)?.into_iter().next()?;

    // version [0] (optional), serial, signature algorithm, issuer, validity,
    // subject. Skipping the version when it is there leaves the subject as
    // the fifth field either way.
    let fields = children(tbs.value)?;
    let fields: Vec<_> = fields.iter().filter(|field| field.tag != VERSION).collect();
    let subject = fields.get(4).filter(|field| field.tag == SEQUENCE)?;

    let mut found = None;

    for set in children(subject.value)? {
        if set.tag != SET {
            continue;
        }

        for attribute in children(set.value)? {
            let parts = children(attribute.value)?;

            let (Some(kind), Some(value)) = (parts.first(), parts.get(1)) else {
                continue;
            };

            if kind.tag == OBJECT_IDENTIFIER && kind.value == COMMON_NAME {
                // UTF8String, PrintableString and IA5String are all read
                // correctly as UTF-8. The other string types are not used for
                // names by anything issued this century.
                found = std::str::from_utf8(value.value).ok().map(str::to_string);
            }
        }
    }

    found.filter(|name| !name.is_empty())
}

/// An ECDSA signature as TLS carries it: `SEQUENCE { INTEGER r, INTEGER s }`.
///
/// A PKCS #11 token returns the two numbers end to end, each padded to the
/// size of the curve.
#[cfg(any(feature = "pkcs11", test))]
pub fn ecdsa_signature(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.is_empty() || raw.len() % 2 != 0 {
        return None;
    }

    let (r, s) = raw.split_at(raw.len() / 2);

    let mut body = integer(r);
    body.extend(integer(s));

    let mut signature = vec![SEQUENCE];
    signature.extend(length(body.len()));
    signature.extend(body);

    Some(signature)
}

/// A positive big-endian number as a DER INTEGER.
#[cfg(any(feature = "pkcs11", test))]
fn integer(bytes: &[u8]) -> Vec<u8> {
    // Minimal: no leading zeros, except the one that keeps a number with its
    // top bit set from reading as negative.
    let start = bytes.iter().position(|byte| *byte != 0);
    let digits = start.map_or(&[0u8][..], |start| &bytes[start..]);

    let pad = digits[0] & 0x80 != 0;

    let mut encoded = vec![INTEGER];
    encoded.extend(length(digits.len() + usize::from(pad)));

    if pad {
        encoded.push(0);
    }

    encoded.extend_from_slice(digits);
    encoded
}

#[cfg(any(feature = "pkcs11", test))]
fn length(length: usize) -> Vec<u8> {
    if length < 0x80 {
        vec![length as u8]
    } else if length <= 0xff {
        vec![0x81, length as u8]
    } else {
        vec![0x82, (length >> 8) as u8, length as u8]
    }
}

/// The value of the OBJECT IDENTIFIER that `der` is, if it is one.
#[cfg(any(feature = "pkcs11", test))]
pub fn object_identifier(der: &[u8]) -> Option<&[u8]> {
    let (oid, rest) = element(der)?;

    (oid.tag == OBJECT_IDENTIFIER && rest.is_empty()).then_some(oid.value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_signature_is_two_small_integers() {
        // r = 1, s = 2 on a toy four-byte curve.
        let der = ecdsa_signature(&[0, 0, 0, 1, 0, 0, 0, 2]).unwrap();

        assert_eq!(der, [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02]);
    }

    /// A number with its top bit set needs a zero in front, or it is a
    /// negative number and the server rejects the handshake. About half of
    /// all signatures have one.
    #[test]
    fn a_high_bit_gets_a_leading_zero() {
        let der = ecdsa_signature(&[0x80, 0x01, 0x7f, 0x02]).unwrap();

        assert_eq!(
            der,
            [0x30, 0x09, 0x02, 0x03, 0x00, 0x80, 0x01, 0x02, 0x02, 0x7f, 0x02]
        );
    }

    #[test]
    fn a_p384_signature_needs_a_long_length() {
        let der = ecdsa_signature(&[0xff; 96]).unwrap();

        // Two 49-byte integers with their headers: 102 bytes, under 128.
        assert_eq!(&der[..2], &[0x30, 102]);

        // P-521 is the one that goes over.
        let der = ecdsa_signature(&[0xff; 132]).unwrap();
        assert_eq!(&der[..3], &[0x30, 0x81, 138]);
    }

    #[test]
    fn an_object_identifier_is_unwrapped() {
        // prime256v1, as a token gives it in CKA_EC_PARAMS.
        let der = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];

        assert_eq!(object_identifier(&der), Some(&der[2..]));

        // Something after it, or something that is not one.
        assert_eq!(object_identifier(&[0x06, 0x01, 0x2a, 0x00]), None);
        assert_eq!(object_identifier(&[0x30, 0x00]), None);
    }

    #[test]
    fn an_odd_or_empty_signature_is_refused() {
        assert!(ecdsa_signature(&[]).is_none());
        assert!(ecdsa_signature(&[1, 2, 3]).is_none());
    }

    #[test]
    fn truncated_der_is_not_read_past() {
        assert!(common_name(&[0x30, 0x82, 0xff, 0xff, 0x00]).is_none());
        assert!(common_name(&[]).is_none());
        assert!(element(&[0x30, 0x85, 1, 1, 1, 1, 1]).is_none());
    }
}
