//! The Unix socket applications connect to.
//!
//! [`protocol`] is the wire format, [`policy`] turns an answer into an action,
//! and this is the server in between: a listener, a set of connections, and the
//! rule that at most one of them is the controller.

pub mod policy;
pub mod protocol;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::error::Error;
use crate::ipc::protocol::{
    ConnectionState, ErrorBody, Event, Frame, Method, Response, ResponseBody, Role, Status,
    UpdateStatus, API_VERSION,
};
use crate::FirmwareMeta;

/// What the agent knows and an application may ask about.
///
/// Behind a mutex rather than passed through channels because every field is a
/// last-known value that several connections read and one writer updates —
/// exactly what a lock is for, and a channel per reader would be a cache with
/// no invalidation.
#[derive(Debug, Default)]
pub struct Shared {
    pub connection: Option<ConnectionState>,
    pub identifier: String,
    pub update_tool: String,
    pub firmware: Option<FirmwareMeta>,
    pub update: Option<UpdateStatus>,
    pub pending_validation: bool,
}

/// Something an application asked the agent to do that the agent alone can do.
#[derive(Debug)]
pub enum Command {
    MarkValid(oneshot::Sender<Result<(), String>>),
    /// Answered before the reboot starts, or with a refusal if the agent will
    /// not reboot now.
    Reboot {
        reason: Option<String>,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

type Pending = (Method, oneshot::Sender<Response>);

/// The response to a request still waiting on the agent.
type Waiting = std::pin::Pin<Box<dyn std::future::Future<Output = Frame> + Send>>;

/// A command given to the agent, and the wait for its answer.
struct Handed {
    /// `None` if the agent was not there to take it.
    answer: Option<oneshot::Receiver<Result<(), String>>>,
    /// The error code for the agent's refusal.
    refused: &'static str,
}

impl Handed {
    async fn response(self) -> Response {
        let Some(answer) = self.answer else {
            return error("agent_stopping", "the agent is shutting down");
        };

        match answer.await {
            Ok(Ok(())) => Response::Ok {
                result: ResponseBody::Empty {},
            },
            Ok(Err(message)) => error(self.refused, &message),
            Err(_) => error("agent_stopping", "the agent is shutting down"),
        }
    }
}

/// How many applications may be connected at once.
///
/// A device has a controller and a handful of observers. Without a limit a
/// client could open connections until the agent ran out of descriptors,
/// which it also needs for the websocket, the download and the update tool.
const MAX_CONNECTIONS: usize = 32;

/// How many of those may be observers.
///
/// Fewer than [`MAX_CONNECTIONS`], so that observers cannot between them hold
/// every connection there is. The difference is kept for the controller and
/// for short visits, which is how a one-off `agent-ctl` gets in, and so how a
/// boot gets marked valid.
const MAX_OBSERVERS: usize = MAX_CONNECTIONS - 4;

/// How many observers past [`MAX_OBSERVERS`] may be in on a short visit.
///
/// A visit is for an observer that subscribes to nothing, as a one-off
/// `agent-ctl status`, `mark-valid` or `reboot` does, so that however many
/// applications are watching, those still get in. It is one request; see
/// [`Ipc::visit`]. One fewer than the places left over, so that the last is
/// always the controller's.
const MAX_VISITORS: usize = MAX_CONNECTIONS - MAX_OBSERVERS - 1;

/// How long a visit has to make its request, for the agent to get to it, and
/// to take the answer.
#[cfg(not(test))]
const VISIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Under test, short enough to wait out and long enough to fill every place
/// before the first visit ends.
#[cfg(test)]
const VISIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a new connection has to say `hello`.
///
/// Until it does, it holds one of the [`MAX_CONNECTIONS`] places while having
/// no role, and nothing has been logged about it.
#[cfg(not(test))]
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Short under test, so that the deadline can be waited out.
#[cfg(test)]
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// The pause after a failed `accept`, so a failure that persists is retried
/// without spinning.
const ACCEPT_RETRY: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone)]
pub struct Ipc {
    shared: Arc<Mutex<Shared>>,
    /// `None` when no controller is connected. Replaced, not mutated, so a
    /// controller that disconnects mid-question drops its receiver and every
    /// outstanding `ask` resolves immediately instead of waiting out its
    /// deadline.
    controller: Arc<Mutex<Option<mpsc::Sender<Pending>>>>,
    events: tokio::sync::broadcast::Sender<Event>,
    commands: mpsc::Sender<Command>,
    /// Places for observers. See [`MAX_OBSERVERS`].
    observers: Arc<tokio::sync::Semaphore>,
    /// Places for visits. See [`MAX_VISITORS`].
    visitors: Arc<tokio::sync::Semaphore>,
}

