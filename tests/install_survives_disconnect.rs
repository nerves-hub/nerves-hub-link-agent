//! An install must not stop the agent from being an agent.
//!
//! This is the failure that got a device stuck twice: the socket closed while
//! an install was running -- NervesHub's device socket times out at 180s and a
//! slow install sends no heartbeats -- and the agent never came back. The
//! install itself was fine. What was broken was everything the agent was
//! supposed to keep doing while it ran.
//!
//! So the test is about the transport, not the installer: a fake NervesHub
//! that offers an update and then drops the connection part-way through it.
//! What has to be true afterwards is that the agent reconnects and rejoins
//! *while the install is still running*, and then reports the result on the
//! new socket.
//!
//! That rejoin also has to say what it is installing. NervesHub abandons the
//! open update of a device that joins without `currently_downloading_uuid`, so
//! a reconnect that stayed quiet would lose the server's record of an install
//! that is going fine. A join once NervesHub knows how the install ended has
//! to say nothing.
//!
//! An install can also end with no socket at all. It settles there and then,
//! so an application can mark the boot valid offline, and NervesHub hears how
//! it went just after the next join -- a join that still names the install, as
//! the one during it did.
//!
//! A NervesHub that names its updates (`update_id`) has every report name the
//! update it is about, and every join name the update the device is still
//! working on (`current_update_id`). That runs past the install, until the
//! reboot into it: a join while the application defers that reboot has to name
//! the update too, or NervesHub abandons an update that worked.
//!
//! The sandbox tool is what makes this runnable anywhere: it downloads,
//! verifies and writes to a file, takes `install_duration_secs` to do it -- the
//! window this test needs -- and its "reboot" is a log line.

// `Tool::Sandbox` only exists when the feature does.
#![cfg(feature = "sandbox")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nerves_hub_link_agent::agent::{Agent, Tool};
use nerves_hub_link_agent::message::{event, Message, DEVICE_TOPIC};
use nerves_hub_link_agent::Config;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Long enough that the install is unambiguously still running when the socket
/// goes, short enough that the test is not a coffee break. Ten steps, so the
/// server has ~9 progress reports left to close on after the first.
const INSTALL_SECS: u64 = 5;

/// Everything here is local sockets and sleeps; if we are past this something
/// is wedged, and a hang is a worse failure report than an assertion.
const PATIENCE: Duration = Duration::from_secs(60);

/// The firmware the fake server offers.
const TARGET_UUID: &str = "22222222-2222-2222-2222-222222222222";

/// The attempt the fake server names the update with, when it names it.
const UPDATE_ID: &str = "7f3c8e2a-5b1d-4c6e-9a0f-2d4b6c8e0a1f";

/// What the fake server saw, tagged with which connection saw it. The
/// connection number is the whole point: the same events on connection 1 and
/// connection 2 mean opposite things.
///
/// Every `Option<Value>` is a key exactly as sent: `None` when the key was left
/// out, which is not the same as a `null`.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// A join: its `currently_downloading_uuid`, then its `current_update_id`.
    Joined(usize, Option<serde_json::Value>, Option<serde_json::Value>),
    /// A progress report, and the `update_id` it names.
    Progress(usize, Option<serde_json::Value>),
    Dropped(usize),
    Rebooting(usize),
    /// A `status_update`: its `status`, and the `update_id` it names.
    Status(usize, String, Option<serde_json::Value>),
}

/// What the test controller on the agent's socket was asked: the method, and
/// the `update_id` among its params.
#[derive(Debug, Clone, PartialEq)]
struct Asked(String, Option<serde_json::Value>);

/// When the fake server hangs up on the device's first connection.
#[derive(Debug, Clone)]
enum HangUp {
    /// It doesn't.
    Never,
    /// At the first progress report, so the install is provably running.
    MidInstall,
    /// Once the device reports how the install ended, so the rejoin comes with
    /// nothing installing.
    AfterInstall,
    /// As `MidInstall`, and then it refuses every connection after, so the
    /// install ends with the device offline.
    ForGood,
    /// As `ForGood` until the flag is set, and then it accepts again: the
    /// device's network coming back.
    UntilBack(Arc<AtomicBool>),
}

impl HangUp {
    /// Whether it hangs up on the first connection mid-install.
    fn mid_install(&self) -> bool {
        matches!(
            self,
            HangUp::MidInstall | HangUp::ForGood | HangUp::UntilBack(_)
        )
    }

