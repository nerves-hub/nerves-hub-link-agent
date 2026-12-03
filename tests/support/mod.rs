//! A certificate authority, a server that demands client certificates, and a
//! device to present one. Shared by the mTLS tests.

// Each test file uses its own part of this, and the upgrade callback's error
// type is tungstenite's to choose.
#![allow(dead_code, clippy::result_large_err)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use nerves_hub_link_agent::config::Config;

/// A CA and what it signs.
pub struct Authority {
    params: CertificateParams,
    key: KeyPair,
    pub certificate_pem: String,
}

impl Authority {
    pub fn new(name: &str) -> Self {
        let key = KeyPair::generate().unwrap();

        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);

        let certificate_pem = params.self_signed(&key).unwrap().pem();

        Self {
            params,
            key,
            certificate_pem,
        }
    }

    /// A certificate for `common_name`, signed by this CA, over `key`.
    pub fn sign(&self, common_name: &str, names: &[&str], key: &KeyPair) -> String {
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();

        let mut params = CertificateParams::new(names).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);

        params
            .signed_by(key, &Issuer::from_params(&self.params, &self.key))
            .unwrap()
            .pem()
    }
}

/// What the server learned from one connection.
#[derive(Debug)]
pub struct Seen {
    /// The common name of the client certificate presented.
    pub common_name: Option<String>,
    /// The headers of the websocket upgrade, lowercased names.
    pub headers: Vec<(String, String)>,
    pub tls_version: Option<rustls::ProtocolVersion>,
}

/// A TLS server on localhost that will not talk to a client without a
/// certificate from `clients`, and reports who each one was.
///
/// `versions` picks the protocol: NervesHub's own development configuration
/// pins TLS 1.2, production negotiates 1.3, and the client's signature is
/// made differently in each.
pub async fn server(
    server_ca: &Authority,
    clients: &Authority,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> (u16, mpsc::UnboundedReceiver<Seen>) {
    let key = KeyPair::generate().unwrap();
    let certificate = server_ca.sign("localhost", &["localhost"], &key);

    let mut roots = rustls::RootCertStore::empty();
    for ca in pem_certificates(&clients.certificate_pem) {
        roots.add(ca).unwrap();
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .unwrap();

    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            pem_certificates(&certificate),
            PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();

    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let (seen, reports) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let seen = seen.clone();

            tokio::spawn(async move {
                // A client without an acceptable certificate ends here.
                let Ok(stream) = acceptor.accept(socket).await else {
                    return;
                };

                let (_, connection) = stream.get_ref();

                let common_name = connection
                    .peer_certificates()
                    .and_then(|chain| chain.first())
                    .and_then(|leaf| common_name(leaf));

                let tls_version = connection.protocol_version();

                let mut headers = Vec::new();

                let upgrade = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     response| {
                        for (name, value) in request.headers() {
                            headers.push((
                                name.as_str().to_ascii_lowercase(),
                                value.to_str().unwrap_or_default().to_string(),
                            ));
                        }

                        Ok(response)
                    },
                )
                .await;

                let _ = seen.send(Seen {
                    common_name,
                    headers,
                    tls_version,
                });

                // Held open until the client goes, so its side sees a socket
                // that works and not one that closed under it.
                if let Ok(mut websocket) = upgrade {
                    use futures_util::StreamExt;

                    while let Some(Ok(_)) = websocket.next().await {}
                }
            });
        }
    });

    (port, reports)
}

/// The subject's common name, read without the agent's own parser, so the
/// server does not check the agent with the agent.
fn common_name(der: &[u8]) -> Option<String> {
    // commonName's OID, then a string type and a length under 128.
    let oid = [0x06, 0x03, 0x55, 0x04, 0x03];

    // The subject comes after the issuer, so the last match is the one.
    let at = der.windows(oid.len()).rposition(|window| window == oid)?;
    let length = *der.get(at + oid.len() + 1)? as usize;
    let start = at + oid.len() + 2;

    String::from_utf8(der.get(start..start + length)?.to_vec()).ok()
}

pub fn pem_certificates(pem: &str) -> Vec<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;

    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A config that trusts `server_ca` and identifies itself as `identity` says.
pub fn config(work: &Path, port: u16, server_ca: &Authority, identity: &str) -> Config {
    let ca = work.join("server-ca.pem");
    std::fs::write(&ca, &server_ca.certificate_pem).unwrap();

    let toml = format!(
        r#"
[server]
host = "localhost"
port = {port}
ca_certificate = "{ca}"

[identity]
{identity}

[update_tool]
name = "sandbox"
work_dir = "{work_dir}"
"#,
        ca = ca.display(),
        work_dir = work.join("sandbox").display(),
    );

    Config::from_toml(&toml).expect("test config")
}

pub fn write(work: &Path, name: &str, contents: &str) -> PathBuf {
    let path = work.join(name);
    std::fs::write(&path, contents).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    path
}
