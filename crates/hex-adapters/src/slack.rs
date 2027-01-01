//! Slack as the assistant's channel: events arrive over Socket Mode, an outbound WebSocket the
//! service opens itself (no public endpoint), and answers go out through the Web API.
//!
//! Only a plain, unedited `message` from the allowed human in the configured workspace and
//! Main channel is admitted. Accept it before acknowledging; a redelivery is deduplicated by
//! the store. If the duplicate check cannot be completed, there is no acknowledgement or
//! apology. By default, Slack redelivers up to three times within a few minutes. If the check
//! keeps failing, a new question is lost without a reply, with only a diagnostic in the log.
//! After acknowledgement, one worker attempts apologies for failed new acceptances.
//! Overflow and work left after the shutdown drain budget are dropped and logged. Only if the
//! worker is unavailable does the receiver post directly.

use std::fmt;
use std::io;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use hex_application::{ChannelError, ChatChannel, ChatRequest, failure_reply};
use hex_domain::{ChatAdapter, ChatId, Conversation, MessageText, MessageTs};
use serde::Deserialize;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};
use ureq::Agent;

use crate::conversations::AcceptError;
use crate::diagnose;
use crate::http::{self, CallError, Dialer, Stream, Tls, Url};
use crate::secret::Secret;
use crate::signal::ShutdownSignal;

/// Deadline for a Web API call that posts or opens a connection.
pub const API_DEADLINE: Duration = Duration::from_secs(10);
/// Number of acceptance apologies that can wait behind a post.
const APOLOGY_CAPACITY: usize = 1024;
/// Deadline for the best-effort typing indication before each model attempt.
pub const TYPING_DEADLINE: Duration = Duration::from_secs(3);
/// Deadline for connecting, name resolution, TLS and the WebSocket handshake together, and for
/// each later write.
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
/// How often the reader wakes without traffic, to notice shutdown.
const TICK: Duration = Duration::from_millis(250);
/// Silence after which the service pings Slack, and after which it reconnects.
const SILENCE: Silence = Silence {
    ping_after: Duration::from_secs(30),
    dead_after: Duration::from_secs(60),
};
/// Longest wait between reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Largest WebSocket message accepted, in bytes.
const MAX_MESSAGE: usize = 512 * 1024;
/// Status shown while an answer is prepared; Slack prefixes the app's name.
const TYPING_STATUS: &str = "is thinking…";
/// Slack's limit on a posted text, in characters. Counted here in UTF-16 code units, which are
/// never fewer than characters however Slack counts them.
const MAX_POST: usize = 40_000;
/// Ends a reply cut to [`MAX_POST`]; free of Slack's control characters.
const TRUNCATED: &str = "\n\n[Answer truncated: too long for Slack.]";

/// Who may reach the assistant, from where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackSettings {
    /// The one workspace hex serves (`T…`).
    pub team: ChatId,
    /// The one human allowed to talk to the assistant (`U…` or `W…`).
    pub allowed_user: ChatId,
    /// The direct message where hex reaches that user unprompted (`D…`), and the only one it
    /// answers in. Answers go to the Conversation they answer, never to this setting.
    pub main_channel: ChatId,
    pub api: Url,
}

/// Parses a Slack ID whose first letter is one of `prefixes`, e.g. `D` for a direct message.
pub fn slack_id(text: &str, prefixes: &str) -> Option<ChatId> {
    ChatId::parse(text)
        .ok()
        .filter(|_| text.len() > 1 && prefixes.contains(&text[..1]))
}

/// Why an event was not admitted. Fixed text only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denied {
    NotAnEvent,
    NotAMessage,
    OtherWorkspace,
    EditedOrSystem,
    FromABot,
    NotADirectMessage,
    NotTheMainChannel,
    SenderNotAllowed,
    Malformed,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAnEvent => "not an event callback",
            Self::NotAMessage => "not a message event",
            Self::OtherWorkspace => "from another workspace",
            Self::EditedOrSystem => "an edit, deletion or system message",
            Self::FromABot => "from a bot or app",
            Self::NotADirectMessage => "not in a direct message",
            Self::NotTheMainChannel => "not in the configured direct message",
            Self::SenderNotAllowed => "sender not allowed",
            Self::Malformed => "malformed message",
        })
    }
}

#[derive(Deserialize)]
struct EventCallback {
    #[serde(rename = "type")]
    kind: String,
    team_id: Option<String>,
    event: Option<Event>,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    subtype: Option<String>,
    bot_id: Option<String>,
    app_id: Option<String>,
    bot_profile: Option<serde::de::IgnoredAny>,
    user: Option<String>,
    channel: Option<String>,
    channel_type: Option<String>,
    text: Option<String>,
    ts: Option<String>,
    thread_ts: Option<String>,
}

/// Admits an Events API payload as a request, or says why not. Checks the sender and the
/// conversation before reading the text.
pub fn admit(settings: &SlackSettings, payload: &serde_json::Value) -> Result<ChatRequest, Denied> {
    let callback = EventCallback::deserialize(payload).map_err(|_| Denied::NotAnEvent)?;
    if callback.kind != "event_callback" {
        return Err(Denied::NotAnEvent);
    }
    let event = callback.event.ok_or(Denied::NotAnEvent)?;
    if event.kind != "message" {
        return Err(Denied::NotAMessage);
    }
    if callback.team_id.as_deref() != Some(settings.team.as_str()) {
        return Err(Denied::OtherWorkspace);
    }
    if event.subtype.is_some() {
        return Err(Denied::EditedOrSystem);
    }
    if event.bot_id.is_some() || event.app_id.is_some() || event.bot_profile.is_some() {
        return Err(Denied::FromABot);
    }
    let channel = event.channel.as_deref().unwrap_or("");
    if event.channel_type.as_deref() != Some("im") || !channel.starts_with('D') {
        return Err(Denied::NotADirectMessage);
    }
    if channel != settings.main_channel.as_str() {
        return Err(Denied::NotTheMainChannel);
    }
    if event.user.as_deref() != Some(settings.allowed_user.as_str()) {
        return Err(Denied::SenderNotAllowed);
    }
    let ts = |raw: Option<&str>| raw.map(MessageTs::parse).transpose();
    let (Ok(channel), Ok(Some(ts)), Ok(thread)) = (
        ChatId::parse(channel),
        ts(event.ts.as_deref()),
        ts(event.thread_ts.as_deref()),
    ) else {
        return Err(Denied::Malformed);
    };
    // Slack sends `&`, `<` and `>` that are not markup as entities; decode them once, `&amp;`
    // last, so the model sees what the user typed. Markup such as `<@U…>` stays as sent.
    let text = event
        .text
        .as_deref()
        .unwrap_or("")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let text = MessageText::parse(&text).map_err(|_| Denied::Malformed)?;
    Ok(ChatRequest {
        // A reply carries its root's timestamp; a root is its own.
        conversation: Conversation {
            adapter: ADAPTER,
            workspace: settings.team.clone(),
            channel,
            root: thread.unwrap_or_else(|| ts.clone()),
        },
        ts,
        text,
    })
}