    /// Whether it refuses connections after the first, for now.
    fn offline(&self) -> bool {
        match self {
            HangUp::ForGood => true,
            HangUp::UntilBack(back) => !back.load(Ordering::SeqCst),
            _ => false,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_reconnects_while_an_install_is_still_running() {
    let work = scratch("survives-disconnect");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::MidInstall, Some(UPDATE_ID)).await;

    let config = config(&work, ws_port, Device::default());
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-01".into(), tool)
        .await
        .expect("agent");

    // Driven from this task rather than spawned, because that is how it runs
    // for real: `Agent` is deliberately not `Send`, and the thing under test is
    // its own reconnect loop. `run` reconnects forever by design, so it is the
    // collector that decides when this is over -- either the event we are
    // waiting for, or `PATIENCE`.
    // Accumulated outside the future so that a timeout can say how far it got.
    // "no reboot report within 60s" on its own does not distinguish a hung
    // reconnect from a server fixture that never offered the update.
    let mut log = Vec::new();

    tokio::select! {
        outcome = agent.run() => panic!("the agent gave up instead of reconnecting: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, collect_until(&mut seen, &mut log, reported_rebooting)) => {
            if collected.is_err() {
                panic!("no reboot report within {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    // The setup: joined, offered an update, started installing, lost the socket.
    // Nothing was installing at the first join, so it said nothing.
    assert!(
        log.contains(&Seen::Joined(1, None, None)),
        "never joined idle on the first connection: {log:?}"
    );
    assert!(
        log.contains(&Seen::Progress(1, Some(json!(UPDATE_ID)))),
        "the install never started, so nothing was interrupted: {log:?}"
    );
    assert!(
        log.contains(&Seen::Dropped(1)),
        "the socket was never dropped, so this proves nothing: {log:?}"
    );

    // The point. A second join means the reconnect got all the way through the
    // handshake -- and it happened before the install finished, which is what
    // "an install does not block the agent" actually means. An agent that only
    // rejoined once the tool was free would still pass a bare `contains`.
    //
    // And it names the firmware it is installing and the update installing
    // it, or NervesHub would abandon the update it has open for this one.
    let rejoined = position(
        &log,
        &Seen::Joined(2, Some(json!(TARGET_UUID)), Some(json!(UPDATE_ID))),
    )
    .unwrap_or_else(|| {
        panic!("never rejoined saying what it was installing after the socket dropped: {log:?}")
    });

    let finished = position(&log, &Seen::Rebooting(2))
        .unwrap_or_else(|| panic!("the install never reported finishing: {log:?}"));

    assert!(
        rejoined < finished,
        "rejoined only after the install finished, so the install was still blocking: {log:?}"
    );

    // And the install the socket interrupted ran to completion regardless.
    let installed = work.join("sandbox").join(format!("{TARGET_UUID}.fw"));

    assert!(
        installed.exists(),
        "the install did not finish: {} is missing",
        installed.display()
    );
}

/// Offline, an application's reboot is refused while an install is writing,
/// as an operator's is, and only then. A finished install settles offline, and
/// its report to NervesHub, which has to wait for a session, is no reason to
/// hold the reboot.
#[tokio::test(flavor = "multi_thread")]
async fn an_application_reboot_waits_only_for_a_running_install() {
    let work = scratch("reboot-mid-install");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::ForGood, None).await;

    let config = config(&work, ws_port, Device::default());
    let socket = config.ipc.socket.clone();
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-05".into(), tool)
        .await
        .expect("agent");

    let mut log = Vec::new();

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        accepted = tokio::time::timeout(PATIENCE, async {
            // The first progress report: the install is provably running.
            collect_until(&mut seen, &mut log, |event| matches!(event, Seen::Progress(..))).await;

            let refused = reboot(&socket).await;
            assert!(refused.contains("reboot_refused"), "{refused}");

            // And then until it is not, which is once the install is over.
            loop {
                let answer = reboot(&socket).await;

                if !answer.contains("reboot_refused") {
                    return answer;
                }

                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }) => {
            let answer = accepted.unwrap_or_else(|_| {
                panic!("a reboot was still refused after {PATIENCE:?}; got as far as {log:?}")
            });

            assert!(!answer.contains("\"error\""), "{answer}");
        }
    }

    let installed = work.join("sandbox").join(format!("{TARGET_UUID}.fw"));
    assert!(
        installed.exists(),
        "a reboot was accepted before the install finished: {} is missing",
        installed.display()
    );

    log.extend(drain(&mut seen));
    assert!(
        !log.iter()
            .any(|event| matches!(event, Seen::Joined(connection, ..) if *connection > 1)),
        "the device got a session back, so this says nothing about offline: {log:?}"
    );
}

/// An install that finishes with the device offline settles there and then:
/// the tool comes back, so an application can mark the boot valid without
/// waiting for a NervesHub it cannot reach. Until then `mark_valid` is
/// refused, because the install is writing.
#[tokio::test(flavor = "multi_thread")]
async fn mark_valid_works_once_an_install_finishes_offline() {
    let work = scratch("mark-valid-offline");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::ForGood, Some(UPDATE_ID)).await;

    let config = config(&work, ws_port, Device::default());
    let socket = config.ipc.socket.clone();
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-09".into(), tool)
        .await
        .expect("agent");

    let mut log = Vec::new();

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        validated = tokio::time::timeout(PATIENCE, validate_offline(&socket, &mut seen, &mut log)) => {
            if validated.is_err() {
                panic!("mark_valid was still refused after {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    let installed = work.join("sandbox").join(format!("{TARGET_UUID}.fw"));
    assert!(
        installed.exists(),
        "marked valid before the install finished: {} is missing",
        installed.display()
    );

    log.extend(drain(&mut seen));
    assert!(
        !log.iter()
            .any(|event| matches!(event, Seen::Joined(connection, ..) if *connection > 1)),
        "the device got a session back, so this says nothing about offline: {log:?}"
    );
}

/// NervesHub hears how an install that finished offline went once the device
/// is back, by name, just after a join that still names it. The join comes
/// first, so NervesHub's record of the update has to survive it: a join that
/// named nothing would have it abandon the update just before being told it
/// worked.
#[tokio::test(flavor = "multi_thread")]
async fn an_install_that_finished_offline_is_reported_on_rejoin() {
    let work = scratch("reported-on-rejoin");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let back = Arc::new(AtomicBool::new(false));
    let ws_port = fake_nerveshub(
        firmware_url,
        events,
        HangUp::UntilBack(back.clone()),
        Some(UPDATE_ID),
    )
    .await;

    let config = config(&work, ws_port, Device::default());
    let socket = config.ipc.socket.clone();
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-10".into(), tool)
        .await
        .expect("agent");

    let mut log = Vec::new();
    let reported = |event: &Seen| {
        matches!(event, Seen::Status(connection, status, _)
            if *connection > 1 && matches!(status.as_str(), "completed" | "failed"))
    };

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, async {
            // Settled offline, which a `mark_valid` that succeeds proves.
            validate_offline(&socket, &mut seen, &mut log).await;

            back.store(true, Ordering::SeqCst);

            collect_until(&mut seen, &mut log, reported).await;
        }) => {
            if collected.is_err() {
                panic!("the install was not reported within {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    // The first join once the device is back.
    let rejoined = log
        .iter()
        .position(|event| matches!(event, Seen::Joined(connection, ..) if *connection > 1))
        .unwrap_or_else(|| panic!("never rejoined: {log:?}"));

    let Seen::Joined(connection, ..) = log[rejoined] else {
        unreachable!()
    };

    assert_eq!(
        log[rejoined],
        Seen::Joined(connection, Some(json!(TARGET_UUID)), Some(json!(UPDATE_ID))),
        "the rejoin did not name the install whose outcome it had yet to report: {log:?}"
    );

    let completed = position(
        &log,
        &Seen::Status(connection, "completed".into(), Some(json!(UPDATE_ID))),
    )
    .unwrap_or_else(|| panic!("never reported the install completing on the rejoin: {log:?}"));

    assert!(
        rejoined < completed,
        "reported before the join it needs: {log:?}"
    );

    // Connection 1 went at the first progress report, so the rejoin is the
    // only place NervesHub could have heard it.
    assert!(
        !log.iter()
            .any(|event| matches!(event, Seen::Status(1, status, _) if status == "completed")),
        "reported completing before the socket dropped, so nothing was kept: {log:?}"
    );
}

/// Wait for the install to start, then show that `mark_valid` is refused while
/// it writes and succeeds once it has finished, all with the device offline.
async fn validate_offline(socket: &Path, seen: &mut UnboundedReceiver<Seen>, log: &mut Vec<Seen>) {
    // The first progress report: the install is provably running, and the
    // fake NervesHub hangs up on it.
    collect_until(seen, log, |event| matches!(event, Seen::Progress(..))).await;

    let refused = mark_valid(socket).await;
    assert!(refused.contains("mark_valid_failed"), "{refused}");
    assert!(refused.contains("an install is in progress"), "{refused}");

    loop {
        let answer = mark_valid(socket).await;

        if !answer.contains("\"error\"") {
            return;
        }

        // Anything but the install still writing is a refusal this change
        // was meant to end.
        assert!(answer.contains("an install is in progress"), "{answer}");

        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Ask for a reboot on the agent's socket, as `agent-ctl reboot` does, and
/// return the answer.
async fn reboot(socket: &Path) -> String {
    request(
        socket,
        json!({ "type": "request", "id": "1", "method": "reboot", "params": {} }),
    )
    .await
}

/// Mark the boot valid on the agent's socket, as `agent-ctl mark-valid` does,
/// and return the answer.
async fn mark_valid(socket: &Path) -> String {
    request(
        socket,
        json!({ "type": "request", "id": "1", "method": "mark_valid" }),
    )
    .await
}

/// Send one request on a connection of its own, and return the answer.
async fn request(socket: &Path, request: serde_json::Value) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("the agent's socket");
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();

    let hello = json!({ "type": "hello", "name": "test", "role": "observer", "api": 1 });
    write
        .write_all(format!("{hello}\n{request}\n").as_bytes())
        .await
        .unwrap();

    while let Some(line) = lines.next_line().await.unwrap() {
        if line.contains("\"response\"") {
            return line;
        }
    }

    panic!("the agent hung up without answering");
}

/// Once an install has reported how it went, there is nothing left for
/// NervesHub to keep open, and a rejoin that still named the firmware would
/// keep the server's record of an update that is over.
///
/// From a NervesHub that doesn't name its updates, so there is no update to
/// name either, and nothing is.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejoin_after_a_finished_install_names_nothing() {
    let work = scratch("rejoin-after-install");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::AfterInstall, None).await;

    let config = config(&work, ws_port, Device::default());
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-03".into(), tool)
        .await
        .expect("agent");

    let log = rejoin_after_install(&mut agent, &mut seen).await;

    let completed = position(&log, &Seen::Status(1, "completed".into(), None))
        .unwrap_or_else(|| panic!("never reported the install completing: {log:?}"));

    let rejoined = position(&log, &Seen::Joined(2, None, None))
        .unwrap_or_else(|| panic!("the rejoin still named the installed firmware: {log:?}"));

    assert!(
        completed < rejoined,
        "rejoined before the install finished, so this proves nothing: {log:?}"
    );
}

/// The same after an install that failed, which ends it as surely as success,
/// and with nothing installed there is no reboot to wait for: the update the
/// failure named is not named again.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejoin_after_a_failed_install_names_nothing() {
    let work = scratch("rejoin-after-failure");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::AfterInstall, Some(UPDATE_ID)).await;

    let device = Device {
        fail_installs: true,
        ..Device::default()
    };
    let config = config(&work, ws_port, device);
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-04".into(), tool)
        .await
        .expect("agent");

    let log = rejoin_after_install(&mut agent, &mut seen).await;

    let failed = position(
        &log,
        &Seen::Status(1, "failed".into(), Some(json!(UPDATE_ID))),
    )
    .unwrap_or_else(|| panic!("never reported the install failing: {log:?}"));

    let rejoined = position(&log, &Seen::Joined(2, None, None))
        .unwrap_or_else(|| panic!("the rejoin still named the failed update: {log:?}"));

    assert!(
        failed < rejoined,
        "rejoined before the install failed, so this proves nothing: {log:?}"
    );
}

/// Run the agent against a server that hangs up once the install has ended,
/// until the device joins a second time.
async fn rejoin_after_install(agent: &mut Agent, seen: &mut UnboundedReceiver<Seen>) -> Vec<Seen> {
    let mut log = Vec::new();

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, collect_until(seen, &mut log, joined_again)) => {
            if collected.is_err() {
                panic!("no second join within {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    assert!(
        log.contains(&Seen::Joined(1, None, None)),
        "never joined idle on the first connection: {log:?}"
    );

    log
}

/// Drain events until `done` says so, keeping them in order.
async fn collect_until(
    seen: &mut UnboundedReceiver<Seen>,
    log: &mut Vec<Seen>,
    done: fn(&Seen) -> bool,
) {
    while let Some(event) = seen.recv().await {
        let finished = done(&event);
        log.push(event);

        if finished {
            return;
        }
    }
}

fn reported_rebooting(event: &Seen) -> bool {
    matches!(event, Seen::Rebooting(_))
}

fn joined_again(event: &Seen) -> bool {
    matches!(event, Seen::Joined(2, _, _))
}

fn position(log: &[Seen], event: &Seen) -> Option<usize> {
    log.iter().position(|seen| seen == event)
}

/// A NervesHub that offers one update and then hangs up on the device
/// mid-install.
///
/// Connection 1 offers the update and drops when `hang_up` says to. Every
/// connection after that behaves: it accepts the join and says there is nothing
/// to do, which is what a reconnecting device should find.
///
/// `update_id` is what the update is sent with: `None` is a NervesHub too old
/// to name its updates.
async fn fake_nerveshub(
    firmware_url: String,
    events: UnboundedSender<Seen>,
    hang_up: HangUp,
    update_id: Option<&'static str>,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        let mut connection = 0usize;

        while let Ok((stream, _)) = listener.accept().await {
            connection += 1;

            // Offline: the port answers, but no websocket does.
            if hang_up.offline() && connection > 1 {
                drop(stream);
                continue;
            }

            let events = events.clone();
            let firmware_url = firmware_url.clone();
            let hang_up = hang_up.clone();

            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };

                while let Some(Ok(frame)) = socket.next().await {
                    let WsMessage::Text(raw) = frame else {
                        continue;
                    };

                    let Ok(message) = Message::decode(&raw) else {
                        continue;
                    };

                    match message.event.as_str() {
                        // The extensions join. Accepted, and neither recorded
                        // nor answered with an update: `Seen::Joined` is the
                        // device join, whose payload these tests read.
                        event::JOIN if message.topic != DEVICE_TOPIC => {
                            let reply = reply_ok(&message);
                            let _ = socket.send(WsMessage::Text(reply)).await;
                        }

                        event::JOIN => {
                            let reply = reply_ok(&message);
                            let _ = socket.send(WsMessage::Text(reply)).await;

                            let downloading =
                                message.payload.get("currently_downloading_uuid").cloned();
                            let working_on = message.payload.get("current_update_id").cloned();
                            let _ = events.send(Seen::Joined(connection, downloading, working_on));

                            if connection == 1 {
                                let update = Message::new(
                                    DEVICE_TOPIC,
                                    event::UPDATE,
                                    update_payload(&firmware_url, update_id),
                                );

                                let _ =
                                    socket.send(WsMessage::Text(update.encode().unwrap())).await;
                            }
                        }

                        event::UPDATE_PROGRESS => {
                            let named = message.payload.get("update_id").cloned();
                            let _ = events.send(Seen::Progress(connection, named));

                            // The whole point of the fixture. Waiting for
                            // progress rather than sleeping means the install is
                            // provably underway when the socket goes, on a slow
                            // machine as well as a fast one.
                            if hang_up.mid_install() && connection == 1 {
                                let _ = events.send(Seen::Dropped(connection));
                                return;
                            }
                        }

                        event::STATUS_UPDATE => {
                            let status = message
                                .payload
                                .get("status")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string();

                            let ended = matches!(status.as_str(), "completed" | "failed");
                            let named = message.payload.get("update_id").cloned();
                            let _ = events.send(Seen::Status(connection, status, named));

                            if matches!(hang_up, HangUp::AfterInstall) && connection == 1 && ended {
                                let _ = events.send(Seen::Dropped(connection));
                                return;
                            }
                        }

                        event::REBOOTING => {
                            let _ = events.send(Seen::Rebooting(connection));
                        }

                        _ => {}
                    }
                }
            });
        }
    });

    port
}

fn reply_ok(join: &Message) -> String {
    Message {
        join_ref: join.join_ref.clone(),
        reference: join.reference.clone(),
        topic: join.topic.clone(),
        event: event::REPLY.into(),
        payload: json!({ "status": "ok", "response": {} }),
    }
    .encode()
    .unwrap()
}

fn update_payload(firmware_url: &str, update_id: Option<&str>) -> serde_json::Value {
    let mut payload = json!({
        "update_available": true,
        "firmware_url": firmware_url,
        "firmware_meta": {
            "uuid": TARGET_UUID,
            "version": "1.0.1",
            "product": "test-product",
            "platform": "sandbox",
            "architecture": "x86_64",
        },
    });

    if let Some(update_id) = update_id {
        payload["update_id"] = json!(update_id);
    }

    payload
}

/// How the device under test is set up.
#[derive(Debug, Clone, Copy)]
struct Device {
    /// Have the sandbox fail every install before it downloads.
    fail_installs: bool,
    /// `updates.policy`. `ask` needs a [`controller`].
    updates: &'static str,
    /// `reboot.policy`. `ask` needs a [`controller`].
    reboot: &'static str,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            fail_installs: false,
            updates: "apply",
            reboot: "immediate",
        }
    }
}

