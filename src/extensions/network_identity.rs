//! Identities the device holds on networks NervesHub does not run.
//!
//! An iroh endpoint id, a Tailscale or NetBird peer key, a WireGuard public
//! key. NervesHub asks once on attach and does not poll — an identity is
//! long-lived by construction — though a device whose details have moved can
//! report again at any time.
//!
//! ```text
//! <- network_identity:request   {}
//! -> network_identity:report    {"identities": [{"service": .., "identifier": ..}]}
//! ```
//!
//! # Why this is configured rather than detected
//!
//! Four services, each with its own CLI, its own output format, and its own
//! version skew. An agent that tried to know all of them would be wrong about
//! one of them within a release, and wrong in the direction of reporting a
//! confidently incorrect key.
//!
//! So the agent is told where to look. An identity is either a literal value or
//! a command to run, and a command that emits JSON can be pointed at a field so
//! that the common cases need no `jq` on the device.

use serde_json::{json, Value};

use crate::config::{IdentitySource, NetworkIdentityConfig};

pub struct NetworkIdentity {
    sources: Vec<IdentitySource>,
}

impl NetworkIdentity {
    pub fn new(config: &NetworkIdentityConfig) -> Self {
        Self {
            sources: config.identities.clone(),
        }
    }

    /// Collect every identity that resolves, in the shape `report` expects.
    ///
    /// A source that fails is logged and skipped rather than failing the
    /// report. A device running Tailscale but not WireGuard should not lose its
    /// Tailscale identity because `wg` is not installed — and on a device where
    /// nothing resolves, an empty list is still a true answer.
    ///
    /// The sources are resolved at once, not in turn. Each command has its own
    /// time limit, and the session loop waits on this: one after another, four
    /// commands waiting on a daemon that is down would hold it for four limits.
    ///
    /// They are awaited here rather than spawned, so a caller that goes away
    /// takes them with it, and their commands are killed then, not at their
    /// own limit.
    pub async fn report(&self) -> Value {
        // In the order they were configured.
        let resolved = futures_util::future::join_all(
            self.sources
                .iter()
                .map(|source| async move { (source, resolve(source).await) }),
        )
        .await;

        let mut identities = Vec::new();

        for (source, resolved) in resolved {
            match resolved {
                Ok(identity) => identities.push(identity),
                Err(e) => log::warn!("network_identity: {}: {e}", source.service),
            }
        }

        json!({ "identities": identities })
    }
}

async fn resolve(source: &IdentitySource) -> Result<Value, String> {
    let identifier = match (&source.identifier, &source.command) {
        (Some(identifier), _) => identifier.clone(),

        (None, Some(command)) => {
            let raw = run(command).await?;

            match &source.json_pointer {
                Some(pointer) => {
                    let value: Value = serde_json::from_str(&raw)
                        .map_err(|e| format!("{command:?} did not emit JSON: {e}"))?;

                    value
                        .pointer(pointer)
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            format!("{pointer} is not a string in the output of {command:?}")
                        })?
                        .to_string()
                }
                // The first line, not the whole output: a CLI that prints a key
                // followed by a blank line is the normal case, and a trailing
                // newline in an identifier is the kind of thing that only shows
                // up as a mismatch much later.
                None => raw.lines().next().unwrap_or("").trim().to_string(),
            }
        }

        (None, None) => return Err("has neither an identifier nor a command".into()),
    };

    if identifier.is_empty() {
        return Err("resolved to nothing".into());
    }

    let mut identity = json!({
        "service": source.service,
        "identifier": identifier,
    });

    if let Some(object) = identity.as_object_mut() {
        if let Some(instance) = &source.instance {
            object.insert("instance".into(), json!(instance));
        }

        if !source.details.is_empty() {
            object.insert("details".into(), json!(source.details));
        }
    }

    Ok(identity)
}

async fn run(command: &str) -> Result<String, String> {
    let output = super::run_command(command).await?;

    if !output.status.success() {
        return Err(format!(
            "{command:?} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn source(service: &str) -> IdentitySource {
        IdentitySource {
            service: service.into(),
            identifier: None,
            command: None,
            json_pointer: None,
            instance: None,
            details: BTreeMap::new(),
        }
    }

    /// A report the session gives up on takes its commands with it, rather
    /// than leaving them to run out their own limit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_report_given_up_on_kills_its_commands() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");

        let identity = NetworkIdentity {
            sources: vec![IdentitySource {
                command: Some(format!("sleep 600 & echo $! > {}; wait", pidfile.display())),
                ..source("wireguard")
            }],
        };

        let report = identity.report();
        let given_up = tokio::time::timeout(std::time::Duration::from_millis(300), report).await;

        assert!(
            given_up.is_err(),
            "the report should still have been running"
        );

        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let pid = pid.trim();

        for _ in 0..50 {
            // Empty once it is gone; `Z` while it waits to be reaped.
            let ps = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&ps.stdout);

            if stat.trim().is_empty() || stat.trim().starts_with('Z') {
                return;
            }

            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        panic!("the command's child {pid} outlived the report");
    }

    /// One limit for the report, however many sources it has.
    #[tokio::test]
    async fn sources_are_resolved_at_once() {
        let sources = (0..4)
            .map(|n| IdentitySource {
                command: Some(format!("sleep 0.5; echo key-{n}")),
                ..source("wireguard")
            })
            .collect();

        let identity = NetworkIdentity { sources };
        let started = std::time::Instant::now();

        let report = identity.report().await;

        let reported: Vec<_> = report["identities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|identity| identity["identifier"].as_str().unwrap().to_string())
            .collect();

        // All of them, in the order configured, in about the time of one.
        assert_eq!(reported, ["key-0", "key-1", "key-2", "key-3"]);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1500),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_literal_identifier_is_reported_as_is() {
        let mut s = source("iroh");
        s.identifier = Some("abc123".into());

        let identity = resolve(&s).await.unwrap();

        assert_eq!(identity["service"], "iroh");
        assert_eq!(identity["identifier"], "abc123");
    }

    #[tokio::test]
    async fn a_command_gives_its_first_line() {
        let mut s = source("wireguard");
        s.command = Some("printf 'thekey=\\n\\n'".into());

        let identity = resolve(&s).await.unwrap();

        assert_eq!(identity["identifier"], "thekey=");
    }

    #[tokio::test]
    async fn a_json_pointer_reaches_into_the_output() {
        let mut s = source("tailscale");
        s.command = Some(r#"printf '{"Self":{"PublicKey":"nodekey:abc"}}'"#.into());
        s.json_pointer = Some("/Self/PublicKey".into());

        let identity = resolve(&s).await.unwrap();

        assert_eq!(identity["identifier"], "nodekey:abc");
    }

    #[tokio::test]
    async fn a_missing_pointer_is_an_error_not_an_empty_identity() {
        let mut s = source("tailscale");
        s.command = Some(r#"printf '{"Self":{}}'"#.into());
        s.json_pointer = Some("/Self/PublicKey".into());

        assert!(resolve(&s).await.is_err());
    }

    #[tokio::test]
    async fn one_failing_source_does_not_lose_the_others() {
        let mut working = source("iroh");
        working.identifier = Some("abc".into());

        let broken = source("wireguard");

        let identity = NetworkIdentity {
            sources: vec![broken, working],
        };

        let report = identity.report().await;
        let identities = report["identities"].as_array().unwrap();

        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0]["service"], "iroh");
    }
}
