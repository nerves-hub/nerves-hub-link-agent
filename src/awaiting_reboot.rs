//! The update a device has installed and not yet rebooted into.
//!
//! NervesHub keeps an update open from the moment it sends it until the device
//! joins running the new firmware, and a device names that update on every join
//! in between (`current_update_id`). A reboot the application defers can stretch
//! that over hours, and the agent can restart in the meantime -- a crash,
//! systemd's `Restart=always`, someone restarting the service. The new process
//! has to know it is still working on that update, or its first join leaves the
//! id out and NervesHub abandons, and counts as a failure, an update that
//! worked.
//!
//! So the id goes into a file when the install completes. A file outlives a
//! reboot as well as a restart, and the reboot is exactly when the update stops
//! being this agent's business, so the file carries the kernel's boot ID and is
//! stale in any other boot. That holds whether the device came up on the new
//! firmware or rolled back to the old one: either way the update is over, and
//! NervesHub hears how it went from the firmware the next join reports.

use std::io;
use std::path::Path;

/// Where Linux keeps an ID that is new at every boot.
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// An installed update, waiting for the reboot that runs it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AwaitingReboot {
    /// The `update_id` NervesHub sent the update with.
    pub update_id: String,
    /// The boot the install completed in.
    pub boot_id: String,
}

/// This boot's ID.
///
/// `None` where there isn't one to read, which is anywhere but Linux. There
/// the agent cannot tell a restart from a reboot, so it keeps nothing across
/// either.
pub fn boot_id() -> Option<String> {
    let raw = std::fs::read_to_string(BOOT_ID).ok()?;
    let id = raw.trim();

    (!id.is_empty()).then(|| id.to_string())
}

/// The update still waiting for a reboot in this boot, if there is one.
///
/// A record from another boot, or one that cannot be read, is removed: the
/// update it names is over one way or another, and leaving it would only have
/// the next start read it again.
pub fn load(path: &Path, boot_id: Option<&str>) -> Option<AwaitingReboot> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!("reading {}: {e}", path.display());
            return None;
        }
    };

    match (serde_json::from_str::<AwaitingReboot>(&raw), boot_id) {
        (Ok(record), Some(boot_id)) if record.boot_id == boot_id => Some(record),

        _ => {
            if let Err(e) = clear(path) {
                log::warn!("removing {}: {e}", path.display());
            }

            None
        }
    }
}

/// Remember `record` until the next boot.
///
/// Written beside the file and renamed over it, so a restart that lands
/// mid-write finds the old record or the new one and never half of either. No
/// fsync: only a restart within this boot reads it, and that reads the page
/// cache, while a power cut is a reboot and makes the record stale anyway.
pub fn save(path: &Path, record: &AwaitingReboot) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }

    let partial = path.with_extension("partial");

    std::fs::write(&partial, serde_json::to_vec(record)?)?;
    std::fs::rename(&partial, path)
}

/// Forget the update, if one was remembered.
pub fn clear(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPDATE_ID: &str = "7f3c8e2a-5b1d-4c6e-9a0f-2d4b6c8e0a1f";

    fn record(boot_id: &str) -> AwaitingReboot {
        AwaitingReboot {
            update_id: UPDATE_ID.into(),
            boot_id: boot_id.into(),
        }
    }

    /// The restart this exists for: same boot, so the update is still on.
    #[test]
    fn a_restart_in_the_same_boot_finds_the_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("awaiting-reboot.json");

        save(&path, &record("boot-1")).unwrap();

        assert_eq!(load(&path, Some("boot-1")), Some(record("boot-1")));
        assert!(path.exists(), "a record still in force was removed");
    }

    /// After a reboot the update is over, whichever firmware came up.
    #[test]
    fn a_record_from_another_boot_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("awaiting-reboot.json");

        save(&path, &record("boot-1")).unwrap();

        assert_eq!(load(&path, Some("boot-2")), None);
        assert!(!path.exists(), "a stale record was left behind");
    }

    /// With no boot ID to compare, a restart and a reboot look the same, and
    /// naming an update that is over is the worse mistake: NervesHub would keep
    /// it open rather than hear that it ended.
    #[test]
    fn nothing_is_trusted_without_a_boot_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("awaiting-reboot.json");

        save(&path, &record("boot-1")).unwrap();

        assert_eq!(load(&path, None), None);
    }

    #[test]
    fn an_unreadable_record_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("awaiting-reboot.json");

        std::fs::write(&path, "{ not json").unwrap();

        assert_eq!(load(&path, Some("boot-1")), None);
        assert!(!path.exists(), "an unreadable record was left behind");
    }

    #[test]
    fn no_record_is_no_update() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(load(&dir.path().join("missing.json"), Some("boot-1")), None);
    }

    #[test]
    fn a_cleared_record_is_gone_and_clearing_twice_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("awaiting-reboot.json");

        save(&path, &record("boot-1")).unwrap();
        clear(&path).unwrap();
        clear(&path).unwrap();

        assert_eq!(load(&path, Some("boot-1")), None);
    }

    /// Linux always has one, and the whole mechanism rests on it.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_has_a_boot_id() {
        let id = boot_id().expect("a boot id");

        assert_eq!(boot_id().as_deref(), Some(id.as_str()), "it changed");
    }
}