impl Ipc {
    /// Bind the socket and start accepting.
    ///
    /// A stale socket file from a killed agent is replaced: refusing to
    /// start until someone deletes a file is a bad trade for a device in the
    /// field, and the socket is not a lock.
    ///
    /// The socket is bound inside a private directory, given its mode and
    /// group there, and only then renamed into place, so it is never reachable
    /// with umask-derived permissions or the agent's own group. A `group` that
    /// does not resolve, or that the agent may not chown to, is an error.
    pub async fn bind(
        path: &Path,
        mode: u32,
        group: Option<&str>,
        shared: Arc<Mutex<Shared>>,
    ) -> Result<(Self, mpsc::Receiver<Command>), Error> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }

        // Looked up before anything is created, so a group that does not
        // exist stops the agent with nothing left behind.
        let gid = group.map(gid_of).transpose()?;

        let staging = Staging::create(path)?;

        // Listening from here on, which is why it happens where nothing else
        // can reach: a connection made before the mode was final would sit in
        // the backlog and be served after the rename.
        let listener = UnixListener::bind(&staging.socket)
            .map_err(|e| Error::Ipc(format!("binding {}: {e}", path.display())))?;

        if let Some(gid) = gid {
            std::os::unix::fs::chown(&staging.socket, None, Some(gid)).map_err(|e| {
                Error::Ipc(format!(
                    "giving {} to group {}: {e}",
                    path.display(),
                    group.unwrap_or_default()
                ))
            })?;
        }

        set_mode(&staging.socket, mode)?;

        // The rename replaces a stale socket from a killed agent in the same
        // step, so there is no moment with nothing at `path` either.
        std::fs::rename(&staging.socket, path)
            .map_err(|e| Error::Ipc(format!("placing {}: {e}", path.display())))?;

        drop(staging);

        let (events, _) = tokio::sync::broadcast::channel(64);
        let (commands, command_rx) = mpsc::channel(8);

        let ipc = Self {
            shared,
            controller: Arc::new(Mutex::new(None)),
            events,
            commands,
            observers: Arc::new(tokio::sync::Semaphore::new(MAX_OBSERVERS)),
            visitors: Arc::new(tokio::sync::Semaphore::new(MAX_VISITORS)),
        };

        let accepting = ipc.clone();
        let socket_path: PathBuf = path.to_path_buf();

        tokio::spawn(async move {
            log::info!("ipc: listening on {}", socket_path.display());

            let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));

            loop {
                // Waited for before accepting, so that past the limit a new
                // connection queues in the kernel's backlog and costs the
                // agent nothing.
                let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                    return;
                };

                match listener.accept().await {
                    Ok((stream, _)) => {
                        let ipc = accepting.clone();
                        tokio::spawn(async move {
                            if let Err(e) = ipc.serve(stream).await {
                                log::debug!("ipc: connection ended: {e}");
                            }

                            drop(slot);
                        });
                    }
                    // Retried, because the usual cause is running out of
                    // descriptors and that passes. The socket is the only way
                    // an application reaches the agent.
                    Err(e) => {
                        log::error!("ipc: accept failed: {e}");
                        tokio::time::sleep(ACCEPT_RETRY).await;
                    }
                }
            }
        });

        Ok((ipc, command_rx))
    }

    /// Ask the controller a question and wait for its answer.
    ///
    /// `None` means there is no controller or it did not answer in time. The
    /// caller turns that into an action via [`policy`] — the two cases are told
    /// apart by [`Ipc::has_controller`] because they are configured separately.
    pub async fn ask(&self, method: Method, timeout_secs: u64) -> Option<Response> {
        let sender = self.controller.lock().await.clone()?;
        let (tx, rx) = oneshot::channel();

        if sender.send((method, tx)).await.is_err() {
            // The controller disconnected between being looked up and being
            // written to. Not a timeout; there is simply nobody there.
            return None;
        }

        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
            Ok(Ok(response)) => Some(response),
            // Elapsed, or the connection dropped while we waited. Both mean no
            // answer is coming, and the caller's fallback is the same.
            _ => None,
        }
    }

    pub async fn has_controller(&self) -> bool {
        self.controller.lock().await.is_some()
    }

    /// Send an event to every subscriber. Nothing listening is not an error.
    pub fn broadcast(&self, event: Event) {
        let _ = self.events.send(event);
    }

    pub async fn update_shared(&self, f: impl FnOnce(&mut Shared)) {
        f(&mut *self.shared.lock().await);
    }

    async fn serve(&self, stream: UnixStream) -> Result<(), Error> {
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = Lines::new(read_half);

        // Nothing is accepted before `hello`, so the role is known before the
        // connection can do anything that depends on it.
        let first = tokio::time::timeout(HELLO_TIMEOUT, lines.next_line())
            .await
            .map_err(|_| Error::Ipc(format!("no hello within {HELLO_TIMEOUT:?}")))??
            .ok_or_else(|| Error::Ipc("connection closed before hello".into()))?;

        let (name, role, subscriptions) = match serde_json::from_str::<Frame>(&first) {
            Ok(Frame::Hello {
                name,
                role,
                api,
                subscribe,
            }) => {
                if api != API_VERSION {
                    let refusal = hello_refusal(
                        "api_mismatch",
                        &format!("agent speaks api {API_VERSION}, you asked for {api}"),
                    );

                    write_line(&mut write_half, &refusal).await?;
                    return Ok(());
                }

                (name, role, subscribe)
            }
            _ => return Err(Error::Ipc("first frame was not a hello".into())),
        };

        // Claim the controller slot, or refuse. Two processes each believing
        // they decide whether the device updates is a bug that should surface
        // here rather than as a fleet that updated when it was told not to.
        let mut controller_rx = None;

        if role == Role::Controller {
            let mut slot = self.controller.lock().await;

            if slot.is_some() {
                let refusal = hello_refusal(
                    "controller_taken",
                    "another connection is already the controller",
                );

                drop(slot);
                write_line(&mut write_half, &refusal).await?;
                return Ok(());
            }

            let (tx, rx) = mpsc::channel::<Pending>(4);
            *slot = Some(tx);
            controller_rx = Some(rx);
        }

        // Past the observer limit, one that subscribes to nothing is let in
        // for a single request instead; see [`MAX_OBSERVERS`] and
        // [`MAX_VISITORS`].
        let (_place, visiting) = if role == Role::Observer {
            match Arc::clone(&self.observers).try_acquire_owned() {
                Ok(place) => (Some(place), false),
                Err(_) => {
                    let visit = if subscriptions.is_empty() {
                        Arc::clone(&self.visitors).try_acquire_owned().ok()
                    } else {
                        None
                    };

                    let Some(place) = visit else {
                        let refusal = hello_refusal(
                            "too_many_observers",
                            &format!("{MAX_OBSERVERS} observers are already connected"),
                        );

                        write_line(&mut write_half, &refusal).await?;
                        return Ok(());
                    };

                    (Some(place), true)
                }
            }
        } else {
            (None, false)
        };

        let update_tool = self.shared.lock().await.update_tool.clone();

        if visiting {
            log::info!("ipc: {name} connected as {role:?}, for one request");
        } else {
            log::info!("ipc: {name} connected as {role:?}");
        }

        // Not `?`: a controller that is gone before its welcome is written
        // still has to give the controller slot back below.
        let welcomed = write_line(
            &mut write_half,
            &Frame::Welcome {
                agent_version: env!("CARGO_PKG_VERSION").into(),
                api: API_VERSION,
                role,
                update_tool,
            },
        )
        .await;

        let result = match welcomed {
            Err(e) => Err(e),
            Ok(()) if visiting => self.visit(&mut lines, &mut write_half).await.map(|()| None),
            Ok(()) => {
                self.pump(&mut lines, &mut write_half, controller_rx, subscriptions)
                    .await
            }
        };

        if role == Role::Controller {
            // Dropping the sender is what makes an outstanding `ask` resolve
            // straight away rather than waiting out its deadline.
            *self.controller.lock().await = None;
        }

        // A client may stop sending once it has asked, as `printf ... | socat`
        // does, and still be reading. Its answer is waited for only now, once
        // it has given up the controller slot and the agent's questions, which
        // it will not answer: the agent may be asking it one before it gets
        // to the command, and a restarted controller may want the slot.
        let result = match result {
            Ok(Some(answer)) => {
                let response = answer.await;
                let _ = write_line(&mut write_half, &response).await;
                Ok(())
            }
            other => other.map(|_| ()),
        };

        log::info!("ipc: {name} disconnected");

        result
    }

    /// Carry a session's requests, events and questions until the client
    /// stops sending, and give back any answer still waiting on the agent.
    async fn pump(
        &self,
        lines: &mut Lines<tokio::net::unix::OwnedReadHalf>,
        write_half: &mut tokio::net::unix::OwnedWriteHalf,
        mut controller_rx: Option<mpsc::Receiver<Pending>>,
        subscriptions: Vec<String>,
    ) -> Result<Option<Waiting>, Error> {
        let mut events = self.events.subscribe();
        let mut subscriptions = subscriptions;

        // Questions the agent has asked this connection and is waiting on.
        let mut outstanding: HashMap<String, oneshot::Sender<Response>> = HashMap::new();
        let mut next_id: u64 = 0;

        // A `mark_valid` or `reboot` from this connection, with the agent and
        // waiting on its answer. Answered from the loop when the agent gets to
        // it rather than awaited inline, because the agent may be waiting on
        // this connection at the same moment, to put a question to the
        // controller, and then neither would move until the question timed
        // out.
        let mut waiting: Option<Waiting> = None;

        loop {
            // `controller_rx` is None for an observer. A never-completing branch
            // keeps the select shape the same rather than duplicating the loop.
            let controller_next = async {
                match controller_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };

            let answered = async {
                match waiting.as_mut() {
                    Some(answer) => answer.await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                line = lines.next_line() => {
                    // Any answer still waiting is given back to be written
                    // once the connection has let go of all else; see `serve`.
                    let Some(line) = line? else {
                        return Ok(waiting.take());
                    };

                    if line.trim().is_empty() {
                        continue;
                    }

                    match serde_json::from_str::<Frame>(&line) {
                        Ok(Frame::Request { id, method }) => match method {
                            // One at a time, so a client cannot pile them up.
                            Method::MarkValid | Method::Reboot { .. } if waiting.is_some() => {
                                let result = error(
                                    "agent_busy",
                                    "this connection's last mark_valid or reboot is still \
                                     waiting on the agent; ask again once it is answered",
                                );

                                write_line(write_half, &Frame::Response { id, result }).await?;
                            }

                            // Given to the agent now, so it is carried out however
                            // this connection ends, even before the answer.
                            method => match self.hand_over(method).await {
                                Ok(handed) => {
                                    waiting = Some(Box::pin(async move {
                                        Frame::Response { id, result: handed.response().await }
                                    }));
                                }

                                Err(method) => {
                                    let response = self.handle_method(*method, &mut subscriptions).await;
                                    write_line(write_half, &Frame::Response { id, result: response }).await?;
                                }
                            },
                        },

                        Ok(Frame::Response { id, result }) => {
                            match outstanding.remove(&id) {
                                Some(tx) => { let _ = tx.send(result); }
                                // A late answer to a question that already timed
                                // out. Logged rather than ignored, because it is
                                // the shape of a controller that is too slow
                                // rather than broken, and that is worth seeing.
                                None => log::debug!("ipc: response to unknown or expired request {id}"),
                            }
                        }

                        Ok(_) => log::debug!("ipc: ignoring unexpected frame"),
                        Err(e) => log::warn!("ipc: undecodable frame: {e}"),
                    }
                }

                response = answered => {
                    waiting = None;
                    write_line(write_half, &response).await?;
                }

                pending = controller_next => {
                    let Some((method, reply_to)) = pending else { return Ok(None) };

                    next_id += 1;
                    let id = format!("a{next_id}");

                    outstanding.insert(id.clone(), reply_to);
                    write_line(write_half, &Frame::Request { id, method }).await?;
                }

                event = events.recv() => {
                    match event {
                        Ok(event) => {
                            if subscriptions.iter().any(|s| s == event.name()) {
                                write_line(write_half, &Frame::Event { event }).await?;
                            }
                        }
                        // Lagged: this connection did not keep up. Dropping
                        // events is correct — they are a running commentary, and
                        // replaying a stale progress percentage is worse than
                        // skipping it.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("ipc: subscriber missed {n} events");
                        }
                        Err(_) => return Ok(None),
                    }
                }
            }
        }
    }

    /// Serve a visit past the limit on observers: one request, then the
    /// connection is closed. See [`MAX_VISITORS`].
    ///
    /// One request rather than a stretch of time, so that the place is free
    /// again as soon as the command is answered, and so that an application
    /// that means to stay, publishing metrics or subscribing later, is told it
    /// cannot rather than welcomed and then cut off.
    async fn visit(
        &self,
        lines: &mut Lines<tokio::net::unix::OwnedReadHalf>,
        write_half: &mut tokio::net::unix::OwnedWriteHalf,
    ) -> Result<(), Error> {
        let next_request = async {
            loop {
                match lines.next_line().await? {
                    Some(line) if line.trim().is_empty() => {}
                    other => return Ok::<_, Error>(other),
                }
            }
        };

        let Some(line) = tokio::time::timeout(VISIT_LIMIT, next_request)
            .await
            .map_err(|_| Error::Ipc(format!("visit sent no request within {VISIT_LIMIT:?}")))??
        else {
            return Ok(());
        };

        let Ok(Frame::Request { id, method }) = serde_json::from_str::<Frame>(&line) else {
            return Err(Error::Ipc(
                "visit sent something other than a request".into(),
            ));
        };

        let result = match method {
            Method::Status => self.handle_method(method, &mut Vec::new()).await,
            // The agent takes these whether or not it has a session, but it
            // can be busy, and a visit may not hold its place while it is. The
            // visit stops waiting after its time, though a command already
            // queued still runs.
            Method::MarkValid | Method::Reboot { .. } => {
                tokio::time::timeout(VISIT_LIMIT, self.handle_method(method, &mut Vec::new()))
                    .await
                    .unwrap_or_else(|_| {
                        error(
                            "agent_busy",
                            &format!(
                                "the agent did not get to this within {VISIT_LIMIT:?}, and may \
                                 still carry it out"
                            ),
                        )
                    })
            }
            _ => error(
                "too_many_observers",
                &format!(
                    "{MAX_OBSERVERS} observers are already connected, so this connection \
                     may only make one call to status, mark_valid or reboot"
                ),
            ),
        };

        // Bounded, so that a visitor that has stopped reading cannot keep its
        // place by never taking the answer.
        tokio::time::timeout(
            VISIT_LIMIT,
            write_line(write_half, &Frame::Response { id, result }),
        )
        .await
        .map_err(|_| {
            Error::Ipc(format!(
                "visit did not take its answer within {VISIT_LIMIT:?}"
            ))
        })?
    }

    /// Give a `mark_valid` or `reboot` to the agent and return the wait for its
    /// answer; any other method is given back.
    ///
    /// The command is with the agent once this returns, so a wait that is
    /// dropped, as when the connection closes, loses only the answer.
    async fn hand_over(&self, method: Method) -> Result<Handed, Box<Method>> {
        let (reply, answer) = oneshot::channel();

        let (command, refused) = match method {
            Method::MarkValid => (Command::MarkValid(reply), "mark_valid_failed"),
            Method::Reboot { reason } => (Command::Reboot { reason, reply }, "reboot_refused"),
            // Boxed, because a `Method` is large.
            other => return Err(Box::new(other)),
        };

        let taken = self.commands.send(command).await.is_ok();

        Ok(Handed {
            answer: taken.then_some(answer),
            refused,
        })
    }

    async fn handle_method(&self, method: Method, subscriptions: &mut Vec<String>) -> Response {
        match method {
            Method::Status => {
                let shared = self.shared.lock().await;

                Response::Ok {
                    result: ResponseBody::Status(Status {
                        connection: shared.connection.unwrap_or(ConnectionState::Disconnected),
                        identifier: shared.identifier.clone(),
                        update_tool: shared.update_tool.clone(),
                        firmware: shared.firmware.clone(),
                        update: shared.update.clone(),
                        pending_validation: shared.pending_validation,
                    }),
                }
            }

            Method::Subscribe { events } => {
                *subscriptions = events;
                Response::Ok {
                    result: ResponseBody::Empty {},
                }
            }

            Method::MarkValid | Method::Reboot { .. } => match self.hand_over(method).await {
                Ok(handed) => handed.response().await,
                Err(_) => unreachable!("both are handed over"),
            },

            // Accepted and dropped. Reporting them needs the health extension,
            // which is not written; answering `unsupported` would make an
            // application that publishes metrics look broken when it is not.
            Method::Metrics { values } => {
                log::debug!("ipc: {} metrics received (not yet reported)", values.len());

                Response::Ok {
                    result: ResponseBody::Empty {},
                }
            }

            // Questions only the agent asks. An application sending one is
            // confused about which end it is.
            Method::UpdateAvailable { .. } | Method::RebootRequest { .. } | Method::Identify => {
                error("wrong_direction", "that is a question the agent asks you")
            }
        }
    }
}

