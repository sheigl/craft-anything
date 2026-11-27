//! The agent CLI OpenCode runs as an owned subprocess with our MCP server. Its JSON event stream
//! becomes [`AgentEvent`]s.
//!
//! How a CLI is driven lives in [`adapters`] ([`AgentAdapter`], registered in [`AgentAdapters`]).
//! The flags we rely on are checked at run time against `<cli> --help`; when they're missing we
//! fall back to the plain adapter (prompt as an argument, stdout streamed as text) and say so.

pub mod acp;
pub mod adapters;
pub mod grants;
pub mod models;
mod shared;
pub mod unfinished;

pub(crate) use shared::SharedConversation;

pub use acp::AcpConversation;
pub use adapters::{AgentAdapter, AgentAdapters, ArgsCx};

use crate::config::BackendOptions;
use crate::model::Stop;
use crate::{AgentEvent, BackendConfig, Conversation, FailureKind, TurnFailure};
use craft_anything_engine::CancelToken;
use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::process::Process;
use craft_anything_platform::sync::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::Duration;

/// Name our MCP server is registered under.
pub const MCP_NAME: &str = "craft-anything";

/// `s` quoted for a POSIX shell, so a printed command can be pasted as one word. Plain words that
/// no shell gives a meaning go unquoted, so a hint stays readable.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Known agent CLIs: (agent id, program, display name). Only OpenCode, which can be pointed at a
/// model server on this machine; the vendor-signed-in coding agents are not part of this build.
pub const KNOWN: &[(&str, &str, &str)] = &[("opencode", "opencode", "OpenCode")];

pub fn program_for(agent: &str) -> String {
    KNOWN.iter().find(|(id, _, _)| *id == agent).map(|(_, p, _)| p.to_string()).unwrap_or_else(|| agent.to_string())
}

/// The program a backend runs: the one chosen for it, else the agent's usual name. A chosen path
/// that's gone from this computer is looked for again (#721): an agent that installs each version
/// in a folder of its own moves on every update, so the same file in the newest folder beside the
/// old one is used, else the usual name on PATH.
pub fn program_of(config: &BackendConfig, options: &BackendOptions) -> Result<String, ToolError> {
    program_in(config, options, craft_anything_platform::which::search_path())
}

/// The saved program path `program` stands in for, when [`program_of`] chose another one (#721).
/// A bare name found as the same agent elsewhere isn't a replacement, nor is a path that's still
/// there (a saved folder): it isn't gone.
pub fn replaced_program(options: &BackendOptions, program: &str) -> Option<String> {
    let saved = options.command.as_deref().map(str::trim).filter(|c| !c.is_empty() && *c != program)?;
    let path = Path::new(saved);
    (path.parent().is_some_and(|p| !p.as_os_str().is_empty()) && !path.exists()).then(|| saved.to_string())
}

/// Resolve a saved command through the shared lookup.
fn program_in(config: &BackendConfig, options: &BackendOptions, search: Option<std::ffi::OsString>) -> Result<String, ToolError> {
    program_in_with_desktop(config, options, search, desktop_candidate)
}

/// [`program_in`] with an injectable off-PATH desktop CLI lookup so tests stay independent of the
/// host machine's installed desktop apps.
fn program_in_with_desktop(
    config: &BackendConfig,
    options: &BackendOptions,
    search: Option<std::ffi::OsString>,
    desktop: impl Fn(&str) -> Option<PathBuf>,
) -> Result<String, ToolError> {
    let usual = program_for(&config.model);
    let Some(chosen) = options.command.as_deref().map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(usual_program_with_desktop(&usual, search, desktop(&usual))?.unwrap_or(usual));
    };
    // A folder or app bundle saved before set_command refused it (#467) can't be started: the usual
    // program is used, as when none is chosen.
    let path = Path::new(chosen);
    if path.is_dir() {
        return Ok(usual_program_with_desktop(&usual, search, desktop(&usual))?.unwrap_or(usual));
    }
    // Saved bare names share detection's desktop-CLI fallback, whichever agent owns it.
    if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return Ok(usual_program_with_desktop(chosen, search, desktop(chosen))?.unwrap_or_else(|| chosen.to_string()));
    }
    if path.exists() {
        return Ok(chosen.to_string());
    }
    // Gone, and nothing beside it: the usual program if it's really here, else the saved path, so
    // the error names it.
    Ok(moved_program(path).or_else(|| usual_program_with_desktop(&usual, search, desktop(&usual)).ok().flatten()).unwrap_or_else(|| chosen.to_string()))
}

/// Off-PATH desktop CLI lookup for a bare agent program name (normalizing `opencode.cmd`/`.exe`
/// to `"opencode"`).
fn desktop_candidate(program: &str) -> Option<PathBuf> {
    if is_opencode_name(program) { local_desktop_cli("opencode") } else { local_desktop_cli(program) }
}

/// How to start the usual program: its name, or the real program's path when the name alone would
/// start something else that comes first on the search path (an OpenCode 1.x binary before an
/// OpenCode 2 installation). `None` when nothing has that name.
fn usual_program_with_desktop(usual: &str, search: Option<std::ffi::OsString>, desktop: Option<PathBuf>) -> Result<Option<String>, ToolError> {
    let first = craft_anything_platform::which::which_in(usual, search.clone()).into_iter().next();
    match (first, find_program_with_desktop(usual, search, desktop, OPENCODE_PROBE_BUDGET)) {
        (None, chosen) => Ok(chosen.map(|cli| cli.display().to_string())),
        (Some(first), Some(real)) => Ok(Some(if first == real { usual.to_string() } else { real.display().to_string() })),
        (Some(_), None) => Ok(Some(usual.to_string())),
    }
}

/// Where an agent's program is on this computer: the first match on the search path that is
/// really it (skipping OpenCode 1.x when OpenCode 2 is available later on the search path or in
/// the desktop app). Detection, the desktop app hint and starting a run all look through this, so
/// what's offered is what runs.
pub fn find_program(program: &str) -> Option<PathBuf> {
    find_program_within(program, OPENCODE_PROBE_BUDGET)
}

/// [`find_program`] with a caller-supplied total budget for multi-candidate OpenCode version
/// probes (used by [`crate::detect`] so multi-candidate probes fit inside the discovery budget).
pub(crate) fn find_program_within(program: &str, probe_budget: Duration) -> Option<PathBuf> {
    find_program_with_desktop(program, craft_anything_platform::which::search_path(), desktop_candidate(program), probe_budget)
}

/// Off-PATH desktop CLI locations stay here, not in backend tests or command selection.
fn local_desktop_cli(program: &str) -> Option<PathBuf> {
    desktop_cli(program, local_app_data().as_deref())
}

/// Agents whose Windows desktop app keeps the command-line program in its own folder, under
/// another name and off the search path, relative to `%LOCALAPPDATA%` (#1060).
const IN_DESKTOP_APP: &[(&str, &str)] = &[("opencode", r"Programs\ai.opencode.desktop\resources\opencode-cli.exe")];

fn local_app_data() -> Option<PathBuf> {
    cfg!(windows).then(|| std::env::var_os("LOCALAPPDATA")).flatten().map(PathBuf::from)
}

/// `program`'s command-line program inside its desktop app, if that's installed under `local_data`.
fn desktop_cli(program: &str, local_data: Option<&Path>) -> Option<PathBuf> {
    let (_, inside) = IN_DESKTOP_APP.iter().find(|(name, _)| *name == program)?;
    Some(local_data?.join(inside)).filter(|cli| cli.is_file())
}

/// Default per-candidate timeout for multi-candidate OpenCode version probes.
const OPENCODE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Default total budget across all candidates for multi-candidate OpenCode version probes.
const OPENCODE_PROBE_BUDGET: Duration = Duration::from_secs(4);
/// Upper bound on cached OpenCode candidate probe entries.
const OPENCODE_PROBE_CACHE_CAP: usize = 64;

/// Whether `program` is a bare command name for OpenCode (`opencode`, `opencode.exe`,
/// `opencode.cmd`, `opencode.bat`, `opencode.com`). Explicit paths and unrelated extensions
/// return `false` so callers passing a concrete file path keep exact path lookup semantics.
fn is_opencode_name(program: &str) -> bool {
    let path = Path::new(program);
    let bare = path.parent().is_none_or(|p| p.as_os_str().is_empty());
    let stem_matches = path.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("opencode"));
    let ext_ok = path.extension().is_none_or(|ext| {
        ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("com")
    });
    bare && stem_matches && ext_ok
}

