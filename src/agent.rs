//! The run loop.

use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};

use crate::config::{Config, UpdateToolConfig};
use crate::error::Error;
use crate::extensions::{
    geo::Geo, health::Health, logging, network_identity::NetworkIdentity, Incoming,
};
use crate::ipc::policy::{decide_reboot, decide_update, Decided};
use crate::ipc::protocol::{
    ConnectionState, Event, Method, RebootDecision, Response, ResponseBody, UpdateDecision,
    UpdateStatus,
};
use crate::ipc::{Command, Ipc, Shared};
use crate::link::{Action, Link};
use crate::message::DEVICE_API_VERSION;
use crate::transport::Transport;
use crate::update_tool::UpdateTool;
use crate::{FirmwareMeta, Stage, UpdatePayload};
use serde_json::json;

/// How long to wait for `extensions:get` before offering extensions anyway.
///
/// Far longer than a round trip, and short enough that the only visible cost
/// against a platform that does not advertise is a few seconds of delay before
/// the first health report.
const EXTENSIONS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The configured update tool.
///
/// An enum rather than `Box<dyn UpdateTool>` because installing is async and
/// the trait is not — the sandbox streams a download, and a real tool will want
/// to read a child process's output without blocking the loop. Async traits
/// would work; a three-armed enum is less machinery for the same thing.
pub enum Tool {
    #[cfg(feature = "sandbox")]
    Sandbox(crate::update_tool::sandbox::Sandbox),
    #[cfg(feature = "fwup")]
    Fwup(crate::update_tool::fwup::Fwup),
    #[cfg(feature = "rauc")]
    Rauc(crate::update_tool::rauc::Rauc),
}

impl Tool {
    pub fn build(config: &UpdateToolConfig) -> Result<Self, Error> {
        match config {
            #[cfg(feature = "sandbox")]
            UpdateToolConfig::Sandbox(c) => Ok(Tool::Sandbox(
                crate::update_tool::sandbox::Sandbox::new(c.clone())?,
            )),

            #[cfg(feature = "fwup")]
            UpdateToolConfig::Fwup(c) => {
                Ok(Tool::Fwup(crate::update_tool::fwup::Fwup::new(c.clone())?))
            }

            #[cfg(feature = "rauc")]
            UpdateToolConfig::Rauc(c) => {
                Ok(Tool::Rauc(crate::update_tool::rauc::Rauc::new(c.clone())?))
            }

            #[allow(unreachable_patterns)]
            other => Err(Error::Config(format!(
                "update tool {} is configured but not built into this binary",
                other.tool_name()
            ))),
        }
    }

    fn as_trait(&self) -> &dyn UpdateTool {
        match self {
            #[cfg(feature = "sandbox")]
            Tool::Sandbox(t) => t,
            #[cfg(feature = "fwup")]
            Tool::Fwup(t) => t,
            #[cfg(feature = "rauc")]
            Tool::Rauc(t) => t,
        }
    }

    pub fn current_firmware(&self) -> Result<FirmwareMeta, Error> {
        self.as_trait().current_firmware()
    }

    pub fn boot_state(&self) -> Result<crate::update_tool::BootState, Error> {
        self.as_trait().boot_state()
    }

    pub fn name(&self) -> &'static str {
        self.as_trait().name()
    }

    /// Everything this tool tells the server on join, metadata included.
    ///
    /// The key names belong to the tool, not to the agent: NervesHub reads a
    /// device's metadata through a per-tool callback, so a RAUC device sending
    /// `nerves_fw_uuid` would be read by the fwup reader and understood as
    /// nothing at all.
    pub fn join_params(&self, firmware: &FirmwareMeta) -> Vec<(&'static str, serde_json::Value)> {
        match self {
            #[cfg(feature = "sandbox")]
            Tool::Sandbox(_) => nerves_fw_params(firmware),

            #[cfg(feature = "fwup")]
            Tool::Fwup(t) => {
                let mut params = nerves_fw_params(firmware);

                // What decides whether this device may be sent a delta. A
                // device that stays quiet is assumed too old for one.
                params.push(("fwup_version", json!(t.version())));
                params
            }

            #[cfg(feature = "rauc")]
            Tool::Rauc(t) => vec![
                ("rauc_uuid", json!(firmware.uuid)),
                ("rauc_version", json!(firmware.version)),
                ("rauc_platform", json!(firmware.platform)),
                ("rauc_product", json!(firmware.product)),
                // Absent from slot status — the server fills it in from the
                // firmware it matches by uuid.
                ("rauc_architecture", json!(firmware.architecture)),
                ("rauc_compatible", json!(t.compatible())),
                ("rauc_tool_version", json!(t.version())),
            ],
        }
    }

    async fn install(
        &mut self,
        update: &UpdatePayload,
        client: &crate::http::Client,
        progress: impl FnMut(Stage, u8),
    ) -> Result<crate::update_tool::Installed, Error> {
        match self {
            #[cfg(feature = "sandbox")]
            Tool::Sandbox(t) => t.install_async(update, client, progress).await,

            #[cfg(feature = "fwup")]
            Tool::Fwup(t) => t.install_async(update, client, progress).await,

            #[cfg(feature = "rauc")]
            Tool::Rauc(t) => t.install_async(update, client, progress).await,
        }
    }

    fn mark_valid(&mut self) -> Result<(), Error> {
        match self {
            #[cfg(feature = "sandbox")]
            Tool::Sandbox(t) => t.mark_valid(),
            #[cfg(feature = "fwup")]
            Tool::Fwup(t) => t.mark_valid(),
            #[cfg(feature = "rauc")]
            Tool::Rauc(t) => t.mark_valid(),
        }
    }
}

