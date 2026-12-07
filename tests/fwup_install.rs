//! Drives `Fwup::install_async` against a real fwup and a real A/B image.
//!
//! Ignored by default: it needs `fwup` on PATH and it writes disk images, so it
//! runs in the container rather than on a laptop.
//!
//!     docker build --target test -t nerves-hub-link-agent:ci .
//!     docker run --rm -v "$PWD:/work" -w /work nerves-hub-link-agent:ci \
//!         cargo test --test fwup_install -- --ignored --nocapture
//!
//! What it checks is the seam the unit tests cannot reach: that the archive
//! streams into fwup's stdin without deadlocking, that `-n` progress comes back
//! as percentages, and that the slot fwup chose is the one that changed.
//!
//! Every archive is signed and the tool is given the matching public key, as on
//! a device: the agent refuses to install without one.

// The whole file drives `Fwup`, which only exists when the feature does.
// Without this, `--features rauc` fails to build its test targets on a
// module that a rauc-only device would never carry.
#![cfg(feature = "fwup")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nerves_hub_link_agent::config::{FwupConfig, FwupMetadataSource};
use nerves_hub_link_agent::http::{Client, Timeouts};
use nerves_hub_link_agent::update_tool::fwup::Fwup;
use nerves_hub_link_agent::{Error, FirmwareMeta, Stage, UpdatePayload};

const ROOTFS_A_LBA: u32 = 2048;
const ROOTFS_B_LBA: u32 = 4096;

#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn an_update_streams_into_fwup_and_lands_in_the_free_slot() {
    let work = scratch("stream");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    assert_eq!(live_slot(&disk), ROOTFS_A_LBA, "factory write lands on A");
    assert_eq!(slot_contents(&disk, ROOTFS_A_LBA), "rootfs version 1");

    let (url, _server) = serve(&v2).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let reports = Arc::new(Mutex::new(Vec::new()));
    let collected = Arc::clone(&reports);

    let installed = fwup
        .install_async(
            &update(&url, &std::fs::read(&v2).unwrap()),
            &nerves_hub_link_agent::http::Client::with_native_roots().unwrap(),
            move |stage, percent| collected.lock().unwrap().push((stage, percent)),
        )
        .await
        .expect("install should succeed");

    // fwup chose the free slot by reading the disk, and rewrote the MBR to say
    // so. Neither of those was told to it by the agent.
    assert_eq!(live_slot(&disk), ROOTFS_B_LBA, "the upgrade flipped to B");
    assert_eq!(slot_contents(&disk, ROOTFS_B_LBA), "rootfs version 2");
    assert_eq!(
        slot_contents(&disk, ROOTFS_A_LBA),
        "rootfs version 1",
        "the slot that was running must be untouched"
    );

    assert_eq!(
        installed.bytes_transferred,
        std::fs::metadata(&v2).unwrap().len()
    );
    assert!(installed.reboot_required);

    let reports = reports.lock().unwrap();

    assert!(!reports.is_empty(), "fwup reported no progress at all");
    assert!(reports.iter().all(|(stage, _)| *stage == Stage::Updating));
    assert_eq!(
        reports.last().map(|(_, percent)| *percent),
        Some(100),
        "progress should reach 100"
    );

    // Monotonic, because the agent only forwards a percentage when it changes.
    let percentages: Vec<u8> = reports.iter().map(|(_, p)| *p).collect();
    let mut sorted = percentages.clone();
    sorted.sort_unstable();
    assert_eq!(
        percentages, sorted,
        "progress went backwards: {percentages:?}"
    );
}

#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn a_checksum_that_does_not_match_is_reported() {
    let work = scratch("checksum");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let (url, _server) = serve(&v2).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let mut payload = update(&url, &std::fs::read(&v2).unwrap());
    payload.checksum = Some("0".repeat(64));

    let error = fwup
        .install_async(
            &payload,
            &nerves_hub_link_agent::http::Client::with_native_roots().unwrap(),
            |_, _| {},
        )
        .await
        .expect_err("a wrong checksum should not be reported as success");

    assert!(
        error.to_string().contains("checksum"),
        "unhelpful error: {error}"
    );

    // fwup accepts this archive, so only the checksum stands between it and
    // the boot slot.
    assert_eq!(
        live_slot(&disk),
        ROOTFS_A_LBA,
        "an archive that failed its checksum was made the active slot"
    );
}

