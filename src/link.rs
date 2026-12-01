//! The channel conversation, as pure functions over messages.
//!
//! Deliberately has no socket in it. The frames are the part most likely to be
//! subtly wrong — a topic that gets rewritten server-side, a join payload
//! missing a key that silently disables a feature — and they are testable only
//! if nothing here needs a server to run.
//!
//! The run loop that owns the socket is [`crate::agent`].

use serde_json::{json, Value};

use crate::config::Extensions as ExtensionsConfig;
use crate::extensions::{Extensions, Incoming, EXTENSIONS_TOPIC};
use crate::message::{event, Message, RefGenerator, CONTROL_TOPIC, DEVICE_TOPIC};
use crate::{Stage, UpdatePayload};

/// The shortest reschedule sent to NervesHub, in minutes. A shorter delay is
/// raised to this, as `nerves_hub_link` does, so a device that asks for 0 is
/// not offered the same update again straight away.
pub const MIN_RESCHEDULE_MINUTES: u64 = 5;

/// Something the run loop has to act on, beyond replying on the channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    None,
    /// The join was accepted. Carries the update the server offered in its
    /// reply, if any — a device that reconnects into a live deployment is told
    /// at join rather than by a separate `update`.
    Joined(Box<Option<UpdatePayload>>),
    /// The join was refused. Almost always the metadata: a version NervesHub
    /// cannot parse, or a product that does not accept this tool.
    JoinFailed(String),
    /// Download and install this.
    ApplyUpdate(Box<UpdatePayload>),
    /// An operator pressed Reboot.
    Reboot,
    /// An operator pressed Identify.
    Identify,
    /// The server closed or errored the channel.
    Reconnect,
    /// The platform attached these extensions. The caller confirms each with
    /// [`Link::extension`] and starts serving them.
    ExtensionsAttached(Vec<(String, Value)>),
    /// The platform asked what this device can serve, and said what it has.
    /// The caller answers with [`Link::join_extensions`].
    ///
    /// Carries the advertisement, or `None` when the platform sent one this
    /// agent cannot read -- which is treated the same as a platform too old to
    /// send one at all, since a malformed message should not cost a device
    /// every extension it has.
    ExtensionsRequested(Option<Value>),
    /// An extension was asked for something.
    Extension(Incoming),
    /// An operator ran a support script against this device.
    RunScript {
        reference: String,
        text: String,
    },
}

pub struct Link {
    refs: RefGenerator,
    join_ref: Option<String>,
    extensions_join_ref: Option<String>,
    joined: bool,
    device_api_version: String,
    update_tool: String,
    extensions: Extensions,
}

impl Link {
    pub fn new(
        device_api_version: impl Into<String>,
        update_tool: impl Into<String>,
        extensions: &ExtensionsConfig,
    ) -> Self {
        Self {
            refs: RefGenerator::default(),
            join_ref: None,
            extensions_join_ref: None,
            joined: false,
            device_api_version: device_api_version.into(),
            update_tool: update_tool.into(),
            extensions: Extensions::new(extensions),
        }
    }

    /// Whether any extension is offered. With none there is nothing to join.
    pub fn has_extensions(&self) -> bool {
        self.extensions.any()
    }

    pub fn extension_attached(&self, key: &str) -> bool {
        self.extensions.is_attached(key)
    }

    /// Join the extensions channel, offering what both sides can serve.
    ///
    /// Joined after the device channel, not before. Extension traffic is
    /// explicitly less important than an update, and a device that cannot get
    /// as far as reporting its firmware has nothing to gain from negotiating a
    /// health report.
    ///
    /// `advertisement` is what the platform said it has, from
    /// [`Action::ExtensionsRequested`]. `None` offers everything this agent
    /// implements, which is the right answer for a platform that does not
    /// advertise: it serves the versions it always did.
    pub fn join_extensions(&mut self, advertisement: Option<&Value>) -> Message {
        let reference = self.refs.next_ref();
        self.extensions_join_ref = Some(reference.clone());

        Message {
            join_ref: Some(reference.clone()),
            reference: Some(reference),
            topic: EXTENSIONS_TOPIC.into(),
            event: event::JOIN.into(),
            payload: self.extensions.join_payload(advertisement),
        }
    }

