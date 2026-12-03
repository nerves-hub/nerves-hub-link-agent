//! The device proves who it is with a key it cannot read: one in an HSM.
//!
//! Ignored by default, and skipped without `NHLA_PKCS11_MODULE`, because it
//! needs a PKCS #11 token to talk to. SoftHSM is one in software:
//!
//!     apt-get install softhsm2 opensc
//!     NHLA_PKCS11_MODULE=/usr/lib/softhsm/libsofthsm2.so \
//!         cargo test --test mtls_pkcs11 -- --ignored
//!
//! The token is made fresh in a temporary directory and never touches the
//! system's. One test function, not several: a module is initialized once per
//! process, and `SOFTHSM2_CONF` is read when it is.

#![cfg(feature = "pkcs11")]

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use rcgen::KeyPair;

use nerves_hub_link_agent::client_auth::ClientIdentity;
use nerves_hub_link_agent::tls;
use nerves_hub_link_agent::transport::Transport;

use support::Authority;

const PIN: &str = "1234";
const TOKEN: &str = "nhla-test";

fn run(command: &mut Command) {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));

    assert!(
        output.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Put a private key, and the certificate for it, on the token.
fn provision(
    module: &str,
    work: &Path,
    label: &str,
    id: &str,
    key_pem: &str,
    certificate_pem: &str,
) {
    let key = support::write(work, &format!("{label}-key.pem"), key_pem);

    run(Command::new("softhsm2-util")
        .args(["--import"])
        .arg(&key)
        .args(["--token", TOKEN, "--label", label, "--id", id, "--pin", PIN]));

    // The key is in the token now, and nowhere else.
    std::fs::remove_file(&key).unwrap();

    let certificate = support::write(work, &format!("{label}.pem"), certificate_pem);
    let der = work.join(format!("{label}.der"));

    run(Command::new("openssl")
        .args(["x509", "-outform", "DER", "-in"])
        .arg(&certificate)
        .arg("-out")
        .arg(&der));

    run(Command::new("pkcs11-tool")
        .args([
            "--module",
            module,
            "--token-label",
            TOKEN,
            "--login",
            "--pin",
            PIN,
        ])
        .args(["--write-object"])
        .arg(&der)
        .args(["--type", "cert", "--label", label, "--id", id]));
}

#[tokio::test]
#[ignore = "needs a PKCS #11 module; see the top of the file"]
async fn a_key_in_a_token_authenticates_the_device() {
    // Skipped, not failed, without one. `cargo test -- --ignored` runs every
    // ignored test there is, and the fwup ones are ignored for wanting a
    // different thing installed.
    let Ok(module) = std::env::var("NHLA_PKCS11_MODULE") else {
        eprintln!("skipped: set NHLA_PKCS11_MODULE to a PKCS #11 module, e.g. libsofthsm2.so");
        return;
    };

    let work = tempfile::tempdir().unwrap();
    let work = work.path();

    // A token of the test's own.
    let tokens = work.join("tokens");
    std::fs::create_dir(&tokens).unwrap();

    let conf = support::write(
        work,
        "softhsm2.conf",
        &format!(
            "directories.tokendir = {}\nobjectstore.backend = file\nlog.level = ERROR\n",
            tokens.display()
        ),
    );

    // Before anything loads the module, which reads it then. Nothing else in
    // this process is running yet.
    std::env::set_var("SOFTHSM2_CONF", &conf);

    run(Command::new("softhsm2-util").args([
        "--init-token",
        "--free",
        "--label",
        TOKEN,
        "--pin",
        PIN,
        "--so-pin",
        "5678",
    ]));

    let server_ca = Authority::new("server ca");
    let device_ca = Authority::new("device ca");

    // One of each kind of key TLS will take from a token.
    let p256 = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let p384 = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();

    let rsa_pem = {
        let output = Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let rsa = KeyPair::from_pem(&rsa_pem).unwrap();

    let keys = [
        ("p256", "01", p256.serialize_pem(), &p256),
        ("p384", "02", p384.serialize_pem(), &p384),
        ("rsa", "03", rsa_pem.clone(), &rsa),
    ];

    for (label, id, key_pem, key) in &keys {
        let certificate = device_ca.sign(&format!("device-{label}"), &[], key);
        provision(&module, work, label, id, key_pem, &certificate);
    }

    let pin_file = support::write(work, "pin", &format!("{PIN}\n"));

    for (label, id, _, _) in &keys {
        for versions in [
            &[&rustls::version::TLS12][..],
            &[&rustls::version::TLS13][..],
        ] {
            let (port, mut reports) = support::server(&server_ca, &device_ca, versions).await;

            // Three ways of saying the same thing, one per key: both halves on
            // the token by label, by id, and the certificate from a file with
            // everything about the token in the URI.
            let identity = match *label {
                "p256" => format!(
                    "certificate = \"pkcs11:token={TOKEN};object={label};type=cert\"\n\
                     private_key = \"pkcs11:token={TOKEN};object={label};type=private\"\n\
                     [identity.pkcs11]\nmodule = \"{module}\"\npin_file = \"{}\"",
                    pin_file.display()
                ),
                "p384" => format!(
                    "certificate = \"pkcs11:token={TOKEN};id=%{id}\"\n\
                     private_key = \"pkcs11:token={TOKEN};id=%{id}\"\n\
                     [identity.pkcs11]\nmodule = \"{module}\"\npin = \"{PIN}\""
                ),
                _ => format!(
                    "certificate = \"{}\"\n\
                     private_key = \"pkcs11:token={TOKEN};object={label}?module-path={module}&pin-source={}\"",
                    work.join(format!("{label}.pem")).display(),
                    pin_file.display()
                ),
            };

            let config = support::config(work, port, &server_ca, &identity);

            let client = ClientIdentity::load(&config.identity)
                .unwrap_or_else(|e| panic!("{label}: {e}"))
                .expect("a certificate identity");

            assert_eq!(client.common_name(), format!("device-{label}"));

            let tls = tls::socket_config(&config, Some(&client)).unwrap();

            let _transport = Transport::connect(&config, client.common_name(), Some(tls))
                .await
                .unwrap_or_else(|e| panic!("{label} over {versions:?}: {e}"));

            let seen = tokio::time::timeout(Duration::from_secs(10), reports.recv())
                .await
                .expect("the server saw no connection")
                .unwrap();

            assert_eq!(
                seen.common_name.as_deref(),
                Some(format!("device-{label}").as_str()),
                "{label} over {versions:?}"
            );
            assert_eq!(seen.tls_version, Some(versions[0].version));

            eprintln!("{label} over {:?}: authenticated", versions[0].version);
        }
    }

    // And what goes wrong, said in a way someone can act on.
    let refused = |identity: String| {
        let config = support::config(work, 443, &server_ca, &identity);

        ClientIdentity::load(&config.identity)
            .expect_err("should be refused")
            .to_string()
    };

    let certificate = work.join("p256.pem");
    let certificate = certificate.display();

    let wrong_pin = refused(format!(
        "certificate = \"{certificate}\"\n\
         private_key = \"pkcs11:token={TOKEN};object=p256?module-path={module}&pin-value=0000\""
    ));
    assert!(wrong_pin.contains("logging in"), "{wrong_pin}");
    assert!(
        !wrong_pin.contains("0000"),
        "the PIN is in the error: {wrong_pin}"
    );

    let no_such_key = refused(format!(
        "certificate = \"{certificate}\"\n\
         private_key = \"pkcs11:token={TOKEN};object=absent?module-path={module}&pin-value={PIN}\""
    ));
    assert!(
        no_such_key.contains("no private key matches"),
        "{no_such_key}"
    );

    let no_such_token = refused(format!(
        "certificate = \"{certificate}\"\n\
         private_key = \"pkcs11:token=elsewhere;object=p256?module-path={module}&pin-value={PIN}\""
    ));
    assert!(
        no_such_token.contains("no token matches"),
        "{no_such_token}"
    );
    assert!(
        no_such_token.contains(TOKEN),
        "should list what is there: {no_such_token}"
    );

    // Three keys and nothing to choose between them.
    let ambiguous = refused(format!(
        "certificate = \"{certificate}\"\n\
         private_key = \"pkcs11:token={TOKEN}?module-path={module}&pin-value={PIN}\""
    ));
    assert!(ambiguous.contains("3 private keys match"), "{ambiguous}");
}