pub struct Agent {
    config: Config,
    identifier: String,
    /// `None` only while an install owns it.
    ///
    /// `Tool::install` needs `&mut Tool`, and an install runs as a task so that
    /// it cannot hold up the session loop. A task cannot borrow from here, so
    /// it takes the tool and hands it back when it finishes. Everything that
    /// reaches for the tool has to cope with an install being in progress --
    /// which is a true statement about the device, not an inconvenience of the
    /// representation.
    tool: Option<Tool>,
    ipc: Ipc,
    commands: mpsc::Receiver<Command>,
    http: crate::http::Client,
    health: Health,
    geo: Geo,
    network_identity: NetworkIdentity,
    /// Finished support scripts, waiting to be sent back. Scripts run in their
    /// own tasks so a slow one cannot hold up heartbeats or an update.
    script_results: (
        mpsc::Sender<crate::scripts::Outcome>,
        mpsc::Receiver<crate::scripts::Outcome>,
    ),
    /// Log lines waiting to be shipped. `None` when the extension is off, in
    /// which case nothing is tailing anything.
    logs: Option<mpsc::Receiver<serde_json::Value>>,
    /// Log lines waiting for the next flush.
    ///
    /// Everything the tail produces waits here for up to a second and then
    /// goes out as one message. Outlives a session, like the tail that fills
    /// it: what a device writes while it is negotiating is what a reconnect is
    /// usually about, and the platform will not take it until the extension is
    /// attached.
    pending_logs: logging::Pending,
    shell: Option<ShellSession>,
    /// The install in flight, if there is one.
    install: Option<InstallSession>,
    /// The question the controller is deciding, if there is one.
    ///
    /// Outlives a session, like an install: the answer is about the device,
    /// not the socket, and is acted on in whichever session is up when it
    /// comes. One at a time, and never alongside an install: an update is
    /// asked about before its install starts, and a reboot after it ends.
    question: Option<Question>,
    /// What the device was running when the tool was last available.
    ///
    /// An install owns the tool, so `current_firmware` cannot be asked during
    /// one. A reconnect mid-install still has to say what it is running, and
    /// the answer has not changed -- the new firmware is going into the other
    /// slot and is not running yet.
    firmware: Option<FirmwareMeta>,
    /// The join the tool last asked for, for the same reason as `firmware`.
    ///
    /// `join_params` needs the tool for more than metadata -- fwup adds its own
    /// version, RAUC adds its compatible string -- so a reconnect during an
    /// install cannot build one. Without this cached, such a reconnect could
    /// not join at all, and since the tool only comes back through a live
    /// session, it could never join again: the agent would back off and retry
    /// forever with the firmware sitting installed and unreported.
    join_params: Option<Vec<(&'static str, serde_json::Value)>>,
    /// Which tool this is. Static for the life of the process, and needed on
    /// every join, including the ones an install is holding the tool through.
    tool_name: &'static str,
    /// The `update_id` of an update that installed and is waiting for its
    /// reboot.
    ///
    /// The device is still working on that update until it reboots into it,
    /// and says so on every join (`current_update_id`). Kept in
    /// `reboot.state_file` as well, so a restart before the reboot says so
    /// too. `None` once another update starts, and for an update sent without
    /// an id.
    awaiting_reboot: Option<String>,
    /// This boot's ID, which is what makes `awaiting_reboot` safe to keep in a
    /// file. `None` off Linux, where nothing is kept.
    boot_id: Option<String>,
    /// A boot was marked valid and NervesHub has not been told, for want of a
    /// session or because the send failed. Said on the next join.
    validation_unreported: bool,
}

/// A running shell and the output still to be sent from it.
struct ShellSession {
    shell: crate::extensions::local_shell::Shell,
    output: mpsc::Receiver<String>,
}

/// An install running as a task, and the two things the session loop needs
/// from it: progress as it happens, and the tool back when it is done.
struct InstallSession {
    /// The firmware being installed, from the update that started it. Its UUID
    /// goes on every join until the install ends.
    firmware: FirmwareMeta,
    /// The id NervesHub sent the update with. Every report about the install
    /// carries it, and so does every join until the install ends -- and past
    /// that, if it ends waiting for a reboot.
    update_id: Option<String>,
    progress: mpsc::UnboundedReceiver<(Stage, u8)>,
    #[allow(clippy::type_complexity)]
    task: tokio::task::JoinHandle<(Tool, Result<crate::update_tool::Installed, Error>)>,
}

/// A question put to the controller, waiting for its answer in a task.
///
/// The controller has `ask_timeout_secs` to answer, 30 by default, and an
/// application showing a prompt to a person may take all of it. Awaited inside
/// a `select!` arm, that wait stopped the whole session loop: no heartbeats
/// went out and no frames were read, so NervesHub could drop the socket, and
/// the loop's own check for a silent server ended the session at the next tick
/// with the server's replies still unread. Asked from a task, the loop carries
/// on and acts on the answer when it comes, which is how an install already
/// runs.
struct Question {
    about: Subject,
    /// `None` when the controller left or did not answer in time, as
    /// [`Ipc::ask`] has it.
    answer: tokio::task::JoinHandle<Option<Response>>,
}

/// What a [`Question`] is about, and what its answer is acted on with.
enum Subject {
    /// `update_available`. Boxed: an update is far larger than the other
    /// variant, and the payload is what gets installed if the answer is yes.
    Update(Box<UpdatePayload>),
    /// `reboot_request`, for the update that just installed. That update is
    /// already in `awaiting_reboot`, so there is nothing more to carry.
    Reboot,
}

impl Agent {
    pub async fn new(config: Config, identifier: String, tool: Tool) -> Result<Self, Error> {
        let shared = Arc::new(Mutex::new(Shared {
            identifier: identifier.clone(),
            update_tool: tool.name().to_string(),
            connection: Some(ConnectionState::Disconnected),
            // Populated before anything connects. What the device is running is
            // a fact about the device, not about the session, and an
            // application asking while the network is down should be told what
            // it is running rather than `null`.
            firmware: tool.current_firmware().ok(),
            // Read from the device, not remembered from an install. After a
            // reboot into new firmware the agent has installed nothing this
            // run, and it still owes a validation — an agent that only tracked
            // its own installs would report `false` on exactly the boot where
            // it matters.
            pending_validation: matches!(
                tool.boot_state(),
                Ok(crate::update_tool::BootState::PendingValidation)
            ),
            ..Default::default()
        }));

        let (ipc, commands) = Ipc::bind(
            &config.ipc.socket,
            config.ipc.mode,
            config.ipc.group.as_deref(),
            shared,
        )
        .await?;

        // The firmware download follows whatever TLS decision the socket made.
        // Two different answers would be worse than one wrong one: a device
        // that trusts the server but not its firmware host is not more secure,
        // it just fails somewhere less obvious.
        let http = crate::http::Client::new(&config)?;

        // The log tail starts once, not per session. A reconnect should not
        // restart journalctl, and a source that dies is a problem worth seeing
        // rather than one papered over by the next reconnect.
        let logs = if config.extensions.logging.enabled {
            Some(logging::spawn(&config.extensions.logging)?)
        } else {
            None
        };

        let pending_lines = logging::pending_lines(config.extensions.logging.max_lines_per_batch);

        let geo = Geo::new(config.extensions.geo.source.clone());
        let network_identity = NetworkIdentity::new(&config.extensions.network_identity);

        let firmware = tool.current_firmware().ok();
        let join_params = firmware.as_ref().map(|f| tool.join_params(f));
        let tool_name = tool.name();

        // An update this process did not install, but a previous one did in
        // this boot, before something restarted the agent. The reboot it was
        // waiting for has not happened, so the device is still on it.
        let boot_id = crate::awaiting_reboot::boot_id();
        let awaiting_reboot =
            crate::awaiting_reboot::load(&config.reboot.state_file, boot_id.as_deref())
                .map(|record| record.update_id);

        if let Some(update_id) = &awaiting_reboot {
            log::info!("update {update_id} is installed and still waiting for a reboot");
        }

        Ok(Self {
            config,
            identifier,
            tool: Some(tool),
            ipc,
            commands,
            http,
            health: Health::new(),
            geo,
            network_identity,
            script_results: mpsc::channel(8),
            logs,
            pending_logs: logging::Pending::new(pending_lines),
            shell: None,
            install: None,
            question: None,
            firmware,
            join_params,
            tool_name,
            awaiting_reboot,
            boot_id,
            validation_unreported: false,
        })
    }