/// The same, with an archive several times the size of what is held back, so
/// that fwup has been given most of it and written the slot by the time the
/// digest is known. The small archive above never reaches fwup at all.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn a_large_archive_that_fails_its_checksum_is_written_but_not_activated() {
    let work = scratch("checksum-large");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_incompressible_archive(&work, &keys, "2", "0.2.0");

    assert!(
        std::fs::metadata(&v2).unwrap().len() > 512 * 1024,
        "the archive has to be much larger than the tail the agent holds back"
    );

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let (url, _server) = serve(&v2).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let mut payload = update(&url, &std::fs::read(&v2).unwrap());
    payload.checksum = Some("0".repeat(64));

    let error = fwup
        .install_async(
            &payload,
            &nerves_hub_link_agent::http::Client::with_native_roots().unwrap(),
            |_, _| {},
        )
        .await
        .expect_err("a wrong checksum should not be reported as success");

    assert!(
        error.to_string().contains("checksum mismatch"),
        "unhelpful error: {error}"
    );

    // Slot B holding v2 shows fwup was fed past the hold-back, unlike the
    // small archive above.
    assert_eq!(slot_contents(&disk, ROOTFS_B_LBA), "rootfs version 2");
    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
}

/// The limit of the hold-back. A zip comment as long as the format allows puts
/// the central directory outside the held-back tail, and whether fwup then
/// reaches `on-finish` before it sees the archive end early is a matter of
/// timing. So this checks what holds either way: the install is reported as a
/// failed checksum, and if a slot was made active it holds the release the
/// update was for, because the archive's signed uuid had to be that release's.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn a_padded_archive_that_fails_its_checksum_is_reported_and_is_the_right_release() {
    let work = scratch("checksum-padded");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = pad_with_comment(&build_archive(&work, &keys, "2", "0.2.0"));

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let (url, _server) = serve(&v2).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let mut payload = update(&url, &std::fs::read(&v2).unwrap());
    payload.checksum = Some("0".repeat(64));

    let error = fwup
        .install_async(&payload, &Client::with_native_roots().unwrap(), |_, _| {})
        .await
        .expect_err("a wrong checksum should not be reported as success");

    assert!(
        error.to_string().contains("checksum mismatch"),
        "unhelpful error: {error}"
    );

    if live_slot(&disk) == ROOTFS_B_LBA {
        assert_eq!(slot_contents(&disk, ROOTFS_B_LBA), "rootfs version 2");
    } else {
        assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
    }
}

/// The downgrade the signature alone does not stop. An older release the fleet
/// signed, padded so the checksum cannot be known in time, served where the
/// update NervesHub sent is for a newer one. Its signed uuid is not that
/// release's, so fwup is never given it to install.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn an_older_signed_release_is_refused_before_fwup_installs_it() {
    let work = scratch("older-release");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");
    let v3 = build_archive(&work, &keys, "3", "0.3.0");

    // Running 0.2.0, about to be told to take 0.3.0.
    let disk = work.join("disk.img");
    factory_write(&disk, &v2);

    let old = pad_with_comment(&v1);
    let (url, _server) = serve(&old).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let error = fwup
        .install_async(
            &update(&url, &std::fs::read(&v3).unwrap()),
            &Client::with_native_roots().unwrap(),
            |_, _| {},
        )
        .await
        .expect_err("an older release was installed in place of the one sent");

    assert!(
        error
            .to_string()
            .contains(&uuid_of(&std::fs::read(&v1).unwrap())),
        "the error should name what the archive was: {error}"
    );
    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
    assert_ne!(slot_contents(&disk, ROOTFS_B_LBA), "rootfs version 1");
}

