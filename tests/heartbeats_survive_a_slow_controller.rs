//! An application taking its time to answer must not take the session with it.
//!
//! With `updates.policy = "ask"` or `reboot.policy = "ask"` the agent puts the
//! question to the application on its socket and gives it `ask_timeout_secs`
//! to answer: 30 by default, all of which an application showing a prompt to
//! a person may use. That wait used to happen inside the session loop, which
//! then sent no heartbeats and read nothing. NervesHub could drop the socket,
//! and the agent's own check for a silent server ended the session at the next
//! tick, with the server's replies sitting unread.
//!
//! So the fixture is a NervesHub that answers heartbeats, as the real one does,
//! and a controller that answers only when the test tells it to. The heartbeat
//! here is a second, so the agent calls the server dead after two and a half
//! seconds of silence, and each slow answer is held for longer than that.
//!
//! The rest is what a question that no longer stops the loop has to get right:
//! the outcomes it always had, a reconnect while it is open, the same update
//! offered again, a different one offered instead, and a reboot decided while
//! there is no session at all.

// `Tool::Sandbox` only exists when the feature does.
#![cfg(feature = "sandbox")]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nerves_hub_link_agent::agent::{Agent, Tool};
use nerves_hub_link_agent::message::{event, Message, DEVICE_TOPIC};
use nerves_hub_link_agent::Config;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;

/// `server.heartbeat_interval_secs`. The agent gives up on a server that has
/// said nothing for two and a half of these.
const HEARTBEAT_SECS: u64 = 1;

/// How long the controller sits on a question it is going to answer slowly:
/// past the point where the agent would have called the server dead, had its
/// loop been waiting for the answer instead of reading the server's replies.
const HOLD: Duration = Duration::from_secs(4);

/// Heartbeats that have to go out during [`HOLD`]. One a second, so four in
/// a perfect world. Three is what a loaded machine still manages, and none is
/// what a loop parked on the question sends.
const HEARTBEATS_DURING_HOLD: usize = 3;

/// Local sockets and short sleeps. Past this something is wedged, and a hang
/// is a worse failure report than an assertion.
const PATIENCE: Duration = Duration::from_secs(60);

/// The update the fake server offers.
const TARGET_UUID: &str = "22222222-2222-2222-2222-222222222222";
const UPDATE_ID: &str = "7f3c8e2a-5b1d-4c6e-9a0f-2d4b6c8e0a1f";

/// A different update, offered while the controller is deciding the first.
const OTHER_UUID: &str = "33333333-3333-3333-3333-333333333333";
const OTHER_UPDATE_ID: &str = "0b9e4d1c-7a2f-4e8b-b3c6-5d1a9f2e7c40";

/// Where an offer nobody downloads points. Nothing listens there, so an
/// update applied when it should have been declined fails loudly.
const NOWHERE: &str = "http://127.0.0.1:9/firmware.fw";

/// What the fake server saw, tagged with the connection that saw it.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// A join of the `device` topic, and its `current_update_id`.
    Joined(usize, Option<Value>),
    /// A join of the `extensions` topic. The agent sends it in answer to the
    /// `extensions:get` that follows every offer, so it is the proof that the
    /// offer before it has been read.
    ExtensionsJoined(usize),
    Heartbeat(usize),
    /// A `status_update`: its `status`, the `update_id` it names, and its
    /// `reason`.
    Status(usize, String, Option<Value>, Option<String>),
    Rebooting(usize),
    /// The server hung up.
    Dropped(usize),
}

/// Something for the fake server to do on the connection that is up.
enum Push {
    Send(Message),
    /// Hang up. The device reconnects.
    HangUp,
    /// Hang up, and take no more connections.
    Close,
}

/// A question the controller was asked, and the means to answer it.
struct Asked {
    method: String,
    /// `firmware.uuid` from the params.
    uuid: Option<Value>,
    update_id: Option<Value>,
    reply: Reply,
}

struct Reply {
    id: Value,
    to: UnboundedSender<String>,
}

