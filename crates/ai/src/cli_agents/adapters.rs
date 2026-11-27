//! How each agent CLI is driven: its arguments, the flags it must have, how its output stream
//! reads, and anything it needs before a run (a sign-in check). Each is an [`AgentAdapter`]; an
//! [`AgentAdapters`] registry maps agent ids to them, and an agent it doesn't know gets the plain
//! adapter (prompt in, text out). Add an agent by implementing the trait and registering it.

use super::*;

mod opencode;
pub use opencode::OpenCode;

/// What a run's arguments are built from.
pub struct ArgsCx<'a> {
    pub options: &'a BackendOptions,
    /// The message, already protected from being read as a flag.
    pub prompt: &'a str,
    pub preamble: &'a str,
    pub mcp: &'a McpCommand,
    /// A saved session to continue (only passed to adapters that [`resume`](AgentAdapter::resumes)).
    pub resume: Option<&'a str>,
    /// Build mode: the agent may edit files; approvals and questions come to us.
    pub builder: bool,
    /// Clean room: reads go through our approval tool too, so the original stays out of reach.
    pub reads_checked: bool,
    /// A question about a build: only reading (none in Clean room), no tool server, and a fresh
    /// session or a fork that leaves the builder's session unchanged.
    pub question: bool,
    /// Where the message was written, for an adapter that [reads it from a file](AgentAdapter::reads_message_file);
    /// None when the file couldn't be written, and the message goes in argv.
    pub message_file: Option<&'a Path>,
}

