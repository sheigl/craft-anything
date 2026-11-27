//! AI backends, the agent loop and crews.
//!
//! The UI talks to this crate only through [`AiHub`] and [`Conversation`]: start a conversation,
//! send a message, then poll [`AgentEvent`]s every frame. All network and subprocess work happens
//! on background threads; nothing here ever blocks the caller (except the explicitly blocking
//! helpers `test_backend`, `list_models` and `check_reachability`, which the UI runs on a worker).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod agent;
pub mod cli_agents;
pub mod config;
pub mod context;
pub mod detect;
mod failure;
pub use craft_anything_engine::failure_log;
pub mod http;
pub mod model;
pub mod model_tools;
pub mod openai;
mod pace;
pub mod prompt;
pub mod rebuild;
pub mod window;

pub use agent::FULL_TOOLS_BUDGET;
pub use cli_agents::models::{AgentModel, ModelContext};
pub use config::{AiConfig, BackendEntry, BackendOptions, ToolList};
pub use failure::{FailureKind, TurnFailure};
pub use model::Effort;

use crate::agent::{ApiConversation, EngineHost, LoopConfig, ModelSlot};
use crate::model::{ChatModel, Msg, Stop, TurnRequest};
use craft_anything_engine::{CancelToken, Engine, Settings};
use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::sync::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long adding a server by its address waits to reach it.
pub const SERVER_CONNECT_WAIT: Duration = Duration::from_secs(15);
/// How long adding a server by its address waits for its models once it's reached: one still
/// starting, or loading a model before it answers, took longer than the 10 seconds it had (#1429).
pub const SERVER_ANSWER_WAIT: Duration = Duration::from_secs(60);
/// The chat models a server listed when [`AiHub::add_server`] refused to guess between them
/// (#1434): empty for any other error.
pub fn models_to_choose(e: &ToolError) -> Vec<String> {
    e.details
        .as_ref()
        .and_then(|d| d.get("choose_model"))
        .and_then(serde_json::Value::as_array)
        .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Kinds of backend. See `plan/05-ai-backends.md`.
///
/// This build reaches models on this computer only: there is no hosted provider, and no backend
/// kind that takes an API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// Ollama, LM Studio, llama.cpp, vLLM… (OpenAI-compatible HTTP).
    OpenaiCompatible,
    /// OpenCode run as a subprocess with our MCP server.
    AgentCli,
}

impl BackendKind {
    pub fn title(self) -> &'static str {
        match self {
            BackendKind::OpenaiCompatible => "Local / OpenAI-compatible server",
            BackendKind::AgentCli => "Agent app (command line)",
        }
    }

    /// Models offered in a dropdown before a live list is fetched.
    pub fn suggested_models(self) -> &'static [&'static str] {
        match self {
            BackendKind::OpenaiCompatible => &[],
            BackendKind::AgentCli => &["opencode"],
        }
    }

    /// A coding agent run as a program, rather than an HTTP API.
    pub fn is_harness(self) -> bool {
        match self {
            BackendKind::AgentCli => true,
            BackendKind::OpenaiCompatible => false,
        }
    }
}

/// One configured backend (stored in `settings.ai`). A backend has no secret: it is a local
/// server's address, or an agent program on this computer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendConfig {
    /// User-chosen name, unique: "Local Llama", "OpenCode".
    pub name: String,
    pub kind: BackendKind,
    /// Model id (API backends) or agent id (`opencode`).
    pub model: String,
    /// Base URL for API backends (defaults per kind).
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// An API backend's own limit on a streamed answer, its `timeout_secs`; none uses the defaults
/// ([`http::stream_agent`]). A slow local model can need hours for a long answer (#1096); 0 is not a
/// limit anyone means.
fn stream_limit(options: &BackendOptions) -> Option<std::time::Duration> {
    options.timeout_secs.filter(|s| *s > 0).map(std::time::Duration::from_secs)
}

/// An OpenAI-compatible client for a server on this network.
fn compatible_client(name: &str, base: &str, key: Option<String>, model: &str) -> openai::OpenAi {
    openai::OpenAi::compatible(name, base, key, model)
}

/// Run a blocking request on a helper thread and wait for its answer, giving up as soon as `cancel`
/// is set. A request given up on ends by itself when its own time limits run out.
fn until_cancelled<T: Send + 'static>(cancel: &CancelToken, ask: impl FnOnce() -> Result<T, ToolError> + Send + 'static) -> Result<T, ToolError> {
    let (send, answer) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("ask-server".into())
        .spawn(move || {
            let _ = send.send(ask());
        })
        .map_err(|e| ToolError::internal(format!("Couldn't start asking the server: {e}")))?;
    loop {
        cancel.check()?;
        match answer.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(ToolError::internal("Asking the server stopped without an answer.")),
        }
    }
}

/// A server on this computer or its network (Ollama, LM Studio, llama.cpp, vLLM): it costs nothing
/// and gets the small context budget, and Auto trims its builder's tools by its window.
pub fn runs_here(c: &BackendConfig) -> bool {
    c.kind == BackendKind::OpenaiCompatible && c.base_url.as_deref().filter(|b| !b.trim().is_empty()).is_none_or(detect::on_this_network)
}

/// The reasoning levels an OpenAI-compatible server takes, which local servers follow.
pub const OPENAI_EFFORTS: [Effort; 6] = [Effort::None, Effort::Minimal, Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh];

/// The effort levels an AI can be set to (Settings → AI): OpenAI's levels for a local server,
/// none for an agent app, which thinks at its own level.
pub fn effort_levels(config: &BackendConfig) -> &'static [Effort] {
    match config.kind {
        BackendKind::OpenaiCompatible => &OPENAI_EFFORTS,
        BackendKind::AgentCli => &[],
    }
}

/// The effort an AI thinks at: for an OpenAI-style API, the chosen level, since not every model
/// there takes one, so nothing is sent until it's chosen. `None` when no level is sent.
pub fn effort_in_use(config: &BackendConfig, options: Option<&BackendOptions>) -> Option<Effort> {
    let chosen = options.and_then(|o| o.effort);
    match effort_levels(config) {
        [] => None,
        levels if levels == Effort::ALL => Some(prompt::choose_effort(chosen)),
        levels => chosen.filter(|e| levels.contains(e)),
    }
}