impl Reply {
    fn answer(self, result: Value) {
        let response = json!({ "type": "response", "id": self.id, "result": result });
        let _ = self.to.send(format!("{response}\n"));
    }
}

struct Controller {
    questions: UnboundedReceiver<Asked>,
    /// The events it subscribed to, as frames.
    events: UnboundedReceiver<Value>,
}

/// How the device under test is set up.
#[derive(Debug, Clone, Copy)]
struct Device {
    /// `updates.policy`.
    updates: &'static str,
    /// `reboot.policy`.
    reboot: &'static str,
    /// For both questions.
    ask_timeout_secs: u64,
    on_timeout: &'static str,
    on_no_controller: &'static str,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            updates: "apply",
            reboot: "immediate",
            ask_timeout_secs: 30,
            on_timeout: "apply",
            on_no_controller: "apply",
        }
    }
}

/// The update question, answered after [`HOLD`]. The answer has to be acted
/// on, on the connection the question was asked on, with the heartbeat going
/// the whole time.
#[tokio::test(flavor = "multi_thread")]
async fn heartbeats_go_out_while_the_controller_decides_on_an_update() {
    let work = scratch("slow-update-answer");
    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, NOWHERE))).await;

    let device = Device {
        updates: "ask",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;
    let mut controller = controller(&work, &[]).await;

    let mut log = Vec::new();

    let held_from = drive(&mut agent, async {
        let asked = next_question(&mut controller).await;
        assert_eq!(asked.method, "update_available");
        assert_eq!(asked.update_id, Some(json!(UPDATE_ID)));

        let held_from = catch_up(&mut seen, &mut log);
        tokio::time::sleep(HOLD).await;
        asked
            .reply
            .answer(json!({ "action": "ignore", "reason": "not now" }));

        collect_until(
            &mut seen,
            &mut log,
            "the update ignored",
            |seen| matches!(seen, Seen::Status(_, status, ..) if status == "ignored"),
        )
        .await;

        held_from
    })
    .await;

    // Acted on, and on the socket the question was asked on: the session the
    // update arrived in lived through the wait.
    assert!(
        matches!(
            log.last(),
            Some(Seen::Status(1, _, Some(id), Some(reason))) if id == UPDATE_ID && reason == "not now"
        ),
        "the answer was not reported on the first connection: {log:?}"
    );

    assert_heartbeats_while_held(&log, held_from, 1);
    assert_never_reconnected(&log);
}

/// The reboot question, the same way. It comes after an install, so this one
/// downloads and installs for real.
#[tokio::test(flavor = "multi_thread")]
async fn heartbeats_go_out_while_the_controller_decides_on_a_reboot() {
    let work = scratch("slow-reboot-answer");
    let firmware = write_firmware(&work);
    let (firmware_url, _http) = serve_file(&firmware).await;

    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, &firmware_url))).await;

    let device = Device {
        reboot: "ask",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;
    let mut controller = controller(&work, &[]).await;

    let mut log = Vec::new();

    let held_from = drive(&mut agent, async {
        let asked = next_question(&mut controller).await;
        assert_eq!(asked.method, "reboot_request");
        assert_eq!(asked.update_id, Some(json!(UPDATE_ID)));

        // The agent reports the install complete before it asks, but over the
        // websocket rather than the IPC socket, so the question can get here
        // first. The hold, and the heartbeats counted during it, start once
        // the report is in.
        collect_until(&mut seen, &mut log, "the install completed", |seen| {
            matches!(seen, Seen::Status(1, status, Some(id), _) if status == "completed" && id == UPDATE_ID)
        })
        .await;

        let held_from = catch_up(&mut seen, &mut log);
        tokio::time::sleep(HOLD).await;
        asked.reply.answer(json!({ "action": "reboot" }));

        collect_until(&mut seen, &mut log, "a reboot", |seen| {
            matches!(seen, Seen::Rebooting(_))
        })
        .await;

        held_from
    })
    .await;

    assert_eq!(
        log.last(),
        Some(&Seen::Rebooting(1)),
        "the reboot was not reported on the first connection: {log:?}"
    );

    assert_heartbeats_while_held(&log, held_from, 1);
    assert_never_reconnected(&log);
}