    /// Connect, and keep reconnecting.
    pub async fn run(&mut self) -> Result<(), Error> {
        let mut attempt = 0usize;

        loop {
            self.set_connection(ConnectionState::Connecting).await;

            match self.session().await {
                Ok(()) => {
                    log::info!("session ended cleanly");
                    attempt = 0;
                }
                Err(e) => {
                    log::warn!("session ended: {e}");
                    attempt += 1;
                }
            }

            // The shell belonged to that session, and the next one may not
            // attach the extension. Dropping it kills it.
            if self.shell.take().is_some() {
                log::warn!("local_shell: the session ended; closing its shell");
            }

            self.set_connection(ConnectionState::Disconnected).await;

            let backoff = self
                .config
                .server
                .reconnect_backoff_secs
                .get(attempt.saturating_sub(1))
                .copied()
                .or_else(|| self.config.server.reconnect_backoff_secs.last().copied())
                .unwrap_or(5);

            log::info!("reconnecting in {backoff}s");

            let backoff = tokio::time::sleep(std::time::Duration::from_secs(backoff));

            if self.answering_until(backoff).await.is_none() {
                return Ok(());
            }
        }
    }

    /// Drive `until` to its end and return its output, answering applications
    /// meanwhile; `None` if the agent shuts down first.
    ///
    /// Applications are answered while the agent waits between sessions and
    /// while it connects, not only in a session. A device with no network
    /// would otherwise leave `agent-ctl reboot` and `mark-valid` waiting for a
    /// session that may never come.
    ///
    /// For the same reason a reboot the controller decides on meanwhile is
    /// carried out. Only a reboot: whatever an update's answer leads to -- a
    /// report, a download -- needs a session, and waits for the next one.
    async fn answering_until<T>(
        &mut self,
        until: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        tokio::pin!(until);

        loop {
            let reboot_asked = matches!(
                self.question,
                Some(Question {
                    about: Subject::Reboot,
                    ..
                })
            );

            tokio::select! {
                done = &mut until => return Some(done),
                command = self.commands.recv() => self.answer(command?, None).await,

                answer = next_answer(&mut self.question), if reboot_asked => {
                    if self.question.take().is_some() {
                        self.settle_reboot(None, true, answer.and_then(reboot_decision))
                            .await;
                    }
                }
            }
        }
    }