/// The longest line an application may send.
///
/// A frame is a method name and a few short fields; the largest is a batch of
/// metrics. This is generous for all of them and small enough that a client
/// cannot make the agent hold much.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Lines from a connection, none longer than [`MAX_LINE_BYTES`].
///
/// Used instead of tokio's `lines()`, which buffers until a newline however
/// long that takes, so any client able to open the socket, observers included,
/// could exhaust the device's memory and take down the process that updates
/// it. A line over the limit is an error that ends the connection, since a
/// stream that has lost its framing cannot recover.
struct Lines<R> {
    reader: BufReader<R>,
    /// The line so far. Kept here rather than in `next_line` so that a call
    /// dropped part-way through, as `select!` does, loses nothing.
    partial: Vec<u8>,
}

impl<R: tokio::io::AsyncRead + Unpin> Lines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            partial: Vec::new(),
        }
    }

    /// The next line without its `\n` or `\r\n`, or `None` at the end.
    ///
    /// Errors on a line over [`MAX_LINE_BYTES`]; invalid UTF-8 is replaced, not
    /// refused.
    async fn next_line(&mut self) -> Result<Option<String>, Error> {
        loop {
            let available = self.reader.fill_buf().await?;

            if available.is_empty() {
                if self.partial.is_empty() {
                    return Ok(None);
                }

                // A last line with no newline after it, as `lines()` gives.
                return Ok(Some(self.take()));
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let taken = newline.unwrap_or(available.len());

            self.partial.extend_from_slice(&available[..taken]);
            self.reader.consume(taken + usize::from(newline.is_some()));

            if self.partial.len() > MAX_LINE_BYTES {
                return Err(Error::Ipc(format!(
                    "client sent a line longer than {MAX_LINE_BYTES} bytes"
                )));
            }

            if newline.is_some() {
                return Ok(Some(self.take()));
            }
        }
    }

    fn take(&mut self) -> String {
        let mut line = std::mem::take(&mut self.partial);

        if line.last() == Some(&b'\r') {
            line.pop();
        }

        String::from_utf8_lossy(&line).into_owned()
    }
}