/// The model an AI uses, when it can be chosen (Settings → AI, #123): an API's own, or the one
/// a coding agent is asked for. `None` for an agent app that picks its own.
pub fn model_in_use(config: &BackendConfig, options: Option<&BackendOptions>) -> Option<String> {
    match config.kind {
        BackendKind::AgentCli if cli_agents::adapter_for(&config.model).has_model_catalog() => {
            Some(options.and_then(|o| o.cli_model.clone()).unwrap_or_else(|| format!("{} default", cli_agents::display_for(&config.model))))
        }
        BackendKind::AgentCli => cli_agents::adapter_for(&config.model).model_in_use(options),
        _ => Some(config.model.clone()),
    }
}

/// The variable that moves an agent app's own folder (its sign-in, settings and sessions), when
/// it has one: Claude Code's `CLAUDE_CONFIG_DIR`. `None` for the others, which
/// [`BackendOptions::config_dir`] doesn't apply to.
pub fn folder_var(config: &BackendConfig) -> Option<&'static str> {
    (config.kind == BackendKind::AgentCli).then(|| cli_agents::adapter_for(&config.model).folder_var()).flatten()
}

/// The backend that builds when none is named: the Builder role's choice while it's on, else an
/// agent app, else an API backend. The same rule as [`AiConfig::backend_for`] for
/// [`Role::Builder`], for a client that holds only the list (the app decides "can it build?"
/// with it, so its warning and Start never disagree).
pub fn default_builder<'a>(backends: &'a [BackendConfig], chosen: Option<&str>) -> Option<&'a BackendConfig> {
    let on = || backends.iter().filter(|b| b.enabled);
    chosen
        .and_then(|n| on().find(|b| b.name == n))
        .or_else(|| on().find(|b| b.kind == BackendKind::AgentCli))
        .or_else(|| on().find(|b| b.kind != BackendKind::AgentCli))
}

/// Whether `name` is a saved AI that is switched on. One saved but switched off is not set up:
/// it's offered again when found, so it can be turned on (#423).
pub fn is_on(backends: &[BackendConfig], name: &str) -> bool {
    backends.iter().any(|b| b.enabled && b.name == name)
}

/// The found AIs that aren't already set up and on.
pub fn leave_out_set_up(found: Vec<Detected>, backends: &[BackendConfig]) -> Vec<Detected> {
    found.into_iter().filter(|d| !is_on(backends, &d.suggestion.name)).collect()
}

/// What a backend does in a crew.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Lead,
    Worker,
    Reviewer,
    Builder,
    /// Takes the original game's files out after the study, in Deep mode (only when chosen).
    Extractor,
}

/// Something that was found on this machine and can be added with one click.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Detected {
    pub suggestion: BackendConfig,
    /// Plain words: "Found Ollama running with 3 models".
    pub reason: String,
}

/// Events the UI renders, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Streaming text from the assistant (append to the current message).
    TextDelta {
        text: String,
    },
    /// A short note on what it's doing ("Looking at the functions that mention 'percent'…").
    Status {
        text: String,
    },
    /// A line a program printed outside the conversation (its stderr), for logs: never part of
    /// the answer.
    Output {
        text: String,
    },
    ToolStarted {
        call_id: String,
        tool: String,
        input: serde_json::Value,
    },
    ToolFinished {
        call_id: String,
        tool: String,
        ok: bool,
        summary: String,
        evidence_id: Option<String>,
    },
    /// The agent wants to run a tool that needs the user's OK. Answer with [`Conversation::answer_consent`].
    ConsentNeeded {
        call_id: String,
        tool: String,
        title: String,
        explanation: String,
    },
    /// One assistant turn finished.
    TurnDone {
        backend: String,
        /// Every prompt token, cached ones included, as agent apps report them.
        input_tokens: u64,
        output_tokens: u64,
        /// The backend didn't report token counts attributable to this turn.
        #[serde(default)]
        tokens_unknown: bool,
    },
    Error {
        message: String,
        remediation: Option<String>,
        /// A log with everything known about the failure, to open and inspect.
        log: Option<std::path::PathBuf>,
    },
}

/// A chat with the agent about the current session.
pub trait Conversation: Send {
    fn send(&mut self, text: &str);
    /// Retry an interrupted turn. Stateless adapters resend `text`; a conversation that keeps
    /// its own history can continue it without appending the user's message again.
    fn retry(&mut self, text: &str) {
        let prompt = if self.session_id().is_some() { failure::CONTINUE_TURN } else { text };
        self.send(prompt);
    }
    /// Why the last turn failed, supplied by its protocol or process boundary. An unknown
    /// failure is never retried automatically. Cleared when the next turn starts.
    fn last_failure(&self) -> Option<TurnFailure> {
        None
    }
    /// A saved session to continue later, for agents that have one (agent CLIs).
    fn session_id(&self) -> Option<String> {
        None
    }
    /// The saved session the last message was to continue isn't on this computer (the project
    /// was started on another one, or in another folder): that message did nothing, and the next
    /// one starts a new session, which knows nothing of the old.
    fn session_lost(&self) -> bool {
        false
    }
    /// Drain new events (non-blocking).
    fn poll(&mut self) -> Vec<AgentEvent>;
    fn answer_consent(&mut self, call_id: &str, allow: bool);
    /// Refuse a tool without asking anyone: the model is told `why`, not that the person said no.
    fn refuse_consent(&mut self, call_id: &str, why: &str) {
        let _ = why;
        self.answer_consent(call_id, false);
    }
    fn stop(&mut self);
    fn is_busy(&self) -> bool;
}

/// A conversation tagged with its backend's name (compare mode).
pub type Labeled = (String, Box<dyn Conversation>);

/// Result of a backend test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestReport {
    pub backend: String,
    pub model: String,
    pub latency_ms: u64,
    pub reply: String,
    /// Only the coding agent's `--version` ran (`reply` is its first line): it's installed, but
    /// whether it's signed in, has a model and quota shows only when it gets a message (#48).
    #[serde(default)]
    pub version_only: bool,
    /// The coding agent's program that ran, which `reply` is the answer of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// The saved program that couldn't be used, when `program` ran in its place (#721: an update
    /// moved it), so a passing test doesn't hide a setting that's out of date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_program_replaced: Option<String>,
}