/// A controller that never answers. The agent waits out `ask_timeout_secs`,
/// heartbeating, and then does what `on_timeout` says.
#[tokio::test(flavor = "multi_thread")]
async fn a_controller_that_never_answers_times_out_with_the_session_up() {
    let work = scratch("silent-controller");
    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, NOWHERE))).await;

    let device = Device {
        updates: "ask",
        ask_timeout_secs: HOLD.as_secs(),
        on_timeout: "ignore",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;
    let mut controller = controller(&work, &[]).await;

    let mut log = Vec::new();

    let held_from = drive(&mut agent, async {
        // Kept, not answered: a reply dropped unsent is a controller that
        // stays connected and silent.
        let _unanswered = next_question(&mut controller).await;

        let held_from = catch_up(&mut seen, &mut log);

        collect_until(
            &mut seen,
            &mut log,
            "the update ignored",
            |seen| matches!(seen, Seen::Status(_, status, ..) if status == "ignored"),
        )
        .await;

        held_from
    })
    .await;

    assert!(
        matches!(
            log.last(),
            Some(Seen::Status(1, _, Some(id), Some(reason))) if id == UPDATE_ID && reason.contains("Timeout")
        ),
        "the timeout fallback was not reported on the first connection: {log:?}"
    );

    assert_heartbeats_while_held(&log, held_from, 1);
    assert_never_reconnected(&log);
}

/// Nobody on the socket at all. Nothing to wait for, so `on_no_controller`
/// decides straight away.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_controller_the_fallback_decides_at_once() {
    let work = scratch("no-controller");
    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, NOWHERE))).await;

    let device = Device {
        updates: "ask",
        on_no_controller: "ignore",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;

    let mut log = Vec::new();

    drive(&mut agent, async {
        collect_until(
            &mut seen,
            &mut log,
            "the update ignored",
            |seen| matches!(seen, Seen::Status(_, status, ..) if status == "ignored"),
        )
        .await;
    })
    .await;

    assert!(
        matches!(
            log.last(),
            Some(Seen::Status(1, _, Some(id), Some(reason))) if id == UPDATE_ID && reason.contains("NoController")
        ),
        "the no-controller fallback was not reported: {log:?}"
    );

    // Decided before the first heartbeat was due.
    assert!(
        !log.iter().any(|seen| matches!(seen, Seen::Heartbeat(_))),
        "waited for a controller that was never there: {log:?}"
    );
}

/// The socket drops while the controller is deciding, and NervesHub offers the
/// same update again when the device rejoins, as it does.
///
/// The question is about the device, not the socket, so it stays open: the
/// rejoin names the update so NervesHub keeps it open too, the offer is not
/// put to the application a second time, and the answer is reported on the
/// connection that is up when it comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_while_the_controller_decides_does_not_ask_again() {
    let work = scratch("reconnect-mid-question");
    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, NOWHERE))).await;

    let device = Device {
        updates: "ask",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;
    let mut controller = controller(&work, &[]).await;

    let mut log = Vec::new();

    drive(&mut agent, async {
        let asked = next_question(&mut controller).await;
        assert_eq!(asked.method, "update_available");

        let _ = server.pushes.send(Push::HangUp);

        // The offer on the new connection has been read once the agent
        // answers the `extensions:get` that comes after it.
        collect_until(&mut seen, &mut log, "the offer read again", |seen| {
            matches!(seen, Seen::ExtensionsJoined(2))
        })
        .await;

        asked.reply.answer(json!({
            "action": "reschedule",
            "delay_minutes": 10,
            "reason": "busy",
        }));

        collect_until(
            &mut seen,
            &mut log,
            "the update rescheduled",
            |seen| matches!(seen, Seen::Status(_, status, ..) if status == "rescheduled"),
        )
        .await;
    })
    .await;

    assert!(
        log.contains(&Seen::Joined(2, Some(json!(UPDATE_ID)))),
        "the rejoin did not name the update the controller was deciding: {log:?}"
    );
    assert!(
        matches!(log.last(), Some(Seen::Status(2, _, Some(id), _)) if id == UPDATE_ID),
        "the answer was not reported on the new connection: {log:?}"
    );

    let asked_again: Vec<_> = drain(&mut controller.questions)
        .into_iter()
        .map(|asked| (asked.method, asked.update_id))
        .collect();

    assert!(
        asked_again.is_empty(),
        "the application was asked again: {asked_again:?}"
    );
}