    /// A message on the extensions topic — a confirmation, or a reply.
    pub fn extension(&mut self, event: &str, payload: Value) -> Message {
        Message {
            join_ref: self.extensions_join_ref.clone(),
            reference: Some(self.refs.next_ref()),
            topic: EXTENSIONS_TOPIC.into(),
            event: event.into(),
            payload,
        }
    }

    pub fn joined(&self) -> bool {
        self.joined
    }

    /// The `phx_join` for the device topic.
    ///
    /// The topic is `device`, unqualified — NervesHub rewrites it to
    /// `device:<device_id>` in its own serializer, and a device does not know
    /// its device id.
    ///
    /// The metadata keys come from the caller rather than being fixed here,
    /// because they belong to the update tool. NervesHub reads a device's
    /// metadata through a per-tool callback: fwup devices send `nerves_fw_*`,
    /// ESP-IDF devices `esp_idf_*`, RAUC devices `rauc_*`. Naming them here
    /// would have every tool claim to be fwup.
    ///
    /// `currently_downloading` is the UUID of the firmware an install is
    /// writing, or `None` when nothing is installing, in which case the key is
    /// left out. NervesHub reads a join without it as a device that is not
    /// updating and abandons whatever update it had open for it: the update is
    /// recorded as abandoned and counted against the device as a failure, and
    /// the progress the install goes on to report belongs to no update. A
    /// device that reconnects mid-install has to say what it is installing.
    ///
    /// `current_update_id` is the `update_id` of the update the device is still
    /// working on: from the moment it applies it until it reboots into it, so
    /// it outlasts `currently_downloading` by the time a deferred reboot
    /// waits. NervesHub keeps that update open and abandons any other. Left
    /// out when the device is working on nothing, or on an update the server
    /// sent without an id.
    pub fn join(
        &mut self,
        params: &[(&str, Value)],
        currently_downloading: Option<&str>,
        current_update_id: Option<&str>,
    ) -> Message {
        let reference = self.refs.next_ref();
        self.join_ref = Some(reference.clone());

        let mut payload = json!({
            "device_api_version": self.device_api_version,
            // Sent explicitly rather than left to be inferred from the metadata
            // keys. NervesHub prefers a declaration when it gets one, and
            // sniffing exists for devices that predate the registry.
            "update_tool": self.update_tool,
        });

        if let Some(object) = payload.as_object_mut() {
            for (key, value) in params {
                object.insert((*key).to_string(), value.clone());
            }

            if let Some(uuid) = currently_downloading {
                object.insert("currently_downloading_uuid".to_string(), json!(uuid));
            }

            if let Some(id) = current_update_id.filter(|id| !id.is_empty()) {
                object.insert("current_update_id".to_string(), json!(id));
            }
        }

        Message {
            join_ref: Some(reference.clone()),
            reference: Some(reference),
            topic: DEVICE_TOPIC.into(),
            event: event::JOIN.into(),
            payload,
        }
    }

    pub fn heartbeat(&mut self) -> Message {
        Message {
            join_ref: None,
            reference: Some(self.refs.next_ref()),
            topic: CONTROL_TOPIC.into(),
            event: event::HEARTBEAT.into(),
            payload: json!({}),
        }
    }

    /// Download/install progress.
    ///
    /// The percentage goes in `value`, which is the key NervesHub matches on --
    /// `device_message(session, event, %{"value" => percent})`. It reads
    /// nothing else, and an unmatched message falls through to a catch-all that
    /// records `unhandled_in` telemetry and drops it. So a payload without
    /// `value` is not a partial report, it is silence: the server showed no
    /// progress at all for this agent until this key was added.
    ///
    /// `update_id` is the id the update came with, and every report about the
    /// update carries it: see [`with_update_id`].
    pub fn progress(&mut self, stage: Stage, percent: u8, update_id: Option<&str>) -> Message {
        self.device_message(
            event::UPDATE_PROGRESS,
            with_update_id(json!({ "stage": stage, "value": percent }), update_id),
        )
    }

    /// Report an outcome that is not progress — `ignored` or `failed`.
    /// NervesHub shows these against the deployment, which is the difference
    /// between a device that declined and one that fell off the net.
    ///
    /// `rescheduled` goes through [`Link::rescheduled`] instead: the server
    /// needs a delay with it and refuses the message without one.
    pub fn status(
        &mut self,
        status: &str,
        reason: Option<&str>,
        update_id: Option<&str>,
    ) -> Message {
        self.device_message(
            event::STATUS_UPDATE,
            with_update_id(json!({ "status": status, "reason": reason }), update_id),
        )
    }