/// Text kept in the journal for a user message (bounded).
pub(crate) fn journal_text(t: &str) -> String {
    t.chars().take(4000).collect()
}

/// The tools this layer adds to the engine's (rebuild control), for
/// [`craft_anything_engine::Engine::shared`].
pub fn tools() -> Vec<craft_anything_engine::ToolSpec> {
    let mut v = rebuild::tools::specs();
    v.extend(model_tools::specs());
    v
}

/// Entry point for the UI and CLI.
pub struct AiHub {
    pub engine: Arc<Engine>,
    settings_path: Option<PathBuf>,
    /// Serializes backend configuration changes, so a save can't land after a remove deleted the
    /// backend. Held across a settings save, so a waiter is a job, not a stuck lock.
    backend_edits: Mutex<()>,
}

impl AiHub {
    pub fn new(engine: Arc<Engine>) -> Self {
        AiHub { engine, settings_path: None, backend_edits: Mutex::new(()) }
    }

    /// A hub with an explicit settings file (tests, portable installs).
    pub fn with_stores(engine: Arc<Engine>, settings_path: PathBuf) -> Self {
        AiHub { engine, settings_path: Some(settings_path), backend_edits: Mutex::new(()) }
    }

    /// This hub with an engine of its own for one run (see [`Engine::for_a_run`]). While the
    /// session is busy it starts from the saved settings. It stays in `deep` (Deep mode or Clean
    /// room) whatever the app changes to meanwhile.
    pub(crate) fn for_a_run(&self, deep: bool) -> Self {
        let busy = || {
            let config_dir = self.settings_path.as_deref().and_then(std::path::Path::parent).map(std::path::Path::to_path_buf);
            craft_anything_engine::Session::for_a_run_from(Settings::load_from(&self.settings_path()), config_dir, Some(deep))
        };
        let engine = self.engine.for_a_run(busy);
        engine.session().deep_for_run = Some(deep);
        AiHub { engine, settings_path: self.settings_path.clone(), backend_edits: Mutex::new(()) }
    }

    fn settings_path(&self) -> PathBuf {
        self.settings_path.clone().unwrap_or_else(Settings::path)
    }

    /// Where a failed model turn writes its log: `logs/` beside the settings file, as an agent
    /// CLI's failures do (see [`failure_log`]).
    fn failure_logs(&self) -> Option<PathBuf> {
        self.settings_path().parent().map(failure_log::dir_in)
    }

    /// The current AI configuration. Never blocks on a running tool: if the session is busy the
    /// saved settings file is read instead.
    pub fn config(&self) -> AiConfig {
        match self.engine.try_session() {
            Some(s) => AiConfig::from_settings(&s.settings),
            None => AiConfig::from_settings(&Settings::load_from(&self.settings_path())),
        }
    }

    /// The configuration to change and save back. An [ai] section that can't be read is an error
    /// here, never the empty default, so a change can't save over it (#261).
    fn config_to_change(&self) -> Result<AiConfig, ToolError> {
        match self.engine.try_session() {
            Some(s) => AiConfig::from_table(&s.settings.ai),
            None => AiConfig::from_table(&Settings::load_from(&self.settings_path()).ai),
        }
    }

    /// Save the AI configuration into the settings file, then the session: a save that fails
    /// changes nothing, so the app never shows a backend or role that isn't saved.
    pub fn save_config(&self, cfg: &AiConfig) -> Result<(), ToolError> {
        let table = cfg.to_table()?;
        let mut s = self.engine.session();
        let mut next = s.settings.clone();
        next.ai = table;
        next.save_to(&self.settings_path())?;
        s.settings = next;
        Ok(())
    }

    /// Configured backends.
    pub fn backends(&self) -> Vec<BackendConfig> {
        self.config().backends.into_iter().map(|b| b.config).collect()
    }

    /// Look for local model servers and agent CLIs (runs quickly; network probes are bounded).
    /// Things already configured (by name) are left out.
    pub fn detect(&self) -> Vec<Detected> {
        leave_out_set_up(detect::detect_all(), &self.backends())
    }

    /// The backend the person chose for `role` in Settings → AI, while it's still enabled.
    pub fn chosen(&self, role: Role) -> Option<String> {
        let cfg = self.config();
        cfg.roles.get(config::role_key(role)).filter(|n| cfg.get(n).is_some_and(|b| b.config.enabled)).cloned()
    }

    /// Choose the backend for `role`; `None` goes back to its default (the builder: an agent app,
    /// else any AI backend; the extractor: none).
    pub fn set_role(&self, role: Role, name: Option<&str>) -> Result<(), ToolError> {
        let mut cfg = self.config_to_change()?;
        let role = config::role_key(role).to_string();
        match name {
            Some(n) if cfg.get(n).is_none() => {
                return Err(
                    ToolError::invalid(format!("No AI backend named {n:?}")).with_remediation("See `craft-anything-cli ai list`, or add one in Settings → AI.")
                );
            }
            Some(n) => {
                cfg.roles.insert(role, n.to_string());
            }
            None => {
                cfg.roles.remove(&role);
            }
        }
        self.save_config(&cfg)
    }

    /// Add (or replace) a backend.
    pub fn add_backend(&self, cfg: BackendConfig) -> Result<(), ToolError> {
        self.add_backend_with(BackendEntry { config: cfg, options: BackendOptions::default() })
    }

    /// Add an OpenAI-compatible server by its address: Ollama, LM Studio, llama.cpp or vLLM on this
    /// computer or its network. It's added only when it answers with its models; without a model, a
    /// chat model it says is loaded (`/api/ps`) is used, else the only one it lists that can chat;
    /// when it lists several, the person chooses ([`models_to_choose`] reads them from the error).
    /// Returns the model.
    pub fn add_server(&self, name: &str, address: &str, model: Option<&str>) -> Result<String, ToolError> {
        self.add_server_within(name, address, model, SERVER_ANSWER_WAIT, &CancelToken::default())
    }

    /// [`AiHub::add_server`], given up as soon as `cancel` is set, even while the server is still
    /// being asked for its models: a person can stop waiting for one that is slow to answer (#1429).
    pub fn add_server_until(&self, name: &str, address: &str, model: Option<&str>, cancel: &CancelToken) -> Result<String, ToolError> {
        self.add_server_within(name, address, model, SERVER_ANSWER_WAIT, cancel)
    }