pub const ADAPTER: ChatAdapter = ChatAdapter::new("slack");

/// The Web API side: replies and the typing indication, with the bot token.
pub struct SlackWeb {
    api: Url,
    bot: Secret,
    agent: Agent,
    typing_agent: Agent,
}

impl SlackWeb {
    pub fn new(api: &Url, bot: Secret, tls: Option<&Tls>) -> Self {
        Self {
            api: api.clone(),
            bot,
            agent: http::agent(tls, API_DEADLINE),
            typing_agent: http::agent(tls, TYPING_DEADLINE),
        }
    }
}

impl ChatChannel for SlackWeb {
    fn typing(&self, conversation: &Conversation) -> Result<(), ChannelError> {
        let body = serde_json::json!({
            "channel_id": conversation.channel.as_str(),
            "thread_ts": conversation.root.as_str(),
            "status": TYPING_STATUS,
        });
        call(
            &self.typing_agent,
            &self.api,
            "assistant.threads.setStatus",
            &self.bot,
            &body,
        )
        .map(drop)
    }

    fn reply(&self, conversation: &Conversation, text: &MessageText) -> Result<(), ChannelError> {
        let body = serde_json::json!({
            "channel": conversation.channel.as_str(),
            "thread_ts": conversation.root.as_str(),
            "text": slack_text(text.as_str()),
        });
        call(&self.agent, &self.api, "chat.postMessage", &self.bot, &body).map(drop)
    }
}

/// `text` as Slack shows it literally: `&`, `<` and `>` become entities, so nothing in it
/// turns into a link, mention or broadcast. Escaped text over [`MAX_POST`] is cut before the
/// character or entity that would cross the limit, and marked with [`TRUNCATED`].
fn slack_text(text: &str) -> String {
    let entity = |c| match c {
        '&' => Some("&amp;"),
        '<' => Some("&lt;"),
        '>' => Some("&gt;"),
        _ => None,
    };
    let units = |c: char| entity(c).map_or(c.len_utf16(), str::len);
    let budget = if text.chars().map(units).sum::<usize>() <= MAX_POST {
        MAX_POST
    } else {
        MAX_POST - TRUNCATED.encode_utf16().count()
    };
    let (mut posted, mut used) = (String::with_capacity(text.len()), 0);
    for c in text.chars() {
        used += units(c);
        if used > budget {
            posted.push_str(TRUNCATED);
            break;
        }
        match entity(c) {
            Some(entity) => posted.push_str(entity),
            None => posted.push(c),
        }
    }
    posted
}

#[derive(Deserialize)]
struct ApiResponse {
    ok: bool,
    error: Option<String>,
    url: Option<String>,
}

/// Calls Web API `method` with a JSON body; returns the parsed response if `ok`.
fn call(
    agent: &Agent,
    api: &Url,
    method: &str,
    token: &Secret,
    body: &serde_json::Value,
) -> Result<ApiResponse, ChannelError> {
    let authorization = format!("Bearer {}", token.expose());
    let (status, body) = http::post_json(
        agent,
        &api.join(method),
        &[("authorization", &authorization)],
        body,
    )
    .map_err(|e| match e {
        CallError::Timeout => ChannelError::Timeout,
        CallError::Transport => ChannelError::Transport,
        CallError::TooLarge => ChannelError::InvalidResponse,
    })?;
    match status {
        200 => {}
        429 => return Err(ChannelError::RateLimited),
        status => return Err(ChannelError::Status(status)),
    }
    let response: ApiResponse =
        serde_json::from_slice(&body).map_err(|_| ChannelError::InvalidResponse)?;
    if response.ok {
        return Ok(response);
    }
    // Only local copies of known codes reach diagnostics, never response text.
    let code = response.error.as_deref().unwrap_or_default();
    if let Some(label) = SLACK_REFUSALS.iter().copied().find(|&label| label == code) {
        return Err(ChannelError::Refused(label));
    }
    let label = SLACK_UNCONFIRMED
        .iter()
        .copied()
        .find(|&label| label == code)
        .unwrap_or("unknown");
    Err(ChannelError::Failed(label))
}

/// Slack Web API codes classified as proof of rejection.
const SLACK_REFUSALS: &[&str] = &[
    "invalid_auth",
    "not_authed",
    "account_inactive",
    "token_revoked",
    "token_expired",
    "missing_scope",
    "not_allowed_token_type",
    "invalid_arguments",
    "channel_not_found",
    "not_in_channel",
    "is_archived",
    "msg_too_long",
    "no_text",
    "method_not_supported_for_channel_type",
    "ratelimited",
    "request_timeout",
];

/// Known diagnostic labels that do not prove rejection; unlisted codes are `unknown`.
const SLACK_UNCONFIRMED: &[&str] = &["internal_error", "fatal_error", "service_unavailable"];

/// Why a Socket Mode connection ended.
#[derive(Debug)]
enum Ended {
    Shutdown,
    /// Slack asked to reconnect, closed the socket or went silent.
    Reconnect(&'static str),
    Failed(String),
}

/// How an envelope affects the connection.
enum Handled {
    Hello,
    Disconnect,
    Other,
}

/// Wait before the first reconnect, and again after each connection Slack greeted.
const MIN_BACKOFF: Duration = Duration::from_secs(1);

/// Receives events over Socket Mode with the app-level token until shutdown, reconnecting
/// with backoff. An admitted request is checked before its envelope is acknowledged;
/// an undetermined acceptance leaves the envelope unacknowledged.
pub struct SocketMode<'a> {
    pub settings: &'a SlackSettings,
    pub app: &'a Secret,
    pub tls: Option<&'a Tls>,
    pub shutdown: &'a ShutdownSignal,
    pub channel: &'a (dyn ChatChannel + Sync),
}