    async fn session(&mut self) -> Result<(), Error> {
        // Owned copies, so that connecting does not borrow the agent and an
        // application can be answered while it is still going on.
        let config = self.config.clone();
        let identifier = self.identifier.clone();

        let Some(connected) = self
            .answering_until(Transport::connect(&config, &identifier))
            .await
        else {
            return Ok(());
        };

        let mut transport = connected?;
        let mut link = Link::new(DEVICE_API_VERSION, self.tool_name, &self.config.extensions);

        // Cached rather than asked for, when an install has the tool. What the
        // device is running has not changed: the new firmware is going into the
        // other slot and is not running yet.
        //
        // Nothing on this path may reach for the tool. A session that could not
        // start without it would be unable to start during an install, and the
        // tool only comes back through a session -- so the first mid-install
        // disconnect would strand the agent for good.
        let (firmware, join_params) = match self.tool.as_ref() {
            Some(tool) => {
                let firmware = tool.current_firmware()?;
                let join_params = tool.join_params(&firmware);

                self.firmware = Some(firmware.clone());
                self.join_params = Some(join_params.clone());

                (firmware, join_params)
            }

            None => {
                let firmware = self.firmware.clone();
                let join_params = self.join_params.clone();

                firmware.zip(join_params).ok_or_else(|| Error::UpdateTool {
                    tool: "agent",
                    message: "an install holds the tool and no join was cached".into(),
                })?
            }
        };

        self.ipc
            .update_shared(|shared| shared.firmware = Some(firmware.clone()))
            .await;

        // What an install is writing, read at every join rather than kept from
        // the first: a session that starts mid-install has to say so, and one
        // that starts after it ended must not.
        //
        // An install whose task finished during the backoff still counts. Its
        // outcome is reported from the loop below, after this join, and a join
        // that said nothing was installing would have NervesHub abandon the
        // update just before being told how it went.
        let currently_downloading = self
            .install
            .as_ref()
            .and_then(|install| install.firmware.uuid.clone());

        // The update the device is still working on: the one installing, the
        // one the controller is still deciding about, or the one installed and
        // waiting for a reboot. Without it NervesHub abandons whatever update
        // it has open for the device. In the second case that would leave the
        // answer, when it comes, reporting on an update the server has already
        // closed; in the third it is an update that worked.
        let current_update_id = match &self.install {
            Some(install) => install.update_id.clone(),
            None => self
                .update_in_question()
                .and_then(|update| update.update_id.clone())
                .or_else(|| self.awaiting_reboot.clone()),
        };

        transport
            .send(&link.join(
                &join_params,
                currently_downloading.as_deref(),
                current_update_id.as_deref(),
            ))
            .await?;

        let heartbeat_interval =
            std::time::Duration::from_secs(self.config.server.heartbeat_interval_secs);
        let mut heartbeat = tokio::time::interval(heartbeat_interval);
        heartbeat.tick().await;

        // When the server was last heard from. It answers every heartbeat, so
        // on a live socket this is never much older than one interval.
        let mut last_heard = tokio::time::Instant::now();

        // Ticks whether or not logging is on. A timer the session already has
        // to hold costs nothing next to a second branch through every join.
        let mut log_flush = tokio::time::interval(logging::FLUSH_INTERVAL);
        log_flush.tick().await;

        // Set once the device topic is joined, cleared by whichever of the
        // advertisement and the deadline gets there first. Per session,
        // because a reconnect negotiates again from nothing: what the platform
        // has may have changed, and it is a new socket either way.
        let mut extensions_deadline: Option<tokio::time::Instant> = None;
        let mut extensions_joined = false;

        let max_lines_per_batch = self.config.extensions.logging.max_lines_per_batch;

        loop {
            tokio::select! {
                incoming = transport.recv() => {
                    let Some(message) = incoming? else {
                        return Ok(());
                    };

                    last_heard = tokio::time::Instant::now();

                    match link.handle(&message) {
                        Action::Joined(update) => {
                            log::info!(
                                "joined as {} running {}",
                                self.identifier,
                                firmware.uuid_or_unknown()
                            );
                            self.set_connection(ConnectionState::Connected).await;

                            if std::mem::take(&mut self.validation_unreported)
                                && transport.send(&link.firmware_validated()).await.is_err()
                            {
                                self.validation_unreported = true;
                            }

                            // Extensions are not joined here. The platform
                            // answers this join with `extensions:get`, which
                            // says which extensions it has and at which
                            // versions, and joining before it arrives means
                            // declaring versions without knowing what is on
                            // the other end.
                            if link.has_extensions() {
                                extensions_deadline =
                                    Some(tokio::time::Instant::now() + EXTENSIONS_WAIT);
                            }

                            if let Some(update) = *update {
                                if self.install.is_some() {
                                    log::warn!(
                                        "an update is already installing; ignoring the one offered at join"
                                    );
                                } else {
                                    self.on_update(&mut link, &mut transport, update).await?;
                                }
                            }
                        }

                        Action::ExtensionsRequested(advertisement) => {
                            if !extensions_joined {
                                extensions_joined = true;
                                extensions_deadline = None;

                                transport
                                    .send(&link.join_extensions(advertisement.as_ref()))
                                    .await?;
                            }
                        }

                        Action::ExtensionsAttached(confirmations) => {
                            for (event, payload) in confirmations {
                                log::info!("extension attached: {event}");
                                transport.send(&link.extension(&event, payload)).await?;
                            }

                            // Whatever the tail wrote while there was nowhere
                            // to send it goes out on the next flush, which is
                            // at most a second away.
                            if link.extension_attached(crate::extensions::LOGGING) {
                                if !self.pending_logs.is_empty() {
                                    log::info!(
                                        "logging attached; {} lines are waiting",
                                        self.pending_logs.len()
                                    );
                                }
                            } else if self.logs.is_some() {
                                // Either an operator turned logging off for
                                // this product, or the platform does not have
                                // the version of the extension this agent
                                // offers. Worth saying out loud: the tail is
                                // still running and filling a buffer nothing
                                // will drain, which from the outside looks
                                // exactly like logs that go missing.
                                log::warn!(
                                    "the platform did not attach logging; lines are being \
                                     buffered and dropped rather than sent"
                                );
                            }
                        }

                        Action::Extension(incoming) => {
                            self.on_extension(&mut link, &mut transport, incoming).await?;
                        }

                        Action::JoinFailed(reason) => {
                            // The server looked at what we sent and refused it
                            // -- usually the metadata, or a product that does
                            // not accept this tool. `run` still reconnects,
                            // because the fix is often on the server and a
                            // device that gave up would need a site visit to
                            // pick the change up. It is logged at each attempt
                            // so it does not read as a network problem.
                            return Err(Error::Connection(format!("join refused: {reason}")));
                        }

                        Action::ApplyUpdate(update) => {
                            // One at a time: two installs would put two writers
                            // on the same slot.
                            if self.install.is_some() {
                                log::warn!(
                                    "an update is already installing; ignoring the new one"
                                );
                            } else {
                                self.on_update(&mut link, &mut transport, *update).await?;
                            }
                        }

                        Action::RunScript { reference, text } => {
                            self.spawn_script(reference, text, &firmware);
                        }

                        Action::Reboot => {
                            // Rebooting now would leave a half-written slot.
                            if self.install.is_some() {
                                log::warn!(
                                    "asked to reboot mid-install; ignoring until it finishes"
                                );
                            } else {
                                let _ = transport.send(&link.rebooting()).await;
                                self.reboot("an operator asked").await;
                            }
                        }

                        Action::Identify => {
                            // Nothing to blink here, so it goes to whoever can.
                            // From a task, and nobody waits for the answer:
                            // there is nothing to do with it, and five seconds
                            // of a slow application is five seconds of no
                            // heartbeats.
                            let ipc = self.ipc.clone();

                            tokio::spawn(async move {
                                let _ = ipc.ask(Method::Identify, 5).await;
                            });
                        }

                        Action::Reconnect => return Ok(()),
                        Action::None => {}
                    }
                }

                _ = heartbeat.tick() => {
                    // Two heartbeats unanswered. A socket that died without a
                    // reset (NAT expiry, server power loss) keeps accepting
                    // writes for minutes until TCP gives up, so nothing else
                    // here fails. Meanwhile the device thinks it is online,
                    // NervesHub shows it offline, and anything sent is lost.
                    if silent_too_long(last_heard.elapsed(), heartbeat_interval) {
                        return Err(Error::Connection(format!(
                            "nothing from the server in {}s, across two heartbeats",
                            last_heard.elapsed().as_secs()
                        )));
                    }

                    transport.send(&link.heartbeat()).await?;
                }

                // Nothing came. A NervesHub old enough not to send
                // `extensions:get` still serves the extensions it always did,
                // so offering everything beats waiting out a session for a
                // message that is never coming.
                _ = wait_until(extensions_deadline), if !extensions_joined => {
                    log::info!(
                        "no extensions advertisement after {}s; offering what this agent implements",
                        EXTENSIONS_WAIT.as_secs()
                    );

                    extensions_joined = true;
                    extensions_deadline = None;

                    transport.send(&link.join_extensions(None)).await?;
                }

                // An install reports through the session loop like anything
                // else, so a slow one cannot starve heartbeats, logs, the
                // shell or the IPC.
                // One arm, not two: `select!` holds every arm's future at once,
                // and two of them borrowing `self.install` is two mutable
                // borrows of the same field.
                event = next_install_event(&mut self.install) => match event {
                    InstallEvent::Progress { uuid, update_id, stage, percent } => {
                        forward_progress(
                            &mut link,
                            &mut transport,
                            &self.ipc,
                            &uuid,
                            update_id.as_deref(),
                            stage,
                            percent,
                        )
                        .await?;
                    }

                    InstallEvent::Finished(outcome) => match *outcome {
                        Ok((tool, result)) => {
                            self.on_install_finished(&mut link, &mut transport, tool, result)
                                .await?;
                        }

                        // The task itself failed -- panicked, or was aborted.
                        // The tool went with it, so there is nothing to put
                        // back and no way to say what this device runs. Ending
                        // the session starts again from a known state.
                        Err(e) => {
                            self.install = None;
                            return Err(Error::UpdateTool {
                                tool: "agent",
                                message: format!("the install task did not finish: {e}"),
                            });
                        }
                    },
                },

                // The controller's answer, or its silence once the deadline
                // passed. Waited for here rather than in the arm that asked,
                // so the heartbeat and everything else keep going while the
                // application makes up its mind.
                answer = next_answer(&mut self.question) => {
                    // `next_answer` only completes with a question in place.
                    if let Some(asked) = self.question.take() {
                        self.on_answer(&mut link, &mut transport, asked.about, answer)
                            .await?;
                    }
                }

                line = recv_log(&mut self.logs) => {
                    // Buffered, never sent from here. NervesHub limits how
                    // often a device may send rather than how much it may say,
                    // so a line at a time is the shape that loses lines; the
                    // flush below turns a second of them into one message.
                    self.pending_logs.push(line);
                }

                _ = log_flush.tick() => {
                    // Only once the platform has attached logging: sending
                    // before the attach would be answering a question nobody
                    // asked, and the lines keep until it does.
                    if link.extension_attached(crate::extensions::LOGGING)
                        && !self.pending_logs.is_empty()
                    {
                        let batch = self.pending_logs.batch(max_lines_per_batch);
                        let sent = batch.len();

                        // Dropped only once the message has gone, so a socket
                        // that dies on this send leaves the lines for the next
                        // session rather than eating them.
                        transport
                            .send(&link.extension("logging:send", logging::batch_payload(batch)))
                            .await?;

                        self.pending_logs.sent(sent);
                    }
                }

                Some(outcome) = self.script_results.1.recv() => {
                    transport
                        .send(&link.script_result(outcome.payload()))
                        .await?;
                }

                output = recv_shell(&mut self.shell) => {
                    transport
                        .send(&link.extension("local_shell:shell_output", json!({ "data": output })))
                        .await?;
                }

                command = self.commands.recv() => {
                    let Some(command) = command else {
                        return Ok(());
                    };

                    self.answer(command, Some((&mut link, &mut transport))).await;
                }
            }
        }
    }