/// Without a uuid there is nothing to match the archive to.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn an_update_that_names_no_uuid_is_refused() {
    let work = scratch("no-uuid");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let mut fwup = tool(&disk, Some(&keys.public));

    let mut payload = update(
        "http://127.0.0.1:1/firmware.fw",
        &std::fs::read(&v2).unwrap(),
    );
    payload.firmware_meta.as_mut().unwrap().uuid = None;

    let error = fwup
        .install_async(&payload, &Client::with_native_roots().unwrap(), |_, _| {})
        .await
        .expect_err("an update with no uuid was installed");

    assert!(
        error.to_string().contains("no firmware uuid"),
        "got: {error}"
    );
    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
}

#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn a_truncated_archive_fails_without_disturbing_the_running_slot() {
    let work = scratch("truncated");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    // Half an archive. fwup should refuse it rather than write half a slot.
    let whole = std::fs::read(&v2).unwrap();
    let half = &whole[..whole.len() / 2];
    let truncated = work.join("truncated.fw");
    std::fs::write(&truncated, half).unwrap();

    let (url, _server) = serve(&truncated).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let error = fwup
        .install_async(
            &update(&url, half),
            &nerves_hub_link_agent::http::Client::with_native_roots().unwrap(),
            |_, _| {},
        )
        .await
        .expect_err("a truncated archive should fail");

    // The point of A/B: a failed write leaves the running system alone.
    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
    assert_eq!(slot_contents(&disk, ROOTFS_A_LBA), "rootfs version 1");

    println!("truncated archive reported: {error}");
}

/// A download that goes quiet part-way ends the install, and the error is the
/// stall rather than the truncated archive fwup was left holding: fwup's
/// complaint is true, and names the wrong problem.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn a_stalled_download_fails_as_a_stall() {
    let work = scratch("stalled");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let whole = std::fs::read(&v2).unwrap();
    let (url, _server) = serve_then_stall(&whole, whole.len() / 2).await;
    let mut fwup = tool(&disk, Some(&keys.public));

    let client = Client::with_native_roots_and_timeouts(Timeouts {
        connect: Duration::from_secs(5),
        stall: Duration::from_secs(1),
    })
    .unwrap();

    let error = tokio::time::timeout(
        Duration::from_secs(30),
        fwup.install_async(&update(&url, &whole), &client, |_, _| {}),
    )
    .await
    .expect("the install never ended: the stall timeout did not fire")
    .expect_err("half an archive installed successfully");

    assert!(
        matches!(&error, Error::Download(m) if m.starts_with("stalled after")),
        "got: {error}"
    );

    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
    assert_eq!(slot_contents(&disk, ROOTFS_A_LBA), "rootfs version 1");
}

/// With no key there is nothing to check a signature against, so nothing is
/// fetched. The URL points at a port nothing listens on: had the agent tried
/// to download, the error would be a refused connection.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn with_no_public_key_nothing_is_downloaded_or_written() {
    let work = scratch("no-key");

    let keys = keys(&work, "fleet");
    let v1 = build_archive(&work, &keys, "1", "0.1.0");
    let v2 = build_archive(&work, &keys, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let mut fwup = tool(&disk, None);

    let error = fwup
        .install_async(
            &update(
                "http://127.0.0.1:1/firmware.fw",
                &std::fs::read(&v2).unwrap(),
            ),
            &Client::with_native_roots().unwrap(),
            |_, _| {},
        )
        .await
        .expect_err("an update was installed with no key to verify it");

    assert!(
        matches!(&error, Error::UpdateTool { message, .. } if message.contains("public_key")),
        "got: {error}"
    );
    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
    assert_ne!(slot_contents(&disk, ROOTFS_B_LBA), "rootfs version 2");
}

/// The case the checksum cannot cover: an archive whose checksum matches,
/// because whoever made it also chose what NervesHub was told, but which was
/// not signed with the fleet's key.
#[tokio::test]
#[ignore = "needs fwup; run in the container"]
async fn an_archive_signed_with_another_key_is_refused() {
    let work = scratch("wrong-key");

    let fleet = keys(&work, "fleet");
    let other = keys(&work, "other");

    let v1 = build_archive(&work, &fleet, "1", "0.1.0");
    let v2 = build_archive(&work, &other, "2", "0.2.0");

    let disk = work.join("disk.img");
    factory_write(&disk, &v1);

    let (url, _server) = serve(&v2).await;
    let mut fwup = tool(&disk, Some(&fleet.public));

    fwup.install_async(
        &update(&url, &std::fs::read(&v2).unwrap()),
        &Client::with_native_roots().unwrap(),
        |_, _| {},
    )
    .await
    .expect_err("an archive signed with another key was installed");

    assert_eq!(live_slot(&disk), ROOTFS_A_LBA);
    assert_ne!(slot_contents(&disk, ROOTFS_B_LBA), "rootfs version 2");
}

