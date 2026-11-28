//! The daemon client: MCP over WebSocket, and the small state a phone screen redraws from.
//!
//! The browser never runs the engine. It asks the daemon on this computer for a snapshot
//! (`core_session_view`), for what the person is being asked (`core_inbox_show`), and answers
//! with `core_inbox_answer`; all the rules (Clean room, consent, approvals) stay on the daemon.
//!
//! Nothing here blocks: [`Client::poll`] takes messages the transport has received and starts
//! the next request when the last one has answered, so an egui frame never waits on the network.

use serde::Deserialize;
use serde_json::{Value, json};

/// How often a screen asks for a fresh snapshot while the previous answer is in.
pub const POLL_SECS: f64 = 1.5;
/// A request that hasn't answered by then is given up on; the screen says so instead of waiting.
pub const TIMEOUT_SECS: f64 = 25.0;
/// How long "Answered: …" stays up.
pub const NOTE_SECS: f64 = 5.0;

/// Where a connection is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Open,
    Closed(String),
}

/// What a transport gives the client. One message is one JSON-RPC message.
pub trait Transport {
    fn send(&mut self, text: &str) -> Result<(), String>;
    fn drain(&mut self) -> Vec<String>;
    fn status(&self) -> Status;
}

// ---------------------------------------------------------------------------------------------
// The snapshot mirrors. Only fields the screens draw; every one defaults, so a newer daemon that
// adds or drops a field never breaks the page.

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Target {
    pub target_id: String,
    pub name: String,
    pub kind: String,
    pub description: String,
    pub bytes: u64,
    pub path: String,
    pub raw: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct EvidenceLine {
    pub id: String,
    pub operation: String,
    pub summary: String,
    pub confidence: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FindingLine {
    pub id: String,
    pub statement: String,
    pub confidence: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UnknownLine {
    pub id: String,
    pub question: String,
    pub domain: String,
    pub severity: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ProjectLine {
    pub name: String,
    pub path: String,
}

/// `core_session_view`: everything the main screen draws.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct View {
    pub targets: Vec<Target>,
    pub active: Option<String>,
    pub clean_room: bool,
    pub evidence_records: u64,
    pub evidence_not_loaded: u64,
    pub ledger: Vec<EvidenceLine>,
    pub unknowns: u64,
    pub unknown_list: Vec<UnknownLine>,
    pub findings: Vec<FindingLine>,
    pub project: Option<ProjectLine>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Request {
    pub id: String,
    /// `question` or `approval`.
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub choices: Vec<String>,
    pub allow_text: bool,
    pub action: Option<String>,
}

impl Request {
    pub fn is_approval(&self) -> bool {
        self.kind == "approval"
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ActivityLine {
    pub at: String,
    pub line: String,
}

/// `core_inbox_show`: the cards, and what the running work is doing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Inbox {
    pub inbox: String,
    pub pending: Vec<Request>,
    pub pending_count: u64,
    pub activity: Vec<ActivityLine>,
}

/// The person's answer to a card.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub choice: Option<String>,
    pub text: Option<String>,
    pub allow: Option<bool>,
    pub always: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RemoteError {
    pub message: String,
    pub remediation: String,
    pub code: String,
}

impl RemoteError {
    pub fn one_line(&self) -> String {
        match (self.message.is_empty(), self.remediation.is_empty()) {
            (true, _) => "The daemon couldn't answer.".to_string(),
            (false, true) => self.message.clone(),
            (false, false) => format!("{} {}", self.message, self.remediation),
        }
    }
}

/// A pending request: which JSON-RPC id answers it, and when it was sent.
#[derive(Debug, Clone, Copy)]
struct Sent {
    id: u64,
    at: f64,
}

struct Answering {
    request: Sent,
    card: String,
}

/// One connection to the daemon.
pub struct Client {
    transport: Box<dyn Transport>,
    pub url: String,
    pub status: Status,
    next_id: u64,
    init: Option<Sent>,
    initialized: bool,
    view: Option<Sent>,
    inbox: Option<Sent>,
    answering: Option<Answering>,
    pub view_data: Option<View>,
    pub inbox_data: Option<Inbox>,
    pub view_error: Option<RemoteError>,
    pub inbox_error: Option<RemoteError>,
    pub note: Option<(String, f64)>,
    next_poll: f64,
}

impl Client {
    pub fn new(url: impl Into<String>, transport: Box<dyn Transport>) -> Self {
        Client {
            transport,
            url: url.into(),
            status: Status::Connecting,
            next_id: 1,
            init: None,
            initialized: false,
            view: None,
            inbox: None,
            answering: None,
            view_data: None,
            inbox_data: None,
            view_error: None,
            inbox_error: None,
            note: None,
            next_poll: 0.0,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.initialized && self.status == Status::Open
    }

    /// Whether a click on this card is already on its way.
    pub fn answering(&self, card: &str) -> bool {
        self.answering.as_ref().is_some_and(|a| a.card == card)
    }

    /// The last answer's line, if it is still worth showing.
    pub fn recent_note(&self, now: f64) -> Option<&str> {
        self.note.as_ref().filter(|(_, at)| now - at < NOTE_SECS).map(|(text, _)| text.as_str())
    }

    /// Send the person's answer to one card. The card leaves the list on the next refresh.
    pub fn answer(&mut self, card: &Request, answer: &Answer, now: f64) {
        if self.answering.is_some() || !self.is_ready() {
            return;
        }
        let mut params = json!({ "id": card.id });
        if let Some(choice) = &answer.choice {
            params["choice"] = json!(choice);
        }
        if let Some(text) = &answer.text {
            params["text"] = json!(text);
        }
        if let Some(allow) = answer.allow {
            params["allow"] = json!(allow);
        }
        if answer.always {
            params["always"] = json!(true);
        }
        if let Ok(id) = self.request("core_inbox_answer", params) {
            self.answering = Some(Answering { request: Sent { id, at: now }, card: card.id.clone() });
        }
    }

    /// Take in what the socket has, then ask for what the screens need.
    pub fn poll(&mut self, now: f64) {
        self.status = self.transport.status();
        for text in self.transport.drain() {
            self.receive(&text, now);
        }
        // The handshake, once the socket is actually open (sending while CONNECTING throws).
        if self.status == Status::Open && !self.initialized && self.init.is_none() {
            match self.send_request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "craft-anything-web", "version": env!("CARGO_PKG_VERSION") },
                }),
            ) {
                Ok(id) => self.init = Some(Sent { id, at: now }),
                Err(e) => self.status = Status::Closed(e),
            }
        }
        self.drop_timed_out(now);
        if !self.is_ready() || now < self.next_poll {
            return;
        }
        // A waiting question holds the engine's session, so a snapshot asked for now would sit
        // on the same lock until the person answers. Ask for it once the inbox is clear.
        let waiting = self.inbox_data.as_ref().map(|i| i.pending_count).unwrap_or(0);
        if waiting == 0
            && self.view.is_none()
            && let Ok(id) = self.request("core_session_view", json!({}))
        {
            self.view = Some(Sent { id, at: now });
        }
        if self.inbox.is_none()
            && let Ok(id) = self.request("core_inbox_show", json!({}))
        {
            self.inbox = Some(Sent { id, at: now });
        }
        self.next_poll = now + POLL_SECS;
    }

    /// Forget a request that never answered, so one bad call doesn't stop the screen refreshing.
    fn drop_timed_out(&mut self, now: f64) {
        let timed_out = |sent: &Option<Sent>| sent.is_some_and(|s| now - s.at > TIMEOUT_SECS);
        if timed_out(&self.init) {
            self.init = None;
        }
        if timed_out(&self.view) {
            self.view = None;
            self.view_error = Some(RemoteError { message: "The daemon didn't answer the session request.".into(), ..Default::default() });
        }
        if timed_out(&self.inbox) {
            self.inbox = None;
            self.inbox_error = Some(RemoteError { message: "The daemon didn't answer the questions request.".into(), ..Default::default() });
        }
        if self.answering.as_ref().is_some_and(|a| now - a.request.at > TIMEOUT_SECS) {
            self.answering = None;
            self.note = Some(("The daemon didn't answer; the card is still here.".to_string(), now));
        }
    }

    fn receive(&mut self, text: &str, now: f64) {
        let Ok(message) = serde_json::from_str::<Value>(text) else { return };
        // A notification (progress, tools/list_changed) has no id; nothing on this screen uses it.
        let Some(id) = message.get("id").and_then(Value::as_u64) else { return };
        if message.get("method").is_some() {
            return;
        }
        let reply = message.get("result").cloned();
        let error = message.get("error");
        if self.init.is_some_and(|s| s.id == id) {
            self.init = None;
            if let Some(error) = error {
                self.status = Status::Closed(json_error(error));
                return;
            }
            if reply.is_some() {
                self.initialized = true;
                self.next_poll = now;
                let _ = self.transport.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string());
            }
            return;
        }
        if self.view.is_some_and(|s| s.id == id) {
            self.view = None;
            match tool_value(reply, error).and_then(|value| {
                serde_json::from_value::<View>(value)
                    .map_err(|e| RemoteError { message: format!("The session snapshot didn't fit this page: {e}"), ..Default::default() })
            }) {
                Ok(view) => {
                    self.view_data = Some(view);
                    self.view_error = None;
                }
                Err(e) => self.view_error = Some(e),
            }
            return;
        }
        if self.inbox.is_some_and(|s| s.id == id) {
            self.inbox = None;
            match tool_value(reply, error).and_then(|value| {
                serde_json::from_value::<Inbox>(value)
                    .map_err(|e| RemoteError { message: format!("The questions didn't fit this page: {e}"), ..Default::default() })
            }) {
                Ok(inbox) => {
                    self.inbox_data = Some(inbox);
                    self.inbox_error = None;
                }
                Err(e) => self.inbox_error = Some(e),
            }
            self.next_poll = now;
            return;
        }
        if let Some(round) = self.answering.as_ref().filter(|a| a.request.id == id) {
            let card = round.card.clone();
            self.answering = None;
            match tool_value(reply, error) {
                Ok(value) => {
                    let shown = value.get("shown").and_then(Value::as_str).unwrap_or("Answered");
                    self.note = Some((format!("Answered: {shown}"), now));
                }
                Err(e) => self.note = Some((e.one_line(), now)),
            }
            // The card is gone now: take it off the list at once, and read the list again.
            if let Some(inbox) = self.inbox_data.as_mut() {
                inbox.pending.retain(|r| r.id != card);
                inbox.pending_count = inbox.pending.len() as u64;
            }
            self.next_poll = now;
        }
    }

    fn request(&mut self, tool: &str, arguments: Value) -> Result<u64, String> {
        self.send_request("tools/call", json!({ "name": tool, "arguments": arguments }))
    }

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.transport.send(&message.to_string())?;
        Ok(id)
    }
}