    /// Answer an application, with a session or without one.
    ///
    /// Neither marking a boot valid nor rebooting needs the network, and a
    /// device that has lost it is the one most likely to be asked for either.
    /// With a session NervesHub is told too. Without one, a validation is told
    /// on the next join, and a reboot goes unannounced.
    async fn answer(&mut self, command: Command, session: Option<(&mut Link, &mut Transport)>) {
        match command {
            Command::MarkValid(reply) => {
                let installing = self.installing();

                let result = match self.tool.as_mut() {
                    Some(tool) => tool.mark_valid().map_err(|e| e.to_string()),
                    // Marking a boot good while an install is writing the
                    // other slot is not something to guess at.
                    None if installing => Err("an install is in progress".to_string()),
                    // An install that has finished keeps the tool until a
                    // session reports how it went.
                    None => Err(
                        "the last install is settled once the agent reaches NervesHub; ask again then"
                            .to_string(),
                    ),
                };

                if result.is_ok() {
                    let told = match session {
                        Some((link, transport)) => {
                            transport.send(&link.firmware_validated()).await.is_ok()
                        }
                        None => false,
                    };

                    if !told {
                        self.validation_unreported = true;
                    }

                    self.ipc
                        .update_shared(|s| s.pending_validation = false)
                        .await;
                }

                let _ = reply.send(result);
            }

            Command::Reboot { reason, reply } => {
                // Same rule as an operator's reboot: rebooting now would leave
                // a half-written slot. Unlike the operator, the application is
                // waiting for an answer, so it is told and can ask again.
                //
                // In a session, an install that has finished but that the
                // session has not yet collected counts too: rebooting first
                // would lose its outcome before NervesHub is told. Offline it
                // stays uncollected until the next session, so there only a
                // running install holds the reboot off.
                if self.installing() || (session.is_some() && self.install.is_some()) {
                    log::warn!(
                        "an application asked to reboot mid-install; refusing until it finishes"
                    );

                    let _ = reply.send(Err(
                        "an install is in progress; ask again once it has finished".into(),
                    ));
                } else {
                    let _ = reply.send(Ok(()));

                    if let Some((link, transport)) = session {
                        let _ = transport.send(&link.rebooting()).await;
                    }

                    self.reboot(reason.as_deref().unwrap_or("an application asked"))
                        .await;
                }
            }
        }
    }

    /// Whether an install is still writing. One that has finished stays in
    /// `install` until a session reports how it went, though it has written
    /// all it will.
    fn installing(&self) -> bool {
        self.install
            .as_ref()
            .is_some_and(|install| !install.task.is_finished())
    }

    /// Run a support script without blocking the loop.
    ///
    /// Its own task, because a script is allowed several seconds and the loop
    /// owes the server a heartbeat well inside that. The result comes back
    /// through a channel and is sent from the loop, so nothing else needs a
    /// handle on the transport.
    fn spawn_script(&self, reference: String, text: String, firmware: &FirmwareMeta) {
        let config = self.config.scripts.clone();
        let results = self.script_results.0.clone();

        // Enough for a script to know which device it woke up on without having
        // to ask the agent for it.
        let env = vec![
            (
                "NERVES_HUB_DEVICE_IDENTIFIER".to_string(),
                self.identifier.clone(),
            ),
            (
                "NERVES_HUB_FIRMWARE_UUID".to_string(),
                firmware.uuid.clone().unwrap_or_default(),
            ),
            (
                "NERVES_HUB_FIRMWARE_VERSION".to_string(),
                firmware.version.clone().unwrap_or_default(),
            ),
        ];

        tokio::spawn(async move {
            let outcome = crate::scripts::run(&config, reference, &text, &env).await;

            let _ = results.send(outcome).await;
        });
    }

    /// Answer whatever an extension was asked for.
    ///
    /// Every arm reports its own failure and carries on. An extension that
    /// cannot answer — no `/proc`, no route to the geo service, a shell that
    /// will not start — must not take down a session whose real job is
    /// firmware.
    async fn on_extension(
        &mut self,
        link: &mut Link,
        transport: &mut Transport,
        incoming: Incoming,
    ) -> Result<(), Error> {
        match incoming {
            Incoming::HealthCheck => {
                let report = self.health.report();
                transport
                    .send(&link.extension("health:report", report))
                    .await?;
            }

            Incoming::IdentityRequest => {
                let report = self.network_identity.report().await;

                transport
                    .send(&link.extension("network_identity:report", report))
                    .await?;
            }

            Incoming::LocationRequest => match self.geo.locate(&self.http).await {
                Ok(location) => {
                    transport
                        .send(&link.extension("geo:location:update", location))
                        .await?;
                }
                // Nothing is sent on failure. A location the agent could not
                // establish is not a location at the origin, and NervesHub keeps
                // the last one it was told rather than showing a gap.
                Err(e) => log::warn!("geo: {e}"),
            },

            Incoming::ShellRequested | Incoming::ShellInput(_) | Incoming::WindowSize { .. } => {
                serve_shell(
                    &mut self.shell,
                    &self.config.extensions.local_shell,
                    link,
                    transport,
                    incoming,
                )
                .await?;
            }
        }

        Ok(())
    }

    /// NervesHub offered an update. Ask the controller about it, or decide
    /// now when there is nobody to ask.
    ///
    /// The caller has already turned it away if an install is running.
    async fn on_update(
        &mut self,
        link: &mut Link,
        transport: &mut Transport,
        update: UpdatePayload,
    ) -> Result<(), Error> {
        let Some(meta) = update.firmware_meta.clone() else {
            log::warn!("update with no metadata, ignoring");
            return Ok(());
        };

        match self.question.as_mut().map(|question| &mut question.about) {
            None => {}

            // The update before this one installed, and is waiting to hear
            // whether it may reboot. Like an install, that is still the last
            // update in progress: taking another now would write over the
            // firmware the reboot is about.
            Some(Subject::Reboot) => {
                log::warn!(
                    "update {} arrived while the reboot into the last one is being decided; \
                     ignoring it",
                    meta.uuid_or_unknown()
                );
                return Ok(());
            }

            // Offered again, usually by the join after a reconnect. The
            // question already open is about this firmware, and asking a
            // second time would put it to the application twice.
            Some(Subject::Update(pending)) if same_firmware(pending, &update) => {
                log::info!(
                    "update {} offered again while the controller is deciding; waiting for that answer",
                    meta.uuid_or_unknown()
                );

                // The newer offer is the one acted on: its URL is the likelier
                // to still work, and its `update_id` is the attempt NervesHub
                // has open now.
                **pending = update;
                return Ok(());
            }

            // Different firmware. NervesHub has moved on, and would ignore a
            // report about the update it replaced, so that answer no longer
            // decides anything.
            Some(Subject::Update(pending)) => {
                log::info!(
                    "update {} replaces {}, which the controller had not answered; asking again",
                    meta.uuid_or_unknown(),
                    pending
                        .firmware_meta
                        .as_ref()
                        .map_or("unknown", FirmwareMeta::uuid_or_unknown)
                );

                if let Some(replaced) = self.question.take() {
                    replaced.answer.abort();
                }
            }
        }

        let had_controller = self.ipc.has_controller().await;

        if self.config.updates.policy == crate::config::UpdatePolicy::Ask && had_controller {
            let method = Method::UpdateAvailable {
                firmware: meta,
                size: update.size,
                deployment_id: update.deployment_id,
                update_id: update.update_id.clone(),
            };

            self.ask(
                Subject::Update(Box::new(update)),
                method,
                self.config.updates.ask_timeout_secs,
            );

            return Ok(());
        }

        // `policy = "apply"`, or nobody to ask.
        let decided = decide_update(&self.config.updates, had_controller, None);

        self.act_on_update(link, transport, update, decided).await
    }