// ---------------------------------------------------------------------------

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("fwup-install-{name}"));

    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();

    path
}

fn conf_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("test/ab/fwup.conf")
}

/// Build a .fw whose rootfs payload says which version it is, so a test can
/// read a slot back and know what landed there.
fn build_archive(work: &Path, keys: &Keys, marker: &str, version: &str) -> PathBuf {
    let rootfs = work.join(format!("rootfs-{marker}.bin"));
    std::fs::write(&rootfs, format!("rootfs version {marker}\n")).unwrap();

    std::fs::OpenOptions::new()
        .write(true)
        .open(&rootfs)
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();

    package(work, keys, &rootfs, marker, version)
}

fn package(work: &Path, keys: &Keys, rootfs: &Path, marker: &str, version: &str) -> PathBuf {
    let out = work.join(format!("v{marker}.fw"));

    let status = Command::new("fwup")
        .args(["-c", "-f"])
        .arg(conf_path())
        .arg("--private-key-file")
        .arg(&keys.private)
        .arg("-o")
        .arg(&out)
        .env("ROOTFS_PATH", rootfs)
        .env("NH_PRODUCT", "test-product")
        .env("NH_VERSION", version)
        .env("NH_PLATFORM", "test")
        .env("NH_ARCHITECTURE", "x86_64")
        .status()
        .expect("fwup should be on PATH");

    assert!(status.success(), "fwup -c failed");

    out
}

/// The same archive with a rootfs that does not compress, so the .fw is about
/// as large as the rootfs.
fn build_incompressible_archive(work: &Path, keys: &Keys, marker: &str, version: &str) -> PathBuf {
    let rootfs = work.join(format!("rootfs-{marker}.bin"));

    // A fixed xorshift stream: nothing deflate can shorten, and the same
    // bytes on every run.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut contents = format!("rootfs version {marker}\n").into_bytes();

    while contents.len() < 1024 * 1024 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        contents.extend_from_slice(&state.to_le_bytes());
    }

    contents.truncate(1024 * 1024);
    std::fs::write(&rootfs, contents).unwrap();

    package(work, keys, &rootfs, marker, version)
}

/// The same archive with the longest zip comment the format allows, written
/// beside it. The comment is not covered by the signature, so this needs no
/// key: anyone serving a signed archive can do it.
fn pad_with_comment(archive: &Path) -> PathBuf {
    let mut bytes = std::fs::read(archive).unwrap();

    // The end of central directory record is the last 22 bytes of an archive
    // with no comment, and its last field is the comment's length.
    let end = bytes.len() - 22;
    assert_eq!(
        &bytes[end..end + 4],
        b"PK\x05\x06",
        "no end record where expected"
    );

    bytes[end + 20..end + 22].copy_from_slice(&u16::MAX.to_le_bytes());
    bytes.extend(std::iter::repeat_n(b' ', usize::from(u16::MAX)));

    let padded = archive.with_extension("padded.fw");
    std::fs::write(&padded, bytes).unwrap();

    padded
}

fn factory_write(disk: &Path, archive: &Path) {
    let status = Command::new("fwup")
        .arg("-a")
        .arg("-d")
        .arg(disk)
        .arg("-i")
        .arg(archive)
        .args(["-t", "complete", "-U", "--quiet"])
        .status()
        .unwrap();

    assert!(status.success(), "factory write failed");
}

/// A signing key pair made by fwup, as a fleet's would be.
struct Keys {
    /// The contents of the `.pub` file, which is what `public_key` holds.
    public: String,
    private: PathBuf,
}