fn json_error(error: &Value) -> String {
    error.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| "The daemon refused the call.".to_string())
}

/// The JSON a tool answered with, or the plain error it refused with.
pub fn tool_value(reply: Option<Value>, error: Option<&Value>) -> Result<Value, RemoteError> {
    if let Some(error) = error {
        return Err(RemoteError { message: json_error(error), ..Default::default() });
    }
    let Some(result) = reply else {
        return Err(RemoteError { message: "The daemon sent no result.".into(), ..Default::default() });
    };
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let text = result.get("content").and_then(Value::as_array).and_then(|c| c.first()).and_then(|c| c.get("text")).and_then(Value::as_str).unwrap_or("");
        let parsed = serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
        let e = parsed.get("error").cloned().unwrap_or(Value::Null);
        return Err(RemoteError {
            message: e.get("message").and_then(Value::as_str).unwrap_or("The daemon refused the call.").to_string(),
            remediation: e.get("remediation").and_then(Value::as_str).unwrap_or_default().to_string(),
            code: e.get("code").and_then(Value::as_str).unwrap_or_default().to_string(),
        });
    }
    // ToolOutput::Value is sent as `{"result": …}` inside structuredContent.
    result
        .get("structuredContent")
        .and_then(|s| s.get("result"))
        .cloned()
        .ok_or_else(|| RemoteError { message: "The daemon answered with something this page doesn't understand.".into(), ..Default::default() })
}

/// Decode a tool's value into one of the snapshot types, or the error to show.
pub fn tool_as<T: for<'de> Deserialize<'de>>(reply: Option<Value>, error: Option<&Value>) -> Result<T, RemoteError> {
    let value = tool_value(reply, error)?;
    serde_json::from_value(value).map_err(|e| RemoteError { message: format!("The daemon's answer didn't fit this page: {e}"), ..Default::default() })
}