    /// Put a question to the controller, from a task.
    ///
    /// The answer comes back through the session loop: see [`Question`].
    fn ask(&mut self, about: Subject, method: Method, timeout_secs: u64) {
        let ipc = self.ipc.clone();
        let answer = tokio::spawn(async move { ipc.ask(method, timeout_secs).await });

        self.question = Some(Question { about, answer });
    }

    /// The controller answered, or did not in time. Act on it.
    async fn on_answer(
        &mut self,
        link: &mut Link,
        transport: &mut Transport,
        about: Subject,
        answer: Option<Response>,
    ) -> Result<(), Error> {
        // Asked only with a controller connected, so no answer means it timed
        // out or left mid-question. Both land on the timeout fallback, as
        // they always have.
        let had_controller = true;

        match about {
            Subject::Update(update) => {
                let decided = decide_update(
                    &self.config.updates,
                    had_controller,
                    answer.and_then(update_decision),
                );

                self.act_on_update(link, transport, *update, decided).await
            }

            Subject::Reboot => {
                self.settle_reboot(
                    Some((link, transport)),
                    had_controller,
                    answer.and_then(reboot_decision),
                )
                .await;

                Ok(())
            }
        }
    }

    /// Install an update, or tell NervesHub why not, as decided.
    async fn act_on_update(
        &mut self,
        link: &mut Link,
        transport: &mut Transport,
        update: UpdatePayload,
        decided: Decided<UpdateDecision>,
    ) -> Result<(), Error> {
        // Checked before anything was decided, in `on_update`.
        let Some(meta) = update.firmware_meta.clone() else {
            return Ok(());
        };

        log::info!(
            "update {} -> {:?} (decided by {:?})",
            meta.uuid_or_unknown(),
            decided.decision,
            decided.source
        );

        match decided.decision {
            UpdateDecision::Ignore { reason } => {
                transport
                    .send(&link.status("ignored", Some(&reason), update.update_id.as_deref()))
                    .await?;
                return Ok(());
            }

            UpdateDecision::Reschedule {
                delay_minutes,
                reason,
            } => {
                // Reported rather than just slept on, and reported *with* the
                // delay: the server sets `updates_blocked_until` from it, which
                // is what makes a deferral visible instead of looking like a
                // device gone quiet.
                let message = link.rescheduled(delay_minutes, &reason, update.update_id.as_deref());
                transport.send(&message).await?;

                // What was sent, which is not what was asked for when the
                // controller asked for less than the minimum.
                log::info!(
                    "update rescheduled for {} min: {reason}",
                    message.payload["delay_for"]
                );
                return Ok(());
            }

            UpdateDecision::Apply => {}
        }

        self.ipc.broadcast(Event::UpdateProgress {
            stage: Stage::Downloading,
            percent: 0,
        });

        // NervesHub is told an update started, and later that it finished. It
        // has a clause for each -- `started` carries its own telemetry, and the
        // inflight update stays open until something closes it.
        //
        // Best effort, like every other report during an install. The install
        // is going to happen whether or not the socket is there to hear about
        // it, and a device that refused to update because it could not say so
        // would be worse off than one that updates quietly.
        let _ = transport
            .send(&link.status("started", None, update.update_id.as_deref()))
            .await;

        // The install runs as a task.
        //
        // It used to run in a loop of its own here, which meant the session
        // loop stopped for the duration and every arm it serves had to be
        // duplicated -- badly, as it turned out. A task cannot borrow from
        // `self`, so it takes the tool and hands it back when it finishes, and
        // the session loop carries on exactly as it does when idle.
        let Some(mut tool) = self.tool.take() else {
            // Guarded by the caller, so this is a bug rather than a race.
            log::error!("asked to install while an install is already running");
            return Ok(());
        };

        // Writing a new update into the other slot replaces whatever was
        // waiting there for a reboot. That update is over, and the joins from
        // here on are about this one.
        self.forget_awaiting_reboot();

        let update_id = update.update_id.clone();

        // The installer's callback is synchronous and everything that reports
        // progress is async, so the callback hands each report out through an
        // unbounded channel -- whose `send` is not a future -- and the session
        // loop forwards it while the install is still running.
        //
        // An earlier version pushed into a `Mutex<Vec>` and drained it after
        // the install returned. That compiles and reports nothing useful: every
        // percentage arrives at once, after the thing it describes has already
        // finished.
        let (reports, progress) = mpsc::unbounded_channel::<(Stage, u8)>();
        let http = self.http.clone();

        let task = tokio::spawn(async move {
            let result = tool
                .install(&update, &http, move |stage, percent| {
                    let _ = reports.send((stage, percent));
                })
                .await;

            // The tool goes back whatever happened. Losing it on a failed
            // install would leave the agent unable to say what it is running.
            (tool, result)
        });

        self.install = Some(InstallSession {
            firmware: meta,
            update_id,
            progress,
            task,
        });

        Ok(())
    }

    /// An install has finished. Put the tool back and act on the outcome.
    async fn on_install_finished(
        &mut self,
        link: &mut Link,
        transport: &mut Transport,
        tool: Tool,
        result: Result<crate::update_tool::Installed, Error>,
    ) -> Result<(), Error> {
        let update_id = self.install.take().and_then(|install| install.update_id);
        self.tool = Some(tool);

        match result {
            Ok(installed) => {
                log::info!(
                    "installed {} ({} bytes transferred)",
                    installed.firmware.uuid_or_unknown(),
                    installed.bytes_transferred
                );

                self.ipc.broadcast(Event::UpdateInstalled {
                    firmware: installed.firmware.clone(),
                });

                self.ipc
                    .update_shared(|s| {
                        s.update = None;
                        s.pending_validation = true;
                    })
                    .await;

                // Before the reboot, not after: with `reboot.policy =
                // "immediate"` `settle_reboot` does not come back, and a
                // completion sent afterwards would never leave the device.
                //
                // Without this NervesHub sees an update start, watches progress
                // reach 100, and then nothing -- the inflight update stays open
                // until the device reconnects on the new firmware, which is a
                // reboot away and reads as a stall in the meantime. The failure
                // path has always reported itself; only success was silent.
                let _ = transport
                    .send(&link.status("completed", None, update_id.as_deref()))
                    .await;

                if installed.reboot_required {
                    // Until the reboot, which the application may put off for
                    // as long as it likes, the device is still on this update.
                    // Recorded before asking about the reboot, so a reconnect
                    // or a restart while the question is open says so too.
                    self.await_reboot(update_id.clone());

                    self.on_reboot_required(link, transport, &installed.firmware, update_id)
                        .await;
                }
            }

            Err(e) => {
                log::error!("install failed: {e}");

                // Best effort: the local bookkeeping below matters more than a
                // report that cannot be delivered, and the reconnect reports
                // whatever the device is actually running.
                let _ = transport
                    .send(&link.status("failed", Some(&e.to_string()), update_id.as_deref()))
                    .await;

                self.ipc.broadcast(Event::UpdateFailed {
                    reason: e.to_string(),
                });

                self.ipc.update_shared(|s| s.update = None).await;
            }
        }

        Ok(())
    }