fn config(work: &Path, ws_port: u16, device: Device) -> Config {
    let toml = format!(
        r#"
[server]
host = "127.0.0.1"
port = {ws_port}
path = "/device-socket"
tls = false
# Nothing here should depend on a heartbeat landing.
heartbeat_interval_secs = 60
# One second, so the reconnect is quick without being a busy loop.
reconnect_backoff_secs = [1]

[identity]
product_key = "nhp_test"
product_secret = "test-secret"
identifier = {{ literal = "agent-test-01" }}

[update_tool]
name = "sandbox"
work_dir = "{work_dir}"
initial_firmware = {{ uuid = "11111111-1111-1111-1111-111111111111", version = "1.0.0", product = "test-product", platform = "sandbox", architecture = "x86_64" }}
install_duration_secs = {INSTALL_SECS}
fail_installs = {fail_installs}

[ipc]
socket = "{ipc}"

[updates]
policy = "{updates}"

[reboot]
policy = "{reboot}"
state_file = "{state_file}"
"#,
        work_dir = work.join("sandbox").display(),
        ipc = work.join("agent.sock").display(),
        fail_installs = device.fail_installs,
        updates = device.updates,
        reboot = device.reboot,
        state_file = state_file(work).display(),
    );

    toml::from_str(&toml).expect("test config")
}