/// One way of driving an agent CLI.
pub trait AgentAdapter: Send + Sync {
    /// The agent id this adapter is registered under (`opencode`), plus any other names.
    fn ids(&self) -> &'static [&'static str];
    /// argv after the program for one message.
    fn args(&self, cx: &ArgsCx) -> Vec<String>;
    /// Whether this agent supplies its own live model and thinking choices.
    fn has_model_catalog(&self) -> bool {
        false
    }

    fn model_catalog_depends_on_selection(&self) -> bool {
        false
    }
    /// Query models visible in this backend's execution context, respecting cancellation.
    /// Agents without catalogue support return an empty list.
    fn model_catalog(
        &self,
        _config: &BackendConfig,
        _options: &BackendOptions,
        _directory: Option<&Path>,
        _stop: &Stop,
    ) -> Result<Vec<models::AgentModel>, ToolError> {
        Ok(Vec::new())
    }
    /// Check a saved choice in the actual run context before invoking the agent.
    fn validate_model(&self, _config: &BackendConfig, _options: &BackendOptions, _directory: Option<&Path>, _stop: &Stop) -> Result<(), ToolError> {
        Ok(())
    }
    /// Refuse options that the native transport cannot support, before preflight or process I/O.
    /// Saving a model choice and discovering its catalogue do not imply native execution support.
    /// `cwd` is the folder the agent will run in on this computer.
    fn check_native_options(&self, _options: &BackendOptions, _cwd: Option<&Path>) -> Result<(), ToolError> {
        Ok(())
    }

    /// Use ACP by default and refuse the per-message CLI runner. An explicit `acp = false` must
    /// fail rather than opening an interactive agent with no approval channel.
    fn requires_acp(&self) -> bool {
        false
    }
    /// Startup arguments before the ACP flags: models, effort and the tools this access mode
    /// may expose. The default keeps the backend's extra arguments unchanged.
    fn acp_options(&self, options: &BackendOptions, _access: Access) -> Vec<String> {
        options.args.clone()
    }
    /// Session-only MCP startup flags for an agent that needs more than `session/new`'s server
    /// list. Questions never receive these flags, and the person's saved config isn't changed.
    fn acp_mcp_options(&self, _mcp: &McpCommand) -> Vec<String> {
        Vec::new()
    }
    /// Include `"type": "stdio"` on the MCP server in `session/new`. Grok's server enum requires
    /// it. Other agents leave it off, so a session that has not been checked with the field
    /// stays on the payload it already accepts.
    fn acp_mcp_stdio_type(&self) -> bool {
        false
    }
    /// Arguments after the ACP mode words and the model flag, still before a trailing subcommand.
    /// The default adds none, so agents whose flags already sit in [`acp_options`](Self::acp_options)
    /// stay unchanged.
    fn acp_mode_options(&self, _options: &BackendOptions, _access: Access) -> Vec<String> {
        Vec::new()
    }
    /// Words after every other ACP argument. Grok Build needs `stdio` last.
    fn acp_trailing(&self) -> &'static [&'static str] {
        &[]
    }
    /// Session options applied with `session/set_config_option` after the session opens, in order,
    /// before the conversation is ready. Each value is sent as a JSON string. The default sets none.
    fn acp_session_config(&self, _options: &BackendOptions) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Refuse backend options that could bypass this adapter's restrictions, before its ACP
    /// process starts. The refusal is kept on the conversation and reported by `send`.
    fn validate_options(&self, _options: &BackendOptions) -> Result<(), ToolError> {
        Ok(())
    }
    /// Refuse an access mode this agent cannot hold. The default allows every mode. A refusal
    /// is kept beside [`validate_options`](Self::validate_options) and reported by `send`.
    /// Model-list discovery sends no prompt, so it does not apply this check.
    fn validate_access(&self, _access: Access) -> Result<(), ToolError> {
        Ok(())
    }
    /// The model shown in Settings: an explicit choice or the CLI's own default. `None` means
    /// the agent picks its model and doesn't offer a model selector here.
    fn model_in_use(&self, _options: Option<&BackendOptions>) -> Option<String> {
        None
    }
    /// Models the person can choose, from a catalogue or a bounded agent query. May block:
    /// call off the UI thread. Empty means this agent offers no choices.
    fn model_choices(&self, _config: &BackendConfig, _options: &BackendOptions) -> Result<Vec<String>, ToolError> {
        Ok(Vec::new())
    }
    /// `(help invocation, substrings it must mention)`, checked once before the first run; when
    /// they're missing the run falls back to the plain adapter. Empty: nothing to check.
    fn required_flags(&self) -> (&'static [&'static str], &'static [&'static str]) {
        (&[], &[])
    }
    /// `program <prompt>` answers and exits, so the plain adapter is a fallback. When it opens an
    /// interactive session instead, a failed flag check keeps this adapter, and the run says what
    /// went wrong (#199).
    fn plain_fallback(&self) -> bool {
        true
    }
    /// When the flag check fails and there's no plain fallback: the error and its fix, if this
    /// agent can't work without those flags (else the run tries anyway).
    fn missing_flags_error(&self) -> Option<(&'static str, &'static str)> {
        None
    }
    /// The CLI writes one JSON event per line (else its output is the answer text).
    fn streams_json(&self) -> bool {
        true
    }
    /// Events for one parsed JSON line.
    fn parse(&self, _p: &mut StreamParser, _v: &Value) -> Vec<AgentEvent> {
        Vec::new()
    }
    /// Diagnostics that an agent reports outside its JSON stream.
    fn parse_stderr(&self, _p: &mut StreamParser, _line: &str) -> Vec<AgentEvent> {
        Vec::new()
    }
    /// It can continue a saved session.
    fn resumes(&self) -> bool {
        false
    }
    /// It honours [`ArgsCx::question`]: it can be held to reading only, using a fresh session
    /// or leaving a resumed session unchanged. Questions go only to adapters that say so.
    fn answers_questions(&self) -> bool {
        false
    }
    /// The message goes in on stdin, not in argv: a long one passes Windows' command-line limit
    /// ("The filename or extension is too long", os error 206, #402).
    fn prompt_on_stdin(&self) -> bool {
        false
    }
    /// The message (preamble first) goes in a file on this computer, named in
    /// [`ArgsCx::message_file`], for an agent that reads one but not stdin: a long one passes
    /// Windows' command-line limit too (#402).
    fn reads_message_file(&self) -> bool {
        false
    }
    /// What goes in on stdin when [`prompt_on_stdin`](AgentAdapter::prompt_on_stdin) says so:
    /// the message, with the preamble in front for an agent that takes no separate one.
    fn stdin_text(&self, _preamble: &str, prompt: &str) -> String {
        prompt.to_string()
    }
    /// The process for a local run of `program` (an adapter may clean its environment).
    fn process(&self, program: &str) -> Process {
        Process::new(program)
    }
    /// Whether it still names an account it was signed in to, so a sign-in that doesn't work any
    /// more has expired (or was signed out) rather than never happened.
    fn signed_in_before(&self) -> bool {
        false
    }
    /// Whether it's signed in, checked before a local build or connection test. `None`: can't
    /// tell; leave version-only results unchanged and let the run report any sign-in problem.
    fn signed_in(&self, _program: &str) -> Option<bool> {
        None
    }
    /// The plain-words fix when sign-in preflight or ACP startup fails. Login stays in the CLI.
    fn sign_in_fix(&self) -> Option<String> {
        None
    }
    /// Whether what a build needs from this computer is there, for an agent that's handed our tool
    /// server, checked before a build starts. An agent that isn't handed it has nothing to check.
    /// `stop` ends the check when the person stops the build.
    fn check_tool_server(&self, _stop: &CancelToken) -> Result<(), ToolError> {
        Ok(())
    }
    /// An environment variable that hands a local native run our tool server, for an agent that
    /// takes it from its environment rather than its arguments.
    fn mcp_env(&self, _mcp: &McpCommand, _access: Access) -> Result<Option<(&'static str, String)>, ToolError> {
        Ok(None)
    }
    /// The file in which this computer keeps the agent's saved session `id`, so the project can
    /// keep a copy that travels with it. `None`: it keeps none we can copy, or not here.
    fn session_file(&self, _id: &str) -> Option<std::path::PathBuf> {
        None
    }
    /// What a new session needs to know of an earlier one, read from a kept copy of its
    /// [`session_file`](AgentAdapter::session_file): what it was asked and what it said, the
    /// newest kept, within `max` characters. `None`: nothing to tell.
    fn handoff(&self, _saved: &str, _max: usize) -> Option<String> {
        None
    }
    /// Put a kept copy of session `id` back where the agent looks for it, for a run in `cwd`,
    /// when this computer doesn't have it, so the same session carries on. `Ok(true)`: put
    /// back; `Ok(false)`: nothing to do (it's here already, or this agent keeps none).
    fn restore_session(&self, _id: &str, _saved: &[u8], _cwd: &std::path::Path) -> Result<bool, ToolError> {
        Ok(false)
    }
    /// The environment variable that moves the agent's own folder (its sign-in, settings and
    /// sessions), for [`BackendOptions::config_dir`]. `None`: it has none, and the setting is
    /// ignored.
    fn folder_var(&self) -> Option<&'static str> {
        None
    }
    /// This adapter for the agent kept in `folder` on this computer: it runs there, checks the
    /// sign-in there and keeps its sessions there. `None` when it has no such folder.
    fn in_folder(&self, _folder: std::path::PathBuf) -> Option<Arc<dyn AgentAdapter>> {
        None
    }
    /// Remove session `id` that a turn run with `program` left unfinished (stopped, failed or timed
    /// out), so nothing the agent keeps running in the background picks it up again and goes on
    /// working after we stopped it (#1115).
    /// Default: this agent leaves nothing that resumes by itself.
    fn discard_unfinished(&self, _program: &str, _id: &str) -> Result<(), ToolError> {
        Ok(())
    }
    /// Whether [`discard_unfinished`](Self::discard_unfinished) really deletes sessions. Only then
    /// is a turn's session recorded for a later sweep, and only then does a sweep take a record's
    /// session as deleted (the default's `Ok` deletes nothing).
    fn discards_sessions(&self) -> bool {
        false
    }
}

