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
    pub async fn report(&self) -> Value {
        let resolving: Vec<_> = self
            .sources
            .iter()
            .cloned()
            .map(|source| {
                tokio::spawn(async move {
                    let resolved = resolve(&source).await;
                    (source.service, resolved)
                })
            })
            .collect();

        let mut identities = Vec::new();

        // Collected in the order they were configured.
        for task in resolving {
            match task.await {
                Ok((_, Ok(identity))) => identities.push(identity),
                Ok((service, Err(e))) => log::warn!("network_identity: {service} — {e}"),
                Err(e) => log::warn!("network_identity: {e}"),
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