/// Serve one file over HTTP, for the firmware url the update points at.
async fn serve_file(file: &Path) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let body = std::fs::read(file).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/firmware.fw", listener.local_addr().unwrap());

    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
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
                let _ = socket.flush().await;
            });
        }
    });

    (url, handle)
}

/// Big enough that the download is a real transfer, small enough to be free.
fn write_firmware(work: &Path) -> PathBuf {
    let path = work.join("firmware.fw");
    std::fs::write(&path, vec![0x5au8; 512 * 1024]).unwrap();
    path
}

/// `/tmp` rather than `std::env::temp_dir`, because the agent's IPC socket
/// lives in here and a unix socket path has to fit in `SUN_LEN` -- about 104
/// bytes. macOS hands out per-user temp directories that are most of that
/// before a filename is added, so `temp_dir` fails to bind on a laptop and
/// works in CI, which is the worst of both.
fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from("/tmp").join("nhla-tests").join(name);

    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sandbox")).unwrap();

    dir
}

/// A successful install has to say so.
///
/// NervesHub opens an inflight update when the device reports `started` and
/// closes it when the device reports `completed`. The failure path always
/// reported itself; success went straight to the reboot, so an update that
/// worked looked from the server exactly like one that stalled at 100%.
#[tokio::test(flavor = "multi_thread")]
async fn a_successful_install_reports_started_and_completed() {
    let work = scratch("reports-status");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::Never, None).await;

    let config = config(&work, ws_port, Device::default());
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-02".into(), tool)
        .await
        .expect("agent");

    let mut log = Vec::new();

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, collect_until(&mut seen, &mut log, reported_rebooting)) => {
            if collected.is_err() {
                panic!("no reboot report within {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    // From a NervesHub that doesn't name its updates, so neither does a
    // report: the key is left out, not sent empty.
    let started = position(&log, &Seen::Status(1, "started".into(), None))
        .unwrap_or_else(|| panic!("never reported the install starting: {log:?}"));

    let completed = position(&log, &Seen::Status(1, "completed".into(), None))
        .unwrap_or_else(|| panic!("never reported the install completing: {log:?}"));

    let rebooting = position(&log, &Seen::Rebooting(1))
        .unwrap_or_else(|| panic!("never reported rebooting: {log:?}"));

    assert!(
        started < completed,
        "reported completion before it reported starting: {log:?}"
    );

    // The ordering that matters. With `reboot.policy = "immediate"` the reboot
    // is the last thing that happens, and a completion sent after it would
    // never leave a real device.
    assert!(
        completed < rebooting,
        "reported completion after the reboot, where it would not be sent: {log:?}"
    );

    // And the install it was reporting on actually happened.
    let installed = work.join("sandbox").join(format!("{TARGET_UUID}.fw"));

    assert!(
        installed.exists(),
        "reported completion without installing anything: {}",
        installed.display()
    );
}

/// Every report about an update NervesHub named carries the name, so each one
/// goes to the attempt it is about.
#[tokio::test(flavor = "multi_thread")]
async fn every_report_about_an_update_names_it() {
    let work = scratch("reports-name-the-update");
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::Never, Some(UPDATE_ID)).await;

    let config = config(&work, ws_port, Device::default());
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-05".into(), tool)
        .await
        .expect("agent");

    let mut log = Vec::new();

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, collect_until(&mut seen, &mut log, reported_rebooting)) => {
            if collected.is_err() {
                panic!("no reboot report within {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    let named = Some(json!(UPDATE_ID));

    assert!(
        log.contains(&Seen::Status(1, "started".into(), named.clone())),
        "never reported starting the update by name: {log:?}"
    );
    assert!(
        log.contains(&Seen::Status(1, "completed".into(), named.clone())),
        "never reported completing the update by name: {log:?}"
    );

    let progress: Vec<_> = log
        .iter()
        .filter(|seen| matches!(seen, Seen::Progress(..)))
        .collect();

    assert!(!progress.is_empty(), "no progress at all: {log:?}");

    for seen in log.iter() {
        if let Seen::Progress(_, id) | Seen::Status(_, _, id) = seen {
            assert_eq!(
                id, &named,
                "a report that did not name its update: {seen:?}"
            );
        }
    }
}

/// Declining an update is a report about it like any other.
#[tokio::test(flavor = "multi_thread")]
async fn ignoring_an_update_names_it() {
    let answer = json!({ "action": "ignore", "reason": "not now" });
    let (log, asked) = decline("ignore-names-the-update", answer, "ignored").await;

    assert!(
        log.contains(&Seen::Status(1, "ignored".into(), Some(json!(UPDATE_ID)))),
        "never reported ignoring the update by name: {log:?}"
    );

    // And the application was told which update it was deciding about.
    assert_eq!(
        asked,
        vec![Asked("update_available".into(), Some(json!(UPDATE_ID)))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rescheduling_an_update_names_it() {
    let answer = json!({ "action": "reschedule", "delay_minutes": 10, "reason": "busy" });
    let (log, _asked) = decline("reschedule-names-the-update", answer, "rescheduled").await;

    assert!(
        log.contains(&Seen::Status(
            1,
            "rescheduled".into(),
            Some(json!(UPDATE_ID))
        )),
        "never reported rescheduling the update by name: {log:?}"
    );
}

/// Have the application answer `update_available` with `answer`, and collect
/// what NervesHub hears until the device reports `status`.
async fn decline(
    name: &str,
    answer: serde_json::Value,
    status: &'static str,
) -> (Vec<Seen>, Vec<Asked>) {
    let work = scratch(name);
    let firmware = write_firmware(&work);

    let (firmware_url, _http) = serve_file(&firmware).await;
    let (events, mut seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::Never, Some(UPDATE_ID)).await;

    let device = Device {
        updates: "ask",
        ..Device::default()
    };
    let config = config(&work, ws_port, device);
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut agent = Agent::new(config, "agent-test-06".into(), tool)
        .await
        .expect("agent");

    let (asks, mut asked) = mpsc::unbounded_channel();
    controller(&work.join("agent.sock"), answer, json!({}), asks).await;

    let mut log = Vec::new();
    let reported = |event: &Seen| matches!(event, Seen::Status(_, s, _) if s == status);

    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, async {
            while let Some(event) = seen.recv().await {
                let done = reported(&event);
                log.push(event);

                if done {
                    return;
                }
            }
        }) => {
            if collected.is_err() {
                panic!("never reported {status} within {PATIENCE:?}; got as far as {log:?}");
            }
        }
    }

    // Declined, so nothing was installed and nothing is waiting for a reboot.
    assert!(
        !log.iter().any(|seen| matches!(seen, Seen::Progress(..))),
        "installed an update it declined: {log:?}"
    );

    (log, drain(&mut asked))
}

/// The case `current_update_id` exists for. The install completed and the
/// application put off the reboot, so the device is still on that update, and
/// a reconnect in the meantime has to say so: a join that didn't would have
/// NervesHub abandon an update that worked, and count it as a failure.
///
/// Nothing is downloading any more, so `currently_downloading_uuid` stays out.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejoin_while_the_reboot_is_deferred_names_the_update() {
    let work = scratch("rejoin-awaiting-reboot");
    let (mut agent, _config, mut seen, mut asked) = install_and_defer(&work, "agent-test-07").await;

    let log = rejoin_after_install(&mut agent, &mut seen).await;

    let completed = position(
        &log,
        &Seen::Status(1, "completed".into(), Some(json!(UPDATE_ID))),
    )
    .unwrap_or_else(|| panic!("never reported the install completing: {log:?}"));

    let rejoined = position(&log, &Seen::Joined(2, None, Some(json!(UPDATE_ID))))
        .unwrap_or_else(|| panic!("the rejoin did not name the update awaiting a reboot: {log:?}"));

    assert!(
        completed < rejoined,
        "rejoined before the install finished, so this proves nothing: {log:?}"
    );

    // The deferral this depends on, asked about by name.
    assert!(
        drain(&mut asked).contains(&Asked("reboot_request".into(), Some(json!(UPDATE_ID)))),
        "the application was never asked to reboot into the update by name"
    );
}

/// The same across a restart of the agent rather than a reconnect: systemd's
/// `Restart=always`, a crash, an operator restarting the service. A new
/// process installed nothing, and has only `reboot.state_file` to know the
/// device is still on an update.
///
/// Linux only, because that is where there is a boot ID to tell a restart from
/// a reboot. Anywhere else the agent keeps nothing across either.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_while_the_reboot_is_deferred_names_the_update() {
    let work = scratch("restart-awaiting-reboot");
    let (mut agent, config, mut seen, _asked) = install_and_defer(&work, "agent-test-08").await;

    let _ = rejoin_after_install(&mut agent, &mut seen).await;

    drop(agent);

    assert!(
        std::fs::read_to_string(state_file(&work))
            .unwrap_or_default()
            .contains(UPDATE_ID),
        "the update awaiting a reboot was not written down"
    );

    // Same config, same fake NervesHub: this is connection 3, and a restarted
    // agent's first join.
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let mut restarted = Agent::new(config, "agent-test-08".into(), tool)
        .await
        .expect("agent");

    let mut log = Vec::new();
    let joined = |event: &Seen| matches!(event, Seen::Joined(3, _, _));

    tokio::select! {
        outcome = restarted.run() => panic!("the agent stopped: {outcome:?}"),

        collected = tokio::time::timeout(PATIENCE, async {
            while let Some(event) = seen.recv().await {
                let done = joined(&event);
                log.push(event);

                if done {
                    return;
                }
            }
        }) => {
            if collected.is_err() {
                panic!("the restarted agent never joined within {PATIENCE:?}; got {log:?}");
            }
        }
    }

    assert!(
        log.contains(&Seen::Joined(3, None, Some(json!(UPDATE_ID)))),
        "the restarted agent did not name the update awaiting a reboot: {log:?}"
    );
}

/// An agent that installs an update named [`UPDATE_ID`], and whose
/// application defers the reboot into it. The fake NervesHub hangs up once the
/// install completes.
///
/// Hands back the agent's config too, for a test that restarts it.
async fn install_and_defer(
    work: &Path,
    identifier: &str,
) -> (
    Agent,
    Config,
    UnboundedReceiver<Seen>,
    UnboundedReceiver<Asked>,
) {
    let firmware = write_firmware(work);

    // The firmware server is a spawned task and keeps serving after its handle
    // is dropped, which is as long as this test needs it.
    let (firmware_url, _http) = serve_file(&firmware).await;

    let (events, seen) = mpsc::unbounded_channel();
    let ws_port = fake_nerveshub(firmware_url, events, HangUp::AfterInstall, Some(UPDATE_ID)).await;

    let device = Device {
        reboot: "ask",
        ..Device::default()
    };
    let config = config(work, ws_port, device);
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");
    let agent = Agent::new(config.clone(), identifier.into(), tool)
        .await
        .expect("agent");

    let (asks, asked) = mpsc::unbounded_channel();
    let defer = json!({ "action": "defer", "delay_ms": 3_600_000, "reason": "operator present" });
    controller(
        &work.join("agent.sock"),
        json!({ "action": "apply" }),
        defer,
        asks,
    )
    .await;

    (agent, config, seen, asked)
}

/// A controller on the agent's socket, answering `update_available` with
/// `update` and `reboot_request` with `reboot`, and passing on what it was
/// asked.
///
/// Returns once the agent has welcomed it, so an update that arrives after
/// this is asked about rather than decided by the no-controller fallback.
async fn controller(
    socket: &Path,
    update: serde_json::Value,
    reboot: serde_json::Value,
    asked: UnboundedSender<Asked>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("the agent's socket");
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();

    let hello = json!({ "type": "hello", "name": "test", "role": "controller", "api": 1 });
    write
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();

    let welcome = lines.next_line().await.unwrap().expect("a welcome");
    assert!(welcome.contains("welcome"), "not welcomed: {welcome}");

    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };

            if frame["type"] != "request" {
                continue;
            }

            let method = frame["method"].as_str().unwrap_or_default().to_string();

            let result = match method.as_str() {
                "update_available" => update.clone(),
                "reboot_request" => reboot.clone(),
                _ => json!({}),
            };

            let _ = asked.send(Asked(method, frame["params"].get("update_id").cloned()));

            let response = json!({ "type": "response", "id": frame["id"], "result": result });
            let _ = write.write_all(format!("{response}\n").as_bytes()).await;
        }
    });
}

/// Everything received so far, without waiting for more.
fn drain<T>(receiver: &mut UnboundedReceiver<T>) -> Vec<T> {
    let mut drained = Vec::new();

    while let Ok(item) = receiver.try_recv() {
        drained.push(item);
    }

    drained
}

/// Where the agent keeps an update awaiting its reboot, in the test's own
/// directory rather than the system's.
fn state_file(work: &Path) -> PathBuf {
    work.join("awaiting-reboot.json")
}
