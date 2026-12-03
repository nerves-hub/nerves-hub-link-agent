//! The device proves who it is with a client certificate.
//!
//! Against a real TLS server that refuses a client without one, in both
//! protocol versions: NervesHub's development configuration pins TLS 1.2 and
//! production negotiates 1.3, and the client's signature is over different
//! things in each.

mod support;

use std::time::Duration;

use rcgen::KeyPair;

use nerves_hub_link_agent::client_auth::ClientIdentity;
use nerves_hub_link_agent::tls;
use nerves_hub_link_agent::transport::Transport;

use support::Authority;

const TLS12: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS12];
const TLS13: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

async fn seen(reports: &mut tokio::sync::mpsc::UnboundedReceiver<support::Seen>) -> support::Seen {
    tokio::time::timeout(Duration::from_secs(10), reports.recv())
        .await
        .expect("the server saw no connection")
        .expect("the server stopped")
}

#[tokio::test]
async fn a_certificate_and_key_on_disk_authenticate_the_device() {
    for versions in [TLS12, TLS13] {
        let work = tempfile::tempdir().unwrap();

        let server_ca = Authority::new("server ca");
        let device_ca = Authority::new("device ca");

        let key = KeyPair::generate().unwrap();
        let certificate = support::write(
            work.path(),
            "device.pem",
            &device_ca.sign("device-1234", &[], &key),
        );
        let private_key = support::write(work.path(), "device-key.pem", &key.serialize_pem());

        let (port, mut reports) = support::server(&server_ca, &device_ca, versions).await;

        let config = support::config(
            work.path(),
            port,
            &server_ca,
            &format!(
                "certificate = \"{}\"\nprivate_key = \"{}\"",
                certificate.display(),
                private_key.display()
            ),
        );

        let client = ClientIdentity::load(&config.identity)
            .unwrap()
            .expect("a certificate identity");

        // What the device calls itself is what the certificate calls it.
        assert_eq!(client.common_name(), "device-1234");

        let tls = tls::socket_config(&config, Some(&client)).unwrap();

        let _transport = Transport::connect(&config, client.common_name(), Some(tls))
            .await
            .unwrap_or_else(|e| panic!("{versions:?}: {e}"));

        let seen = seen(&mut reports).await;

        assert_eq!(seen.common_name.as_deref(), Some("device-1234"));
        assert_eq!(seen.tls_version, Some(versions[0].version));

        // The certificate is the whole of the authentication. A device that
        // also sent shared-secret headers would be asking the server to pick.
        assert!(
            !seen
                .headers
                .iter()
                .any(|(name, _)| name.starts_with("x-nh-")),
            "{:?}",
            seen.headers
        );
    }
}

/// The intermediate goes after the leaf in the same file, as it does for any
/// other TLS client, and the server is given both.
#[tokio::test]
async fn a_chain_in_the_certificate_file_is_sent_whole() {
    let work = tempfile::tempdir().unwrap();

    let server_ca = Authority::new("server ca");
    let device_ca = Authority::new("device ca");

    let key = KeyPair::generate().unwrap();
    let leaf = device_ca.sign("device-chained", &[], &key);

    let certificate = support::write(
        work.path(),
        "device.pem",
        &format!("{leaf}{}", device_ca.certificate_pem),
    );
    let private_key = support::write(work.path(), "device-key.pem", &key.serialize_pem());

    let (port, mut reports) = support::server(&server_ca, &device_ca, TLS13).await;

    let config = support::config(
        work.path(),
        port,
        &server_ca,
        &format!(
            "certificate = \"{}\"\nprivate_key = \"{}\"",
            certificate.display(),
            private_key.display()
        ),
    );

    let client = ClientIdentity::load(&config.identity).unwrap().unwrap();
    assert_eq!(client.common_name(), "device-chained");

    let tls = tls::socket_config(&config, Some(&client)).unwrap();
    let _transport = Transport::connect(&config, "device-chained", Some(tls))
        .await
        .unwrap();

    assert_eq!(
        seen(&mut reports).await.common_name.as_deref(),
        Some("device-chained")
    );
}