    /// [`AiHub::add_server`], waiting `wait` for the server to list its models once reached.
    fn add_server_within(&self, name: &str, address: &str, model: Option<&str>, wait: Duration, cancel: &CancelToken) -> Result<String, ToolError> {
        let name = name.trim();
        let address = address.trim().trim_end_matches('/');
        if name.is_empty() {
            return Err(ToolError::invalid("A backend needs a name."));
        }
        if !(address.starts_with("http://") || address.starts_with("https://")) {
            return Err(ToolError::invalid(format!("{address:?} isn't a web address."))
                .with_remediation("Give the server's address, like http://192.168.1.20:11434/v1."));
        }
        // This build reaches a model server you run yourself. A hosted service's address is refused
        // here, so it can never be saved and tried later.
        if !detect::on_this_network(address) {
            return Err(ToolError::invalid(format!("{address} is not a server on this computer or its network."))
                .with_remediation("This build uses a model server you run yourself: Ollama, LM Studio, llama.cpp or vLLM."));
        }
        let (asked_name, asked_address) = (name.to_string(), address.to_string());
        let listed =
            until_cancelled(cancel, move || openai::OpenAi::compatible(&asked_name, &asked_address, None, "").list_models_within(SERVER_CONNECT_WAIT, wait));
        let models = listed.map_err(|e| {
            if e.code == ErrorCode::Cancelled || http::interrupted(&e) {
                return e;
            }
            // A server that took the request has the right address: it may still be starting, or
            // loading a model before it answers (#1429).
            if http::was_reached(&e) {
                let secs = wait.as_secs();
                return e.with_remediation(format!(
                    "The server was reached but didn't list its models within {secs} seconds. It may still be starting or loading a model: \
                     wait until it's ready, then add it again."
                ));
            }
            e.with_remediation("Check the address (it usually ends in /v1) and that the server is running and can be reached from this computer.")
        })?;
        // With no model named, one the server has loaded comes first: its `/models` may be a
        // download catalogue, and the first entry there may start a download and unload the
        // model in use (#1434).
        cancel.check()?;
        let loaded = || detect::chat_model(&openai::OpenAi::compatible(name, address, None, "").loaded_models(Duration::from_secs(5)));
        // Several chat models and none known to be loaded: which one is in use can't be told, and
        // the first may be one the server would download (#1434). The person picks; the list
        // goes in `details.choose_model` for the form to offer.
        let several = || {
            let chats = detect::chat_models(&models);
            if chats.len() < 2 {
                return Ok(None);
            }
            let some = chats.iter().take(5).map(String::as_str).collect::<Vec<_>>().join(", ");
            let more = if chats.len() > 5 { ", …" } else { "" };
            Err(ToolError::new(ErrorCode::BadInput, format!("{address} lists {} chat models and doesn't say which one is loaded.", chats.len()))
                .with_remediation(format!(
                    "Choose the model to use ({some}{more}), then add it again: asking for one the server hasn't got may start a download."
                ))
                .with_details(serde_json::json!({ "choose_model": chats })))
        };
        let model = match model.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => loaded().map_or_else(several, |m| Ok(Some(m)))?.or_else(|| detect::chat_model(&models)).ok_or_else(|| {
                let reason = if models.is_empty() { "has no models yet" } else { "doesn't list a model that can chat" };
                ToolError::new(ErrorCode::NotFound, format!("{address} {reason}."))
                    .with_remediation("Load a chat model on the server first, or enter the name of a chat model you know is available.")
            })?,
        };
        let config = BackendConfig {
            name: name.to_string(),
            kind: BackendKind::OpenaiCompatible,
            model: model.clone(),
            base_url: Some(address.to_string()),
            enabled: true,
        };
        self.add_backend(config)?;
        Ok(model)
    }

    /// Like [`AiHub::add_backend`], with options.
    pub fn add_backend_with(&self, entry: BackendEntry) -> Result<(), ToolError> {
        self.add_backend_with_until(entry, &CancelToken::default())
    }

    /// [`AiHub::add_backend_with`], given up as soon as `cancel` is set.
    pub fn add_backend_with_until(&self, entry: BackendEntry, cancel: &CancelToken) -> Result<(), ToolError> {
        cancel.check()?;
        if entry.config.name.trim().is_empty() {
            return Err(ToolError::invalid("A backend needs a name."));
        }
        // A server address outside this computer and its network is a hosted service: refuse it
        // before anything is saved, so it can't be reached later.
        if entry.config.kind == BackendKind::OpenaiCompatible
            && let Some(base) = entry.config.base_url.as_deref().map(str::trim).filter(|b| !b.is_empty())
            && !detect::on_this_network(base)
        {
            return Err(ToolError::invalid(format!("{} points at {base}, which is not a server on this computer or its network.", entry.config.name))
                .with_remediation("This build uses a model server you run yourself: Ollama, LM Studio, llama.cpp or vLLM."));
        }
        let mut cfg = self.config_to_change()?;
        cancel.check()?;
        cfg.upsert(entry);
        self.save_config(&cfg)
    }

    /// Turn a backend on or off; it keeps its settings. Returns false when there was no
    /// such backend.
    pub fn set_enabled(&self, name: &str, on: bool) -> Result<bool, ToolError> {
        let mut cfg = self.config_to_change()?;
        let Some(b) = cfg.backends.iter_mut().find(|b| b.config.name == name) else { return Ok(false) };
        b.config.enabled = on;
        self.save_config(&cfg)?;
        Ok(true)
    }

    /// The program an agent app runs (`None` or empty: found by its usual name, on PATH and in the
    /// usual install folders). Returns false when there was no such backend.
    pub fn set_command(&self, name: &str, command: Option<&str>) -> Result<bool, ToolError> {
        let command = command.map(str::trim).filter(|c| !c.is_empty());
        let mut cfg = self.config_to_change()?;
        let Some(b) = cfg.backends.iter_mut().find(|b| b.config.name == name) else { return Ok(false) };
        // A folder can't be started, and on a Mac an app is one (#467: the file picker returned
        // an `.app`).
        if let Some(c) = command
            && std::path::Path::new(c).is_dir()
        {
            return Err(ToolError::invalid(format!("{c} is a folder, so it can't be the agent's program. On a Mac an app is a folder."))
                .with_remediation("Pick the agent's command-line program instead, such as `opencode`, or clear the program to use the usual one."));
        }
        b.options.command = command.map(str::to_string);
        self.save_config(&cfg)?;
        Ok(true)
    }

    /// The folder an agent app keeps its settings and sessions in ([`folder_var`]) (`None` or
    /// empty: its usual one). A full path or one under `~/`. Returns false when there was no such
    /// backend.
    pub fn set_config_dir(&self, name: &str, dir: Option<&str>) -> Result<bool, ToolError> {
        let dir = dir.map(str::trim).filter(|d| !d.is_empty());
        let mut cfg = self.config_to_change()?;
        let Some(b) = cfg.backends.iter_mut().find(|b| b.config.name == name) else { return Ok(false) };
        if let Some(d) = dir {
            if folder_var(&b.config).is_none() {
                return Err(ToolError::invalid(format!("{name} doesn't keep a folder of its own.")));
            }
            // A relative folder would move with whatever folder the agent is started in.
            let full = d == "~" || d.starts_with("~/") || std::path::Path::new(d).is_absolute();
            if !full {
                return Err(ToolError::invalid(format!("{d:?} isn't a full path."))
                    .with_remediation("Give the whole path, or one starting with ~/ for the home folder."));
            }
        }
        b.options.config_dir = dir.map(str::to_string);
        self.save_config(&cfg)?;
        Ok(true)
    }

    /// Each backend's options (an agent app's program and model…), by name.
    pub fn options(&self) -> std::collections::BTreeMap<String, BackendOptions> {
        self.config().backends.into_iter().map(|b| (b.config.name, b.options)).collect()
    }

    /// For each agent app whose saved program can't be used (an update moved it,
    /// #721), the program that runs in its place. It looks at the disk and PATH: call it on a worker.
    pub fn replaced_programs(&self) -> std::collections::BTreeMap<String, String> {
        self.config()
            .backends
            .into_iter()
            .filter(|b| b.config.kind == BackendKind::AgentCli)
            .filter_map(|b| {
                let program = cli_agents::program_of(&b.config, &b.options).ok()?;
                cli_agents::replaced_program(&b.options, &program)?;
                Some((b.config.name, program))
            })
            .collect()
    }

    /// The model a backend uses: an API's model, or the one its agent is asked for. Returns
    /// false when there was no such backend.
    pub fn set_model(&self, name: &str, model: &str) -> Result<bool, ToolError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(ToolError::invalid("Name a model."));
        }
        if self.config().get(name).is_some_and(|e| e.config.kind == BackendKind::AgentCli && cli_agents::adapter_for(&e.config.model).has_model_catalog()) {
            return self.set_agent_model(name, Some(model), None);
        }
        let mut cfg = self.config_to_change()?;
        let Some(b) = cfg.backends.iter_mut().find(|b| b.config.name == name) else { return Ok(false) };
        match b.config.kind {
            BackendKind::AgentCli => b.options.cli_model = Some(model.to_string()),
            _ => b.config.model = model.to_string(),
        }
        self.save_config(&cfg)?;
        Ok(true)
    }

    /// How hard a backend thinks (`None`: the usual level again). Only the levels in
    /// [`effort_levels`] are taken. Returns false when there was no such backend.
    pub fn set_effort(&self, name: &str, effort: Option<Effort>) -> Result<bool, ToolError> {
        let mut cfg = self.config_to_change()?;
        let Some(b) = cfg.backends.iter_mut().find(|b| b.config.name == name) else { return Ok(false) };
        let levels = effort_levels(&b.config);
        if let Some(e) = effort.filter(|e| !levels.contains(e)) {
            let fix = match levels {
                [] => "Effort is for a model server, not an agent app.".to_string(),
                levels => format!("Use one of: {}.", levels.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", ")),
            };
            return Err(ToolError::invalid(format!("{name} doesn't take the effort level {}.", e.as_str())).with_remediation(fix));
        }
        b.options.effort = effort;
        self.save_config(&cfg)?;
        Ok(true)
    }

    /// The request rate for a configured API backend. No rate means requests are not paced.
    pub fn requests_per_minute(&self, name: &str) -> Result<Option<u32>, ToolError> {
        Self::api_request_rate(&self.entry(name)?)
    }

    /// Change the rate for future conversations. Zero removes the pacing setting.
    pub fn set_requests_per_minute(&self, name: &str, rate: u32) -> Result<Option<u32>, ToolError> {
        let mut config = self.config_to_change()?;
        let entry = config.backends.iter_mut().find(|entry| entry.config.name == name).ok_or_else(|| {
            ToolError::invalid(format!("No AI backend named {name:?}")).with_remediation("See `craft-anything-cli ai list`, or add one in Settings → AI.")
        })?;
        Self::api_request_rate(entry)?;
        let requested = Some(rate).filter(|rate| *rate != 0);
        if entry.options.requests_per_minute != requested {
            entry.options.requests_per_minute = requested;
            self.save_config(&config)?;
        }
        Ok(requested)
    }

    /// The tools a builder on this API backend is offered, and whether Auto here depends on the
    /// model's window (a local model) rather than offering every tool (a paid service).
    pub fn tool_list(&self, name: &str) -> Result<(ToolList, bool), ToolError> {
        let entry = self.entry(name)?;
        Self::api_only(&entry, "tool list")?;
        Ok((entry.options.tools.unwrap_or_default(), runs_here(&entry.config)))
    }

    /// Change the tools future builders on this backend are offered. Auto is saved as no setting.
    pub fn set_tool_list(&self, name: &str, list: ToolList) -> Result<ToolList, ToolError> {
        let mut config = self.config_to_change()?;
        let entry = config.backends.iter_mut().find(|entry| entry.config.name == name).ok_or_else(|| {
            ToolError::invalid(format!("No AI backend named {name:?}")).with_remediation("See `craft-anything-cli ai list`, or add one in Settings → AI.")
        })?;
        Self::api_only(entry, "tool list")?;
        let requested = Some(list).filter(|l| *l != ToolList::Auto);
        if entry.options.tools != requested {
            entry.options.tools = requested;
            self.save_config(&config)?;
        }
        Ok(list)
    }

    fn api_only(entry: &BackendEntry, what: &str) -> Result<(), ToolError> {
        if entry.config.kind == BackendKind::AgentCli {
            return Err(ToolError::invalid(format!("Agent apps choose their own tools. Set a {what} on an API backend.")));
        }
        Ok(())
    }

    fn api_request_rate(entry: &BackendEntry) -> Result<Option<u32>, ToolError> {
        if entry.config.kind == BackendKind::AgentCli {
            return Err(ToolError::invalid("Agent apps send their own requests. Set a request rate on an API backend."));
        }
        Ok(entry.options.requests_per_minute.filter(|rate| *rate != 0))
    }

    /// The models a backend can be set to: the API's or registered agent's list.
    /// Empty for an agent app that picks its own. Blocking (bounded); run it off the UI thread.
    pub fn model_choices(&self, name: &str) -> Result<Vec<String>, ToolError> {
        let e = self.entry(name)?;
        if e.config.kind == BackendKind::AgentCli && cli_agents::adapter_for(&e.config.model).has_model_catalog() {
            return Ok(self.agent_models(&self.model_context(name)?)?.into_iter().map(|m| m.id).collect());
        }
        match (e.config.kind, model_in_use(&e.config, Some(&e.options))) {
            (_, None) => Ok(Vec::new()),
            (BackendKind::AgentCli, Some(_)) => cli_agents::adapter_for(&e.config.model).model_choices(&e.config, &e.options),
            _ => self.list_models(name),
        }
    }

    /// Capture the exact settings and working directory that model discovery will use.
    pub fn model_context(&self, name: &str) -> Result<ModelContext, ToolError> {
        // Capture both fields under one guard: a busy session is not an absent project,
        // and a concurrent settings change must not produce a mixed snapshot.
        let session = self.engine.try_session().ok_or_else(|| ToolError::invalid("The app is busy with another task. Try again in a moment."))?;
        let config = AiConfig::from_table(&session.settings.ai)?;
        let backend = config.get(name).cloned().ok_or_else(|| {
            ToolError::invalid(format!("No AI backend named {name:?}")).with_remediation("See `craft-anything-cli ai list`, or add one in Settings → AI.")
        })?;
        Ok(ModelContext { backend, directory: session.project.as_ref().map(|p| p.root.clone()) })
    }

    /// Model metadata from an agent's own instance; no API-provider catalogue is substituted.
    pub fn agent_models(&self, context: &ModelContext) -> Result<Vec<AgentModel>, ToolError> {
        let e = &context.backend;
        cli_agents::adapter_for(&e.config.model).model_catalog(&e.config, &e.options, context.directory.as_deref(), &Stop::default())
    }

    /// Set an agent's model and thinking together. None uses OpenCode's default.
    /// Discovery happens before taking the session lock, and stale settings aren't overwritten.
    pub fn set_agent_model(&self, name: &str, model: Option<&str>, thinking: Option<Effort>) -> Result<bool, ToolError> {
        let context = self.model_context(name)?;
        self.set_agent_selection(&context, model, thinking)
    }

    /// Commit a picker selection only if its captured settings and project are still current.
    pub fn set_agent_selection(&self, context: &ModelContext, model: Option<&str>, thinking: Option<Effort>) -> Result<bool, ToolError> {
        let options = cli_agents::models::select(context, model, thinking)?;
        // Re-read and compare under the same lock as the save. A long catalogue lookup must
        // not overwrite another settings change that finished while it was running.
        let mut session = self.engine.session();
        config::save_agent_selection(&mut session, &self.settings_path(), context, options)
    }

    /// Remove a backend. Returns false when there was no such backend.
    pub fn remove_backend(&self, name: &str) -> Result<bool, ToolError> {
        let edit = self.backend_edits.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        edit.label("Backend removal");
        let mut cfg = self.config_to_change()?;
        let removed = cfg.remove(name);
        if removed {
            self.save_config(&cfg)?;
        }
        Ok(removed)
    }

    /// Every backend is ready to use: a local server needs no key, and an agent app runs the
    /// program on this computer.
    pub fn has_key(&self, name: &str) -> bool {
        self.config().get(name).is_some()
    }

    fn entry(&self, name: &str) -> Result<BackendEntry, ToolError> {
        let cfg = self.config();
        cfg.get(name).cloned().ok_or_else(|| Self::no_backend(name))
    }

    fn no_backend(name: &str) -> ToolError {
        ToolError::invalid(format!("No AI backend named {name:?}")).with_remediation("See `craft-anything-cli ai list`, or add one in Settings → AI.")
    }

    /// A backend that is named for a conversation must be on: `ai off` says nothing uses it, and
    /// Settings treats an off AI as unusable. Listing models and testing a saved backend still
    /// reach it through `entry`, so it can be configured before it is turned on. `cfg` is the
    /// same snapshot the conversation is started from.
    fn entry_on(cfg: &AiConfig, name: &str) -> Result<BackendEntry, ToolError> {
        let e = cfg.get(name).cloned().ok_or_else(|| Self::no_backend(name))?;
        if !e.config.enabled {
            return Err(ToolError::new(ErrorCode::BadSettings, format!("{} is turned off.", e.config.name))
                .with_remediation("Turn it on in Settings → AI, or run `craft-anything-cli ai on` with its name, then try again."));
        }
        Ok(e)
    }

    /// Build the model for an API backend (not agent CLIs).
    pub fn build_model(&self, e: &BackendEntry) -> Result<ModelSlot, ToolError> {
        let c = &e.config;
        let base = c.base_url.as_deref().filter(|b| !b.trim().is_empty());
        let local = runs_here(c);
        let limit = stream_limit(&e.options);
        let sends_effort = effort_in_use(c, Some(&e.options)).is_some();
        let with_limit = |mut o: openai::OpenAi| {
            o.stream_limit = limit;
            o.sends_effort = sends_effort;
            Box::new(o) as Box<dyn ChatModel>
        };
        let model: Box<dyn ChatModel> = match c.kind {
            BackendKind::OpenaiCompatible => {
                let base = base.unwrap_or("http://127.0.0.1:11434/v1");
                let mut o = compatible_client(&c.name, base, None, &c.model);
                o.react = e.options.react_fallback.unwrap_or(false);
                o.asks_window = true;
                o.on_this_network = local;
                with_limit(o)
            }
            BackendKind::AgentCli => return Err(ToolError::invalid(format!("{} is an agent app, not an API backend.", c.name))),
        };
        // One request at a time in the whole app: a local model server usually answers one at a
        // time, and a second request makes both slower.
        let model: Box<dyn ChatModel> = Box::new(pace::OneAtATime { inner: model, backend: c.name.clone() });
        let model = match pace::gap(e.options.requests_per_minute) {
            Some(gap) => Box::new(pace::Paced { inner: model, backend: c.name.clone(), gap }) as Box<dyn ChatModel>,
            None => model,
        };
        Ok(ModelSlot {
            name: c.name.clone(),
            model,
            local,
            effort: e.options.effort,
            max_turns: e.options.max_turns.unwrap_or(agent::DEFAULT_MAX_TURNS),
            context_tokens: e.options.context_tokens.unwrap_or(0),
            tools: e.options.tools.unwrap_or_default(),
        })
    }

    /// Start a conversation with the lead backend (or the named one, while it is enabled).
    pub fn start(&self, backend: Option<&str>, beginner: bool) -> Result<Box<dyn Conversation>, ToolError> {
        let cfg = self.config();
        let first = match backend {
            Some(n) => Self::entry_on(&cfg, n)?,
            None => cfg
                .backend_for(Role::Lead)
                .cloned()
                .ok_or_else(|| ToolError::unavailable("No AI is set up yet.").with_remediation("Add one in Settings → AI."))?,
        };
        self.start_selected(first, &cfg, beginner)
    }

    /// Start on an entry already chosen (and, when named, checked to be on), using the same
    /// configuration snapshot for its fallback chain.
    fn start_selected(&self, first: BackendEntry, cfg: &AiConfig, beginner: bool) -> Result<Box<dyn Conversation>, ToolError> {
        if first.config.kind == BackendKind::AgentCli {
            return Ok(Box::new(cli_agents::SharedConversation::new(self.engine.clone(), first, beginner)?));
        }
        let mut chain = vec![self.build_model(&first)?];
        for name in cfg.chain_from(&first.config.name).into_iter().skip(1) {
            if let Some(e) = cfg.get(&name).filter(|e| e.config.kind != BackendKind::AgentCli) {
                match self.build_model(e) {
                    Ok(slot) => chain.push(slot),
                    Err(err) => log::info!("fallback {name} skipped: {}", err.message),
                }
            }
        }
        let host = Arc::new(EngineHost(self.engine.clone()));
        let conv = ApiConversation::start(host, chain, LoopConfig { beginner, logs: self.failure_logs(), ..LoopConfig::default() })?;
        Ok(Box::new(conv))
    }

    /// A builder conversation on an API backend: our agent loop with the Build toolset (files and
    /// commands in the project) enabled from the start, and room for a long build. In Deep mode
    /// every toolset is enabled, so it can look inside the original with all of them.
    /// `transcript`: where the conversation is kept, and resumed from when it's there in this
    /// mode. `deep` is the run's mode, given by the caller: a tool that starts a build holds the
    /// session (#1102). `notes`: the build's notes folder, read between tool steps.
    pub fn start_builder(
        &self,
        entry: &BackendEntry,
        beginner: bool,
        transcript: Option<PathBuf>,
        deep: bool,
        notes: Option<PathBuf>,
    ) -> Result<ApiConversation, ToolError> {
        use craft_anything_engine::Toolset;
        let toolsets = if deep { self.engine.registry().toolsets() } else { vec![Toolset::Core, Toolset::Build] };
        self.start_loop(entry, &toolsets, LoopConfig { beginner, transcript, deep, lean_for_local: true, notes, ..LoopConfig::default() })
    }

    /// Start the asset extractor: our agent loop with the Build tools and the game archive tools.
    pub fn start_extractor(&self, entry: &BackendEntry, beginner: bool, transcript: Option<PathBuf>) -> Result<ApiConversation, ToolError> {
        use craft_anything_engine::Toolset;
        let cfg = LoopConfig { beginner, transcript, deep: true, ..LoopConfig::default() };
        self.start_loop(entry, &[Toolset::Core, Toolset::Build, Toolset::Formats], cfg)
    }

    /// Start one loop with these toolsets and `cfg`, which keeps its transcript and resumes it only
    /// in its mode; the failure logs are the hub's.
    fn start_loop(&self, entry: &BackendEntry, toolsets: &[craft_anything_engine::Toolset], cfg: LoopConfig) -> Result<ApiConversation, ToolError> {
        let mut slot = self.build_model(entry)?;
        slot.max_turns = slot.max_turns.max(agent::BUILDER_MAX_TURNS);
        let host = Arc::new(EngineHost(self.engine.clone()));
        let cfg = LoopConfig { logs: self.failure_logs(), ..cfg };
        ApiConversation::start_with(host, vec![slot], cfg, toolsets.iter().copied().collect())
    }

    /// Start a conversation with whichever backend fills `role` in the crew.
    pub fn start_role(&self, role: Role, beginner: bool) -> Result<Box<dyn Conversation>, ToolError> {
        let cfg = self.config();
        let e = cfg.backend_for(role).ok_or_else(|| {
            ToolError::unavailable(format!("No backend is set for the {} role.", config::role_key(role)))
                .with_remediation("Choose one in Settings → AI → Roles.")
        })?;
        self.start(Some(&e.config.name), beginner)
    }

    /// Compare mode: the same question to two backends. Returns one conversation per backend,
    /// tagged by name; the caller sends the same text to both and shows them side by side.
    pub fn compare(&self, a: &str, b: &str, beginner: bool) -> Result<Vec<Labeled>, ToolError> {
        if a == b {
            return Err(ToolError::invalid("Pick two different backends to compare."));
        }
        // Check both before the first conversation starts, and start from those checked entries,
        // so an off or unknown second name cannot leave a comparison half-started.
        let cfg = self.config();
        let a_entry = Self::entry_on(&cfg, a)?;
        let b_entry = Self::entry_on(&cfg, b)?;
        Ok(vec![(a.to_string(), self.start_selected(a_entry, &cfg, beginner)?), (b.to_string(), self.start_selected(b_entry, &cfg, beginner)?)])
    }

    /// Live model list for a backend. Blocking (bounded); run it off the UI thread.
    pub fn list_models(&self, name: &str) -> Result<Vec<String>, ToolError> {
        let e = self.entry(name)?;
        let base = e.config.base_url.as_deref().filter(|b| !b.trim().is_empty());
        let t = Duration::from_secs(10);
        match e.config.kind {
            BackendKind::OpenaiCompatible => {
                let b = base.unwrap_or("http://127.0.0.1:11434/v1");
                compatible_client(&e.config.name, b, None, "").list_models(t)
            }
            BackendKind::AgentCli => self.model_choices(name),
        }
    }

    /// Send a tiny request and time it; a coding agent checks its version and, when its local
    /// adapter can tell, sign-in, without a prompt (`version_only`). Blocking; run off the UI thread.
    pub fn test_backend(&self, name: &str) -> Result<TestReport, ToolError> {
        let e = self.entry(name)?;
        let start = Instant::now();
        if e.config.kind == BackendKind::AgentCli {
            let program = cli_agents::program_of(&e.config, &e.options)?;
            let out = craft_anything_platform::Process::new(&program).arg("--version").timeout(Duration::from_secs(15)).run_checked()?;
            let mut reply = out.stdout_text().lines().next().unwrap_or_default().trim().to_string();
            let adapter = cli_agents::AgentAdapters::built_in().for_backend(&e.config.model, &e.options);
            match adapter.signed_in(&program) {
                Some(true) => reply.push_str(" · ready (model access is checked when you send a message)"),
                Some(false) => {
                    return Err(ToolError::new(ErrorCode::BadSettings, format!("{} is installed but is not ready.", e.config.name))
                        .with_remediation(adapter.sign_in_fix().unwrap_or_default()));
                }
                None => {}
            }
            return Ok(TestReport {
                backend: e.config.name.clone(),
                model: e.config.model.clone(),
                latency_ms: start.elapsed().as_millis() as u64,
                reply,
                version_only: true,
                saved_program_replaced: crate::cli_agents::replaced_program(&e.options, &program),
                program: Some(program),
            });
        }
        let mut slot = self.build_model(&e)?;
        let stop = Stop::default();
        let (tx, rx) = std::sync::mpsc::channel();
        // A hard bound even if the server trickles bytes forever.
        std::thread::Builder::new()
            .name("ai-test".into())
            .spawn(move || {
                let msgs = req_parts();
                // The level the AI is set to, so the test sends what its conversations will.
                let req = TurnRequest { effort: prompt::choose_effort(slot.effort), ..req_owned(&msgs) };
                let r = slot.model.turn(&req, &mut |_| {}, &stop).map(|r| (r, slot.model.model()));
                let _ = tx.send(r);
            })
            .map_err(|e| ToolError::internal(e.to_string()))?;
        let (r, model) =
            rx.recv_timeout(Duration::from_secs(60)).map_err(|_| ToolError::new(ErrorCode::TimedOut, format!("{name} didn't answer within 60 s.")))??;
        Ok(TestReport {
            backend: e.config.name.clone(),
            model: if r.model.is_empty() { model } else { r.model },
            latency_ms: start.elapsed().as_millis() as u64,
            reply: r.message.text().trim().to_string(),
            version_only: false,
            program: None,
            saved_program_replaced: None,
        })
    }

    /// For `doctor`: is each enabled backend reachable? `(name, Ok(latency ms) | Err(reason))`.
    /// Probes run in parallel; the whole check is bounded to about 12 s.
    pub fn check_reachability(&self) -> Vec<(String, Result<u64, String>)> {
        let entries: Vec<BackendEntry> = self.config().enabled().cloned().collect();
        let (tx, rx) = std::sync::mpsc::channel();
        for (i, e) in entries.iter().enumerate() {
            let e = e.clone();
            let tx = tx.clone();
            let _ = std::thread::Builder::new().name("ai-reach".into()).spawn(move || {
                let _ = tx.send((i, reach(&e)));
            });
        }
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut results: Vec<Option<Result<u64, String>>> = vec![None; entries.len()];
        while results.iter().any(Option::is_none) {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok((i, r)) => {
                    if let Some(slot) = results.get_mut(i) {
                        *slot = Some(r);
                    }
                }
                Err(_) => break,
            }
        }
        entries.into_iter().zip(results).map(|(e, r)| (e.config.name, r.unwrap_or_else(|| Err("no answer in time".into())))).collect()
    }
}