fn error(code: &str, message: &str) -> Response {
    Response::Err {
        error: ErrorBody {
            code: code.into(),
            message: message.into(),
        },
    }
}

/// The answer to a `hello` the agent turns down.
fn hello_refusal(code: &str, message: &str) -> Frame {
    Frame::Response {
        id: "hello".into(),
        result: error(code, message),
    }
}

async fn write_line(
    write_half: &mut tokio::net::unix::OwnedWriteHalf,
    frame: &Frame,
) -> Result<(), Error> {
    let mut line = serde_json::to_string(frame)?;
    line.push('\n');

    write_half.write_all(line.as_bytes()).await?;

    Ok(())
}

/// A directory only the agent can enter, to bind the socket in.
///
/// Beside the real socket, so the rename out of it cannot cross a filesystem.
/// Removed when dropped, with whatever is still in it.
struct Staging {
    directory: PathBuf,
    socket: PathBuf,
}

impl Staging {
    fn create(path: &Path) -> Result<Self, Error> {
        use std::os::unix::fs::DirBuilderExt;

        // A short name of its own, not one built on the socket's: a socket
        // path has about a hundred bytes to fit in.
        let directory = path
            .parent()
            .unwrap_or(Path::new("."))
            .join(format!(".bind-{}", std::process::id()));

        // Left by an agent killed part-way through, whose pid this one has.
        let _ = std::fs::remove_dir_all(&directory);

        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|e| Error::Ipc(format!("creating {}: {e}", directory.display())))?;