/// Normalized identity key for deduplicating candidate paths and keying the probe cache:
/// resolves symlinks/junctions when possible and folds ASCII case on Windows.
fn candidate_key(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Search `path` for `program` without consulting off-PATH desktop app folders.
#[cfg(test)]
fn find_program_in(program: &str, path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    find_program_with_desktop(program, path, None, OPENCODE_PROBE_BUDGET)
}

/// Collect deduplicated OpenCode candidates across `path` (expanding `PATHEXT` via `"opencode"`
/// even when the caller saved an extensioned bare name like `opencode.cmd`) plus any off-PATH
/// desktop CLI.
fn opencode_candidates(program: &str, path: Option<std::ffi::OsString>, desktop: Option<PathBuf>) -> Vec<PathBuf> {
    let mut matches = craft_anything_platform::which::which_in(program, path.clone());
    if Path::new(program).extension().is_some() {
        matches.extend(craft_anything_platform::which::which_in("opencode", path));
    }
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for candidate in matches.into_iter().chain(desktop) {
        if seen.insert(candidate_key(&candidate)) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Search `path` and an optional off-PATH `desktop` CLI for `program`, filtering out the Claude
/// desktop app and preferring an OpenCode 2 installation over OpenCode 1.x (#1111).
fn find_program_with_desktop(program: &str, path: Option<std::ffi::OsString>, desktop: Option<PathBuf>, probe_budget: Duration) -> Option<PathBuf> {
    let bare = Path::new(program).parent().is_none_or(|p| p.as_os_str().is_empty());
    let desktop = bare.then_some(desktop).flatten();
    if is_opencode_name(program) {
        let candidates = opencode_candidates(program, path, desktop);
        return pick_opencode_candidate(candidates, probe_budget);
    }
    let matches = craft_anything_platform::which::which_in(program, path);
    matches.into_iter().next().or(desktop)
}

/// Cached OpenCode 2 probe result for one normalized path, invalidated when its file metadata
/// changes.
struct OpenCodeProbe {
    mtime: std::time::SystemTime,
    len: u64,
    is_v2: bool,
}

/// Cached probe results for OpenCode candidates, keyed by [`candidate_key`].
/// Only conclusive results (`Some(true)` / `Some(false)`) with a readable modification time are
/// cached so transient failures retry next time and in-place upgrades invalidate the entry.
static OPENCODE_PROBE_CACHE: OnceLock<Mutex<HashMap<PathBuf, OpenCodeProbe>>> = OnceLock::new();

/// Probe whether `candidate` is OpenCode 2 (`run --help` lists `--format` and `--standalone`),
/// reusing the cached result while the file's modification time and size are unchanged (#1111).
fn probe_opencode_v2(candidate: &Path, timeout: Duration) -> Option<bool> {
    let key = candidate_key(candidate);
    let stamp = std::fs::metadata(candidate).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
    let cache = OPENCODE_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((mtime, len)) = stamp {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guard.get(&key)
            && entry.mtime == mtime
            && entry.len == len
        {
            return Some(entry.is_v2);
        }
    }
    let (help, needed) = adapters::OpenCode.required_flags();
    let result = verify_flags_within(&candidate.to_string_lossy(), help, needed, timeout);
    if let (Some((mtime, len)), Some(is_v2)) = (stamp, result) {
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= OPENCODE_PROBE_CACHE_CAP && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, OpenCodeProbe { mtime, len, is_v2 });
    }
    result
}

/// Choose an OpenCode 2 binary from `candidates` when more than one distinct installation exists,
/// bounded by `total_budget` across the entire loop (#1111).
///
/// With a single candidate, return it directly without spawning a probe: the turn's own
/// `required_flags` check will run it or report the OpenCode 1.x refusal. With multiple candidates,
/// pick the first whose `run --help` lists `--format` and `--standalone` before `total_budget`
/// expires; if none confirm 2.x (or the budget runs out), keep the first candidate in search order
/// so a leading 1.x still triggers the dedicated 1.x refusal and a leading broken launcher still
/// reports its own failure.
fn pick_opencode_candidate(candidates: Vec<PathBuf>, total_budget: Duration) -> Option<PathBuf> {
    pick_opencode_candidate_with(candidates, total_budget, std::time::Instant::now, probe_opencode_v2)
}

fn pick_opencode_candidate_with(
    candidates: Vec<PathBuf>,
    total_budget: Duration,
    mut now: impl FnMut() -> std::time::Instant,
    mut probe: impl FnMut(&Path, Duration) -> Option<bool>,
) -> Option<PathBuf> {
    if candidates.len() <= 1 {
        return candidates.into_iter().next();
    }
    let deadline = now() + total_budget;
    for candidate in &candidates {
        let Some(remaining) = deadline.checked_duration_since(now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        if probe(candidate, remaining.min(OPENCODE_PROBE_TIMEOUT)) == Some(true) {
            return Some(candidate.clone());
        }
    }
    candidates.into_iter().next()
}

/// The same file in the most recently changed sibling of its missing folder, if there is one.
fn moved_program(missing: &Path) -> Option<String> {
    let file = missing.file_name()?;
    let versions = missing.parent()?.parent()?;
    std::fs::read_dir(versions)
        .ok()?
        .flatten()
        .take(256)
        .map(|e| e.path().join(file))
        .filter(|p| p.is_file())
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
        .map(|p| p.display().to_string())
}

pub fn display_for(agent: &str) -> String {
    KNOWN.iter().find(|(id, _, _)| *id == agent).map(|(_, _, d)| d.to_string()).unwrap_or_else(|| agent.to_string())
}

/// The built-in adapter for an agent id (the plain one for agents without their own).
pub fn adapter_for(agent: &str) -> Arc<dyn AgentAdapter> {
    AgentAdapters::built_in().for_agent(agent)
}

/// The MCP server command handed to the CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct McpCommand {
    pub command: String,
    pub args: Vec<String>,
    /// Where the person's notes wait for a builder on this computer (`rebuild::notes`), so an
    /// agent with tool hooks can hand them over at its next step. None for remote runs.
    pub notes: Option<PathBuf>,
}

impl McpCommand {
    /// Our installed CLI (`craft-anything-cli mcp [--project <dir>] [--inbox <dir>]`). Remote runs
    /// use the name on the remote PATH and have no local project or inbox.
    /// The tool server a local run gets: this installation's own helper, pointed at `project`
    /// and, for a builder, its `inbox`.
    pub fn local(project: Option<PathBuf>, inbox: Option<PathBuf>) -> McpCommand {
        let command = craft_anything_platform::self_cli_path().map(|p| p.display().to_string()).unwrap_or_else(|| "craft-anything-cli".to_string());
        let mut args = vec!["mcp".to_string()];
        if let Some(p) = project {
            args.push("--project".into());
            args.push(p.display().to_string());
        }
        let notes = inbox.as_deref().map(crate::rebuild::notes::notes_dir);
        if let Some(i) = inbox {
            args.push("--inbox".into());
            args.push(i.display().to_string());
        }
        McpCommand { command, args, notes }
    }
}

/// Whether the `craft-anything-cli` a builder's tool server runs from (None: there isn't one) can
/// start. Without it the builder stops at its first approval with a stack trace (#91). A check
/// that ran out of time says nothing about the program, so the build goes ahead. Stopping the
/// build ends the check, as `ErrorCode::Cancelled`.
pub fn cli_can_start(cli: Option<&Path>, stop: &CancelToken) -> Result<(), ToolError> {
    const REINSTALL: &str = "Install the latest Craft Anything again: it keeps this helper next to the app. If you built the app yourself, run `cargo build -p craft-anything-cli` too.";
    let Some(cli) = cli else {
        return Err(ToolError::new(ErrorCode::EngineMissing, "Craft Anything's helper program (craft-anything-cli) is missing, so the builder can't start.")
            .with_remediation(REINSTALL));
    };
    let failed = |why: String| {
        ToolError::new(ErrorCode::EngineMissing, format!("Craft Anything's helper program at {} wouldn't start: {why}", cli.display()))
            .with_remediation(REINSTALL)
    };
    let stop = stop.clone();
    match Process::new(cli.as_os_str()).arg("--version").timeout(Duration::from_secs(30)).stdout_cap(64 * 1024).cancel_when(move || stop.is_cancelled()).run() {
        Ok(out) if out.success => Ok(()),
        Ok(out) => Err(failed(out.code.map_or_else(|| "it was stopped by the system".to_string(), |c| format!("it exited with code {c}")))),
        Err(e) if e.code == ErrorCode::TimedOut => Ok(()),
        Err(e) if e.code == ErrorCode::Cancelled => Err(e),
        Err(e) => Err(failed(e.message)),
    }
}

/// Whether a local build by `agent` in `cwd` can have our tool server: over ACP every agent is
/// handed it, else its adapter says.
pub fn check_builder_tools(adapter: &dyn AgentAdapter, agent: &str, options: &BackendOptions, cwd: &Path, stop: &CancelToken) -> Result<(), ToolError> {
    if selected_acp_args(adapter, agent, options).is_some() {
        return cli_can_start(craft_anything_platform::self_cli_path().as_deref(), stop);
    }
    adapter.check_native_options(options, Some(cwd))?;
    adapter.check_tool_server(stop)
}

/// The requested transport, shared by builder preflight and execution. ACP cannot carry explicit
/// catalogue model/variant selections yet, so those must pass the native adapter's checks.
fn selected_acp_args(adapter: &dyn AgentAdapter, agent: &str, options: &BackendOptions) -> Option<&'static [&'static str]> {
    if adapter.has_model_catalog() && !adapter.requires_acp() && (options.cli_model.is_some() || options.cli_thinking.is_some()) {
        return None;
    }
    acp::acp_args(agent).filter(|_| options.acp.unwrap_or_else(|| adapter.requires_acp()))
}

/// The permission-prompt tool a builder run routes its approvals through.
pub const APPROVAL_TOOL: &str = craft_anything_engine::tools::interaction_tools::APPROVE_TOOL;

/// What an agent run may do with files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Only analyse: no edits.
    Analyse,
    /// The same in Clean room (#564): the agent's own file, shell and web tools are refused outright,
    /// so it works only through our tool server, which keeps the original out of reach. It isn't
    /// left to the agent's defaults (they allow reads in its folder and may change).
    CleanRoomAnalyse,
    /// Build: read freely, edit through our approval tool (which asks the person when needed).
    Build,
    /// Build in Clean room: every read and edit goes through our approval tool, which keeps the
    /// original out of reach.
    CleanRoomBuild,
    /// A question about a build: read the project's files, change nothing, keep no session.
    Question,
    /// The same in Clean room: no file tools at all (the answer comes from what it knows and
    /// what the question says), so the original stays out of reach.
    CleanRoomQuestion,
}

/// argv (after the program) for one prompt.
pub fn build_args(
    adapter: &dyn AgentAdapter,
    opts: &BackendOptions,
    prompt: &str,
    preamble: &str,
    mcp: &McpCommand,
    resume: Option<&str>,
    access: Access,
) -> Vec<String> {
    args_for(adapter, opts, prompt, preamble, mcp, resume, access, None)
}

/// [`build_args`], with the message already written to `message_file` for an adapter that
/// [reads it there](AgentAdapter::reads_message_file).
#[expect(clippy::too_many_arguments, reason = "build_args' inputs and the file")]
fn args_for(
    adapter: &dyn AgentAdapter,
    opts: &BackendOptions,
    prompt: &str,
    preamble: &str,
    mcp: &McpCommand,
    resume: Option<&str>,
    access: Access,
    message_file: Option<&Path>,
) -> Vec<String> {
    // A leading dash would be read as a flag.
    let prompt = if prompt.starts_with('-') { format!(" {prompt}") } else { prompt.to_string() };
    let builder = matches!(access, Access::Build | Access::CleanRoomBuild);
    let question = matches!(access, Access::Question | Access::CleanRoomQuestion);
    let reads_checked = matches!(access, Access::CleanRoomBuild | Access::CleanRoomQuestion | Access::CleanRoomAnalyse);
    adapter.args(&ArgsCx { options: opts, prompt: &prompt, preamble, mcp, resume, builder, reads_checked, question, message_file })
}

/// The message written to a private file for one run, removed when the run is over.
struct MessageFile(PathBuf);

impl MessageFile {
    /// None when it couldn't be written: the message then goes in argv as before.
    fn write(dir: &Path, text: &str) -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = dir.join(format!("craft-anything-message-{}-{nanos}-{n}.txt", std::process::id()));
        match craft_anything_platform::fs::write_atomic_private(&path, text.as_bytes()) {
            Ok(()) => Some(Self(path)),
            Err(e) => {
                log::warn!("couldn't write the message to a file, so it goes on the command line: {}", e.message);
                None
            }
        }
    }
}

impl Drop for MessageFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a run may do with files: a question reads only, a builder builds, anything else analyses;
/// Deep mode or not decides whether the original is in reach (#564).
fn access_for(builder: bool, deep: bool, question: bool) -> Access {
    match (builder, deep, question) {
        (_, true, true) => Access::Question,
        (_, false, true) => Access::CleanRoomQuestion,
        (true, true, false) => Access::Build,
        (true, false, false) => Access::CleanRoomBuild,
        (false, true, false) => Access::Analyse,
        (false, false, false) => Access::CleanRoomAnalyse,
    }
}

/// Whether `program`'s help mentions every required flag (10 s limit, stdin closed); `None` when
/// the help couldn't be read (the program is missing, or too slow).
pub fn verify_flags(program: &str, help_args: &[&str], needed: &[&str]) -> Option<bool> {
    verify_flags_within(program, help_args, needed, Duration::from_secs(10))
}

/// [`verify_flags`] with a caller-chosen timeout.
fn verify_flags_within(program: &str, help_args: &[&str], needed: &[&str], timeout: Duration) -> Option<bool> {
    if needed.is_empty() {
        return Some(true);
    }
    match Process::new(program).args(help_args).timeout(timeout).stdout_cap(256 * 1024).run() {
        Ok(out) => {
            let text = format!("{}{}", out.stdout_text(), out.stderr_text());
            if needed.iter().all(|f| text.contains(f)) {
                return Some(true);
            }
            // A failed probe that printed no usage (a broken launcher) says nothing about the version.
            (out.code == Some(0) || text.to_ascii_lowercase().contains("usage")).then_some(false)
        }
        Err(_) => None,
    }
}

/// Parses one CLI's output stream: the adapter reads each line, this keeps what it learned.
pub struct StreamParser {
    adapter: Arc<dyn AgentAdapter>,
    pub session_id: Option<String>,
    /// The agent's own session for this run, kept even when it can't be resumed
    /// ([`AgentAdapter::resumes`]), so a turn that doesn't finish can be cleaned up
    /// ([`AgentAdapter::discard_unfinished`]).
    pub run_session: Option<String>,
    pub tool_names: HashMap<String, String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub saw_result: bool,
    /// The run was asked to continue a saved session the agent can't continue: it doesn't have it
    /// (it lives on another computer, or under another folder), or the session has grown too long
    /// to take another message. Either way it did nothing, and the next message starts a new one.
    pub session_missing: bool,
    /// A protocol fact about the failed turn, independent of the text shown to the person.
    pub failure: Option<TurnFailure>,
}

fn short_tool(name: &str) -> String {
    name.strip_prefix(&format!("mcp__{MCP_NAME}__")).or_else(|| name.strip_prefix(&format!("{MCP_NAME}__"))).unwrap_or(name).to_string()
}

fn find_evidence_id(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(pos) = rest.find("ev_") {
        let cand = rest.get(pos..pos + 67).unwrap_or_default();
        if craft_anything_evidence::is_evidence_id(cand) {
            return Some(cand.to_string());
        }
        rest = rest.get(pos + 3..).unwrap_or_default();
    }
    None
}

fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn summary_of(s: &str) -> String {
    s.chars().take(200).collect()
}

impl StreamParser {
    /// A parser for one run, reading lines the way `adapter` says.
    pub fn new(adapter: Arc<dyn AgentAdapter>) -> Self {
        StreamParser {
            adapter,
            session_id: None,
            run_session: None,
            tool_names: HashMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            saw_result: false,
            session_missing: false,
            failure: None,
        }
    }