/// Two more offers while the controller is deciding on the first: the same
/// update again, which is not a new question, and then a different one, which
/// is. NervesHub has moved on from the first, so its answer, when it comes,
/// decides nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_different_update_replaces_the_open_question() {
    let work = scratch("replaced-question");
    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, NOWHERE))).await;

    let device = Device {
        updates: "ask",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;
    let mut controller = controller(&work, &[]).await;

    let mut log = Vec::new();

    drive(&mut agent, async {
        let first = next_question(&mut controller).await;
        assert_eq!(first.uuid, Some(json!(TARGET_UUID)));

        let again = offer(TARGET_UUID, UPDATE_ID, NOWHERE);
        let other = offer(OTHER_UUID, OTHER_UPDATE_ID, NOWHERE);

        for payload in [again, other] {
            let update = Message::new(DEVICE_TOPIC, event::UPDATE, payload);
            let _ = server.pushes.send(Push::Send(update));
        }

        // The repeat came first. Had it been asked about, this would be it.
        let second = next_question(&mut controller).await;
        assert_eq!(
            (second.uuid.clone(), second.update_id.clone()),
            (Some(json!(OTHER_UUID)), Some(json!(OTHER_UPDATE_ID))),
            "the next question was not about the update that replaced the first"
        );

        // In the order they would be acted on, if both were.
        first
            .reply
            .answer(json!({ "action": "ignore", "reason": "stale" }));
        second.reply.answer(json!({
            "action": "reschedule",
            "delay_minutes": 10,
            "reason": "busy",
        }));

        collect_until(
            &mut seen,
            &mut log,
            "the update rescheduled",
            |seen| matches!(seen, Seen::Status(_, status, ..) if status == "rescheduled"),
        )
        .await;
    })
    .await;

    assert!(
        matches!(log.last(), Some(Seen::Status(1, _, Some(id), _)) if id == OTHER_UPDATE_ID),
        "the answer about the replacement was not reported by its name: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|seen| matches!(seen, Seen::Status(_, status, ..) if status == "ignored")),
        "acted on the answer about the update that was replaced: {log:?}"
    );
    assert!(
        drain(&mut controller.questions).is_empty(),
        "asked more than twice"
    );
}

/// The socket goes, and the server with it, while the controller is deciding
/// on a reboot. A reboot needs nothing from the server, so the answer is acted
/// on without a session: here a deferral, which the application hears about.
#[tokio::test(flavor = "multi_thread")]
async fn a_reboot_decided_while_disconnected_is_settled() {
    let work = scratch("reboot-while-disconnected");
    let firmware = write_firmware(&work);
    let (firmware_url, _http) = serve_file(&firmware).await;

    let (events, mut seen) = mpsc::unbounded_channel();
    let server = fake_nerveshub(events, Some(offer(TARGET_UUID, UPDATE_ID, &firmware_url))).await;

    let device = Device {
        reboot: "ask",
        ..Device::default()
    };
    let mut agent = agent(&work, server.port, device).await;
    let mut controller = controller(&work, &["connection", "reboot_pending"]).await;

    let mut log = Vec::new();

    let pending = drive(&mut agent, async {
        let asked = next_question(&mut controller).await;
        assert_eq!(asked.method, "reboot_request");

        let _ = server.pushes.send(Push::Close);

        // Answered only once the agent has said it is disconnected, so the
        // answer cannot land in the session that was up when it was asked.
        next_event(&mut controller, "disconnected", |frame| {
            frame["event"] == "connection" && frame["payload"]["state"] == "disconnected"
        })
        .await;

        asked.reply.answer(json!({
            "action": "defer",
            "delay_ms": 3_600_000,
            "reason": "operator present",
        }));

        next_event(&mut controller, "reboot_pending", |frame| {
            frame["event"] == "reboot_pending"
        })
        .await
    })
    .await;

    assert_eq!(pending["payload"]["deferred_until_ms"], json!(3_600_000));

    catch_up(&mut seen, &mut log);

    assert!(
        log.contains(&Seen::Dropped(1)),
        "the server never hung up: {log:?}"
    );
    assert!(
        !log.iter().any(|seen| matches!(seen, Seen::Joined(2, _))),
        "reconnected, so this proves nothing: {log:?}"
    );
}