/// The adapters a run can use.
#[derive(Clone)]
pub struct AgentAdapters {
    adapters: Vec<Arc<dyn AgentAdapter>>,
}

impl std::fmt::Debug for AgentAdapters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.adapters.iter().map(|a| a.ids().first().copied().unwrap_or_default())).finish()
    }
}

impl Default for AgentAdapters {
    fn default() -> Self {
        AgentAdapters::built_in()
    }
}

impl AgentAdapters {
    /// The built-in coding agents: OpenCode, which can be pointed at a model server here.
    pub fn built_in() -> AgentAdapters {
        AgentAdapters { adapters: vec![Arc::new(OpenCode)] }
    }

    /// Add an adapter; it takes over any ids it shares with one already registered.
    pub fn register(&mut self, adapter: Arc<dyn AgentAdapter>) {
        self.adapters.retain(|a| !a.ids().iter().any(|id| adapter.ids().contains(id)));
        self.adapters.push(adapter);
    }

    /// Every registered adapter, in the order they were registered.
    pub fn all(&self) -> &[Arc<dyn AgentAdapter>] {
        &self.adapters
    }

    /// The adapter for an agent id; one it doesn't know gets the plain adapter.
    pub fn for_agent(&self, agent: &str) -> Arc<dyn AgentAdapter> {
        self.adapters.iter().find(|a| a.ids().contains(&agent)).cloned().unwrap_or_else(|| Arc::new(Plain))
    }

    /// The adapter for an agent with a backend's options: in the folder they choose for it, when
    /// it keeps one ([`AgentAdapter::in_folder`]).
    pub fn for_backend(&self, agent: &str, options: &BackendOptions) -> Arc<dyn AgentAdapter> {
        let adapter = self.for_agent(agent);
        options.config_dir_here().and_then(|dir| adapter.in_folder(dir)).unwrap_or(adapter)
    }
}

/// Any CLI: the prompt as its last argument, its output streamed as text.
pub struct Plain;

impl AgentAdapter for Plain {
    fn ids(&self) -> &'static [&'static str] {
        &[]
    }
    fn args(&self, cx: &ArgsCx) -> Vec<String> {
        let mut a = cx.options.args.clone();
        a.push(format!("{}{}", cx.preamble, cx.prompt));
        a
    }
    fn streams_json(&self) -> bool {
        false
    }
}