    /// Events for one output line.
    pub fn line(&mut self, line: &str) -> Vec<AgentEvent> {
        if !self.adapter.streams_json() {
            return vec![AgentEvent::TextDelta { text: format!("{line}\n") }];
        }
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            // Non-JSON lines (warnings, banners) are shown as status, not answer text.
            let t = line.trim();
            return if t.is_empty() { Vec::new() } else { vec![AgentEvent::Status { text: summary_of(t) }] };
        };
        let adapter = self.adapter.clone();
        adapter.parse(self, &v)
    }

    /// A tool call began (adapters call this from `parse`).
    pub fn started(&mut self, id: &str, name: &str, input: Value) -> AgentEvent {
        let tool = short_tool(name);
        self.tool_names.insert(id.to_string(), tool.clone());
        AgentEvent::ToolStarted { call_id: id.to_string(), tool, input }
    }

    /// A tool call ended.
    pub fn finished(&mut self, id: &str, ok: bool, text: &str) -> AgentEvent {
        let tool = self.tool_names.get(id).cloned().unwrap_or_default();
        AgentEvent::ToolFinished { call_id: id.to_string(), tool, ok, summary: summary_of(text), evidence_id: find_evidence_id(text) }
    }
}

/// Everything needed to run one CLI backend.
#[derive(Debug, Clone)]
pub struct CliSpec {
    pub config: BackendConfig,
    pub options: BackendOptions,
    pub beginner: bool,
    /// The working folder (and, without `builder`, the investigation handed to our MCP server).
    pub project: Option<PathBuf>,
    /// The desktop's open targets, active last; the MCP child restores them before serving.
    pub targets: Vec<craft_anything_engine::target::TargetContext>,
    /// Build mode: the agent may edit files in the working folder.
    pub builder: Option<Builder>,
    /// A saved agent session to continue.
    pub resume: Option<String>,
    /// Deep mode: our MCP server runs in it, and a builder sees every tool and may read files
    /// anywhere. In Clean room a builder sees only Clean room's tools, and every file it reads
    /// goes through the approval policy.
    pub deep: bool,
    /// Replaces the default analysis preamble.
    pub preamble: Option<String>,
    /// How each agent CLI is driven.
    pub adapters: AgentAdapters,
    /// A question about a build: read-only, with a fresh session or an unkept fork, so the
    /// builder's own session is never changed. Only adapters that
    /// [answer questions](adapters::AgentAdapter::answers_questions) take it.
    pub question: bool,
    /// Where a failed run writes what's known about it ([`crate::failure_log`]). None writes no log.
    pub logs: Option<PathBuf>,
}

/// What a building run needs besides the working folder.
#[derive(Debug, Clone)]
pub struct Builder {
    /// The investigation project our MCP server keeps evidence in.
    pub investigation: Option<PathBuf>,
    /// Where questions and approvals for the person go.
    pub inbox: PathBuf,
}

/// Our MCP server for `spec`, in the run's mode whatever the saved settings say; a builder's lists
/// every tool in Deep mode.
fn mcp_for(spec: &CliSpec) -> McpCommand {
    let mut mcp = match &spec.builder {
        Some(b) => McpCommand::local(b.investigation.clone(), Some(b.inbox.clone())),
        None => McpCommand::local(spec.project.clone(), None),
    };
    mcp.args.push(if spec.deep { "--deep" } else { "--clean-room" }.into());
    if spec.deep && spec.builder.is_some() {
        mcp.args.push("--all-tools".into());
    }
    for target in spec.targets.iter().skip(spec.targets.len().saturating_sub(128)) {
        if let Ok(target) = serde_json::to_string(target) {
            mcp.args.extend(["--target".into(), target]);
        }
    }
    mcp
}

impl CliSpec {
    pub fn new(config: BackendConfig, options: BackendOptions, beginner: bool, project: Option<PathBuf>) -> Self {
        CliSpec {
            config,
            options,
            beginner,
            project,
            targets: Vec::new(),
            builder: None,
            resume: None,
            deep: false,
            preamble: None,
            logs: None,
            adapters: AgentAdapters::built_in(),
            question: false,
        }
    }
}

/// The conversation for a chat with an agent CLI: over ACP when the backend enables or requires
/// it and the agent speaks it (a local, non-building run), else one CLI run per message.
pub fn conversation(spec: CliSpec) -> Box<dyn Conversation> {
    match acp_for(&spec).filter(|_| spec.builder.is_none()) {
        // In Clean room the agent's own file, shell and web requests are refused, not put to the
        // person as a card they could allow with one click (#564).
        Some(c) if !spec.deep => Box::new(c.with_approver(acp::clean_room_chat_approver())),
        Some(c) => Box::new(c),
        None => Box::new(CliConversation::new(spec)),
    }
}

/// The conversation for a builder run: over ACP (permission requests decided by `approver`, the
/// approval policy) when the backend enables or requires it and the agent speaks it, else one
/// CLI run per message (approvals through our approval tool).
pub fn builder_conversation(spec: CliSpec, approver: acp::Approver) -> Box<dyn Conversation> {
    match acp_for(&spec) {
        Some(c) => Box::new(c.with_approver(approver)),
        None => Box::new(CliConversation::new(spec)),
    }
}

/// An ACP conversation for a local backend that enables or requires ACP. The adapter chooses
/// the tool restrictions for this access mode; questions omit MCP startup flags and never load
/// the builder's session. Unsupported routes return to the CLI runner, which refuses ACP-only agents.
fn acp_for(spec: &CliSpec) -> Option<AcpConversation> {
    let agent = spec.config.model.clone();
    let adapter = spec.adapters.for_agent(&agent);
    if spec.question && !adapter.answers_questions() {
        return None;
    }
    let acp_args = selected_acp_args(adapter.as_ref(), &agent, &spec.options)?;
    // No program to start: the plain run reports why.
    let program = program_of(&spec.config, &spec.options).ok()?;
    // Same modes as the plain runner, including Clean room chat (no builder, not deep).
    let access = access_for(spec.builder.is_some(), spec.deep, spec.question);
    let mut args = adapter.acp_options(&spec.options, access);
    args.extend(acp_args.iter().map(|a| a.to_string()));
    args.extend(acp::model_args(&agent, spec.options.cli_model.as_deref()));
    // After the mode words and model flag, still before a trailing subcommand (`stdio` for Grok).
    args.extend(adapter.acp_mode_options(&spec.options, access));
    let cwd = spec.project.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_else(std::env::temp_dir);
    let mcp = mcp_for(spec);
    if !spec.question {
        args.extend(adapter.acp_mcp_options(&mcp));
    }
    args.extend(adapter.acp_trailing().iter().map(|word| (*word).to_string()));
    let preamble = spec.preamble.clone().unwrap_or_else(|| crate::prompt::cli_preamble(spec.beginner));
    let session_config = adapter.acp_session_config(&spec.options);
    Some(
        AcpConversation::new(&spec.config.name, &agent, program, args, cwd, mcp, if spec.question { None } else { spec.resume.clone() })
            .with_validation(adapter.validate_options(&spec.options))
            .with_access_limit(adapter.validate_access(access))
            .with_adapter(adapter)
            .with_question(spec.question)
            .with_session_config(session_config)
            .with_preamble(preamble)
            .with_logs(spec.logs.clone()),
    )
}

/// A conversation backed by an agent CLI. Each message is one CLI run; OpenCode runs resume
/// the previous session.
pub struct CliConversation {
    spec: CliSpec,
    tx: Sender<AgentEvent>,
    rx: Receiver<AgentEvent>,
    busy: Arc<AtomicBool>,
    stop: Stop,
    session: Arc<Mutex<Option<String>>>,
    verified: Arc<Mutex<Option<bool>>>,
    /// The last run's saved session wasn't there (see [`Conversation::session_lost`]).
    lost: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<TurnFailure>>>,
}

impl CliConversation {
    /// A conversation run as `spec` says; with `spec.resume`, its first message continues that
    /// saved session.
    pub fn new(spec: CliSpec) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let session = Arc::new(Mutex::new(spec.resume.clone()));
        CliConversation {
            spec,
            tx,
            rx,
            busy: Arc::default(),
            stop: Stop::default(),
            session,
            verified: Arc::default(),
            lost: Arc::default(),
            failure: Arc::default(),
        }
    }

    /// The agent's session id once a run has reported it (to continue later).
    pub fn session_id(&self) -> Option<String> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn send_prompt(&mut self, text: &str, retry: bool) {
        if self.busy.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(AgentEvent::Error {
                message: "Still working on the last message.".into(),
                remediation: Some("Wait for it to finish or press stop.".into()),
                log: None,
            });
            return;
        }
        self.stop.reset();
        self.lost.store(false, Ordering::SeqCst);
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let (spec, tx, stop, busy) = (self.spec.clone(), self.tx.clone(), self.stop.clone(), self.busy.clone());
        let state = RunState { session: self.session.clone(), verified: self.verified.clone(), lost: self.lost.clone(), failure: self.failure.clone() };
        let text = text.to_string();
        let spawned = std::thread::Builder::new().name("ai-cli".into()).spawn(move || {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_cli(&spec, &text, retry, &tx, &stop, &state))).unwrap_or_else(|_| {
                let _ = tx.send(AgentEvent::Error { message: "The agent runner hit a bug and stopped safely.".into(), remediation: None, log: None });
                nothing_done(&spec.config.name)
            });
            end_turn(&busy, done, |e| {
                let _ = tx.send(e);
            });
        });
        if spawned.is_err() {
            let _ = self.tx.send(AgentEvent::Error { message: "Couldn't start a worker thread.".into(), remediation: None, log: None });
            end_turn(&self.busy, nothing_done(&self.spec.config.name), |e| {
                let _ = self.tx.send(e);
            });
        }
    }
}

/// The environment an agent program runs with. Our own CLI, started from inside the agent, calls
/// tools as an agent (not the person).
fn agent_env() -> Vec<(&'static str, String)> {
    vec![(craft_anything_engine::AGENT_ENV, "1".into())]
}

/// The run's shared state: the session it continues and reports, whether the agent's flags were
/// checked, and whether the session it was to continue was missing.
struct RunState {
    session: Arc<Mutex<Option<String>>>,
    verified: Arc<Mutex<Option<bool>>>,
    lost: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<TurnFailure>>>,
}

/// End a turn: take the next message first, then say the turn is done (`send(done)`), since
/// whoever reads `TurnDone` may send the next message at once. The other order refuses it ("Still
/// working") with no `TurnDone`, and the caller waits forever.
fn end_turn(busy: &AtomicBool, done: AgentEvent, send: impl FnOnce(AgentEvent)) {
    busy.store(false, Ordering::SeqCst);
    send(done);
}

/// The `TurnDone` that ends a turn of `backend` with no usage to report.
fn nothing_done(backend: &str) -> AgentEvent {
    AgentEvent::TurnDone { backend: backend.to_string(), input_tokens: 0, output_tokens: 0, tokens_unknown: false }
}

/// How long a turn's process may keep running after its stream already said the turn was done
/// (Claude Code's final `result` line, or another adapter's equivalent) before we stop waiting on
/// it. The turn is over once the stream says so; a shutdown hook or cleanup step that hangs after
/// that must not leave the build "Pausing" for as long as the idle timeout allows (hours, for a
/// builder turn, since a hung hook alone never touches stdout again to reset it).
const RESULT_GRACE: Duration = Duration::from_secs(5);