/// Every heartbeat from `held_from` on came while the controller was holding
/// its answer, and there have to be enough of them, all on `connection`.
fn assert_heartbeats_while_held(log: &[Seen], held_from: usize, connection: usize) {
    let heartbeats: Vec<_> = log[held_from..]
        .iter()
        .filter_map(|seen| match seen {
            Seen::Heartbeat(on) => Some(*on),
            _ => None,
        })
        .collect();

    assert!(
        heartbeats.len() >= HEARTBEATS_DURING_HOLD,
        "{} heartbeats while the controller held its answer for {HOLD:?}, wanted at least \
         {HEARTBEATS_DURING_HOLD}: {log:?}",
        heartbeats.len()
    );
    assert!(
        heartbeats.iter().all(|on| *on == connection),
        "heartbeats on another connection: {log:?}"
    );
}

fn assert_never_reconnected(log: &[Seen]) {
    assert!(
        !log.iter()
            .any(|seen| matches!(seen, Seen::Joined(2, _) | Seen::Dropped(_))),
        "the session did not survive the wait: {log:?}"
    );
}

/// Run `scenario` with the agent running alongside it.
///
/// The agent is driven from this task rather than spawned, because that is how
/// it runs for real: `Agent` is deliberately not `Send`. `run` reconnects
/// forever, so it is the scenario that decides when this is over.
async fn drive<T>(agent: &mut Agent, scenario: impl Future<Output = T>) -> T {
    tokio::select! {
        outcome = agent.run() => panic!("the agent stopped: {outcome:?}"),
        done = scenario => done,
    }
}

/// Move everything seen so far into `log`, and say where it ends.
fn catch_up(seen: &mut UnboundedReceiver<Seen>, log: &mut Vec<Seen>) -> usize {
    log.extend(drain(seen));
    log.len()
}

/// Collect into `log` until `done` says so.
async fn collect_until(
    seen: &mut UnboundedReceiver<Seen>,
    log: &mut Vec<Seen>,
    what: &str,
    done: impl Fn(&Seen) -> bool,
) {
    let collected = tokio::time::timeout(PATIENCE, async {
        while let Some(event) = seen.recv().await {
            let finished = done(&event);
            log.push(event);

            if finished {
                return;
            }
        }
    })
    .await;

    if collected.is_err() {
        panic!("never saw {what} within {PATIENCE:?}; got as far as {log:?}");
    }
}

async fn next_question(controller: &mut Controller) -> Asked {
    tokio::time::timeout(PATIENCE, controller.questions.recv())
        .await
        .unwrap_or_else(|_| panic!("the controller was not asked anything within {PATIENCE:?}"))
        .expect("the controller's connection closed")
}

async fn next_event(
    controller: &mut Controller,
    what: &str,
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let found = tokio::time::timeout(PATIENCE, async {
        while let Some(frame) = controller.events.recv().await {
            if wanted(&frame) {
                return frame;
            }
        }

        panic!("the controller's connection closed before {what}");
    })
    .await;

    found.unwrap_or_else(|_| panic!("no {what} event within {PATIENCE:?}"))
}

/// Everything received so far, without waiting for more.
fn drain<T>(receiver: &mut UnboundedReceiver<T>) -> Vec<T> {
    let mut drained = Vec::new();

    while let Ok(item) = receiver.try_recv() {
        drained.push(item);
    }

    drained
}

struct Server {
    port: u16,
    pushes: UnboundedSender<Push>,
}