fn req_parts() -> Vec<Msg> {
    vec![Msg::user_text("Reply with the single word: ready")]
}

fn req_owned(msgs: &[Msg]) -> TurnRequest<'_> {
    TurnRequest { system: "You are a connectivity check. Answer in one word.", messages: msgs, tools: &[], effort: Effort::High, max_tokens: 2048 }
}

fn reach(e: &BackendEntry) -> Result<u64, String> {
    let start = Instant::now();
    let t = Duration::from_secs(8);
    let base = e.config.base_url.as_deref().filter(|b| !b.trim().is_empty());
    let r: Result<(), String> = match e.config.kind {
        BackendKind::OpenaiCompatible => {
            let b = base.unwrap_or("http://127.0.0.1:11434/v1");
            if !b.starts_with("https://") && !detect::port_open(b, Duration::from_millis(500)) {
                Err(format!("nothing is listening at {b}"))
            } else {
                // An open port isn't a model server: another program may hold it (#37).
                compatible_client(&e.config.name, b, None, &e.config.model).list_models(t).map(|_| ()).map_err(|x| x.message)
            }
        }
        BackendKind::AgentCli => match cli_agents::program_of(&e.config, &e.options) {
            Err(x) => Err(x.message),
            Ok(program) => {
                // A saved path that's gone (#721): PATH has nothing to do with it.
                let by_path = std::path::Path::new(&program).parent().is_some_and(|p| !p.as_os_str().is_empty());
                craft_anything_platform::which(&program)
                    .map(|_| ())
                    .ok_or_else(|| if by_path { format!("there's no program at {program}") } else { format!("{program} isn't on PATH") })
            }
        },
    };
    r.map(|_| start.elapsed().as_millis() as u64)
}

#[cfg(test)]
mod tests;