/// One message as one run of the agent's program on this computer, its events sent on `tx`
/// as they come. Returns the `TurnDone` that ends the turn, whatever happened, for the caller to
/// send once the conversation can take the next message. The session it reports is kept for the
/// next message; one it was asked to continue but doesn't have is forgotten and flagged in
/// `state.lost` before the error that says so is sent.
fn run_cli(spec: &CliSpec, text: &str, retry: bool, tx: &Sender<AgentEvent>, stop: &Stop, state: &RunState) -> AgentEvent {
    let RunState { session, verified, lost, failure } = state;
    let name = spec.config.name.clone();
    let agent = spec.config.model.clone();
    // One model request at a time in the whole app. An agent app decides its own requests, so its
    // whole turn takes the place, and the place is taken before its model check and its own
    // subprocesses start: a local model server usually answers one at a time, and a second turn
    // alongside makes both slower (and may make it swap models).
    let _turn = {
        let mut say = |text: String| {
            let _ = tx.send(AgentEvent::Status { text });
        };
        match crate::pace::one_at_a_time(&name, stop, &mut say) {
            Ok(turn) => turn,
            Err(_) => {
                let _ = tx.send(AgentEvent::Status { text: "Stopped.".into() });
                return nothing_done(&name);
            }
        }
    };
    let program = match program_of(&spec.config, &spec.options) {
        Ok(program) => program,
        Err(e) => {
            let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
            return nothing_done(&name);
        }
    };
    let mut adapter = spec.adapters.for_backend(&agent, &spec.options);
    if adapter.requires_acp() {
        let sign_in = adapter.sign_in_fix().map(|fix| format!(" {fix}")).unwrap_or_default();
        let _ = tx.send(AgentEvent::Error {
            message: format!("{name} requires a local ACP connection."),
            remediation: Some(format!("Run {} on this computer and do not disable ACP.{sign_in}", display_for(&agent))),
            log: None,
        });
        return nothing_done(&name);
    }
    // An access mode this agent can't hold (Clean room, for one whose reads we can't check) is
    // refused before anything else starts.
    if let Err(e) = adapter.validate_access(access_for(spec.builder.is_some(), spec.deep, spec.question)) {
        let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
        return nothing_done(&name);
    }
    // The folder the agent's process starts in below.
    let cwd = spec.project.clone().or_else(|| std::env::current_dir().ok());
    let checked = adapter.check_native_options(&spec.options, cwd.as_deref());
    if let Err(e) = checked {
        let event = if e.code == ErrorCode::Cancelled {
            AgentEvent::Status { text: "Stopped.".into() }
        } else {
            AgentEvent::Error { message: e.message, remediation: e.remediation, log: None }
        };
        let _ = tx.send(event);
        return nothing_done(&name);
    }
    if let Err(e) = adapter.validate_model(&spec.config, &spec.options, spec.project.as_deref(), stop) {
        let event = if e.code == ErrorCode::Cancelled {
            AgentEvent::Status { text: "Stopped.".into() }
        } else {
            AgentEvent::Error { message: e.message, remediation: e.remediation, log: None }
        };
        let _ = tx.send(event);
        return nothing_done(&name);
    }
    let (help, needed) = adapter.required_flags();
    if !needed.is_empty() {
        // Only a help with the flags is kept: anything else is checked again next turn, so a
        // program updated in place is seen.
        let checked = {
            let mut v = verified.lock().unwrap_or_else(PoisonError::into_inner);
            if *v != Some(true) {
                *v = verify_flags(&program, help, needed);
            }
            *v
        };
        let ok = checked == Some(true);
        if !ok && adapter.plain_fallback() {
            let _ = tx.send(AgentEvent::Status {
                text: format!("{program}'s help doesn't list {} here, so it runs with the plain adapter (prompt in, text out).", needed.join(" / ")),
            });
            adapter = Arc::new(adapters::Plain);
            // A saved session cannot be continued through the adapter that will actually run.
            // Forget it before retry chooses between the original request and a continuation.
            *session.lock().unwrap_or_else(PoisonError::into_inner) = None;
        } else if !ok {
            // Only a help that was read and lacks the flags says which version this is (#1111).
            if let Some((message, remediation)) = adapter.missing_flags_error().filter(|_| checked == Some(false)) {
                let _ = tx.send(AgentEvent::Error { message: message.into(), remediation: Some(remediation.into()), log: None });
                return nothing_done(&name);
            }
            let _ = tx.send(AgentEvent::Status { text: format!("Couldn't confirm that {program} has {}; trying it anyway.", needed.join(" / ")) });
        }
    }
    let preamble = spec.preamble.clone().unwrap_or_else(|| crate::prompt::cli_preamble(spec.beginner));
    let mcp = mcp_for(spec);
    let resume = session.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let text = if retry && adapter.resumes() && resume.is_some() { crate::failure::CONTINUE_TURN } else { text };
    let builder = spec.builder.is_some();
    // A question goes only to an agent that can be held to reading (a fallback adapter can't).
    if spec.question && !adapter.answers_questions() {
        let _ = tx.send(AgentEvent::Error {
            message: format!("{name} can't be kept to only reading here, so it isn't asked questions about a build."),
            remediation: Some("Ask with a local model server instead.".into()),
            log: None,
        });
        return nothing_done(&name);
    }
    let access = access_for(spec.builder.is_some(), spec.deep, spec.question);
    // Kept until the run is over.
    let message_file = adapter.reads_message_file().then(|| MessageFile::write(&std::env::temp_dir(), &format!("{preamble}{text}"))).flatten();
    let resume_arg = if adapter.resumes() { resume.as_deref() } else { None };
    let args = args_for(adapter.as_ref(), &spec.options, text, &preamble, &mcp, resume_arg, access, message_file.as_ref().map(|f| f.0.as_path()));
    let shown = FailureContext::new(&program, &args, text, spec);
    // A builder turn may take hours and sit silent for long stretches: Ghidra's first look at a big
    // game, an engine build, or the person answering a question. The run's own limits are wide
    // enough that nothing cuts a long clone short.
    let (turn, quiet) = if builder { (24 * 3600, 8 * 3600) } else { (30 * 60, 15 * 60) };
    let mut env = agent_env();
    match adapter.mcp_env(&mcp, access) {
        Ok(var) => env.extend(var),
        Err(e) => {
            let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
            return nothing_done(&name);
        }
    }
    let (prog, argv) = (program.clone(), args);
    let _ = tx.send(AgentEvent::Status { text: format!("Asking {}…", display_for(&agent)) });
    // Sessions earlier turns left behind when Craft Anything was killed mid-turn (#1115). Off this
    // thread: a delete can wait on the agent's own service.
    let records = spec.logs.as_deref().map(unfinished::dir_in);
    if let Some(dir) = records.clone() {
        let (adapters, tx3) = (spec.adapters.clone(), tx.clone());
        let _ = std::thread::Builder::new().name("unfinished-sessions".into()).spawn(move || {
            for text in unfinished::sweep(&dir, &adapters) {
                let _ = tx3.send(AgentEvent::Status { text });
            }
        });
    }
    // This turn's own session, recorded once the agent names it, for a sweep if we're killed.
    let records = records.filter(|_| adapter.discards_sessions());
    // Some once tried, recorded or not.
    let held: Arc<Mutex<Option<Option<unfinished::Held>>>> = Arc::new(Mutex::new(None));
    let (held2, agent2, program2) = (held.clone(), agent.clone(), program.clone());
    let parser = Arc::new(Mutex::new(StreamParser::new(adapter.clone())));
    let (p2, tx2, tx_err, lost2, failure2) = (parser.clone(), tx.clone(), tx.clone(), lost.clone(), failure.clone());
    let (stderr_parser, stderr_lost) = (parser.clone(), lost.clone());
    let stop2 = stop.clone();
    // Set once the stream's own terminal event is parsed, so the process is stopped `RESULT_GRACE`
    // after rather than whenever it happens to exit (its own shutdown hooks aren't ours to wait on).
    let result_seen: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
    let (result_seen2, result_seen3) = (result_seen.clone(), result_seen.clone());
    let mut proc =
        adapter.process(&prog).args(&argv).timeout(Duration::from_secs(spec.options.timeout_secs.unwrap_or(turn))).idle_timeout(Duration::from_secs(quiet));
    for (k, v) in &env {
        proc = proc.env(k, v.as_str());
    }
    let mut proc = proc
        .stdout_cap(4 * 1024 * 1024)
        .cancel_when(move || {
            let seen: Option<std::time::Instant> = *result_seen3.lock().unwrap_or_else(PoisonError::into_inner);
            stop2.is_stopped() || seen.is_some_and(|at| at.elapsed() >= RESULT_GRACE)
        })
        .on_stdout_line(move |l| {
            let mut p = p2.lock().unwrap_or_else(PoisonError::into_inner);
            let events = p.line(l);
            if let (Some(dir), Some(id)) = (&records, &p.run_session) {
                let mut h = held2.lock().unwrap_or_else(PoisonError::into_inner);
                if h.is_none() {
                    *h = Some(unfinished::Held::record(dir, &unfinished::Entry::new(&agent2, &program2, id)).ok());
                }
            }
            // Said before the error that follows it, so whoever reads the error can tell.
            if p.session_missing {
                lost2.store(true, Ordering::SeqCst);
            }
            if let Some(failed) = p.failure {
                *failure2.lock().unwrap_or_else(PoisonError::into_inner) = Some(failed);
            }
            if p.saw_result {
                let mut seen = result_seen2.lock().unwrap_or_else(PoisonError::into_inner);
                if seen.is_none() {
                    *seen = Some(std::time::Instant::now());
                }
            }
            for e in events {
                let _ = tx2.send(e);
            }
        })
        .on_stderr_line(move |l| {
            let mut p = stderr_parser.lock().unwrap_or_else(PoisonError::into_inner);
            let adapter = p.adapter.clone();
            let events = adapter.parse_stderr(&mut p, l);
            if p.session_missing {
                stderr_lost.store(true, Ordering::SeqCst);
            }
            drop(p);
            for event in events {
                let _ = tx_err.send(event);
            }
            if !l.trim().is_empty() {
                let _ = tx_err.send(AgentEvent::Output { text: l.to_string() });
            }
        })
        .remediation(format!("Install {}, or choose its program in Settings → AI.", display_for(&agent)));
    if let Some(p) = spec.project.as_ref() {
        proc = proc.cwd(p);
    }
    if adapter.prompt_on_stdin() {
        proc = proc.stdin_bytes(adapter.stdin_text(&preamble, text));
    }
    let result = proc.run();
    let p = parser.lock().unwrap_or_else(PoisonError::into_inner);
    if p.session_missing {
        // The id it reported is the one it couldn't find: the next message starts a new session.
        *session.lock().unwrap_or_else(PoisonError::into_inner) = None;
    } else if let Some(id) = &p.session_id {
        *session.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.clone());
    }
    // The stream already said the turn was done (its terminal `result` line): whatever ended the
    // process after that — our own cancellation once `RESULT_GRACE` passed, or a wall/idle
    // deadline that happened to fire in that same window — isn't a failure of the turn itself. A
    // genuine protocol failure (`p.failure`, handled above) and a deadline hit before any result
    // was parsed still are: this never excuses a turn that didn't finish.
    let ended_after_result = p.saw_result && matches!(result.as_ref().err().map(|e| e.code), Some(ErrorCode::Cancelled) | Some(ErrorCode::TimedOut));
    if p.failure.is_none() {
        let failed = match &result {
            Ok(out) if !out.success => Some(TurnFailure::process_exit(out.code)),
            Err(e) if e.code != ErrorCode::Cancelled && !ended_after_result => Some(TurnFailure::from_process(e)),
            _ => None,
        };
        *failure.lock().unwrap_or_else(PoisonError::into_inner) = failed;
    }
    let unfinished = match &result {
        Ok(out) => !out.success,
        Err(_) => true,
    };
    match result {
        // It said why already, and there's nothing more in its output to keep.
        Ok(_) if p.session_missing => {}
        Ok(out) if !out.success && !p.saw_result => {
            let _ = tx.send(shown.exit_event(&agent, &out));
        }
        Ok(out) if !out.success => {
            // The agent already said what went wrong; keep the rest for anyone looking into it.
            if let Some(path) = shown.save(&agent, Some(&out), None).0 {
                let _ = tx.send(AgentEvent::Status { text: format!("The details are in {}", path.display()) });
            }
        }
        Ok(_) => {}
        // The stream already said the turn was done; it's that result, not this cancellation or
        // deadline, that ends the turn. Whatever kept the process itself running past that (a
        // shutdown hook, logging, cleanup) isn't ours to wait on or report as a stop or a failure.
        Err(_) if ended_after_result => {}
        Err(e) if e.code == craft_anything_evidence::ErrorCode::Cancelled => {
            let _ = tx.send(AgentEvent::Status { text: "Stopped.".into() });
        }
        Err(e) => {
            let _ = tx.send(shown.error_event(&agent, e));
        }
    }
    // #1115: a turn that didn't finish leaves its session marked as running, and the agent's
    // background service may pick it up later and carry on with nobody watching.
    let held = held.lock().unwrap_or_else(PoisonError::into_inner).take().flatten();
    let gone = match &p.run_session {
        Some(id) if unfinished => match adapter.discard_unfinished(&program, id) {
            Ok(()) => true,
            Err(e) => {
                let fix = e.remediation.map(|r| format!(" {r}")).unwrap_or_default();
                let _ = tx.send(AgentEvent::Status { text: format!("Couldn't remove {}'s unfinished session {id}: {}.{fix}", display_for(&agent), e.message) });
                false
            }
        },
        _ => true,
    };
    // Kept (unlocked) when the delete failed, so a later sweep tries again.
    if gone && let Some(h) = held {
        h.done();
    }
    AgentEvent::TurnDone { backend: name, input_tokens: p.input_tokens, output_tokens: p.output_tokens, tokens_unknown: false }
}