/// A NervesHub that answers joins and heartbeats, and offers `offer` after
/// every device join, followed by an `extensions:get`.
///
/// Connections are served one at a time, which is all a device opens, so
/// whatever the test pushes goes to the one that is up.
async fn fake_nerveshub(events: UnboundedSender<Seen>, offer: Option<Value>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (pushes, mut pushed) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut connection = 0usize;

        while let Ok((stream, _)) = listener.accept().await {
            connection += 1;

            let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };

            let keep_listening =
                serve(connection, socket, &events, offer.as_ref(), &mut pushed).await;

            if !keep_listening {
                // Dropping the listener refuses every connection after this.
                return;
            }
        }
    });

    Server { port, pushes }
}

/// One connection, until either end hangs up. `false` once told to take no
/// more.
async fn serve(
    connection: usize,
    mut socket: WebSocketStream<tokio::net::TcpStream>,
    events: &UnboundedSender<Seen>,
    offer: Option<&Value>,
    pushed: &mut UnboundedReceiver<Push>,
) -> bool {
    loop {
        tokio::select! {
            frame = socket.next() => {
                let Some(Ok(frame)) = frame else {
                    return true;
                };

                let WsMessage::Text(raw) = frame else {
                    continue;
                };

                let Ok(message) = Message::decode(&raw) else {
                    continue;
                };

                match message.event.as_str() {
                    event::HEARTBEAT => {
                        let _ = socket.send(WsMessage::Text(reply_ok(&message))).await;
                        let _ = events.send(Seen::Heartbeat(connection));
                    }

                    event::JOIN if message.topic != DEVICE_TOPIC => {
                        let _ = socket.send(WsMessage::Text(reply_ok(&message))).await;
                        let _ = events.send(Seen::ExtensionsJoined(connection));
                    }

                    event::JOIN => {
                        let _ = socket.send(WsMessage::Text(reply_ok(&message))).await;

                        let working_on = message.payload.get("current_update_id").cloned();
                        let _ = events.send(Seen::Joined(connection, working_on));

                        if let Some(offer) = offer {
                            let update = Message::new(DEVICE_TOPIC, event::UPDATE, offer.clone());
                            let _ = socket.send(WsMessage::Text(update.encode().unwrap())).await;
                        }

                        // Advertising nothing, so nothing attaches. What
                        // matters is that the agent answers it, and only
                        // after reading the offer above.
                        let get = Message::new(
                            DEVICE_TOPIC,
                            event::EXTENSIONS_GET,
                            json!({ "extensions": {} }),
                        );
                        let _ = socket.send(WsMessage::Text(get.encode().unwrap())).await;
                    }

                    event::STATUS_UPDATE => {
                        let payload = &message.payload;
                        let status = payload["status"].as_str().unwrap_or_default().to_string();
                        let named = payload.get("update_id").cloned();
                        let reason = payload["reason"].as_str().map(str::to_string);

                        let _ = events.send(Seen::Status(connection, status, named, reason));
                    }

                    event::REBOOTING => {
                        let _ = events.send(Seen::Rebooting(connection));
                    }

                    _ => {}
                }
            }

            Some(push) = pushed.recv() => match push {
                Push::Send(message) => {
                    let _ = socket.send(WsMessage::Text(message.encode().unwrap())).await;
                }

                Push::HangUp => {
                    let _ = events.send(Seen::Dropped(connection));
                    return true;
                }

                Push::Close => {
                    let _ = events.send(Seen::Dropped(connection));
                    return false;
                }
            },
        }
    }
}

fn reply_ok(to: &Message) -> String {
    Message {
        join_ref: to.join_ref.clone(),
        reference: to.reference.clone(),
        topic: to.topic.clone(),
        event: event::REPLY.into(),
        payload: json!({ "status": "ok", "response": {} }),
    }
    .encode()
    .unwrap()
}

fn offer(uuid: &str, update_id: &str, firmware_url: &str) -> Value {
    json!({
        "update_available": true,
        "firmware_url": firmware_url,
        "firmware_meta": {
            "uuid": uuid,
            "version": "1.0.1",
            "product": "test-product",
            "platform": "sandbox",
            "architecture": "x86_64",
        },
        "update_id": update_id,
    })
}