    /// Ask NervesHub to hold off for `delay_minutes` whole minutes.
    ///
    /// `delay_for` is in minutes, which is what `nerves_hub_link` sends and
    /// what NervesHub's docs describe. Milliseconds read as minutes hold a
    /// device back 60,000 times longer than it asked for.
    ///
    /// `delay_for` is required, and not merely to be informative. The server
    /// matches `status_update("rescheduled", _, %{"delay_for" => delay_for}, _)`
    /// and computes `updates_blocked_until` from it — so without the key there
    /// is no matching clause, the call raises inside the device's channel
    /// process, and the deferral the device asked for never happens.
    ///
    /// A delay under [`MIN_RESCHEDULE_MINUTES`] is sent as that minimum.
    pub fn rescheduled(
        &mut self,
        delay_minutes: u64,
        reason: &str,
        update_id: Option<&str>,
    ) -> Message {
        self.device_message(
            event::STATUS_UPDATE,
            with_update_id(
                json!({
                    "status": "rescheduled",
                    "reason": reason,
                    "delay_for": delay_minutes.max(MIN_RESCHEDULE_MINUTES),
                }),
                update_id,
            ),
        )
    }

    /// The answer to a `scripts/run`, carrying the ref it came with.
    ///
    /// NervesHub drops the ref after 15 seconds, so a late answer is discarded
    /// server-side. The agent's own script timeout is what keeps this inside
    /// that window.
    pub fn script_result(&mut self, payload: Value) -> Message {
        self.device_message(event::SCRIPTS_RUN, payload)
    }

    pub fn rebooting(&mut self) -> Message {
        self.device_message(event::REBOOTING, json!({}))
    }

    pub fn firmware_validated(&mut self) -> Message {
        self.device_message(event::FIRMWARE_VALIDATED, json!({}))
    }

    fn device_message(&mut self, event: &str, payload: Value) -> Message {
        Message {
            join_ref: self.join_ref.clone(),
            reference: Some(self.refs.next_ref()),
            topic: DEVICE_TOPIC.into(),
            event: event.into(),
            payload,
        }
    }

    /// Fold an incoming frame into the link's state and say what it means.
    pub fn handle(&mut self, message: &Message) -> Action {
        if message.topic == EXTENSIONS_TOPIC {
            return self.handle_extensions(message);
        }

        match message.event.as_str() {
            event::REPLY if message.reference == self.join_ref => {
                let ok = message.payload.get("status").and_then(Value::as_str) == Some("ok");

                if ok {
                    self.joined = true;

                    let update = message
                        .reply_response()
                        .and_then(|response| {
                            serde_json::from_value::<UpdatePayload>(response.clone()).ok()
                        })
                        .filter(|update| update.update_available);

                    Action::Joined(Box::new(update))
                } else {
                    self.joined = false;

                    let reason = message
                        .reply_response()
                        .and_then(|r| r.get("reason"))
                        .and_then(|r| r.as_str())
                        .unwrap_or("unknown")
                        .to_string();

                    Action::JoinFailed(reason)
                }
            }

            event::UPDATE => match serde_json::from_value::<UpdatePayload>(message.payload.clone())
            {
                Ok(update) if update.update_available => Action::ApplyUpdate(Box::new(update)),
                // `update_available: false` is normal — it is how the server
                // says a deployment no longer applies to this device.
                _ => Action::None,
            },

            event::SCRIPTS_RUN => {
                let reference = message.payload.get("ref").and_then(Value::as_str);
                let text = message.payload.get("text").and_then(Value::as_str);

                match (reference, text) {
                    (Some(reference), Some(text)) => Action::RunScript {
                        reference: reference.to_string(),
                        text: text.to_string(),
                    },
                    // Nothing to answer to without a ref, and nothing to run
                    // without text. Both would be a server bug.
                    _ => Action::None,
                }
            }

            event::EXTENSIONS_GET => {
                Action::ExtensionsRequested(message.payload.get("extensions").cloned())
            }

            event::REBOOT => Action::Reboot,
            event::IDENTIFY => Action::Identify,

            event::CLOSE | event::ERROR => {
                self.joined = false;
                self.extensions.reset();
                Action::Reconnect
            }

            _ => Action::None,
        }
    }