impl SocketMode<'_> {
    pub fn run(&self, accept: &dyn Fn(&ChatRequest) -> Result<(), AcceptError>) {
        self.run_with(accept, SILENCE);
    }

    /// [`Self::run`] with liveness thresholds `silence`, so tests need not wait a minute.
    fn run_with(&self, accept: &dyn Fn(&ChatRequest) -> Result<(), AcceptError>, silence: Silence) {
        thread::scope(|scope| {
            let send = start_apology_worker(|receive| {
                thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        post_apologies(
                            receive,
                            || self.shutdown.wait(Duration::ZERO),
                            Instant::now,
                            |conversation| self.apologize(conversation),
                        );
                    })
                    .map(drop)
            });
            let hand_off = |conversation| {
                hand_off_apology(&send, conversation, |conversation| {
                    self.apologize(conversation)
                });
            };
            let agent = http::agent(self.tls, API_DEADLINE);
            let mut dialer = Dialer::default();
            let mut backoff = MIN_BACKOFF;
            loop {
                match self.connection(
                    &agent,
                    &mut dialer,
                    accept,
                    &hand_off,
                    &mut backoff,
                    silence,
                ) {
                    Ended::Shutdown => return,
                    Ended::Reconnect(why) => diagnose!("hex-server: slack: reconnecting: {why}"),
                    Ended::Failed(why) => diagnose!("hex-server: slack: connection failed: {why}"),
                }
                if self.shutdown.wait(backoff) {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        });
    }

    fn apologize(&self, conversation: &Conversation) {
        if let Err(e) = self.channel.reply(conversation, &failure_reply()) {
            diagnose!(
                "hex-server: slack: acceptance apology {}: {e}",
                e.posting_status()
            );
        }
    }

    /// One connection; resets `backoff` once Slack says hello on it.
    fn connection(
        &self,
        agent: &Agent,
        dialer: &mut Dialer,
        accept: &dyn Fn(&ChatRequest) -> Result<(), AcceptError>,
        apologize: &dyn Fn(Conversation),
        backoff: &mut Duration,
        silence: Silence,
    ) -> Ended {
        let mut socket = match self.open(agent, dialer, CONNECT_DEADLINE) {
            Ok(socket) => socket,
            Err(ended) => return ended,
        };
        let mut heard = Instant::now();
        let mut pinged = false;
        loop {
            if self.shutdown.wait(Duration::ZERO) {
                let _ = socket.close(None);
                let _ = socket.flush();
                return Ended::Shutdown;
            }
            match socket.read() {
                Ok(Message::Text(text)) => {
                    (heard, pinged) = (Instant::now(), false);
                    match Self::envelope(
                        self.settings,
                        &mut socket,
                        text.as_bytes(),
                        accept,
                        apologize,
                    ) {
                        Ok(Handled::Hello) => *backoff = MIN_BACKOFF,
                        Ok(Handled::Disconnect) => {
                            return Ended::Reconnect("Slack asked to reconnect");
                        }
                        Ok(Handled::Other) => {}
                        Err(e) => return Ended::Failed(format!("acknowledgement not sent: {e}")),
                    }
                }
                Ok(Message::Close(_)) => return Ended::Reconnect("Slack closed the connection"),
                Ok(_) => (heard, pinged) = (Instant::now(), false),
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    match liveness(heard.elapsed(), pinged, silence) {
                        Liveness::Dead => return Ended::Reconnect("no traffic from Slack"),
                        Liveness::Ping => {
                            pinged = true;
                            if let Err(e) = socket.send(Message::Ping(Default::default())) {
                                return Ended::Failed(format!("ping not sent: {}", ws_error(&e)));
                            }
                        }
                        Liveness::Wait => {
                            if let Err(e) = socket.flush() {
                                return Ended::Failed(format!("write failed: {}", ws_error(&e)));
                            }
                        }
                    }
                }
                Err(e) => return Ended::Failed(format!("read failed: {}", ws_error(&e))),
            }
        }
    }

    /// Opens a Socket Mode connection: asks the Web API for a URL, then connects to it within
    /// `within`, or until shutdown.
    fn open(
        &self,
        agent: &Agent,
        dialer: &mut Dialer,
        within: Duration,
    ) -> Result<WebSocket<Stream>, Ended> {
        let opened = call(
            agent,
            &self.settings.api,
            "apps.connections.open",
            self.app,
            &serde_json::json!({}),
        )
        .map_err(|e| Ended::Failed(format!("apps.connections.open: {e}")))?;
        // The URL carries a connection ticket, so it is never logged.
        let url = opened
            .url
            .as_deref()
            .and_then(|raw| Url::websocket(raw).ok())
            .ok_or_else(|| Ended::Failed("apps.connections.open: unusable URL".into()))?;
        let deadline = Instant::now() + within;
        let shutdown = || self.shutdown.wait(Duration::ZERO);
        let stream = Stream::connect(&url, self.tls, deadline, dialer, &shutdown).map_err(|e| {
            match e.kind() {
                io::ErrorKind::Interrupted => Ended::Shutdown,
                kind => Ended::Failed(format!("connect: {kind}")),
            }
        })?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let mut handshake =
            tungstenite::client::client_with_config(url.as_str(), stream, Some(config));
        // The stream fails past the deadline, and pauses (`Interrupted`) to let shutdown in.
        let mut socket = loop {
            match handshake {
                Ok((socket, _)) => break socket,
                Err(tungstenite::HandshakeError::Interrupted(_)) if shutdown() => {
                    return Err(Ended::Shutdown);
                }
                Err(tungstenite::HandshakeError::Interrupted(mid)) => handshake = mid.handshake(),
                Err(tungstenite::HandshakeError::Failure(e)) => {
                    return Err(Ended::Failed(format!("handshake: {}", ws_error(&e))));
                }
            }
        };
        socket
            .get_mut()
            .established(TICK, CONNECT_DEADLINE)
            .map_err(|e| Ended::Failed(format!("configure: {}", e.kind())))?;
        Ok(socket)
    }

    /// Leave an undetermined acceptance unacknowledged. Hand off a failed new acceptance's
    /// apology after ACK, without waiting for space.
    fn envelope(
        settings: &SlackSettings,
        socket: &mut WebSocket<impl io::Read + io::Write>,
        text: &[u8],
        accept: &dyn Fn(&ChatRequest) -> Result<(), AcceptError>,
        apologize: &dyn Fn(Conversation),
    ) -> Result<Handled, String> {
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            kind: Option<String>,
            envelope_id: Option<String>,
            #[serde(default)]
            payload: serde_json::Value,
        }
        let Ok(envelope) = serde_json::from_slice::<Envelope>(text) else {
            diagnose!("hex-server: slack: unreadable envelope ignored");
            return Ok(Handled::Other);
        };
        let is_event = envelope.kind.as_deref() == Some("events_api");
        if is_event && envelope.envelope_id.as_deref().is_none_or(str::is_empty) {
            diagnose!("hex-server: slack: event without an envelope ID ignored");
            return Ok(Handled::Other);
        }
        let admitted = is_event.then(|| admit(settings, &envelope.payload));
        let failure = if let Some(Ok(request)) = &admitted {
            match accept(request) {
                Ok(()) => false,
                Err(AcceptError::Undetermined(error)) => {
                    diagnose!(
                        "hex-server: slack: conversation acceptance undetermined, event not acknowledged: {error}"
                    );
                    return Ok(Handled::Other);
                }
                Err(AcceptError::Failed(error)) => {
                    diagnose!("hex-server: slack: conversation acceptance failed: {error}");
                    true
                }
            }
        } else {
            false
        };
        let acknowledged = if let Some(id) = &envelope.envelope_id {
            let ack = serde_json::json!({ "envelope_id": id }).to_string();
            socket.send(Message::text(ack)).map_err(|e| ws_error(&e))
        } else {
            Ok(())
        };
        acknowledged?;
        if failure && let Some(Ok(request)) = admitted {
            apologize(request.conversation);
            return Ok(Handled::Other);
        }
        Ok(match envelope.kind.as_deref() {
            Some("hello") => Handled::Hello,
            Some("disconnect") => Handled::Disconnect,
            Some("events_api") => {
                if let Some(Err(denied)) = admitted {
                    diagnose!("hex-server: slack: event ignored: {denied}");
                }
                Handled::Other
            }
            _ => {
                diagnose!("hex-server: slack: envelope ignored: not an Events API event");
                Handled::Other
            }
        })
    }
}