    /// An update installed and needs a reboot to run. Ask the controller
    /// whether to, or settle it now when there is nobody to ask.
    async fn on_reboot_required(
        &mut self,
        link: &mut Link,
        transport: &mut Transport,
        firmware: &FirmwareMeta,
        update_id: Option<String>,
    ) {
        let had_controller = self.ipc.has_controller().await;

        if self.config.reboot.policy == crate::config::RebootPolicy::Ask && had_controller {
            let method = Method::RebootRequest {
                firmware: firmware.clone(),
                update_id,
            };

            self.ask(
                Subject::Reboot,
                method,
                self.config.reboot.ask_timeout_secs.unwrap_or(30),
            );

            return;
        }

        // `policy` of `immediate` or `never`, or nobody to ask.
        self.settle_reboot(Some((link, transport)), had_controller, None)
            .await;
    }

    /// Reboot into the installed update, or put it off, as `answer` and the
    /// policy decide.
    ///
    /// `session` is where to say the device is rebooting, when there is one.
    /// Without one the reboot still happens: see [`Agent::answering_until`].
    async fn settle_reboot(
        &mut self,
        session: Option<(&mut Link, &mut Transport)>,
        had_controller: bool,
        answer: Option<RebootDecision>,
    ) {
        // Deferral is not tracked across restarts yet, so the elapsed count
        // always starts at zero. That makes `max_defer_secs` a per-boot cap
        // rather than a total one — fine while nothing persists, wrong once
        // deferrals survive a restart.
        let decided = decide_reboot(&self.config.reboot, had_controller, answer, 0);

        match decided.decision {
            RebootDecision::Reboot => {
                // Best effort, like the operator-triggered reboot. The decision
                // is made and the firmware is already in the slot; a socket
                // that has gone away is not a reason to leave the device on the
                // old one until someone power-cycles it.
                if let Some((link, transport)) = session {
                    let _ = transport.send(&link.rebooting()).await;
                }

                self.reboot(&format!("{:?}", decided.source)).await;
            }

            RebootDecision::Defer { delay_ms, reason } => {
                // `u64::MAX` is how `reboot.policy = "never"` says there is no
                // deadline. Printing it as a number of milliseconds is true and
                // useless — it reads as a bug in the deferral arithmetic.
                let indefinite = delay_ms == u64::MAX;

                if indefinite {
                    log::info!("reboot deferred indefinitely: {reason}");
                } else {
                    log::info!("reboot deferred for {delay_ms}ms: {reason}");
                }

                self.ipc.broadcast(Event::RebootPending {
                    deferred_until_ms: (!indefinite).then_some(delay_ms),
                });
            }
        }
    }

    /// Remember that the device is on `update_id` until it reboots.
    ///
    /// In memory for reconnects, and in `reboot.state_file` for a restart of
    /// the agent. Neither is fatal to lose: the cost is NervesHub abandoning
    /// an update that worked, which it did before the id existed.
    fn await_reboot(&mut self, update_id: Option<String>) {
        let Some(update_id) = update_id else {
            // Sent without an id, so there is nothing to name on join.
            return;
        };

        self.awaiting_reboot = Some(update_id.clone());

        let Some(boot_id) = self.boot_id.clone() else {
            log::debug!("no boot id, so update {update_id} is not kept across a restart");
            return;
        };

        let path = &self.config.reboot.state_file;
        let record = crate::awaiting_reboot::AwaitingReboot { update_id, boot_id };

        if let Err(e) = crate::awaiting_reboot::save(path, &record) {
            log::warn!(
                "writing {}: {e}; a restart before the reboot will not name update {}",
                path.display(),
                record.update_id
            );
        }
    }

    fn forget_awaiting_reboot(&mut self) {
        self.awaiting_reboot = None;

        let path = &self.config.reboot.state_file;

        if let Err(e) = crate::awaiting_reboot::clear(path) {
            log::warn!("removing {}: {e}", path.display());
        }
    }

    /// What passes for rebooting.
    ///
    /// In a container there is nothing to reboot into, so the agent says what it
    /// would have done and carries on. That is a lie in production and the
    /// right behaviour in development, which is exactly why it is gated on the
    /// sandbox rather than on a flag someone could set anywhere.
    async fn reboot(&self, reason: &str) {
        if !self.config.update_tool.can_touch_the_system() {
            log::warn!("would reboot now ({reason}) — sandbox tool, staying up");
            return;
        }

        log::warn!("rebooting: {reason}");

        let command = self.config.reboot.command.clone();

        match tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .status()
            .await
        {
            // A zero exit is normal, not a failure. `reboot` under systemd asks
            // the init system to shut down and returns immediately, so the
            // command succeeds well before anything stops running — treating
            // that as an error logged a lie on every successful reboot.
            Ok(status) if status.success() => {
                log::info!("{command} accepted; waiting for the system to go down")
            }
            Ok(status) => log::error!("{command} exited with {status}"),
            Err(e) => log::error!("running {command}: {e}"),
        }
    }

    /// The update the controller is deciding about, if it is deciding one.
    fn update_in_question(&self) -> Option<&UpdatePayload> {
        match &self.question {
            Some(Question {
                about: Subject::Update(update),
                ..
            }) => Some(update),
            _ => None,
        }
    }