/// What's needed to explain a failed CLI run: the command with the person's message left out, and
/// where to write the log.
struct FailureContext {
    command: String,
    check: String,
    backend: String,
    cwd: Option<PathBuf>,
    logs: Option<PathBuf>,
}

impl FailureContext {
    fn new(program: &str, args: &[String], message: &str, spec: &CliSpec) -> Self {
        use craft_anything_platform::process::printable_command;
        let message = message.trim();
        let args: Vec<String> = args
            .iter()
            .map(|a| if !message.is_empty() && a.contains(message) { format!("[your message, {} characters]", message.chars().count()) } else { a.clone() })
            .collect();
        FailureContext {
            command: printable_command(OsStr::new(program), &args),
            check: format!("{} --version", shell_quote(program)),
            backend: spec.config.name.clone(),
            cwd: spec.project.clone(),
            logs: spec.logs.clone(),
        }
    }

    /// Write the log. Returns its path, or what to tell the person when it couldn't be written.
    fn save(&self, agent: &str, out: Option<&craft_anything_platform::Output>, diagnosis: Option<&str>) -> (Option<PathBuf>, Option<String>) {
        self.save_with(agent, out, diagnosis, None)
    }

    fn save_with(
        &self,
        agent: &str,
        out: Option<&craft_anything_platform::Output>,
        diagnosis: Option<&str>,
        error: Option<&str>,
    ) -> (Option<PathBuf>, Option<String>) {
        let Some(dir) = &self.logs else { return (None, None) };
        let report = crate::failure_log::Report {
            what: format!("{} ({})", display_for(agent), self.backend),
            command: self.command.clone(),
            check: self.check.clone(),
            diagnosis: diagnosis.map(str::to_string),
            error: error.map(str::to_string),
            cwd: self.cwd.clone(),
            exit_code: out.and_then(|o| o.code),
            duration: out.map(|o| o.duration),
            stdout: out.map(|o| o.stdout.clone()).unwrap_or_default(),
            stderr: out.map(|o| o.stderr.clone()).unwrap_or_default(),
        };
        match crate::failure_log::write(dir, &report) {
            Ok(path) => {
                log::warn!("{} failed; details in {}", display_for(agent), path.display());
                (Some(path), None)
            }
            Err(e) => {
                log::warn!("couldn't write a failure log: {e}");
                (None, Some(format!("The details couldn't be saved: {e}")))
            }
        }
    }

    fn exit_event(&self, agent: &str, out: &craft_anything_platform::Output) -> AgentEvent {
        let name = display_for(agent);
        let plain = craft_anything_platform::process::nonzero_error_with(&name, out, Some(&self.command));
        let excerpt = craft_anything_platform::process::output_excerpt(&out.end_text());
        let (message, mut remediation) = {
            // Keep an excerpt of what the program printed when there's no remediation of its own.
            let _ = excerpt;
            (plain.message, plain.remediation.unwrap_or_default())
        };
        let (log, unsaved) = self.save(agent, Some(out), Some(&message));
        if let Some(u) = unsaved {
            remediation.push_str(&format!("\n\n{u}"));
        }
        AgentEvent::Error { message, remediation: Some(remediation), log }
    }

    fn error_event(&self, agent: &str, e: ToolError) -> AgentEvent {
        let details = e.details.as_ref().map(ToString::to_string);
        let text = match details {
            Some(d) => format!("{}\n{d}", e.message),
            None => e.message.clone(),
        };
        let (log, unsaved) = self.save_with(agent, None, None, Some(&text));
        let remediation = match (e.remediation, unsaved) {
            (Some(r), Some(u)) => Some(format!("{r}\n\n{u}")),
            (r, u) => r.or(u),
        };
        AgentEvent::Error { message: e.message, remediation, log }
    }
}

impl Conversation for CliConversation {
    fn retry(&mut self, text: &str) {
        self.send_prompt(text, true);
    }

    fn last_failure(&self) -> Option<TurnFailure> {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session_id(&self) -> Option<String> {
        CliConversation::session_id(self)
    }

    /// Set by the last run (see `run_cli`) and cleared when the next message is sent.
    fn session_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Runs the message on a thread of its own; a message while one is running is refused with an
    /// error event. Every turn ends with `TurnDone`, a runner that panics or can't start included,
    /// and the conversation takes the next message before that's sent: whoever reads it may send
    /// the next message at once (a session that wasn't there is followed by a fresh start).
    fn send(&mut self, text: &str) {
        self.send_prompt(text, false);
    }

    fn poll(&mut self) -> Vec<AgentEvent> {
        self.rx.try_iter().collect()
    }

    /// Agent CLIs ask for approval through their own UI; our MCP server refuses consent-gated
    /// tools unless it was started with `--allow-run`.
    fn answer_consent(&mut self, _call_id: &str, _allow: bool) {}

    fn stop(&mut self) {
        self.stop.stop();
    }

    fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

impl Drop for CliConversation {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #721: Codex's desktop app keeps its CLI in `bin/<build>/codex.exe` and moves it on every
    /// update; a backend set to the old path kept failing on a file that was gone.
    #[test]
    fn a_chosen_program_that_moved_with_an_update_is_found_again() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("Codex/bin");
        let new = bin.join("build-2").join("codex.exe");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, b"").unwrap();
        let gone = bin.join("build-1").join("codex.exe");
        let config = || BackendConfig { name: "Codex".into(), kind: crate::BackendKind::AgentCli, model: "codex".into(), base_url: None, enabled: true };
        let chosen = |p: &Path| BackendOptions { command: Some(p.display().to_string()), ..Default::default() };
        assert_eq!(program_of(&config(), &chosen(&gone)).unwrap(), new.display().to_string(), "the same file in the newer build folder");
        assert_eq!(program_of(&config(), &chosen(&new)).unwrap(), new.display().to_string(), "a path that's there is used as it is");
        let program = program_of(&config(), &chosen(&gone)).unwrap();
        assert_eq!(replaced_program(&chosen(&gone), &program), Some(gone.display().to_string()), "the gone path is named");
        assert_eq!(replaced_program(&chosen(&new), &new.display().to_string()), None, "nothing replaced");
        assert_eq!(replaced_program(&BackendOptions::default(), "codex"), None, "nothing saved");
        let bare = BackendOptions { command: Some("opencode.exe".into()), ..Default::default() };
        assert_eq!(replaced_program(&bare, "opencode"), None, "a bare name found as the same agent");
        let folder = new.parent().unwrap();
        assert_eq!(replaced_program(&chosen(folder), &new.display().to_string()), None, "a saved folder that's there isn't gone");
        assert_eq!(program_of(&config(), &BackendOptions::default()).unwrap(), "codex", "nothing chosen: the usual name");
        // #467: a saved app bundle is never started; the usual name is looked up instead.
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Codex.app");
        std::fs::create_dir_all(&bundle).unwrap();
        assert_eq!(program_of(&config(), &chosen(&bundle)).unwrap(), "codex", "an app bundle is not the program");
        let bare = BackendOptions { command: Some("my-codex".into()), ..Default::default() };
        assert_eq!(program_of(&config(), &bare).unwrap(), "my-codex", "a bare name is left to PATH");
    }