fn keys(work: &Path, name: &str) -> Keys {
    let prefix = work.join(name);

    let status = Command::new("fwup")
        .arg("-g")
        .arg("-o")
        .arg(&prefix)
        .stdout(std::process::Stdio::null())
        .status()
        .expect("fwup should be on PATH");

    assert!(status.success(), "fwup -g failed");

    Keys {
        public: std::fs::read_to_string(prefix.with_extension("pub")).unwrap(),
        private: prefix.with_extension("priv"),
    }
}

fn tool(disk: &Path, public_key: Option<&str>) -> Fwup {
    Fwup::new(FwupConfig {
        device: disk.to_path_buf(),
        task: "upgrade".into(),
        binary: PathBuf::from("fwup"),
        public_key: public_key.map(str::to_string),
        extra_args: vec![],
        allow_block_device: false,
        confirm_command: None,
        metadata: FwupMetadataSource::default(),
    })
    .expect("fwup should be available")
}

/// The update NervesHub would send for `contents`: its uuid and its checksum.
fn update(url: &str, contents: &[u8]) -> UpdatePayload {
    use sha2::{Digest, Sha256};

    UpdatePayload {
        update_available: true,
        firmware_url: Some(url.to_string()),
        firmware_meta: Some(FirmwareMeta {
            uuid: Some(uuid_of(contents)),
            version: Some("0.2.0".into()),
            product: Some("test-product".into()),
            platform: Some("test".into()),
            architecture: Some("x86_64".into()),
        }),
        size: Some(contents.len() as u64),
        checksum: Some(format!("{:X}", Sha256::digest(contents))),
        deployment_id: None,
        update_id: None,
    }
}

/// The uuid in an archive's metadata, as NervesHub reads it at upload.
fn uuid_of(contents: &[u8]) -> String {
    use std::io::Write;

    let mut child = Command::new("fwup")
        .args(["-m", "-i", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("fwup should be on PATH");

    // fwup stops reading once it has the metadata, so a broken pipe is fine.
    let _ = child.stdin.take().unwrap().write_all(contents);
    let output = child.wait_with_output().unwrap();

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("meta-uuid="))
        .map(|uuid| uuid.trim_matches('"').to_string())
        .expect("the archive has a uuid")
}

/// Which slot the MBR names as partition 0 — the live one.
fn live_slot(disk: &Path) -> u32 {
    let raw = std::fs::read(disk).unwrap();

    // Partition entry 0 is at byte 446; its start-LBA is the u32 at offset 8.
    u32::from_le_bytes(raw[454..458].try_into().unwrap())
}

/// The first line of a slot, or nothing if the image does not reach it yet,
/// which is how a slot nothing has written to looks in a sparse image.
fn slot_contents(disk: &Path, lba: u32) -> String {
    let raw = std::fs::read(disk).unwrap();
    let start = lba as usize * 512;

    String::from_utf8_lossy(raw.get(start..start + 64).unwrap_or_default())
        .lines()
        .next()
        .unwrap_or("")
        .trim_end_matches('\0')
        .to_string()
}

/// The smallest HTTP server that can hand over one file.
///
/// A real one would be a dependency and a fixture directory; this is twenty
/// lines and serves exactly the one thing the test needs.
async fn serve(file: &Path) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let body = std::fs::read(file).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/firmware.fw", listener.local_addr().unwrap());

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };

            let body = body.clone();

            tokio::spawn(async move {
                let mut scratch = [0u8; 2048];
                let _ = socket.read(&mut scratch).await;

                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );

                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (url, handle)
}

/// Headers for the whole of `body`, the first `sent` bytes of it, then silence
/// on a connection that stays open, as a dead one does.
async fn serve_then_stall(body: &[u8], sent: usize) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let length = body.len();
    let prefix = body[..sent].to_vec();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/firmware.fw", listener.local_addr().unwrap());

    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let prefix = prefix.clone();

            tokio::spawn(async move {
                let mut scratch = [0u8; 2048];
                let _ = socket.read(&mut scratch).await;

                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&prefix).await;

                while socket.read(&mut scratch).await.is_ok_and(|n| n > 0) {}
            });
        }
    });

    (url, handle)
}