        Ok(Self {
            socket: directory.join("s"),
            directory,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// The gid for `ipc.group`: a group name, or a number.
fn gid_of(group: &str) -> Result<u32, Error> {
    // u32::MAX is (gid_t)-1, which chown takes as "leave the group alone".
    if let Some(gid) = group.parse::<u32>().ok().filter(|gid| *gid != u32::MAX) {
        return Ok(gid);
    }

    let unknown = || Error::Ipc(format!("ipc.group {group:?} is not a group on this system"));

    let name = std::ffi::CString::new(group).map_err(|_| unknown())?;
    let mut buffer = vec![0u8; 1024];

    loop {
        // SAFETY: `entry` is plain data for getgrnam_r to fill in, `name` is
        // NUL-terminated, and `buffer` is as long as it is said to be. On
        // success `found` is either null or points at `entry`, and only the
        // gid -- an integer, not one of its pointers -- is read from it.
        let (status, gid) = unsafe {
            let mut entry: libc::group = std::mem::zeroed();
            let mut found: *mut libc::group = std::ptr::null_mut();

            let status = libc::getgrnam_r(
                name.as_ptr(),
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            );

            (status, (!found.is_null()).then_some(entry.gr_gid))
        };

        match (status, gid) {
            (0, Some(gid)) => return Ok(gid),
            // A group with more members than the buffer holds.
            (libc::ERANGE, _) if buffer.len() < 1024 * 1024 => {
                buffer.resize(buffer.len() * 4, 0);
            }
            (0, None) => return Err(unknown()),
            // The lookup failed; the group may well exist.
            (status, _) => {
                return Err(Error::Ipc(format!(
                    "looking up ipc.group {group:?}: {}",
                    std::io::Error::from_raw_os_error(status)
                )))
            }
        }
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| Error::Ipc(format!("chmod {}: {e}", path.display())))
}

#[cfg(test)]
mod line_tests {
    use super::*;

    #[tokio::test]
    async fn lines_come_out_one_at_a_time() {
        let mut lines = Lines::new(&b"one\ntwo\r\n\nlast"[..]);

        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("one"));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("two"));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some(""));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("last"));
        assert_eq!(lines.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_line_with_no_end_is_refused() {
        use tokio::io::AsyncReadExt;

        let endless = tokio::io::repeat(b'x').take(64 * 1024 * 1024);
        let mut lines = Lines::new(endless);

        let error = lines.next_line().await.expect_err("should give up");

        assert!(error.to_string().contains("longer than"), "{error}");
        assert!(lines.partial.len() <= MAX_LINE_BYTES + 16 * 1024);
    }

    #[tokio::test]
    async fn a_line_at_the_limit_is_fine() {
        let mut input = vec![b'x'; MAX_LINE_BYTES];
        input.push(b'\n');

        let mut lines = Lines::new(&input[..]);

        assert_eq!(
            lines.next_line().await.unwrap().unwrap().len(),
            MAX_LINE_BYTES
        );
    }
}

#[cfg(test)]
mod bind_tests {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    use super::*;