    /// #1111: when an OpenCode 1.x binary comes first on PATH and an OpenCode 2.x binary is later
    /// on PATH (or in the desktop app's CLI folder), skip 1.x and pick the 2.x program; when only
    /// 1.x is present, keep returning it so the run shows the clear 1.x refusal instead of
    /// claiming Claude desktop app.
    #[test]
    fn opencode_lookup_skips_v1_to_find_v2_later_on_path_or_in_desktop_folder() {
        let d = tempfile::tempdir().unwrap();
        let write_fake = |dir: &Path, name: &str, help_line: &str, exit_code: i32| {
            std::fs::create_dir_all(dir).unwrap();
            let file = if cfg!(windows) { format!("{name}.cmd") } else { name.to_string() };
            let path = dir.join(file);
            let script = if cfg!(windows) {
                format!("@echo off\r\necho {help_line}\r\nexit /b {exit_code}\r\n")
            } else {
                format!("#!/bin/sh\nprintf '%s\\n' '{help_line}'\nexit {exit_code}\n")
            };
            std::fs::write(&path, script).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            path
        };

        let v1_dir = d.path().join("v1");
        let v2_dir = d.path().join("v2");
        let broken_dir = d.path().join("broken");
        let v1 = write_fake(&v1_dir, "opencode", "Usage: opencode run --format --title --auto", 0);
        let v2 = write_fake(&v2_dir, "opencode", "Usage: opencode run --format --standalone --auto", 0);
        let broken = write_fake(&broken_dir, "opencode", "node: command not found", 1);

        let path = |dirs: &[&Path]| std::env::join_paths(dirs).ok();
        let no_desktop = |_: &str| None;
        let opencode = BackendConfig { name: "OpenCode".into(), kind: crate::BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
        let none = BackendOptions::default();

        // `is_opencode_name` matches bare OpenCode names only, never explicit paths or unrelated extensions.
        assert!(is_opencode_name("opencode") && is_opencode_name("OPENCODE") && is_opencode_name("opencode.cmd") && is_opencode_name("opencode.exe"));
        assert!(!is_opencode_name("opencode.bak"));
        assert!(!is_opencode_name(&v1.display().to_string()));
        let missing_explicit = d.path().join("missing").join(if cfg!(windows) { "opencode.exe" } else { "opencode" });
        assert_eq!(
            find_program_with_desktop(&missing_explicit.display().to_string(), path(&[&v2_dir]), Some(v2.clone()), OPENCODE_PROBE_TIMEOUT),
            None,
            "an explicit missing path must never fall back to the desktop CLI"
        );
        assert_eq!(
            find_program_with_desktop(&v1.display().to_string(), path(&[&v2_dir]), Some(v2.clone()), OPENCODE_PROBE_TIMEOUT),
            Some(v1.clone()),
            "an explicit existing v1 path must not be replaced with v2"
        );

        // PATH has 1.x before 2.x: discovery and execution both pick 2.x.
        assert_eq!(find_program_in("opencode", path(&[&v1_dir, &v2_dir])), Some(v2.clone()), "detection skips v1 for v2");
        assert_eq!(
            program_in_with_desktop(&opencode, &none, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(),
            v2.display().to_string(),
            "run skips v1 on PATH and returns full path to v2"
        );
        // Saved bare names ("opencode", "OPENCODE", and on Windows "opencode.cmd") skip v1 too.
        let bare = BackendOptions { command: Some("opencode".into()), ..Default::default() };
        assert_eq!(program_in_with_desktop(&opencode, &bare, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());
        if cfg!(windows) {
            let bare_cmd = BackendOptions { command: Some("opencode.cmd".into()), ..Default::default() };
            assert_eq!(program_in_with_desktop(&opencode, &bare_cmd, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());
        }

        // A missing saved path with no sibling falls back through `usual_program` to v2 on PATH.
        let gone_v1 = BackendOptions { command: Some(d.path().join("gone-ver").join("v1").join("opencode.exe").display().to_string()), ..Default::default() };
        assert_eq!(program_in_with_desktop(&opencode, &gone_v1, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());

        // PATH already has 2.x first: keep the bare command name.
        assert_eq!(find_program_in("opencode", path(&[&v2_dir, &v1_dir])), Some(v2.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&v2_dir, &v1_dir]), no_desktop).unwrap(), "opencode");

        // Broken launcher before 2.x picks 2.x; without 2.x, search order is preserved so
        // `[v1, broken]` keeps v1 (triggers 1.x refusal) and `[broken, v1]` keeps broken.
        assert_eq!(find_program_in("opencode", path(&[&broken_dir, &v2_dir])), Some(v2.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&broken_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());
        assert_eq!(find_program_in("opencode", path(&[&v1_dir, &broken_dir])), Some(v1.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&v1_dir, &broken_dir]), no_desktop).unwrap(), "opencode");
        assert_eq!(find_program_in("opencode", path(&[&broken_dir, &v1_dir])), Some(broken.clone()));

        // Only 1.x on PATH: do not fail with Claude's desktop-app error; keep v1 so the run's
        // required_flags check gives the dedicated OpenCode 1.x refusal.
        assert_eq!(find_program_in("opencode", path(&[&v1_dir])), Some(v1.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&v1_dir]), no_desktop).unwrap(), "opencode");

        // An explicitly chosen full path to 1.x stays untouched.
        let explicit_v1 = BackendOptions { command: Some(v1.display().to_string()), ..Default::default() };
        assert_eq!(program_in_with_desktop(&opencode, &explicit_v1, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v1.display().to_string());

        // PATH has only 1.x, while the desktop app's off-PATH CLI is 2.x: pick the desktop 2.x CLI.
        let desktop_dir = d.path().join("desktop");
        let desktop_v2 = write_fake(&desktop_dir, "opencode-cli", "Usage: opencode run --format --standalone --auto", 0);
        assert_eq!(find_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v2.clone()), OPENCODE_PROBE_TIMEOUT), Some(desktop_v2.clone()));
        assert_eq!(usual_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v2.clone())).unwrap(), Some(desktop_v2.display().to_string()));

        // PATH has 1.x and the desktop CLI is also 1.x: keep the first PATH entry so the dedicated
        // 1.x refusal still fires rather than throwing a Claude desktop error.
        let desktop_v1 = write_fake(&d.path().join("desktop-v1"), "opencode-cli", "Usage: opencode run --format --title --auto", 0);
        assert_eq!(find_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v1.clone()), OPENCODE_PROBE_TIMEOUT), Some(v1.clone()));
        assert_eq!(usual_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v1)).unwrap(), Some("opencode".to_string()));

        // Deduplication: when the desktop path (or a duplicate PATH entry with different case on
        // Windows) resolves to the same single file, no probe runs at all.
        let single_dir = d.path().join("single-counted");
        let single_log = d.path().join("single-runs.log");
        let write_counted = |dir: &Path, log: &Path, help_line: &str, exit_code: i32| {
            std::fs::create_dir_all(dir).unwrap();
            let file = if cfg!(windows) { "opencode.cmd" } else { "opencode" };
            let path = dir.join(file);
            let script = if cfg!(windows) {
                format!("@echo off\r\necho x>>\"{}\"\r\necho {help_line}\r\nexit /b {exit_code}\r\n", log.display())
            } else {
                format!("#!/bin/sh\necho x >> '{}'\nprintf '%s\\n' '{help_line}'\nexit {exit_code}\n", log.display())
            };
            std::fs::write(&path, script).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            path
        };
        let single = write_counted(&single_dir, &single_log, "Usage: opencode run --format --title --auto", 0);
        let alt_single = if cfg!(windows) { PathBuf::from(single.to_string_lossy().to_ascii_uppercase()) } else { single.clone() };
        assert_eq!(find_program_with_desktop("opencode", path(&[&single_dir, &single_dir]), Some(alt_single), OPENCODE_PROBE_TIMEOUT), Some(single));
        assert!(!single_log.exists(), "a single deduplicated candidate must not spawn a probe");

        // Caching & invalidation: repeated multi-candidate lookups reuse cached results, while an
        // in-place upgrade (changing size/mtime) invalidates the cache and picks the upgraded file.
        let c1_dir = d.path().join("cached-1");
        let c2_dir = d.path().join("cached-2");
        let c1_log = d.path().join("c1-runs.log");
        let c2_log = d.path().join("c2-runs.log");
        let _c1 = write_counted(&c1_dir, &c1_log, "Usage: opencode run --format --title", 0);
        let c2 = write_counted(&c2_dir, &c2_log, "Usage: opencode run --format --standalone", 0);
        assert_eq!(find_program_in("opencode", path(&[&c1_dir, &c2_dir])), Some(c2.clone()));
        assert_eq!(find_program_in("opencode", path(&[&c1_dir, &c2_dir])), Some(c2));
        let c1_runs = std::fs::read_to_string(&c1_log).unwrap_or_default().lines().count();
        let c2_runs = std::fs::read_to_string(&c2_log).unwrap_or_default().lines().count();
        assert_eq!((c1_runs, c2_runs), (1, 1), "second lookup must hit cache instead of respawning probes");

        // Upgrade c1 in place to 2.x (longer help text changes file size): cache invalidates.
        let c1 = write_counted(&c1_dir, &c1_log, "Usage: opencode run --format --standalone --auto --extra", 0);
        assert_eq!(find_program_in("opencode", path(&[&c1_dir, &c2_dir])), Some(c1));
        assert_eq!(std::fs::read_to_string(&c1_log).unwrap_or_default().lines().count(), 2, "upgraded candidate is re-probed once");

        // Inconclusive probes (`None`, such as a broken launcher) are never cached.
        let inc_dir = d.path().join("inconclusive");
        let inc_log = d.path().join("inc-runs.log");
        let inc = write_counted(&inc_dir, &inc_log, "node: command not found", 1);
        assert_eq!(find_program_in("opencode", path(&[&inc_dir, &v1_dir])), Some(inc.clone()));
        assert_eq!(find_program_in("opencode", path(&[&inc_dir, &v1_dir])), Some(inc));
        assert_eq!(std::fs::read_to_string(&inc_log).unwrap_or_default().lines().count(), 2, "inconclusive probes must not be cached");

        // Extensioned bare OpenCode names (e.g. saved `opencode.cmd` on Windows) still expand
        // across PATHEXT so a later `opencode.exe` or `opencode.bat` v2 installation is found.
        if cfg!(windows) {
            let cmd_v1_dir = d.path().join("ext-cmd-v1");
            let bat_v2_dir = d.path().join("ext-bat-v2");
            let exe_v2_dir = d.path().join("ext-exe-v2");
            std::fs::create_dir_all(&cmd_v1_dir).unwrap();
            std::fs::create_dir_all(&bat_v2_dir).unwrap();
            std::fs::create_dir_all(&exe_v2_dir).unwrap();
            let cmd_v1 = cmd_v1_dir.join("opencode.cmd");
            let bat_v2 = bat_v2_dir.join("opencode.bat");
            let exe_v2 = exe_v2_dir.join("opencode.exe");
            std::fs::write(&cmd_v1, "@echo off\r\necho Usage: opencode run --format --title\r\nexit /b 0\r\n").unwrap();
            std::fs::write(&bat_v2, "@echo off\r\necho Usage: opencode run --format --standalone\r\nexit /b 0\r\n").unwrap();
            std::fs::write(&exe_v2, b"").unwrap();
            let saved_cmd = BackendOptions { command: Some("opencode.cmd".into()), ..Default::default() };
            assert_eq!(
                program_in_with_desktop(&opencode, &saved_cmd, path(&[&cmd_v1_dir, &bat_v2_dir]), no_desktop).unwrap(),
                bat_v2.display().to_string(),
                "saved opencode.cmd expands PATHEXT to find v2 under another extension"
            );
            let collected = opencode_candidates("opencode.cmd", path(&[&cmd_v1_dir, &exe_v2_dir]), None);
            assert_eq!(collected, vec![cmd_v1.clone(), exe_v2.clone()], "saved opencode.cmd collects later opencode.exe");
            let picked = pick_opencode_candidate_with(collected, OPENCODE_PROBE_BUDGET, std::time::Instant::now, |p, _| Some(p == exe_v2));
            assert_eq!(picked, Some(exe_v2), "saved opencode.cmd picks v2 opencode.exe");
        }
    }

    /// #1111: multi-candidate OpenCode probing enforces a shared total budget across candidates
    /// (passing only the remaining time to each probe) so discovery stays inside `detect_all`'s
    /// 1.5 s window and falls back to the first candidate in search order when the budget runs out.
    #[test]
    fn opencode_candidate_probing_enforces_shared_total_budget() {
        use std::cell::Cell;
        let t0 = std::time::Instant::now();
        let clock = Cell::new(t0);
        let c1 = PathBuf::from("v1/opencode");
        let c2 = PathBuf::from("v2-slow/opencode");
        let c3 = PathBuf::from("v2-unreached/opencode");

        // Budget 900 ms: c1 spends 800 ms (v1), c2 gets only 100 ms remaining and times out, c3
        // is never probed, and selection falls back to c1 (search order).
        let mut seen_timeouts = Vec::new();
        let picked = pick_opencode_candidate_with(
            vec![c1.clone(), c2.clone(), c3.clone()],
            Duration::from_millis(900),
            || clock.get(),
            |cand, timeout| {
                seen_timeouts.push((cand.to_path_buf(), timeout));
                if cand == c1 {
                    clock.set(clock.get() + Duration::from_millis(800));
                    Some(false)
                } else {
                    clock.set(clock.get() + timeout);
                    None
                }
            },
        );
        assert_eq!(picked, Some(c1.clone()), "exhausted budget falls back to first candidate");
        assert_eq!(seen_timeouts, vec![(c1.clone(), Duration::from_millis(900)), (c2.clone(), Duration::from_millis(100))]);

        // Within budget: c1 spends 400 ms (v1), c2 gets 500 ms remaining and confirms v2.
        clock.set(t0);
        let mut seen_within = Vec::new();
        let picked = pick_opencode_candidate_with(
            vec![c1.clone(), c2.clone()],
            Duration::from_millis(900),
            || clock.get(),
            |cand, timeout| {
                seen_within.push((cand.to_path_buf(), timeout));
                if cand == c1 {
                    clock.set(clock.get() + Duration::from_millis(400));
                    Some(false)
                } else {
                    clock.set(clock.get() + Duration::from_millis(100));
                    Some(true)
                }
            },
        );
        assert_eq!(picked, Some(c2.clone()), "v2 confirmed within shared budget wins");
        assert_eq!(seen_within, vec![(c1, Duration::from_millis(900)), (c2, Duration::from_millis(500))]);
    }

    use crate::BackendKind;

    /// Explicit OpenCode picks run natively, where the tool server comes through inline config.
    #[test]
    fn explicit_opencode_picks_run_natively_with_our_tools() {
        let adapter = adapter_for("opencode");
        let defaults = BackendOptions { acp: Some(true), ..Default::default() };
        assert!(selected_acp_args(adapter.as_ref(), "opencode", &defaults).is_some());
        for (model, thinking) in [(Some("test/model"), None), (None, Some(crate::Effort::High)), (Some("test/model"), Some(crate::Effort::Max))] {
            for acp in [false, true] {
                let options = BackendOptions { cli_model: model.map(str::to_string), cli_thinking: thinking, acp: Some(acp), ..Default::default() };
                assert!(selected_acp_args(adapter.as_ref(), "opencode", &options).is_none());
                assert!(adapter.check_native_options(&options, None).is_ok());
            }
        }
        let mcp = McpCommand { command: "craft-anything-cli".into(), args: vec![], notes: None };
        assert!(adapter.mcp_env(&mcp, Access::Build).unwrap().is_some());
    }

    /// A saved bare program name shares the desktop lookup, so it finds the same program.
    #[test]
    fn saved_bare_agent_names_share_the_usual_lookup() {
        let empty = std::env::join_paths(std::iter::empty::<&Path>()).ok();
        for (model, program, _) in KNOWN {
            let config = BackendConfig { name: "Agent test".into(), kind: BackendKind::AgentCli, model: (*model).into(), base_url: None, enabled: true };
            let options = BackendOptions { command: Some((*program).into()), ..Default::default() };
            assert_eq!(
                program_in(&config, &options, empty.clone()).unwrap(),
                program_in(&config, &BackendOptions::default(), empty.clone()).unwrap(),
                "{model}"
            );
        }
    }

    /// #1060: OpenCode's desktop app keeps its CLI in its own folder, as `opencode-cli.exe`.
    #[test]
    fn a_cli_inside_its_desktop_app_is_found() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(desktop_cli("opencode", Some(d.path())), None, "not installed");
        assert_eq!(desktop_cli("opencode", None), None, "not Windows");
        let cli = d.path().join(IN_DESKTOP_APP[0].1);
        std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
        std::fs::write(&cli, b"").unwrap();
        assert_eq!(desktop_cli("opencode", Some(d.path())), Some(cli));
        assert_eq!(desktop_cli("codex", Some(d.path())), None, "only the agents listed");
    }

    const UNFINISHED_CHILD_ENV: &str = "CRAFT_ANYTHING_TEST_UNFINISHED_CHILD";

    /// The stand-in agent of `a_stopped_turn_discards_its_session`: it names its session in
    /// OpenCode's format, then finishes or hangs as told. Run as an ordinary test, it does nothing.
    #[test]
    fn unfinished_child() {
        let Some(how) = std::env::var_os(UNFINISHED_CHILD_ENV) else { return };
        // On a line of its own: libtest has already written "test … ... " without a line break.
        println!("\n{}", json!({"type":"text","sessionID":"ses_child","part":{"text":"working"}}));
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        if how == "hang" {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    /// #1115: a turn stopped part-way removes the session it started, so the agent's background
    /// service can't pick it up again; a turn that finishes leaves its session alone.
    #[test]
    fn a_stopped_turn_discards_its_session() {
        struct StandIn {
            how: &'static str,
            discarded: Arc<Mutex<Vec<String>>>,
        }
        impl AgentAdapter for StandIn {
            /// Register the fixture without replacing any built-in agent.
            fn ids(&self) -> &'static [&'static str] {
                &["test-unfinished"]
            }
            /// Run only `unfinished_child` in this test program.
            fn args(&self, _cx: &ArgsCx) -> Vec<String> {
                ["--exact", "--test-threads=1", "--nocapture", "cli_agents::tests::unfinished_child"].map(String::from).to_vec()
            }
            fn streams_json(&self) -> bool {
                true
            }
            /// Tell the child how to behave (the runner hands the agent this variable).
            fn mcp_env(&self, _mcp: &McpCommand, _access: Access) -> Result<Option<(&'static str, String)>, ToolError> {
                Ok(Some((UNFINISHED_CHILD_ENV, self.how.to_string())))
            }
            /// Read the stream as OpenCode's adapter does.
            fn parse(&self, p: &mut StreamParser, v: &Value) -> Vec<AgentEvent> {
                adapters::OpenCode.parse(p, v)
            }
            /// It stands in for an agent whose sessions are deleted.
            fn discards_sessions(&self) -> bool {
                true
            }
            /// Record what would be deleted.
            fn discard_unfinished(&self, _program: &str, id: &str) -> Result<(), ToolError> {
                self.discarded.lock().unwrap_or_else(PoisonError::into_inner).push(id.to_string());
                Ok(())
            }
        }
        for (how, stopped) in [("hang", true), ("finish", false)] {
            let discarded = Arc::new(Mutex::new(Vec::new()));
            let config = BackendConfig { name: "Test".into(), kind: BackendKind::AgentCli, model: "test-unfinished".into(), base_url: None, enabled: true };
            let options = BackendOptions { command: Some(std::env::current_exe().unwrap().display().to_string()), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, None);
            let logs = tempfile::tempdir().unwrap();
            spec.logs = Some(logs.path().to_path_buf());
            spec.adapters.register(Arc::new(StandIn { how, discarded: discarded.clone() }));
            let mut c = CliConversation::new(spec);
            c.send("go");
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let mut all = Vec::new();
            while !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                assert!(std::time::Instant::now() < deadline, "{how}: no TurnDone: {all:?}");
                let got = c.poll();
                // Stopped once it's working, as Pause does.
                if stopped && got.iter().any(|e| matches!(e, AgentEvent::TextDelta { .. })) {
                    c.stop();
                }
                all.extend(got);
                std::thread::sleep(Duration::from_millis(10));
            }
            let want: &[&str] = if stopped { &["ses_child"] } else { &[] };
            assert_eq!(*discarded.lock().unwrap_or_else(PoisonError::into_inner), want, "{how}: {all:?}");
            // Its record of the session goes once the session is deleted or finished.
            let left = std::fs::read_dir(unfinished::dir_in(logs.path())).map(|rd| rd.flatten().count());
            assert_eq!(left.ok(), Some(0), "{how}: the session was recorded, then its record removed");
        }
    }

    /// Validation failures finish exactly once, preserving cancellation status and other error details.
    #[test]
    fn cancelled_model_validation_reports_stopped_and_other_failures_stay_errors() {
        struct RefusedModel(ErrorCode);
        impl AgentAdapter for RefusedModel {
            /// Register the fixture without replacing any built-in agent.
            fn ids(&self) -> &'static [&'static str] {
                &["test-validation"]
            }
            /// Fail the test if a rejected model reaches command construction.
            fn args(&self, _cx: &ArgsCx) -> Vec<String> {
                panic!("failed validation must not start the agent")
            }
            /// Return the selected validation failure without performing I/O.
            fn validate_model(&self, _config: &BackendConfig, _options: &BackendOptions, _directory: Option<&Path>, _stop: &Stop) -> Result<(), ToolError> {
                Err(ToolError::new(self.0, "Validation stopped").with_remediation("Reload the models."))
            }
        }
        for code in [ErrorCode::Cancelled, ErrorCode::BadInput, ErrorCode::TimedOut] {
            let config = BackendConfig { name: "Test".into(), kind: BackendKind::AgentCli, model: "test-validation".into(), base_url: None, enabled: true };
            let mut spec = CliSpec::new(config, BackendOptions::default(), false, None);
            spec.adapters.register(Arc::new(RefusedModel(code)));
            let mut conversation = CliConversation::new(spec);
            conversation.send("test");
            let events: Vec<_> = (0..2).map(|_| conversation.rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
            assert!(!conversation.is_busy(), "the next message is accepted before TurnDone");
            assert!(conversation.poll().is_empty(), "exactly one terminal event");
            if code == ErrorCode::Cancelled {
                assert!(matches!(events.as_slice(), [AgentEvent::Status { text }, AgentEvent::TurnDone { .. }] if text == "Stopped."), "{events:?}");
            } else {
                assert!(
                    matches!(events.as_slice(), [AgentEvent::Error { message, remediation: Some(help), log: None }, AgentEvent::TurnDone { .. }]
                    if message == "Validation stopped" && help == "Reload the models."),
                    "{events:?}"
                );
            }
            assert!(
                matches!(events.last(), Some(AgentEvent::TurnDone {
                backend, input_tokens: 0, output_tokens: 0, tokens_unknown: false,
            }) if backend == "Test"),
                "{events:?}"
            );
        }
    }

    fn mcp() -> McpCommand {
        McpCommand { command: "/opt/ca/craft-anything-cli".into(), args: vec!["mcp".into(), "--project".into(), "/p/x.cany".into()], notes: None }
    }

    fn failed(code: i32, stderr: &str) -> craft_anything_platform::Output {
        craft_anything_platform::Output {
            code: Some(code),
            success: false,
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            duration: Duration::from_millis(400),
        }
    }

    fn context(logs: Option<PathBuf>) -> FailureContext {
        let config = BackendConfig { name: "Mine".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
        let spec = CliSpec { logs, ..CliSpec::new(config, BackendOptions::default(), false, None) };
        let args = ["run".to_string(), "PRE private plans for my app".to_string()];
        FailureContext::new("opencode", &args, "private plans for my app", &spec)
    }

    #[test]
    fn a_failed_local_run_shows_its_output_and_command() {
        let dir = tempfile::tempdir().unwrap();
        let ev = context(Some(dir.path().to_path_buf())).exit_event("opencode", &failed(3, "first\nreal reason\n"));
        let AgentEvent::Error { message, remediation, log } = ev else { panic!("not an error") };
        let help = remediation.unwrap();
        assert!(message.contains("exit code 3: real reason"), "{message}");
        assert!(help.contains("first\nreal reason") && help.contains("run '[your message, 24 characters]'"), "{help}");
        assert!(log.is_some());
    }

    #[test]
    fn without_a_log_folder_nothing_is_written_and_a_failed_write_is_reported() {
        let ev = context(None).exit_event("opencode", &failed(1, "x"));
        assert!(matches!(ev, AgentEvent::Error { log: None, .. }));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, "").unwrap();
        let AgentEvent::Error { remediation, log, .. } = context(Some(file)).exit_event("opencode", &failed(1, "x")) else { panic!("not an error") };
        assert!(log.is_none());
        assert!(remediation.unwrap().contains("The details couldn't be saved"));
    }

    /// #564: chats take their access from the mode, as builds and questions do.
    #[test]
    fn a_run_gets_its_access_from_what_it_is_and_the_mode() {
        assert_eq!(access_for(false, true, false), Access::Analyse);
        assert_eq!(access_for(false, false, false), Access::CleanRoomAnalyse);
        assert_eq!(access_for(true, true, false), Access::Build);
        assert_eq!(access_for(true, false, false), Access::CleanRoomBuild);
        assert_eq!(access_for(false, true, true), Access::Question);
        assert_eq!(access_for(false, false, true), Access::CleanRoomQuestion);
        assert_eq!(access_for(true, false, true), Access::CleanRoomQuestion);
    }

    /// #564: an ACP chat in Clean room refuses the agent's own reads, writes, commands and fetches
    /// instead of putting them to the person.
    #[test]
    fn a_clean_room_acp_chat_refuses_the_agents_own_actions() {
        let approve = acp::clean_room_chat_approver();
        for tool in ["Read", "Write", "Bash", "WebFetch"] {
            assert!(!approve(tool, &serde_json::json!({"file_path": "/original/secret.txt"})), "{tool}");
        }
        assert!(approve("TodoWrite", &serde_json::Value::Null));
    }

    #[test]
    fn the_builder_tool_server_gets_the_mode_it_runs_in() {
        let spec = |deep, builder: bool| CliSpec {
            deep,
            builder: builder.then(|| Builder { investigation: None, inbox: PathBuf::from("/p/inbox") }),
            ..CliSpec::new(
                BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true },
                BackendOptions::default(),
                false,
                None,
            )
        };
        let args = |deep, builder| mcp_for(&spec(deep, builder)).args;
        assert!(args(true, true).contains(&"--all-tools".to_string()) && args(true, true).contains(&"--deep".to_string()));
        assert!(!args(false, true).contains(&"--all-tools".to_string()) && args(false, true).contains(&"--clean-room".to_string()));
        // A chat's server runs in the chat's mode too, whatever was saved.
        assert!(args(true, false).contains(&"--deep".to_string()) && !args(true, false).contains(&"--all-tools".to_string()));
        assert!(args(false, false).contains(&"--clean-room".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn generic_cli_runs_through_owned_process_and_streams_text() {
        // `echo` stands in for an unknown agent CLI: prompt via argv, stdout as text.
        let spec = CliSpec::new(
            BackendConfig { name: "Echo".into(), kind: BackendKind::AgentCli, model: "echo".into(), base_url: None, enabled: true },
            BackendOptions::default(),
            true,
            None,
        );
        let mut c = CliConversation::new(spec);
        c.send("hello there");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        let text: String = all.iter().filter_map(|e| if let AgentEvent::TextDelta { text } = e { Some(text.clone()) } else { None }).collect();
        assert!(text.contains("hello there"), "{all:?}");
        assert!(text.contains("Request"), "preamble is passed too");
    }

    #[cfg(unix)]
    #[test]
    fn a_retry_uses_the_adapter_selected_after_checking_required_flags() {
        retry_after_checking_flags(true);
    }

    #[cfg(unix)]
    #[test]
    fn a_first_retry_waits_for_the_actual_adapter_selection() {
        retry_after_checking_flags(false);
    }

    /// A stand-in agent whose run needs a flag: it continues a session with `--conversation <id>`
    /// and takes the message last.
    struct FlagAgent;

    impl AgentAdapter for FlagAgent {
        fn ids(&self) -> &'static [&'static str] {
            &["flag-agent"]
        }
        fn resumes(&self) -> bool {
            true
        }
        fn args(&self, cx: &ArgsCx) -> Vec<String> {
            let mut a = Vec::new();
            if let Some(id) = cx.resume {
                a.extend(["--conversation".to_string(), id.to_string()]);
            }
            a.extend(["--magic".to_string(), format!("{}{}", cx.preamble, cx.prompt)]);
            a
        }
        fn required_flags(&self) -> (&'static [&'static str], &'static [&'static str]) {
            (&["--help"], &["--magic"])
        }
    }

    #[cfg(unix)]
    fn retry_after_checking_flags(send_first: bool) {
        use std::os::unix::fs::PermissionsExt;
        for supported in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join("flag-agent");
            let help = if supported { "--magic --conversation" } else { "old command options" };
            let script = format!(
                "#!/bin/sh\nd=$(dirname \"$0\")\nif [ \"$1\" = --help ]; then echo '{help}'; exit 0; fi\nprintf '%s\\n' \"$@\" > \"$d/argv\"\necho run >> \"$d/runs\"\nexit 7\n"
            );
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let config = BackendConfig { name: "Flaggy".into(), kind: BackendKind::AgentCli, model: "flag-agent".into(), base_url: None, enabled: true };
            let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, None);
            spec.adapters.register(Arc::new(FlagAgent));
            spec.preamble = Some("P:".into());
            spec.resume = Some("saved".into());
            let mut c = CliConversation::new(spec);
            let finish = |c: &mut CliConversation| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut all = Vec::new();
                while !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                    assert!(std::time::Instant::now() < deadline, "no TurnDone: {all:?}");
                    all.extend(c.poll());
                    std::thread::sleep(Duration::from_millis(10));
                }
                all
            };
            let original = "Build the requested blue header.";
            if send_first {
                c.send(original);
                let first = finish(&mut c);
                assert!(first.iter().any(|e| matches!(e, AgentEvent::Error { .. })), "{first:?}");
            }
            c.retry(original);
            let retried = finish(&mut c);
            assert_eq!(retried.iter().any(|e| matches!(e, AgentEvent::Status { text } if text.contains("plain adapter"))), !supported);
            let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
            let expected = format!("P:{}", if supported { crate::failure::CONTINUE_TURN } else { original });
            assert_eq!(argv.lines().last(), Some(expected.as_str()), "supported={supported}: {argv}");
            assert_eq!(argv.contains("--conversation\nsaved\n"), supported, "{argv}");
            assert_eq!(std::fs::read_to_string(dir.path().join("runs")).unwrap(), if send_first { "run\nrun\n" } else { "run\n" });
        }
    }

    #[test]
    fn a_message_file_holds_the_message_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = MessageFile::write(dir.path(), "P:make a game").unwrap();
        let other = MessageFile::write(dir.path(), "another run").unwrap();
        assert_ne!(file.0, other.0, "two runs at once get two files");
        assert_eq!(std::fs::read_to_string(&file.0).unwrap(), "P:make a game");
        let path = file.0.clone();
        drop(file);
        assert!(!path.exists(), "removed when the run is over");
        std::fs::write(dir.path().join("a-file"), "").unwrap();
        assert!(MessageFile::write(&dir.path().join("a-file"), "x").is_none(), "a folder that can't be written: the message goes in argv");
    }

    const STDIN_ECHO_ENV: &str = "CRAFT_ANYTHING_TEST_STDIN_ECHO";

    /// Not a test on its own: when run as the child of the test above, writes its stdin to the
    /// file it's told to.
    #[test]
    fn stdin_echo_child() {
        if let Some(path) = std::env::var_os(STDIN_ECHO_ENV) {
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut got).unwrap();
            std::fs::write(path, got).unwrap();
        }
    }

    /// Whoever reads `TurnDone` may send the next message at once (a session that wasn't there is
    /// followed by a fresh start), so the conversation takes it before the turn is said to be
    /// done. The race this prevents lasts nanoseconds, too short to catch from outside, so the
    /// order is checked where it's made.
    #[test]
    fn a_turn_is_said_to_be_done_only_once_the_next_message_can_be_taken() {
        let busy = AtomicBool::new(true);
        let mut sent = None;
        end_turn(&busy, nothing_done("Claude"), |e| {
            assert!(!busy.load(Ordering::SeqCst), "TurnDone sent while still busy");
            sent = Some(e);
        });
        assert!(matches!(sent, Some(AgentEvent::TurnDone { .. })));
    }

    /// Message after message, each turn ends with `TurnDone`, with nothing refused as "still
    /// working" when the next is sent the moment the last is done.
    #[cfg(unix)]
    #[test]
    fn the_next_message_is_taken_as_soon_as_a_turn_is_done() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        let reply = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s1"}"#;
        std::fs::write(&program, format!("#!/bin/sh\ncat >/dev/null\necho '{reply}'\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = BackendConfig { name: "Claude".into(), kind: BackendKind::AgentCli, model: "claude-code".into(), base_url: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        for round in 0..25 {
            c.send("go");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut events = Vec::new();
            loop {
                let got = c.poll();
                let done = got.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. }));
                events.extend(got);
                if done {
                    assert!(!c.is_busy(), "round {round}: the turn was said to be done while still busy");
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "round {round}: no TurnDone: {events:?}");
                std::hint::spin_loop();
            }
            assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })), "round {round}: {events:?}");
        }
    }

    /// #91: a Mac app with no CLI beside it reached Claude Code, which stopped with a stack trace.
    #[test]
    fn a_missing_or_broken_helper_is_said_plainly() {
        let stop = CancelToken::default();
        let none = cli_can_start(None, &stop).unwrap_err();
        assert!(none.message.contains("craft-anything-cli") && none.message.contains("missing"), "{none:?}");
        assert!(none.remediation.as_deref().is_some_and(|r| r.contains("Install the latest")), "{none:?}");

        let dir = tempfile::tempdir().unwrap();
        let gone = cli_can_start(Some(&dir.path().join("craft-anything-cli")), &stop).unwrap_err();
        assert!(gone.message.contains("wouldn't start"), "{gone:?}");
        assert!(gone.remediation.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_is_judged_by_whether_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let helper = |name: &str, script: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, script).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let stop = CancelToken::default();
        assert!(cli_can_start(Some(&helper("good", "#!/bin/sh\necho 1.0\n")), &stop).is_ok());
        let bad = cli_can_start(Some(&helper("bad", "#!/bin/sh\nexit 3\n")), &stop).unwrap_err();
        assert!(bad.message.contains("exited with code 3"), "{bad:?}");
    }

    /// Stopping a build doesn't wait for a helper that hangs, and reads as stopped, not as broken.
    #[cfg(unix)]
    #[test]
    fn stopping_ends_the_check_of_a_hung_helper() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let hung = dir.path().join("hung");
        std::fs::write(&hung, "#!/bin/sh\nexec sleep 25\n").unwrap();
        std::fs::set_permissions(&hung, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stop = CancelToken::default();
        let stopper = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stopper.cancel();
        });
        let began = std::time::Instant::now();
        let e = cli_can_start(Some(&hung), &stop).unwrap_err();
        assert_eq!(e.code, ErrorCode::Cancelled, "{e:?}");
        assert!(began.elapsed() < Duration::from_secs(10), "it waited for the helper: {:?}", began.elapsed());
    }

    /// Agents that are never handed the tool server build without the helper.
    #[test]
    fn only_agents_handed_the_tool_server_need_the_helper() {
        // Aider is handed no tool server, so it needs no helper; it still needs a model or key
        // before it runs (#72), which its own tests cover.
        let aider = BackendOptions { cli_model: Some("anthropic/claude-sonnet-4".into()), ..Default::default() };
        for (agent, options) in [("gemini-cli", BackendOptions::default()), ("aider", aider), ("no-such-agent", BackendOptions::default())] {
            assert!(check_builder_tools(adapter_for(agent).as_ref(), agent, &options, Path::new("."), &CancelToken::default()).is_ok(), "{agent}");
        }
    }

    #[test]
    fn missing_cli_is_a_clear_error() {
        let spec = CliSpec::new(
            BackendConfig { name: "Nope".into(), kind: BackendKind::AgentCli, model: "no-such-agent-cli-xyz".into(), base_url: None, enabled: true },
            BackendOptions::default(),
            false,
            None,
        );
        let mut c = CliConversation::new(spec);
        c.send("x");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("isn't installed"))), "{all:?}");
    }

    /// #1111: OpenCode 1.x's `run --help` lists no `--standalone` and rejects it, so the turn is
    /// stopped with the fix before the program runs (it would print its usage and fail).
    #[cfg(unix)]
    #[test]
    fn opencode_1_is_refused_before_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("opencode");
        let ran = dir.path().join("ran");
        // OpenCode 1.x's help, and a run of it that leaves a mark so the test sees it happened.
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = run ] && [ \"$2\" = --help ]; then printf '%s\\n' '--format --title --auto'; exit 0; fi\ntouch '{}'\nexit 1\n",
            ran.display()
        );
        std::fs::write(&program, &script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        c.send("What does this program do?");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            all.iter().any(|e| matches!(
                e,
                AgentEvent::Error { message, remediation: Some(fix), .. }
                    if message.contains("OpenCode 1.x") && fix.contains("@opencode/cli")
            )),
            "{all:?}"
        );
        let said = |w: &str| all.iter().any(|e| matches!(e, AgentEvent::Status { text } if text.contains(w)));
        assert!(!said("trying it anyway"), "{all:?}");
        assert!(!ran.exists(), "OpenCode 1.x ran anyway: {all:?}");

        // Updated in place to OpenCode 2: the next turn checks again and runs it.
        let v2 = dir.path().join("opencode-v2");
        std::fs::write(&v2, script.replace("--format --title --auto", "--format --standalone")).unwrap();
        std::fs::set_permissions(&v2, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&v2, &program).unwrap();
        let all = one_turn(&mut c, "And now?");
        assert!(!all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("1.x"))), "{all:?}");
        assert!(ran.exists(), "OpenCode 2 didn't run: {all:?}");
    }

    /// A help probe that fails without printing usage (a broken launcher) isn't taken for
    /// OpenCode 1.x: the run goes on and shows its own failure.
    #[cfg(unix)]
    #[test]
    fn a_failed_help_probe_is_not_called_version_1() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("opencode");
        std::fs::write(&program, "#!/bin/sh\necho 'env: node: No such file or directory' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        let all = one_turn(&mut c, "What does this program do?");
        assert!(!all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("1.x"))), "{all:?}");
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Status { text } if text.contains("trying it anyway"))), "{all:?}");
    }

    /// Sends `text` and collects the turn's events up to its end. Only the Unix tests use it.
    #[cfg(unix)]
    fn one_turn(c: &mut CliConversation, text: &str) -> Vec<AgentEvent> {
        c.send(text);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        all
    }

    /// A help that couldn't be read (here, no program) isn't taken for OpenCode 1.x: the run goes
    /// on to say the program is missing.
    #[test]
    fn a_missing_opencode_is_not_called_version_1() {
        let config = BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
        let options = BackendOptions { command: Some("no-such-opencode-xyz".into()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        c.send("What does this program do?");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("isn't installed"))), "{all:?}");
        assert!(!all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("1.x"))), "{all:?}");
    }

    /// A fork's own agent: JSON lines of `{"say": …}`, registered under its id.
    struct EchoAgent;
    impl AgentAdapter for EchoAgent {
        fn ids(&self) -> &'static [&'static str] {
            &["echo-agent"]
        }
        fn args(&self, cx: &ArgsCx) -> Vec<String> {
            vec!["--json".into(), cx.prompt.to_string()]
        }
        fn parse(&self, _p: &mut StreamParser, v: &Value) -> Vec<AgentEvent> {
            v.get("say").and_then(Value::as_str).map(|t| AgentEvent::TextDelta { text: t.into() }).into_iter().collect()
        }
    }

    #[test]
    fn a_registered_adapter_drives_its_agent_and_unknown_ones_get_plain() {
        let mut reg = AgentAdapters::built_in();
        reg.register(Arc::new(EchoAgent));
        let echo = reg.for_agent("echo-agent");
        assert_eq!(build_args(echo.as_ref(), &BackendOptions::default(), "hi", "", &mcp(), None, Access::Analyse), ["--json", "hi"]);
        let mut p = StreamParser::new(echo);
        assert!(matches!(p.line(r#"{"say":"hello"}"#).as_slice(), [AgentEvent::TextDelta { text }] if text == "hello"));
        // Unknown agents stream their output as text; the built-ins keep their own adapters.
        assert!(!reg.for_agent("no-such-agent").streams_json());
        assert!(reg.for_agent("opencode").discards_sessions(), "a built-in keeps its own adapter");
        // Registering an adapter for an existing id replaces that one.
        reg.register(Arc::new(EchoAgent));
        assert_eq!(format!("{reg:?}"), r#"["opencode", "echo-agent"]"#);
    }

    #[test]
    fn mcp_target_handoff_is_bounded_and_keeps_the_active_target_last() {
        use craft_anything_engine::{TargetKind, target::TargetContext};
        let directory = tempfile::tempdir().unwrap();
        for count in [0, 128, 129, 130] {
            let config = BackendConfig { name: "Test".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
            let mut spec = CliSpec::new(config, BackendOptions::default(), false, None);
            spec.targets = (0..count)
                .map(|index| TargetContext {
                    path: directory.path().join(format!("target-{index}")),
                    sha256: format!("{index:064x}"),
                    kind: TargetKind::Elf,
                    raw: None,
                })
                .collect();
            let command = mcp_for(&spec);
            let shared: Vec<TargetContext> =
                command.args.windows(2).filter(|pair| pair[0] == "--target").map(|pair| serde_json::from_str(&pair[1]).unwrap()).collect();
            assert_eq!(shared.len(), count.min(128));
            assert_eq!(
                shared.iter().map(|target| &target.path).collect::<Vec<_>>(),
                spec.targets.iter().skip(count.saturating_sub(128)).map(|target| &target.path).collect::<Vec<_>>()
            );
            assert_eq!(shared.last().map(|target| &target.path), spec.targets.last().map(|target| &target.path));
        }
    }
}