    fn handle_extensions(&mut self, message: &Message) -> Action {
        if message.event == event::REPLY && message.reference == self.extensions_join_ref {
            let ok = message.payload.get("status").and_then(Value::as_str) == Some("ok");

            if !ok {
                // Not fatal. Extensions are meant to be refusable, and a device
                // that gives up its session over one would be trading an update
                // path for a health report.
                log::warn!("extensions join refused: {}", message.payload);
                return Action::None;
            }

            // The reply is the attach list: the subset the platform wants,
            // which is narrower than what was offered.
            let attach_list: Vec<String> = message
                .reply_response()
                .and_then(|response| serde_json::from_value(response.clone()).ok())
                .unwrap_or_default();

            return Action::ExtensionsAttached(self.extensions.attach(&attach_list));
        }

        match self.extensions.handle(&message.event, &message.payload) {
            Some(incoming) => Action::Extension(incoming),
            None => Action::None,
        }
    }
}

/// Name the update a report is about.
///
/// NervesHub applies a report that carries `update_id` to that update, and
/// ignores it if the update is no longer the one in progress, so a late report
/// about an update the device has moved on from cannot land on the next one. A
/// report without it goes to whatever update is in progress, which is all an
/// older NervesHub, one that sends no id, ever does. So with no id the key is
/// left out, not sent as `null` or `""`.
fn with_update_id(mut payload: Value, update_id: Option<&str>) -> Value {
    if let (Some(object), Some(id)) = (
        payload.as_object_mut(),
        update_id.filter(|id| !id.is_empty()),
    ) {
        object.insert("update_id".to_string(), json!(id));
    }

    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FirmwareMeta;

    /// What the fwup tool sends. Built here rather than imported so the test
    /// pins the wire names independently of the code that produces them.
    fn fwup_params() -> Vec<(&'static str, Value)> {
        vec![
            ("nerves_fw_uuid", json!("abc-123")),
            ("nerves_fw_version", json!("1.0.0")),
            ("nerves_fw_product", json!("gateway")),
        ]
    }

    /// NervesHub matches `%{"value" => percent}` and drops anything else into
    /// an `unhandled_in` counter. This assertion is the whole contract.
    #[test]
    fn progress_reports_the_percentage_under_value() {
        let mut link = Link::new("2.2.0", "fwup", &ExtensionsConfig::default());
        let message = link.progress(Stage::Updating, 42, None);

        assert_eq!(message.event, event::UPDATE_PROGRESS);
        assert_eq!(message.payload["value"], json!(42));
        assert_eq!(message.payload["stage"], json!("updating"));
    }

    /// Without `delay_for` the server has no matching clause for a reschedule,
    /// so the call raises rather than blocking updates for the delay asked for.
    #[test]
    fn a_reschedule_carries_the_delay() {
        let mut link = Link::new("2.2.0", "fwup", &ExtensionsConfig::default());
        let message = link.rescheduled(15, "busy", None);

        assert_eq!(message.event, event::STATUS_UPDATE);
        assert_eq!(message.payload["status"], json!("rescheduled"));
        assert_eq!(message.payload["delay_for"], json!(15));
        assert_eq!(message.payload["reason"], json!("busy"));
    }

    /// `nerves_hub_link` never asks for less than five minutes, and neither
    /// does the agent.
    #[test]
    fn a_reschedule_is_at_least_five_minutes() {
        let mut link = Link::new("2.2.0", "fwup", &ExtensionsConfig::default());

        for asked in [0, 1, 4] {
            let message = link.rescheduled(asked, "busy", None);
            assert_eq!(message.payload["delay_for"], json!(5), "asked for {asked}");
        }

        let message = link.rescheduled(5, "busy", None);
        assert_eq!(message.payload["delay_for"], json!(5));
    }

    #[allow(dead_code)]
    fn firmware() -> FirmwareMeta {
        FirmwareMeta {
            uuid: Some("abc-123".into()),
            version: Some("1.0.0".into()),
            product: Some("gateway".into()),
            platform: Some("rpi4".into()),
            architecture: Some("arm".into()),
        }
    }

    #[test]
    fn the_join_topic_is_unqualified() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let join = link.join(&fwup_params(), None, None);

        assert_eq!(join.topic, "device");
        assert_eq!(join.payload["update_tool"], "fwup");
        assert_eq!(join.payload["nerves_fw_uuid"], "abc-123");
    }

    /// NervesHub keeps the inflight update of a device that joins saying what
    /// it is downloading, and abandons it otherwise.
    #[test]
    fn a_join_mid_install_names_the_firmware_being_installed() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let join = link.join(&fwup_params(), Some("def-456"), None);

        assert_eq!(join.payload["currently_downloading_uuid"], "def-456");

        // The running firmware is still the running firmware: the new one is
        // going into the other slot.
        assert_eq!(join.payload["nerves_fw_uuid"], "abc-123");
    }

    /// Left out rather than sent as `null`, as the ESP32 agent does. NervesHub
    /// treats the two the same.
    #[test]
    fn an_idle_join_leaves_currently_downloading_uuid_out() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let join = link.join(&fwup_params(), None, None);

        assert!(
            join.payload.get("currently_downloading_uuid").is_none(),
            "an idle join sent {}",
            join.payload
        );
        assert!(
            join.payload.get("current_update_id").is_none(),
            "an idle join sent {}",
            join.payload
        );
    }

    const UPDATE_ID: &str = "7f3c8e2a-5b1d-4c6e-9a0f-2d4b6c8e0a1f";

    /// Mid-install, the join names the update as well as the firmware.
    /// `currently_downloading_uuid` stays for NervesHubs that only read that.
    #[test]
    fn a_join_mid_install_names_the_update() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let join = link.join(&fwup_params(), Some("def-456"), Some(UPDATE_ID));

        assert_eq!(join.payload["current_update_id"], UPDATE_ID);
        assert_eq!(join.payload["currently_downloading_uuid"], "def-456");
    }

    /// Installed and waiting for a reboot the application deferred: nothing is
    /// downloading, but the device is still working on the update, and a join
    /// without its id would have NervesHub abandon an update that worked.
    #[test]
    fn a_join_awaiting_a_reboot_names_the_update_and_no_download() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let join = link.join(&fwup_params(), None, Some(UPDATE_ID));

        assert_eq!(join.payload["current_update_id"], UPDATE_ID);
        assert!(
            join.payload.get("currently_downloading_uuid").is_none(),
            "a join awaiting a reboot sent {}",
            join.payload
        );
    }

    /// An update from a NervesHub that sends no id: the join says what is
    /// downloading, as it always did, and nothing about an id.
    #[test]
    fn a_join_mid_install_without_an_id_leaves_current_update_id_out() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        for id in [None, Some("")] {
            let join = link.join(&fwup_params(), Some("def-456"), id);

            assert_eq!(join.payload["currently_downloading_uuid"], "def-456");
            assert!(
                join.payload.get("current_update_id").is_none(),
                "with {id:?} the join sent {}",
                join.payload
            );
        }
    }

    /// Every report about an update, whatever it says, names the update.
    #[test]
    fn every_report_about_an_update_names_it() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        let reports = [
            link.status("started", None, Some(UPDATE_ID)),
            link.progress(Stage::Downloading, 5, Some(UPDATE_ID)),
            link.progress(Stage::Updating, 100, Some(UPDATE_ID)),
            link.status("completed", None, Some(UPDATE_ID)),
            link.status("failed", Some("checksum mismatch"), Some(UPDATE_ID)),
            link.status("ignored", Some("not now"), Some(UPDATE_ID)),
            link.rescheduled(15, "busy", Some(UPDATE_ID)),
        ];

        for report in reports {
            assert_eq!(
                report.payload["update_id"], UPDATE_ID,
                "{} {} did not name its update",
                report.event, report.payload
            );
        }
    }

    /// The id rides alongside what each report already said, not instead of
    /// any of it.
    #[test]
    fn naming_the_update_changes_nothing_else_in_a_report() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        let progress = link.progress(Stage::Updating, 42, Some(UPDATE_ID));
        assert_eq!(progress.event, event::UPDATE_PROGRESS);
        assert_eq!(progress.payload["value"], json!(42));
        assert_eq!(progress.payload["stage"], json!("updating"));

        let failed = link.status("failed", Some("no space"), Some(UPDATE_ID));
        assert_eq!(failed.event, event::STATUS_UPDATE);
        assert_eq!(failed.payload["status"], json!("failed"));
        assert_eq!(failed.payload["reason"], json!("no space"));

        let rescheduled = link.rescheduled(15, "busy", Some(UPDATE_ID));
        assert_eq!(rescheduled.payload["status"], json!("rescheduled"));
        assert_eq!(rescheduled.payload["delay_for"], json!(15));
        assert_eq!(rescheduled.payload["reason"], json!("busy"));
    }

    /// With no id, a report leaves the key out rather than sending `null` or
    /// `""`. NervesHub reads both as no id today, but a missing key is what an
    /// older client sends, and is the one shape every server version expects.
    #[test]
    fn a_report_about_an_update_without_an_id_leaves_the_key_out() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        for id in [None, Some("")] {
            let reports = [
                link.status("started", None, id),
                link.progress(Stage::Downloading, 5, id),
                link.status("completed", None, id),
                link.status("failed", Some("checksum mismatch"), id),
                link.status("ignored", Some("not now"), id),
                link.rescheduled(15, "busy", id),
            ];

            for report in reports {
                assert!(
                    report.payload.get("update_id").is_none(),
                    "with {id:?}, {} sent {}",
                    report.event,
                    report.payload
                );
            }
        }
    }

    fn update_push(payload: Value) -> Message {
        Message {
            join_ref: None,
            reference: None,
            topic: "device".into(),
            event: "update".into(),
            payload,
        }
    }

    #[test]
    fn an_update_carries_its_id() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        let push = update_push(json!({
            "update_available": true,
            "firmware_url": "https://example.test/f.fw",
            "firmware_meta": { "uuid": "def-456" },
            "update_id": UPDATE_ID,
        }));

        match link.handle(&push) {
            Action::ApplyUpdate(update) => {
                assert_eq!(update.update_id.as_deref(), Some(UPDATE_ID))
            }
            other => panic!("expected ApplyUpdate, got {other:?}"),
        }
    }

    /// An older NervesHub sends no id. A newer one with no attempt to name
    /// sends `null`. Neither is a reason not to install, and a malformed id is
    /// not either: it is dropped and the update goes ahead without one.
    #[test]
    fn an_update_without_a_usable_id_is_still_an_update() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        for id in [None, Some(json!(null)), Some(json!("")), Some(json!(42))] {
            let mut payload = json!({
                "update_available": true,
                "firmware_url": "https://example.test/f.fw",
                "firmware_meta": { "uuid": "def-456" },
            });

            if let Some(id) = &id {
                payload["update_id"] = id.clone();
            }

            match link.handle(&update_push(payload)) {
                Action::ApplyUpdate(update) => {
                    assert_eq!(update.update_id, None, "update_id {id:?}")
                }
                other => panic!("update_id {id:?}: expected ApplyUpdate, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_join_reply_carrying_an_update_is_acted_on() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let join = link.join(&fwup_params(), None, None);

        let reply = Message {
            join_ref: join.join_ref.clone(),
            reference: join.reference.clone(),
            topic: "device".into(),
            event: "phx_reply".into(),
            payload: json!({
                "status": "ok",
                "response": {
                    "update_available": true,
                    "firmware_url": "https://example.test/f.fw",
                    "firmware_meta": { "uuid": "def-456" },
                    "update_id": UPDATE_ID
                }
            }),
        };

        match link.handle(&reply) {
            Action::Joined(update) => {
                let update = update.expect("an update was offered at join");
                assert_eq!(update.update_id.as_deref(), Some(UPDATE_ID));
                assert_eq!(
                    update.firmware_meta.unwrap().uuid,
                    Some("def-456".to_string())
                );
            }
            other => panic!("expected Joined, got {other:?}"),
        }

        assert!(link.joined());
    }

    #[test]
    fn an_update_saying_nothing_is_available_is_not_an_update() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());

        let message = Message {
            join_ref: None,
            reference: None,
            topic: "device".into(),
            event: "update".into(),
            payload: json!({ "update_available": false }),
        };

        assert_eq!(link.handle(&message), Action::None);
    }

    #[test]
    fn a_closed_channel_asks_for_a_reconnect() {
        let mut link = Link::new("2.2.0", "fwup", &Default::default());
        let _ = link.join(&fwup_params(), None, None);

        let close = Message {
            join_ref: None,
            reference: None,
            topic: "device".into(),
            event: "phx_close".into(),
            payload: json!({}),
        };

        assert_eq!(link.handle(&close), Action::Reconnect);
        assert!(!link.joined());
    }
}