    fn shared() -> Arc<Mutex<Shared>> {
        Arc::new(Mutex::new(Shared::default()))
    }

    /// The test process's own group is the one group it is certain to be
    /// allowed to give a file to.
    #[tokio::test]
    async fn the_socket_gets_its_mode_and_group() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");

        // SAFETY: getegid has no preconditions and cannot fail.
        let gid = unsafe { libc::getegid() };

        let _bound = Ipc::bind(&path, 0o660, Some(&gid.to_string()), shared())
            .await
            .unwrap();

        let metadata = std::fs::metadata(&path).unwrap();

        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o660);
        assert_eq!(metadata.gid(), gid);

        // Nothing but the socket: the directory it was bound in is gone.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Starting anyway would leave the socket with the agent's own group,
    /// which is the outcome the setting exists to prevent.
    #[tokio::test]
    async fn an_unknown_group_stops_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");

        let error = match Ipc::bind(&path, 0o660, Some("no-such-group-here"), shared()).await {
            Ok(_) => panic!("bound with a group that does not exist"),
            Err(e) => e,
        };

        assert!(error.to_string().contains("no-such-group-here"), "{error}");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");

        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());

        let _bound = Ipc::bind(&path, 0o600, None, shared()).await.unwrap();

        assert!(UnixStream::connect(&path).await.is_ok());
    }

    #[test]
    fn a_group_is_found_by_name() {
        // Group 0 is `root` on Linux and `wheel` on macOS and the BSDs.
        let zero = std::fs::read_to_string("/etc/group")
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with('#'))
            .find_map(|line| {
                let mut fields = line.split(':');
                let name = fields.next()?;
                let gid = fields.nth(1)?;

                (gid == "0").then(|| name.to_string())
            })
            .expect("/etc/group should name group 0");

        assert_eq!(gid_of(&zero).unwrap(), 0);
        assert_eq!(gid_of("1234").unwrap(), 1234);
        // Which chown would take as "leave the group alone", not as a group.
        assert!(gid_of(&u32::MAX.to_string()).is_err());
        assert!(gid_of("no-such-group-here").is_err());
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    /// Bound, with nothing taking the agent's commands.
    async fn bound(dir: &Path) -> PathBuf {
        let path = dir.join("agent.sock");
        let shared = Arc::new(Mutex::new(Shared::default()));

        let (ipc, commands) = Ipc::bind(&path, 0o600, None, shared).await.unwrap();

        // Kept for the life of the test: the accept loop owns the listener,
        // and these own the channels it answers on.
        std::mem::forget((ipc, commands));

        path
    }

    /// An observer that subscribes to something, and so means to stay.
    const WATCHING: &str =
        r#"{"type":"hello","name":"t","role":"observer","api":1,"subscribe":["connection"]}"#;

    /// An observer that subscribes to nothing, as `agent-ctl status` is.
    const CALLING: &str = r#"{"type":"hello","name":"t","role":"observer","api":1}"#;

    const CONTROLLER: &str = r#"{"type":"hello","name":"t","role":"controller","api":1}"#;

    /// Say `greeting` and return the agent's answer.
    async fn hello(path: &Path, greeting: &str) -> Option<String> {
        connected(path, greeting).await.map(|(_, answer)| answer)
    }

    /// The same, keeping the connection, which holds its place while it lives.
    async fn connected(path: &Path, greeting: &str) -> Option<(UnixStream, String)> {
        let mut stream = UnixStream::connect(path).await.ok()?;

        stream
            .write_all(format!("{greeting}\n").as_bytes())
            .await
            .ok()?;

        let answer = read_line(&mut stream).await?;

        Some((stream, answer))
    }

    /// Take every observer's place, with connections that have each said
    /// hello, or the deadline for it would free the place. Each holds its
    /// place for as long as it is kept.
    async fn fill_observers(path: &Path) -> Vec<(UnixStream, String)> {
        let mut held = Vec::new();

        for _ in 0..MAX_OBSERVERS {
            held.push(
                connected(path, WATCHING)
                    .await
                    .expect("an observer's place"),
            );
        }

        held
    }

    /// The next line from the agent, or `None` if there is none before a
    /// visit would have run out of time twice over.
    async fn read_line(stream: &mut UnixStream) -> Option<String> {
        // A byte at a time, so that nothing past the newline is taken from
        // the stream.
        let mut line = Vec::new();
        let mut byte = [0u8; 1];

        let read = async {
            use tokio::io::AsyncReadExt;

            while stream.read_exact(&mut byte).await.is_ok() {
                if byte[0] == b'\n' {
                    break;
                }

                line.push(byte[0]);
            }
        };

        tokio::time::timeout(VISIT_LIMIT * 2, read).await.ok()?;

        let line = String::from_utf8(line).ok()?;

        (!line.is_empty()).then_some(line)
    }

    /// Observers can stay connected indefinitely, so they are not allowed to
    /// hold every connection between them.
    #[tokio::test]
    async fn observers_cannot_keep_the_controller_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = bound(dir.path()).await;

        let mut held = fill_observers(&path).await;

        // Observers have no more places, and are told so.
        let refused = hello(&path, WATCHING).await.unwrap();
        assert!(refused.contains("too_many_observers"), "{refused}");

        // The controller still gets in, which is what the difference between
        // the two limits is for.
        let controller = connected(&path, CONTROLLER).await;
        assert!(controller.is_some(), "observers kept the controller out");

        // And an observer does once one of the others has gone.
        held.pop();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let welcomed = hello(&path, WATCHING).await.unwrap();
        assert!(welcomed.contains("welcome"), "{welcomed}");
    }

    /// Whether the agent has closed `stream` within `within`.
    async fn closed(stream: &mut UnixStream, within: std::time::Duration) -> bool {
        use tokio::io::AsyncReadExt;

        let mut rest = Vec::new();

        matches!(
            tokio::time::timeout(within, stream.read_to_end(&mut rest)).await,
            Ok(Ok(0))
        )
    }

    async fn request(stream: &mut UnixStream, method: &str) -> String {
        let request = format!("{{\"type\":\"request\",\"id\":\"1\",{method}}}\n");
        stream.write_all(request.as_bytes()).await.unwrap();

        read_line(stream).await.expect("an answer")
    }

    /// `agent-ctl mark-valid` says hello as an observer that subscribes to
    /// nothing, so with every observer's place taken it is let in on a visit.
    #[tokio::test]
    async fn a_one_off_command_gets_in_past_the_observer_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = bound(dir.path()).await;

        let _held = fill_observers(&path).await;

        let mut visits = Vec::new();
        for _ in 0..MAX_VISITORS {
            let (visit, welcome) = connected(&path, CALLING).await.expect("a visit");
            assert!(welcome.contains("welcome"), "{welcome}");

            visits.push(visit);
        }

        // Visits have a limit of their own, which leaves the controller its
        // place.
        let refused = hello(&path, CALLING).await.unwrap();
        assert!(refused.contains("too_many_observers"), "{refused}");

        let controller = connected(&path, CONTROLLER).await;
        assert!(controller.is_some(), "visits kept the controller out");

        let [called, staying, silent] = &mut visits[..] else {
            panic!("expected {MAX_VISITORS} visits");
        };

        // A visit can do what it came for, and is closed once it has, long
        // before its time runs out.
        let status = request(called, r#""method":"status""#).await;
        assert!(status.contains("pending_validation"), "{status}");
        assert!(
            closed(called, VISIT_LIMIT / 2).await,
            "the visit stayed open"
        );

        // One that means to stay is told it cannot, rather than being let in
        // and later cut off.
        let refused = request(
            staying,
            r#""method":"subscribe","params":{"events":["connection"]}"#,
        )
        .await;
        assert!(refused.contains("too_many_observers"), "{refused}");
        assert!(
            closed(staying, VISIT_LIMIT / 2).await,
            "the visit stayed open"
        );

        // And one that asks nothing gives its place up when its time is out.
        assert!(
            closed(silent, VISIT_LIMIT * 2).await,
            "the visit never ended"
        );
    }

    /// The agent answers `mark_valid` with or without a session, so a visit's
    /// request is passed on even with no connection at all.
    #[tokio::test]
    async fn a_visit_can_mark_a_boot_valid_without_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let shared = Arc::new(Mutex::new(Shared::default()));

        let (ipc, mut commands) = Ipc::bind(&path, 0o600, None, shared).await.unwrap();
        std::mem::forget(ipc);

        // The agent's side, answering as it does between sessions.
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                match command {
                    Command::MarkValid(reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    Command::Reboot { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        });

        let _held = fill_observers(&path).await;

        let (mut visit, _) = connected(&path, CALLING).await.expect("a visit");
        let answer = request(&mut visit, r#""method":"mark_valid""#).await;
        assert!(
            answer.contains("result") && !answer.contains("error"),
            "{answer}"
        );
    }

    /// With nothing taking the agent's commands, as when it is busy, a
    /// visit's `mark_valid` is given up on rather than holding the place.
    #[tokio::test]
    async fn a_visit_is_not_kept_waiting_on_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = bound(dir.path()).await;

        let _held = fill_observers(&path).await;

        let (mut visit, _) = connected(&path, CALLING).await.expect("a visit");
        let refused = request(&mut visit, r#""method":"mark_valid""#).await;
        assert!(refused.contains("agent_busy"), "{refused}");
        assert!(
            closed(&mut visit, VISIT_LIMIT / 2).await,
            "the visit stayed open"
        );
    }

    /// The agent may be waiting on the controller, to put a question to it,
    /// while the controller waits on the agent for a `reboot`. The question
    /// still reaches the controller, and the reboot is answered after it.
    #[tokio::test]
    async fn a_controller_waiting_on_the_agent_still_hears_its_questions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let shared = Arc::new(Mutex::new(Shared::default()));

        let (ipc, mut commands) = Ipc::bind(&path, 0o600, None, shared).await.unwrap();

        let (mut controller, _) = connected(&path, CONTROLLER).await.expect("the controller");
        controller
            .write_all(b"{\"type\":\"request\",\"id\":\"1\",\"method\":\"reboot\",\"params\":{}}\n")
            .await
            .unwrap();

        // The agent takes the reboot and, before answering it, asks the
        // controller something, as it does when an update arrives.
        let agent = tokio::spawn(async move {
            let Some(Command::Reboot { reply, .. }) = commands.recv().await else {
                panic!("expected the reboot");
            };

            let answer = ipc.ask(Method::Identify, 2).await;
            let _ = reply.send(Ok(()));

            answer
        });

        let question = read_line(&mut controller)
            .await
            .expect("the agent's question");
        assert!(question.contains("identify"), "{question}");

        let id = serde_json::from_str::<serde_json::Value>(&question).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let answer = format!("{{\"type\":\"response\",\"id\":\"{id}\",\"result\":{{}}}}\n");
        controller.write_all(answer.as_bytes()).await.unwrap();

        let rebooting = read_line(&mut controller)
            .await
            .expect("the reboot's answer");
        assert!(
            rebooting.contains("\"id\":\"1\"") && !rebooting.contains("error"),
            "{rebooting}"
        );

        assert!(agent.await.unwrap().is_some(), "the question timed out");
    }

    /// A client that stops sending after its request, as `printf ... | socat`
    /// does, still has its `reboot` carried out and answered.
    #[tokio::test]
    async fn a_client_that_has_stopped_sending_is_still_answered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let shared = Arc::new(Mutex::new(Shared::default()));

        let (ipc, mut commands) = Ipc::bind(&path, 0o600, None, shared).await.unwrap();
        std::mem::forget(ipc);

        // Several times, since whether the pump sees the end of input or the
        // agent's answer first is up to the scheduler.
        for _ in 0..20 {
            let mut stream = UnixStream::connect(&path).await.unwrap();
            let request = r#"{"type":"request","id":"1","method":"reboot","params":{}}"#;
            stream
                .write_all(format!("{WATCHING}\n{request}\n").as_bytes())
                .await
                .unwrap();
            stream.shutdown().await.unwrap();

            let command = tokio::time::timeout(VISIT_LIMIT, commands.recv())
                .await
                .expect("the reboot never reached the agent")
                .unwrap();
            let Command::Reboot { reply, .. } = command else {
                panic!("expected the reboot");
            };
            let _ = reply.send(Ok(()));

            let welcome = read_line(&mut stream).await.expect("a welcome");
            assert!(welcome.contains("welcome"), "{welcome}");

            let answer = read_line(&mut stream).await.expect("the reboot's answer");
            assert!(
                answer.contains("\"id\":\"1\"") && !answer.contains("error"),
                "{answer}"
            );
        }
    }

    /// A controller that stops sending with a `reboot` waiting gives up the
    /// controller slot and the agent's questions at once, rather than once the
    /// agent gets to the reboot, and is still answered.
    #[tokio::test]
    async fn a_controller_that_stops_sending_lets_go_before_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let shared = Arc::new(Mutex::new(Shared::default()));

        let (ipc, mut commands) = Ipc::bind(&path, 0o600, None, shared).await.unwrap();

        let (mut controller, _) = connected(&path, CONTROLLER).await.expect("the controller");
        controller
            .write_all(b"{\"type\":\"request\",\"id\":\"1\",\"method\":\"reboot\",\"params\":{}}\n")
            .await
            .unwrap();
        controller.shutdown().await.unwrap();

        let Some(Command::Reboot { reply, .. }) = commands.recv().await else {
            panic!("expected the reboot");
        };

        // Before answering, the agent asks the controller something, as it does
        // when an update arrives. Nobody is there to answer, so it hears so
        // now rather than at its deadline.
        let asked = tokio::time::timeout(VISIT_LIMIT, ipc.ask(Method::Identify, 30))
            .await
            .expect("the question waited on a controller that had gone");
        assert!(asked.is_none(), "{asked:?}");

        // The question is let go a moment before the slot is.
        tokio::time::timeout(VISIT_LIMIT, async {
            while ipc.has_controller().await {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the slot was kept while the reboot waited");

        let (_, welcome) = connected(&path, CONTROLLER)
            .await
            .expect("a restarted controller");
        assert!(welcome.contains("welcome"), "{welcome}");

        let _ = reply.send(Ok(()));

        let answer = read_line(&mut controller)
            .await
            .expect("the reboot's answer");
        assert!(
            answer.contains("\"id\":\"1\"") && !answer.contains("error"),
            "{answer}"
        );
    }

    /// One `mark_valid` or `reboot` per connection waits on the agent at a
    /// time. A second is refused rather than piling up.
    #[tokio::test]
    async fn a_second_command_while_one_waits_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = bound(dir.path()).await;

        let (mut stream, _) = connected(&path, WATCHING).await.expect("an observer");
        stream
            .write_all(
                b"{\"type\":\"request\",\"id\":\"1\",\"method\":\"mark_valid\"}\n\
                  {\"type\":\"request\",\"id\":\"2\",\"method\":\"reboot\",\"params\":{}}\n",
            )
            .await
            .unwrap();

        // Nothing takes the agent's commands here, so the first is never
        // answered and the second is refused.
        let refused = read_line(&mut stream).await.expect("an answer");
        assert!(
            refused.contains("\"id\":\"2\"") && refused.contains("agent_busy"),
            "{refused}"
        );
    }

    /// A controller that hangs up before its welcome can be written does not
    /// keep the controller slot from the next.
    #[tokio::test]
    async fn a_controller_gone_before_its_welcome_gives_the_slot_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = bound(dir.path()).await;

        let mut gone = UnixStream::connect(&path).await.unwrap();
        gone.write_all(format!("{CONTROLLER}\n").as_bytes())
            .await
            .unwrap();
        drop(gone);

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let welcomed = hello(&path, CONTROLLER).await.unwrap();
        assert!(welcomed.contains("welcome"), "{welcomed}");
    }

    /// A connection that never says hello gives its place up.
    #[tokio::test]
    async fn a_connection_that_never_says_hello_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = bound(dir.path()).await;

        let mut silent = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            silent.push(UnixStream::connect(&path).await.unwrap());
        }

        // Every place is taken by something that has said nothing. They are
        // still open on this side; it is the agent that lets go of them.
        tokio::time::sleep(HELLO_TIMEOUT * 2).await;

        let welcomed = hello(&path, WATCHING).await.unwrap();
        assert!(welcomed.contains("welcome"), "{welcomed}");

        drop(silent);
    }
}