/// A controller on the agent's socket, subscribed to `subscribe`, that hands
/// every question to the test to answer.
///
/// Returns once the agent has welcomed it, so an update that arrives after
/// this is asked about rather than decided by the no-controller fallback.
async fn controller(work: &Path, subscribe: &[&str]) -> Controller {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let stream = tokio::net::UnixStream::connect(work.join("agent.sock"))
        .await
        .expect("the agent's socket");
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();

    let hello = json!({
        "type": "hello",
        "name": "test",
        "role": "controller",
        "api": 1,
        "subscribe": subscribe,
    });
    write
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();

    let welcome = lines.next_line().await.unwrap().expect("a welcome");
    assert!(welcome.contains("welcome"), "not welcomed: {welcome}");

    let (asked, questions) = mpsc::unbounded_channel();
    let (heard, events) = mpsc::unbounded_channel();
    let (answers, mut answered) = mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else {
                        return;
                    };

                    let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };

                    match frame["type"].as_str() {
                        Some("request") => {
                            let params = &frame["params"];

                            let _ = asked.send(Asked {
                                method: frame["method"].as_str().unwrap_or_default().to_string(),
                                uuid: params["firmware"].get("uuid").cloned(),
                                update_id: params.get("update_id").cloned(),
                                reply: Reply {
                                    id: frame["id"].clone(),
                                    to: answers.clone(),
                                },
                            });
                        }

                        Some("event") => {
                            let _ = heard.send(frame);
                        }

                        _ => {}
                    }
                }

                Some(answer) = answered.recv() => {
                    if write.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
        }
    });

    Controller { questions, events }
}

async fn agent(work: &Path, ws_port: u16, device: Device) -> Agent {
    let config = config(work, ws_port, device);
    let tool = Tool::build(&config.update_tool).expect("sandbox tool");

    Agent::new(config, "agent-test-slow-controller".into(), tool)
        .await
        .expect("agent")
}

fn config(work: &Path, ws_port: u16, device: Device) -> Config {
    let toml = format!(
        r#"
[server]
host = "127.0.0.1"
port = {ws_port}
path = "/device-socket"
tls = false
heartbeat_interval_secs = {HEARTBEAT_SECS}
# One second, so the reconnect is quick without being a busy loop.
reconnect_backoff_secs = [1]

[identity]
product_key = "nhp_test"
product_secret = "test-secret"
identifier = {{ literal = "agent-test-slow-controller" }}

[update_tool]
name = "sandbox"
work_dir = "{work_dir}"
initial_firmware = {{ uuid = "11111111-1111-1111-1111-111111111111", version = "1.0.0", product = "test-product", platform = "sandbox", architecture = "x86_64" }}
install_duration_secs = 1

[ipc]
socket = "{ipc}"

[updates]
policy = "{updates}"
ask_timeout_secs = {ask_timeout_secs}
on_timeout = "{on_timeout}"
on_no_controller = "{on_no_controller}"

[reboot]
policy = "{reboot}"
ask_timeout_secs = {ask_timeout_secs}
state_file = "{state_file}"
"#,
        work_dir = work.join("sandbox").display(),
        ipc = work.join("agent.sock").display(),
        updates = device.updates,
        reboot = device.reboot,
        ask_timeout_secs = device.ask_timeout_secs,
        on_timeout = device.on_timeout,
        on_no_controller = device.on_no_controller,
        state_file = work.join("awaiting-reboot.json").display(),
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

fn write_firmware(work: &Path) -> PathBuf {
    let path = work.join("firmware.fw");
    std::fs::write(&path, vec![0x5au8; 64 * 1024]).unwrap();
    path
}

/// `/tmp` rather than `std::env::temp_dir`, because the agent's IPC socket
/// lives in here and a unix socket path has to fit in `SUN_LEN` -- about 104
/// bytes. macOS hands out per-user temp directories that are most of that
/// before a filename is added.
fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from("/tmp").join("nhla-tests").join(name);

    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sandbox")).unwrap();

    dir
}