/// A certificate from a CA the server was never told about. The handshake
/// fails; the device is not let in as somebody else or as nobody.
#[tokio::test]
async fn a_certificate_the_server_does_not_trust_is_refused() {
    let work = tempfile::tempdir().unwrap();

    let server_ca = Authority::new("server ca");
    let device_ca = Authority::new("device ca");
    let another_ca = Authority::new("somebody else's ca");

    let key = KeyPair::generate().unwrap();
    let certificate = support::write(
        work.path(),
        "device.pem",
        &another_ca.sign("device-1234", &[], &key),
    );
    let private_key = support::write(work.path(), "device-key.pem", &key.serialize_pem());

    let (port, _reports) = support::server(&server_ca, &device_ca, TLS13).await;

    let config = support::config(
        work.path(),
        port,
        &server_ca,
        &format!(
            "certificate = \"{}\"\nprivate_key = \"{}\"",
            certificate.display(),
            private_key.display()
        ),
    );

    let client = ClientIdentity::load(&config.identity).unwrap().unwrap();
    let tls = tls::socket_config(&config, Some(&client)).unwrap();

    assert!(Transport::connect(&config, "device-1234", Some(tls))
        .await
        .is_err());
}

/// Somebody else's key beside the device's certificate. Without the check
/// this starts, and then fails every handshake with an alert that names
/// nothing.
#[test]
fn a_key_that_is_not_the_certificates_is_refused_at_startup() {
    let work = tempfile::tempdir().unwrap();
    let device_ca = Authority::new("device ca");

    let key = KeyPair::generate().unwrap();
    let another = KeyPair::generate().unwrap();

    let certificate = support::write(
        work.path(),
        "device.pem",
        &device_ca.sign("device-1234", &[], &key),
    );
    let private_key = support::write(work.path(), "device-key.pem", &another.serialize_pem());

    let config = support::config(
        work.path(),
        443,
        &device_ca,
        &format!(
            "certificate = \"{}\"\nprivate_key = \"{}\"",
            certificate.display(),
            private_key.display()
        ),
    );

    let error = ClientIdentity::load(&config.identity).expect_err("should be refused");

    assert!(error.to_string().contains("does not match"), "{error}");
}

#[test]
fn a_missing_file_is_named() {
    let work = tempfile::tempdir().unwrap();
    let ca = Authority::new("ca");

    let config = support::config(
        work.path(),
        443,
        &ca,
        "certificate = \"/nowhere/device.pem\"\nprivate_key = \"/nowhere/device-key.pem\"",
    );

    let error = ClientIdentity::load(&config.identity).expect_err("should be refused");

    assert!(error.to_string().contains("/nowhere/device.pem"), "{error}");
}

/// The firmware download goes wherever NervesHub keeps firmware. It trusts
/// what the socket trusts and does not introduce the device to it.
#[tokio::test]
async fn the_download_client_presents_no_certificate() {
    let work = tempfile::tempdir().unwrap();

    let server_ca = Authority::new("server ca");
    let device_ca = Authority::new("device ca");

    let key = KeyPair::generate().unwrap();
    let certificate = support::write(
        work.path(),
        "device.pem",
        &device_ca.sign("device-1234", &[], &key),
    );
    let private_key = support::write(work.path(), "device-key.pem", &key.serialize_pem());

    let (port, mut reports) = support::server(&server_ca, &device_ca, TLS13).await;

    let config = support::config(
        work.path(),
        port,
        &server_ca,
        &format!(
            "certificate = \"{}\"\nprivate_key = \"{}\"",
            certificate.display(),
            private_key.display()
        ),
    );

    let http = nerves_hub_link_agent::http::Client::new(&config).unwrap();
    let _ = http
        .get(&format!("https://localhost:{port}/firmware.fw"))
        .await;

    // The server reports every connection whose TLS handshake it accepted,
    // and it accepts none without a certificate. The request failing is not
    // the evidence: it is not a websocket upgrade and would fail either way.
    assert!(
        tokio::time::timeout(Duration::from_millis(500), reports.recv())
            .await
            .is_err(),
        "the download client completed a handshake that needs a client certificate"
    );

    // And the same server, asked the same way by the socket's configuration,
    // does report one. Without this the assertion above would also pass
    // against a server that reported nothing at all.
    let client = ClientIdentity::load(&config.identity).unwrap().unwrap();
    let tls = tls::socket_config(&config, Some(&client)).unwrap();
    let _transport = Transport::connect(&config, "device-1234", Some(tls))
        .await
        .unwrap();

    assert_eq!(
        seen(&mut reports).await.common_name.as_deref(),
        Some("device-1234")
    );
}