    async fn set_connection(&self, state: ConnectionState) {
        self.ipc.update_shared(|s| s.connection = Some(state)).await;
        self.ipc.broadcast(Event::Connection { state });
    }
}

/// Send one progress report everywhere it has to go.
///
/// Three places, and they are not interchangeable: NervesHub drives the
/// deployment view, IPC subscribers are watching an update they may have
/// approved, and the shared state answers a `status` from an application that
/// connected halfway through.
async fn forward_progress(
    link: &mut Link,
    transport: &mut Transport,
    ipc: &Ipc,
    uuid: &str,
    update_id: Option<&str>,
    stage: Stage,
    percent: u8,
) -> Result<(), Error> {
    transport
        .send(&link.progress(stage, percent, update_id))
        .await?;

    ipc.broadcast(Event::UpdateProgress { stage, percent });

    ipc.update_shared(|s| {
        s.update = Some(UpdateStatus {
            uuid: uuid.to_string(),
            stage,
            percent,
        })
    })
    .await;

    Ok(())
}

/// The next log line, or never when logging is off.
///
/// A branch that never completes keeps the select shape the same whether or not
/// the extension is enabled, rather than duplicating the loop.
/// Something an install has to say.
enum InstallEvent {
    Progress {
        uuid: String,
        update_id: Option<String>,
        stage: Stage,
        percent: u8,
    },
    /// Boxed because the outcome carries the tool back, which makes it much
    /// larger than a progress report -- and this enum is returned on every
    /// percentage point.
    #[allow(clippy::type_complexity)]
    Finished(
        Box<Result<(Tool, Result<crate::update_tool::Installed, Error>), tokio::task::JoinError>>,
    ),
}

/// The next thing a running install has to say, or park when there is none.
///
/// Progress is biased ahead of completion so the reports queued in the same
/// tick as the install finishing are forwarded rather than skipped. The
/// progress channel closes when the task's closure is dropped, which disables
/// that arm and lets completion through.
async fn next_install_event(install: &mut Option<InstallSession>) -> InstallEvent {
    let Some(session) = install else {
        return std::future::pending().await;
    };

    let uuid = session.firmware.uuid_or_unknown().to_string();
    let update_id = session.update_id.clone();

    tokio::select! {
        biased;

        Some((stage, percent)) = session.progress.recv() => {
            InstallEvent::Progress { uuid, update_id, stage, percent }
        }

        finished = &mut session.task => InstallEvent::Finished(Box::new(finished)),
    }
}

/// The controller's answer to the open question, or park when there is none.
///
/// The question stays where it is: the caller takes it once this completes.
/// A future dropped by the `select!` before then leaves it in place, and the
/// answer is still there to be read on the next turn of the loop.
async fn next_answer(question: &mut Option<Question>) -> Option<Response> {
    let Some(asked) = question else {
        return std::future::pending().await;
    };

    match (&mut asked.answer).await {
        Ok(answer) => answer,
        // Panicked, which `Ipc::ask` has no business doing. No answer either
        // way, and the fallback is the same.
        Err(e) => {
            log::warn!("ipc: the question to the controller did not finish: {e}");
            None
        }
    }
}

/// Whether two offers are the same update as far as the controller's answer
/// goes: the same firmware, or failing a UUID to compare, the same attempt.
///
/// The firmware is what the application decides about. NervesHub may make a
/// new attempt at the same firmware, under a new `update_id`, after a
/// reconnect, and that is not a new question.
fn same_firmware(asked: &UpdatePayload, offered: &UpdatePayload) -> bool {
    fn uuid(update: &UpdatePayload) -> Option<&str> {
        update.firmware_meta.as_ref()?.uuid.as_deref()
    }

    match (uuid(asked), uuid(offered)) {
        (Some(asked), Some(offered)) => asked == offered,
        _ => asked.update_id.is_some() && asked.update_id == offered.update_id,
    }
}

/// Whether the server has been quiet for long enough to call the socket dead:
/// two heartbeats it did not answer.
///
/// This is checked on a heartbeat tick, so a limit of exactly two intervals
/// would land on one, and whether a single late reply ended the session would
/// come down to how late that tick ran. Half an interval more keeps the limit
/// between ticks. It still trips on the third tick after the last reply, by
/// which time two heartbeats have gone unanswered.
fn silent_too_long(silent: std::time::Duration, heartbeat: std::time::Duration) -> bool {
    silent >= heartbeat * 2 + heartbeat / 2
}

/// Completes at `deadline`, or never if there is not one.
///
/// Parking rather than completing is what lets this sit in the `select!` with
/// no deadline set: an arm that returns instantly forever starves every other
/// arm in the loop.
async fn wait_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn recv_log(logs: &mut Option<mpsc::Receiver<serde_json::Value>>) -> serde_json::Value {
    match logs {
        Some(rx) => match rx.recv().await {
            Some(line) => line,
            // The tail died. Park rather than spin: the alternative is a select
            // arm that completes instantly forever and starves everything else.
            None => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

/// The shell half of `on_extension`, taking only the pieces it needs.
///
/// A free function rather than a method because an install borrows
/// `&mut self.tool` for its whole duration, which rules out calling any
/// `&mut self` method while one runs. The install loop serves the shell by
/// passing the fields it destructured, and a shell is wanted exactly when an
/// update is misbehaving.
async fn serve_shell(
    shell: &mut Option<ShellSession>,
    config: &crate::config::LocalShellConfig,
    link: &mut Link,
    transport: &mut Transport,
    incoming: Incoming,
) -> Result<(), Error> {
    match incoming {
        Incoming::ShellRequested => {
            // Dropping any previous session kills it first. The platform asks
            // again when a second user opens the tab, and two shells writing
            // into one stream is unreadable for both.
            *shell = None;

            match crate::extensions::local_shell::Shell::spawn(config) {
                Ok((spawned, output)) => {
                    *shell = Some(ShellSession {
                        shell: spawned,
                        output,
                    })
                }
                Err(e) => {
                    log::error!("{e}");

                    transport
                        .send(&link.extension(
                            "local_shell:shell_output",
                            json!({ "data": format!("\r\nagent could not start a shell: {e}\r\n") }),
                        ))
                        .await?;
                }
            }
        }

        Incoming::ShellInput(data) => {
            if let Some(session) = shell {
                if let Err(e) = session.shell.input(data).await {
                    log::warn!("{e}");
                }
            }
        }

        Incoming::WindowSize { rows, cols } => {
            if let Some(session) = shell {
                if let Err(e) = session.shell.resize(rows, cols) {
                    log::warn!("{e}");
                }
            }
        }

        // The reading extensions need `&mut self` and stay in `on_extension`;
        // nothing routes them here.
        _ => {}
    }

    Ok(())
}

async fn recv_shell(shell: &mut Option<ShellSession>) -> String {
    match shell {
        Some(session) => match session.output.recv().await {
            Some(output) => output,
            None => {
                // The shell exited. Drop it so the next request starts a fresh
                // one, and park.
                *shell = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

/// The keys the fwup reader on the server understands.
#[cfg(any(feature = "fwup", feature = "sandbox"))]
fn nerves_fw_params(firmware: &FirmwareMeta) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("nerves_fw_uuid", json!(firmware.uuid)),
        ("nerves_fw_version", json!(firmware.version)),
        ("nerves_fw_product", json!(firmware.product)),
        ("nerves_fw_platform", json!(firmware.platform)),
        ("nerves_fw_architecture", json!(firmware.architecture)),
    ]
}

fn update_decision(response: Response) -> Option<UpdateDecision> {
    match response {
        Response::Ok {
            result: ResponseBody::Update(decision),
        } => Some(decision),
        // A body that is not a decision, such as a reschedule still carrying
        // `delay_ms` from before the delay moved to minutes. Silence, like
        // the error below, but warned about: the controller believes it
        // answered, and the fallback may well be to apply.
        Response::Ok { result } => {
            log::warn!(
                "ipc: controller's answer to update_available is not apply, ignore or \
                 reschedule with delay_minutes, treating it as no answer: {result:?}"
            );
            None
        }
        // An error is not an answer. Treated as silence so it lands on the
        // configured fallback rather than inventing one.
        _ => None,
    }
}

fn reboot_decision(response: Response) -> Option<RebootDecision> {
    match response {
        Response::Ok {
            result: ResponseBody::Reboot(decision),
        } => Some(decision),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::silent_too_long;

    #[test]
    fn two_unanswered_heartbeats_is_a_dead_socket() {
        let heartbeat = Duration::from_secs(30);

        // One late reply is a slow network, not a dead one, even when the
        // tick that checks runs late and the reply before it came back fast.
        assert!(!silent_too_long(Duration::from_secs(31), heartbeat));
        assert!(!silent_too_long(Duration::from_secs(60), heartbeat));
        assert!(!silent_too_long(Duration::from_millis(60_900), heartbeat));

        // The third tick after the last reply, less the round trip that reply
        // took: two heartbeats sent since, and neither answered.
        assert!(silent_too_long(Duration::from_millis(89_500), heartbeat));
        assert!(silent_too_long(Duration::from_secs(600), heartbeat));
    }
}