fn start_apology_worker(
    start: impl FnOnce(Receiver<Conversation>) -> io::Result<()>,
) -> SyncSender<Conversation> {
    let (send, receive) = sync_channel(APOLOGY_CAPACITY);
    if let Err(error) = start(receive) {
        diagnose!("hex-server: slack: cannot start acceptance apology worker: {error}");
    }
    send
}

fn post_apologies(
    receive: Receiver<Conversation>,
    shutdown: impl Fn() -> bool,
    now: impl Fn() -> Instant,
    post: impl Fn(&Conversation),
) {
    let mut deadline = None;
    for conversation in &receive {
        if deadline.is_some() || shutdown() {
            let now = now();
            if now >= *deadline.get_or_insert(now + API_DEADLINE) {
                // The receiver drops its sender on shutdown; count any last handoffs too.
                let dropped = 1 + receive.into_iter().count();
                diagnose!("hex-server: slack: dropped {dropped} acceptance apologies on shutdown");
                return;
            }
        }
        post(&conversation);
    }
}

fn hand_off_apology(
    send: &SyncSender<Conversation>,
    conversation: Conversation,
    apologize: impl FnOnce(&Conversation),
) {
    match send.try_send(conversation) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            diagnose!("hex-server: slack: acceptance apology queue full; dropped apology")
        }
        Err(TrySendError::Disconnected(conversation)) => apologize(&conversation),
    }
}

/// What a quiet connection does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Liveness {
    Wait,
    Ping,
    Dead,
}

/// How long a connection may stay silent.
#[derive(Debug, Clone, Copy)]
struct Silence {
    ping_after: Duration,
    dead_after: Duration,
}

/// After `silent` without traffic: ping once after `ping_after`, give up at `dead_after`.
fn liveness(silent: Duration, pinged: bool, silence: Silence) -> Liveness {
    if silent >= silence.dead_after {
        Liveness::Dead
    } else if silent >= silence.ping_after && !pinged {
        Liveness::Ping
    } else {
        Liveness::Wait
    }
}

/// A WebSocket error without anything the peer sent.
fn ws_error(e: &tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Io(e) => format!("I/O: {}", e.kind()),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            "connection closed".into()
        }
        tungstenite::Error::Capacity(_) => "message too large".into(),
        tungstenite::Error::Http(response) => format!("HTTP {}", response.status().as_u16()),
        _ => "protocol error".into(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn settings() -> SlackSettings {
        SlackSettings {
            team: slack_id("T1", "T").unwrap(),
            allowed_user: slack_id("U1", "UW").unwrap(),
            main_channel: slack_id("D1", "D").unwrap(),
            api: Url::http("https://slack.com/api").unwrap(),
        }
    }

    fn payload(event: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"type": "event_callback", "team_id": "T1", "event": event})
    }

    fn dm(changes: serde_json::Value) -> serde_json::Value {
        let mut event = serde_json::json!({
            "type": "message", "channel": "D1", "channel_type": "im", "user": "U1",
            "text": "hi", "ts": "1.000200",
        });
        for (key, value) in changes.as_object().unwrap() {
            if value.is_null() {
                event.as_object_mut().unwrap().remove(key);
            } else {
                event[key] = value.clone();
            }
        }
        event
    }

    fn apology_target(root: &str) -> Conversation {
        Conversation {
            adapter: ADAPTER,
            workspace: settings().team,
            channel: settings().main_channel,
            root: MessageTs::parse(root).unwrap(),
        }
    }

    fn assert_apology_diagnostic(test: &str, expected: &str, exercise: impl FnOnce()) {
        const CHILD: &str = "HEX_TEST_APOLOGY_DIAGNOSTIC";
        if std::env::var(CHILD).ok().as_deref() == Some(test) {
            exercise();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, test)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            output.status.success(),
            "{stderr}\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(stderr.lines().collect::<Vec<_>>(), [expected]);
    }

    #[test]
    fn full_apology_queue_drops_without_posting_directly() {
        assert_apology_diagnostic(
            "slack::tests::full_apology_queue_drops_without_posting_directly",
            "hex-server: slack: acceptance apology queue full; dropped apology",
            || {
                let mut receive = None;
                let send = start_apology_worker(|receiver| {
                    receive = Some(receiver);
                    Ok(())
                });
                let receive = receive.unwrap();
                let target = |n| apology_target(&format!("{n}.1"));
                for n in 1..=1025 {
                    hand_off_apology(&send, target(n), |_| panic!("posted on receiver"));
                }
                for n in 1..=1024 {
                    assert_eq!(receive.try_recv().unwrap(), target(n));
                }
                assert!(receive.try_recv().is_err());
            },
        );
    }

    #[test]
    fn apology_worker_shares_one_shutdown_budget_across_posts() {
        use std::cell::{Cell, RefCell};

        assert_apology_diagnostic(
            "slack::tests::apology_worker_shares_one_shutdown_budget_across_posts",
            "hex-server: slack: dropped 2 acceptance apologies on shutdown",
            || {
                let (send, receive) = sync_channel(5);
                for root in ["1.1", "2.1", "3.1", "4.1", "5.1"] {
                    send.send(apology_target(root)).unwrap();
                }
                drop(send);
                let start = Instant::now();
                let stopped = Cell::new(false);
                let elapsed = Cell::new(Duration::ZERO);
                let starts = RefCell::new(Vec::new());
                post_apologies(
                    receive,
                    || stopped.get(),
                    || start + elapsed.get(),
                    |conversation| {
                        let mut starts = starts.borrow_mut();
                        starts.push((conversation.root.as_str().to_owned(), elapsed.get()));
                        elapsed.set(match starts.len() {
                            1 => {
                                stopped.set(true);
                                Duration::from_secs(20)
                            }
                            2 => Duration::from_millis(29_999),
                            _ => Duration::from_secs(30),
                        });
                    },
                );
                let starts = starts.into_inner();
                assert_eq!(
                    starts
                        .iter()
                        .map(|(root, time)| (root.as_str(), *time))
                        .collect::<Vec<_>>(),
                    [
                        ("1.1", Duration::ZERO),
                        ("2.1", Duration::from_secs(20)),
                        ("3.1", Duration::from_millis(29_999)),
                    ]
                );
            },
        );
    }

    #[test]
    fn apology_worker_starts_its_budget_at_the_first_apology_when_already_stopped() {
        use std::cell::{Cell, RefCell};

        assert_apology_diagnostic(
            "slack::tests::apology_worker_starts_its_budget_at_the_first_apology_when_already_stopped",
            "hex-server: slack: dropped 2 acceptance apologies on shutdown",
            || {
                let (send, receive) = sync_channel(4);
                for root in ["1.1", "2.1", "3.1", "4.1"] {
                    send.send(apology_target(root)).unwrap();
                }
                drop(send);
                let start = Instant::now();
                let elapsed = Cell::new(Duration::ZERO);
                let starts = RefCell::new(Vec::new());
                post_apologies(
                    receive,
                    || true,
                    || start + elapsed.get(),
                    |_| {
                        starts.borrow_mut().push(elapsed.get());
                        elapsed.set(elapsed.get() + Duration::from_secs(6));
                    },
                );
                assert_eq!(
                    starts.into_inner(),
                    [Duration::ZERO, Duration::from_secs(6)]
                );
            },
        );
    }

    #[test]
    fn acknowledgement_follows_acceptance_and_precedes_the_failure_apology() {
        use std::cell::RefCell;

        struct Wire<'a>(&'a RefCell<Vec<&'static str>>, Vec<u8>, bool);
        impl Read for Wire<'_> {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }
        impl Write for Wire<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().push("acknowledge");
                if self.2 {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.1.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let events = RefCell::new(Vec::new());
        let send = start_apology_worker(|_| Err(io::ErrorKind::WouldBlock.into()));
        let envelope = serde_json::json!({
            "envelope_id":"e1", "type":"events_api", "payload":payload(dm(serde_json::json!({}))),
        })
        .to_string();
        for (undetermined, ack_fails) in [(true, false), (false, false), (false, true)] {
            events.borrow_mut().clear();
            let mut socket = WebSocket::from_raw_socket(
                Wire(&events, Vec::new(), ack_fails),
                tungstenite::protocol::Role::Server,
                None,
            );
            let handled = SocketMode::envelope(
                &settings(),
                &mut socket,
                envelope.as_bytes(),
                &|request| {
                    assert_eq!(request.text.as_str(), "hi");
                    events.borrow_mut().push("accept");
                    let error = hex_application::LedgerError::InUse;
                    Err(if undetermined {
                        AcceptError::Undetermined(error)
                    } else {
                        AcceptError::Failed(error)
                    })
                },
                &|conversation| {
                    hand_off_apology(&send, conversation, |conversation| {
                        assert_eq!(conversation.root.as_str(), "1.000200");
                        events.borrow_mut().push("apologize");
                    });
                },
            );
            if undetermined {
                assert!(matches!(handled, Ok(Handled::Other)));
                assert_eq!(*events.borrow(), ["accept"]);
                assert!(socket.get_ref().1.is_empty());
            } else if ack_fails {
                assert!(handled.is_err());
                assert_eq!(*events.borrow(), ["accept", "acknowledge"]);
            } else {
                handled.unwrap();
                assert_eq!(*events.borrow(), ["accept", "acknowledge", "apologize"]);
                assert!(socket.get_ref().1.ends_with(br#"{"envelope_id":"e1"}"#));
            }
        }
    }

    #[test]
    fn slack_ids_need_their_kind() {
        assert!(slack_id("W0A", "UW").is_some());
        for (bad, prefixes) in [("C1", "D"), ("D", "D"), ("", "T"), ("Tx", "T")] {
            assert_eq!(slack_id(bad, prefixes), None, "{bad:?}");
        }
    }

    #[test]
    fn only_plain_direct_messages_from_the_allowed_user_are_admitted() {
        let root = admit(&settings(), &payload(dm(serde_json::json!({})))).unwrap();
        assert_eq!(root.conversation.adapter.as_str(), "slack");
        assert_eq!(root.conversation.root.as_str(), "1.000200");
        assert_eq!(root.text.as_str(), "hi");
        let reply = admit(
            &settings(),
            &payload(dm(serde_json::json!({"thread_ts": "1.000100"}))),
        )
        .unwrap();
        assert_eq!(reply.conversation.root.as_str(), "1.000100");

        let other_team = serde_json::json!({
            "type": "event_callback", "team_id": "T2", "event": dm(serde_json::json!({})),
        });
        for (changes, want) in [
            (serde_json::json!({"user": "U2"}), Denied::SenderNotAllowed),
            (
                serde_json::json!({"channel": "D2"}),
                Denied::NotTheMainChannel,
            ),
            (serde_json::json!({"user": null}), Denied::SenderNotAllowed),
            (
                serde_json::json!({"channel_type": "channel", "channel": "C1"}),
                Denied::NotADirectMessage,
            ),
            (
                serde_json::json!({"channel_type": "mpim", "channel": "G1"}),
                Denied::NotADirectMessage,
            ),
            (
                serde_json::json!({"channel_type": null}),
                Denied::NotADirectMessage,
            ),
            (
                serde_json::json!({"subtype": "message_changed"}),
                Denied::EditedOrSystem,
            ),
            (
                serde_json::json!({"subtype": "bot_message"}),
                Denied::EditedOrSystem,
            ),
            (serde_json::json!({"bot_id": "B1"}), Denied::FromABot),
            (serde_json::json!({"app_id": "A1"}), Denied::FromABot),
            (serde_json::json!({"bot_profile": {}}), Denied::FromABot),
            (
                serde_json::json!({"type": "reaction_added"}),
                Denied::NotAMessage,
            ),
            (serde_json::json!({"text": "  "}), Denied::Malformed),
            (serde_json::json!({"ts": "x"}), Denied::Malformed),
            (serde_json::json!({"thread_ts": "x"}), Denied::Malformed),
        ] {
            assert_eq!(
                admit(&settings(), &payload(dm(changes.clone()))).unwrap_err(),
                want,
                "{changes}"
            );
        }
        assert_eq!(
            admit(&settings(), &other_team).unwrap_err(),
            Denied::OtherWorkspace
        );
        for other in [
            serde_json::Value::Null,
            serde_json::json!({"type": "url_verification"}),
            serde_json::json!({"type": "event_callback", "team_id": "T1"}),
        ] {
            assert_eq!(admit(&settings(), &other).unwrap_err(), Denied::NotAnEvent);
        }
    }

    #[test]
    fn admitted_text_has_slack_entities_decoded_once() {
        let text = |sent: &str| {
            admit(&settings(), &payload(dm(serde_json::json!({"text": sent}))))
                .map(|request| request.text.as_str().to_owned())
        };
        assert_eq!(
            text("a &lt; b &amp;&amp; Vec&lt;T&gt; &amp;lt; <@U2> <https://x.test|x>").unwrap(),
            "a < b && Vec<T> &lt; <@U2> <https://x.test|x>"
        );
        // The length limit applies to the decoded text.
        assert_eq!(text(&"&lt;".repeat(10_001)).unwrap(), "<".repeat(10_001));
        assert_eq!(text(&"x".repeat(40_001)), Err(Denied::Malformed));
        assert_eq!(text("&amp;nbsp;").unwrap(), "&nbsp;");
        // A denied sender's text is never decoded or read.
        assert_eq!(
            admit(
                &settings(),
                &payload(dm(serde_json::json!({"user": "U2", "text": "&lt;"})))
            )
            .unwrap_err(),
            Denied::SenderNotAllowed
        );
    }

    #[test]
    fn replies_escape_slack_markup_within_slacks_limit() {
        assert_eq!(
            slack_text("a < b && Vec<T> <!here> <@U1> &amp; ✓"),
            "a &lt; b &amp;&amp; Vec&lt;T&gt; &lt;!here&gt; &lt;@U1&gt; &amp;amp; ✓"
        );
        let units = |posted: &str| posted.encode_utf16().count();
        // Exact fits are posted whole: plain, all entities, and two units per emoji.
        for fits in [
            "x".repeat(MAX_POST),
            "&".repeat(MAX_POST / 5),
            "😀".repeat(MAX_POST / 2),
        ] {
            let posted = slack_text(&fits);
            assert_eq!(units(&posted), MAX_POST);
            assert!(!posted.ends_with(TRUNCATED));
        }
        // One more unit is cut at a whole character or entity, and marked.
        let room = MAX_POST - units(TRUNCATED);
        for (over, kept) in [
            (format!("{}<", "x".repeat(MAX_POST - 3)), "x".repeat(room)),
            ("&".repeat(MAX_POST / 5 + 1), "&amp;".repeat(room / 5)),
            ("😀".repeat(MAX_POST / 2) + "x", "😀".repeat(room / 2)),
        ] {
            assert_eq!(slack_text(&over), kept + TRUNCATED);
        }
    }

    /// A Web API peer whose `apps.connections.open` always hands out `ws_url`.
    fn api(ws_url: String) -> Url {
        scripted_api(ws_url, 0).0
    }

    /// A WebSocket peer's next connection, or `None` after 5 s.
    fn accepted(listener: &TcpListener) -> Option<std::net::TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                return Some(stream);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// A Web API peer whose `apps.connections.open` refuses the first `failures` calls, then
    /// hands out `ws_url`. Reports when each call arrived; stops reporting after 15 s.
    fn scripted_api(ws_url: String, failures: usize) -> (Url, impl Iterator<Item = Instant>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (opened, opens) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let _ = opened.send(Instant::now());
                let mut stream = stream.unwrap();
                // Read the whole request, so closing does not reset the connection.
                let mut reader = BufReader::new(&stream);
                let (mut line, mut length) = (String::new(), 0);
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                        length = n.trim().parse().unwrap();
                    }
                    line.clear();
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let body = if n < failures {
                    r#"{"ok":false,"error":"internal_error"}"#.to_owned()
                } else {
                    format!(r#"{{"ok":true,"url":"{ws_url}"}}"#)
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let url = Url::http(&format!("http://127.0.0.1:{port}/api")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let opens = std::iter::from_fn(move || {
            opens
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
        });
        (url, opens)
    }

    /// Opens against a WebSocket peer at `scheme://127.0.0.1:{port}`; returns the outcome and
    /// how long it took.
    fn open(
        scheme: &str,
        port: u16,
        within: Duration,
        shutdown: &ShutdownSignal,
    ) -> (Result<WebSocket<Stream>, Ended>, Duration) {
        let settings = SlackSettings {
            api: api(format!("{scheme}://127.0.0.1:{port}/link")),
            ..settings()
        };
        let app = Secret::parse("xapp-x", "xapp-").unwrap();
        let tls = Tls::trusting_nothing();
        let channel = SlackWeb::new(
            &settings.api,
            Secret::parse("xoxb-x", "xoxb-").unwrap(),
            None,
        );
        let socket_mode = SocketMode {
            settings: &settings,
            app: &app,
            tls: Some(&tls),
            shutdown,
            channel: &channel,
        };
        let started = Instant::now();
        let opened = socket_mode.open(
            &http::agent(None, API_DEADLINE),
            &mut Dialer::default(),
            within,
        );
        (opened, started.elapsed())
    }

    /// A peer answering every connection with `pattern`, repeated one byte every 40 ms, so a
    /// handshake never completes; it hangs up after 4 s, so a regression fails instead of hanging.
    fn trickler(pattern: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                thread::spawn(move || {
                    for byte in pattern.iter().cycle().take(100) {
                        if stream.write_all(&[*byte]).is_err() {
                            return;
                        }
                        thread::sleep(Duration::from_millis(40));
                    }
                });
            }
        });
        port
    }

    /// The start of a 16 KiB TLS handshake record, then its body.
    const TLS_RECORD: &[u8] = b"\x16\x03\x03\x40\x00\0\0\0\0\0\0\0\0\0\0\0";

    #[test]
    fn a_stalled_or_trickling_handshake_ends_at_one_deadline() {
        let shutdown = ShutdownSignal::unregistered().unwrap();
        // Accepted by the kernel, never answered.
        let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
        for (scheme, port) in [
            ("ws", stalled.local_addr().unwrap().port()),
            ("ws", trickler(b"HTTP/1.1 101 Switching Protocols\r\n")),
            ("wss", stalled.local_addr().unwrap().port()),
            // rustls reads a trickling TLS handshake in one loop.
            ("wss", trickler(TLS_RECORD)),
        ] {
            let (opened, took) = open(scheme, port, Duration::from_millis(600), &shutdown);
            match opened {
                Err(Ended::Failed(why)) => assert_eq!(why, "handshake: I/O: timed out"),
                other => panic!("{scheme} {:?}", other.map(drop)),
            }
            assert!(took < Duration::from_secs(2), "{scheme} {took:?}");
        }
    }

    #[test]
    fn shutdown_ends_an_open_in_progress() {
        let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = stalled.local_addr().unwrap().port();
        for (scheme, port) in [("ws", port), ("wss", trickler(TLS_RECORD))] {
            let shutdown = ShutdownSignal::unregistered().unwrap();
            let (opened, took) = thread::scope(|scope| {
                scope.spawn(|| {
                    thread::sleep(Duration::from_millis(300));
                    shutdown.raise();
                });
                open(scheme, port, Duration::from_secs(30), &shutdown)
            });
            assert!(
                matches!(opened, Err(Ended::Shutdown)),
                "{scheme} {:?}",
                opened.map(drop)
            );
            assert!(took < Duration::from_secs(2), "{scheme} {took:?}");
        }
    }

    #[test]
    fn an_opened_connection_reads_past_its_opening_deadline() {
        let shutdown = ShutdownSignal::unregistered().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        thread::spawn(move || {
            let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            // Sends only once the test has passed the opening deadline, then holds on.
            if wait.recv().is_ok() {
                socket.send(Message::text("after the deadline")).unwrap();
                let _ = socket.read();
            }
        });
        let within = Duration::from_millis(200);
        let mut socket = open("ws", port, within, &shutdown).0.unwrap();
        // The opening deadline was set within `open`, so it has passed after this.
        thread::sleep(within + Duration::from_millis(100));
        go.send(()).unwrap();
        // Each read waits at most `TICK`, so retry quiet ticks, bounded.
        let reading = Instant::now();
        let read = loop {
            match socket.read() {
                Err(tungstenite::Error::Io(e))
                    if e.kind() == io::ErrorKind::WouldBlock
                        && reading.elapsed() < Duration::from_secs(5) => {}
                other => break other,
            }
        };
        assert_eq!(
            read.map_err(|e| ws_error(&e)),
            Ok(Message::text("after the deadline"))
        );
    }

    #[test]
    fn web_api_calls_end_at_their_deadline() {
        let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Url::http(&format!(
            "http://127.0.0.1:{}",
            stalled.local_addr().unwrap().port()
        ))
        .unwrap();
        let bot = Secret::parse("xoxb-x", "xoxb-").unwrap();
        let agent = http::agent(None, Duration::from_millis(300));
        let called = call(
            &agent,
            &api,
            "chat.postMessage",
            &bot,
            &serde_json::json!({}),
        );
        assert_eq!(called.err(), Some(ChannelError::Timeout));
    }

    #[test]
    fn a_quiet_connection_pings_once_then_reconnects() {
        let s = Duration::from_secs;
        for (silent, pinged, want) in [
            (s(0), false, Liveness::Wait),
            (s(30) - Duration::from_millis(1), false, Liveness::Wait),
            (s(30), false, Liveness::Ping),
            (s(30), true, Liveness::Wait),
            (s(60) - Duration::from_millis(1), false, Liveness::Ping),
            (s(60) - Duration::from_millis(1), true, Liveness::Wait),
            (s(60), true, Liveness::Dead),
            (s(60), false, Liveness::Dead),
        ] {
            assert_eq!(
                liveness(silent, pinged, SILENCE),
                want,
                "{silent:?} {pinged}"
            );
        }
    }

    /// Runs Socket Mode against `api` on another thread until the test's `body` returns, then
    /// raises shutdown, so a regression fails the test instead of hanging it.
    fn running<T>(
        api: Url,
        silence: Silence,
        accept: &(dyn Fn(&ChatRequest) -> Result<(), AcceptError> + Sync),
        body: impl FnOnce() -> T,
    ) -> T {
        let settings = SlackSettings { api, ..settings() };
        let app = Secret::parse("xapp-x", "xapp-").unwrap();
        let shutdown = ShutdownSignal::unregistered().unwrap();
        let channel = SlackWeb::new(
            &settings.api,
            Secret::parse("xoxb-x", "xoxb-").unwrap(),
            None,
        );
        thread::scope(|scope| {
            let run = scope.spawn(|| {
                SocketMode {
                    settings: &settings,
                    app: &app,
                    tls: None,
                    shutdown: &shutdown,
                    channel: &channel,
                }
                .run_with(accept, silence);
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
            shutdown.raise();
            run.join().unwrap();
            result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }

    #[test]
    fn broken_acknowledgement_reconnects_and_redelivery_creates_no_second_work() {
        use std::fs;
        use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};
        use std::sync::Mutex;

        use crate::conversations::SqliteConversationStore;
        use hex_application::{ConversationStore, Turn};

        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = api(format!("ws://{}/link", listener.local_addr().unwrap()));
        let (recorded, committed) = std::sync::mpsc::channel();
        let (reset, ack_can_run) = std::sync::mpsc::channel();
        let ack_can_run = Mutex::new(ack_can_run);
        let accept = |request: &ChatRequest| {
            if store.accept(request)? {
                recorded.send(request.clone()).unwrap();
                // Do not race the ACK with the peer reset.
                ack_can_run
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            Ok(())
        };
        let envelope = || {
            Message::text(serde_json::json!({
            "envelope_id":"e1", "type":"events_api", "payload":payload(dm(serde_json::json!({}))),
        }).to_string())
        };

        running(api, SILENCE, &accept, || {
            let mut first = tungstenite::accept(accepted(&listener).unwrap()).unwrap();
            first.send(envelope()).unwrap();
            let request = committed.recv_timeout(Duration::from_secs(2)).unwrap();
            let settings = settings();
            let claim = || {
                store
                    .claim(ADAPTER, &settings.team, &settings.main_channel, &[])
                    .unwrap()
            };
            assert_eq!(claim().unwrap().id, request.id());
            store
                .record_turn(
                    request.id(),
                    0,
                    &Turn::Answer {
                        text: MessageText::parse("answer").unwrap(),
                        continuation: None,
                    },
                )
                .unwrap();
            store.close(request.id()).unwrap();

            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            // SAFETY: the live socket and initialized linger value are valid for setsockopt.
            assert_eq!(
                unsafe {
                    libc::setsockopt(
                        first.get_ref().as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        (&raw const linger).cast(),
                        size_of::<libc::linger>() as libc::socklen_t,
                    )
                },
                0
            );
            drop(first);
            reset.send(()).unwrap();

            let stream = accepted(&listener).expect("no reconnect after broken ACK");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut second = tungstenite::accept(stream).unwrap();
            second.send(envelope()).unwrap();
            assert_eq!(
                second.read().unwrap(),
                Message::text(r#"{"envelope_id":"e1"}"#)
            );
            assert!(committed.try_recv().is_err());
            assert!(claim().is_none());
            assert_eq!(store.history(request.id()).unwrap().len(), 2);
        });
    }

    #[test]
    fn a_silent_connection_is_pinged_once_then_replaced() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_url = format!("ws://{}/link", listener.local_addr().unwrap());
        let (api, mut opens) = scripted_api(ws_url, 0);
        let silence = Silence {
            ping_after: Duration::from_millis(300),
            dead_after: Duration::from_millis(900),
        };
        let (sent, opened_again) = running(api, silence, &|_| Ok(()), || {
            let first = accepted(&listener).expect("no connection");
            let mut socket = tungstenite::accept(first).unwrap();
            socket.send(Message::text(r#"{"type":"hello"}"#)).unwrap();
            // Read raw bytes, so tungstenite never answers a Ping with a Pong.
            let stream = socket.get_mut();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut sent = Vec::new();
            let _ = stream.read_to_end(&mut sent);
            let opened_again = opens.nth(1).is_some() && accepted(&listener).is_some();
            (sent, opened_again)
        });
        // One masked, empty Ping frame and nothing else, then the socket was dropped.
        assert_eq!(sent.len(), 6, "{sent:x?}");
        assert_eq!(sent[..2], [0x89, 0x80], "{sent:x?}");
        assert!(
            opened_again,
            "no second apps.connections.open and connection"
        );
    }

    #[test]
    fn reconnect_waits_grow_after_failures_and_reset_after_hello() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_url = format!("ws://{}/link", listener.local_addr().unwrap());
        let (api, opens) = scripted_api(ws_url, 2);
        let times = running(api, SILENCE, &|_| Ok(()), || {
            let mut times = Vec::new();
            for (n, time) in opens.take(4).enumerate() {
                times.push(time);
                if n == 2 {
                    let Some(stream) = accepted(&listener) else {
                        break;
                    };
                    let mut socket = tungstenite::accept(stream).unwrap();
                    socket.send(Message::text(r#"{"type":"hello"}"#)).unwrap();
                    let disconnect = r#"{"type":"disconnect","envelope_id":"e1"}"#;
                    socket.send(Message::text(disconnect)).unwrap();
                    let _ = socket.read();
                }
            }
            times
        });
        let gaps: Vec<_> = times.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(gaps.len(), 3, "{gaps:?}");
        // Failed opens wait 1 s, then 2 s; a greeted connection waits 1 s again, not 4 s.
        let margin = Duration::from_millis(500);
        assert!(gaps[0] + margin < gaps[1], "{gaps:?}");
        assert!(gaps[2] + margin < gaps[1], "{gaps:?}");
    }
}
