//! End-to-end tests: a tiny std TcpListener HTTP server stands in for the model APIs, and a real
//! engine runs the tools. No real network.

use super::*;
use craft_anything_platform::sync::Mutex;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

/// #1096, #1239: an AI's timeout_secs is its own limit on a streamed answer, starting included;
/// unset or 0 leaves the defaults.
#[test]
fn an_ais_own_timeout_bounds_its_streamed_answer() {
    let with = |timeout_secs| BackendOptions { timeout_secs, ..Default::default() };
    assert_eq!(stream_limit(&with(None)), None);
    assert_eq!(stream_limit(&with(Some(0))), None);
    assert_eq!(stream_limit(&with(Some(2700))), Some(std::time::Duration::from_secs(2700)));
}

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Seen {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
}

/// Serve canned responses `(status, content_type, body)` in order; record requests.
fn mock(responses: Vec<(u16, &'static str, String)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        let mut responses = responses.into_iter().peekable();
        while let Some((next_status, next_type, _)) = responses.peek() {
            let lists_next = *next_status == 200 && *next_type == "application/json";
            let Ok((stream, _)) = l.accept() else { return };
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
            // Scripted questions are model lists answered with a list. Any other question is a
            // window probe (crate::window) the test didn't script: say nothing, as a server that
            // doesn't report its window does, and keep the scripted answer for the request after.
            if line.starts_with("GET ") && !(lists_next && path.ends_with("/models")) {
                let mut w = stream;
                write!(w, "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").unwrap();
                w.flush().unwrap();
                continue;
            }
            let Some((status, ctype, reply)) = responses.next() else { return };
            let mut headers = Vec::new();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                let h = h.trim_end().to_string();
                if h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap();
                    }
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            let mut buf = vec![0; len];
            r.read_exact(&mut buf).unwrap();
            let body = serde_json::from_slice(&buf).unwrap_or(Value::Null);
            s2.lock().unwrap().push(Seen { path, headers, body });
            let mut w = stream;
            let reason = if status == 200 { "OK" } else { "Error" };
            // A client that hangs up early (a cancelled request) must not take the server down.
            let _ = write!(w, "HTTP/1.1 {status} {reason}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
            let _ = w.flush();
        }
    });
    (url, seen)
}

/// A stand-in server on a free port that answers every request (and any number of them, unlike
/// [`mock`]) with `status` and `body`; its `/v1` address.
pub(crate) fn serve(status: &'static str, body: &'static str) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
            if !got.is_empty() {
                let _ = write!(s, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            }
        }
    });
    base
}

/// #48: a coding agent's test only runs `--version`, and its report says so.
#[test]
fn a_coding_agent_test_says_it_only_checked_the_version() {
    let (h, _d) = hub();
    let config = BackendConfig { name: "Agent".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
    // cargo stands in for the agent's program: it's there wherever these tests run.
    let options = BackendOptions { command: Some("cargo".into()), ..Default::default() };
    h.add_backend_with(BackendEntry { config, options }).unwrap();
    let r = h.test_backend("Agent").unwrap();
    assert!(r.version_only && r.reply.starts_with("cargo "), "{r:?}");
    assert_eq!(serde_json::to_value(&r).unwrap()["version_only"], true, "the CLI's ai test prints it");
    assert_eq!((r.program.as_deref(), r.saved_program_replaced), (Some("cargo"), None), "the saved program ran");
}

/// #721: a saved path an update removed. A test that passes through the usual program says so, and
/// doctor doesn't blame PATH when nothing can be found.
#[test]
fn a_saved_program_that_is_gone_is_named_by_test_and_doctor() {
    let (h, _d) = hub();
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("old-build").join("agent").display().to_string();
    let backend = |name: &str, model: &str| BackendEntry {
        config: BackendConfig { name: name.into(), kind: BackendKind::AgentCli, model: model.into(), base_url: None, enabled: true },
        options: BackendOptions { command: Some(gone.clone()), ..Default::default() },
    };
    // cargo stands in for the agent's usual program: it's there wherever these tests run.
    h.add_backend_with(backend("Usual", "cargo")).unwrap();
    h.add_backend_with(backend("Nowhere", "no-such-agent-program")).unwrap();

    let r = h.test_backend("Usual").unwrap();
    assert_eq!((r.program.as_deref(), r.saved_program_replaced.as_deref()), (Some("cargo"), Some(gone.as_str())));

    let reach = h.check_reachability();
    let nowhere = reach.iter().find(|(name, _)| name == "Nowhere").map(|(_, r)| r.clone()).unwrap();
    assert_eq!(nowhere, Err(format!("there's no program at {gone}")));

    // What Settings says: each AI whose saved program is gone, and what runs instead. One whose
    // saved program is there, that has none saved, or that has nothing to run instead (doctor
    // says that one), isn't listed.
    let there = dir.path().join("agent-here");
    std::fs::write(&there, "").unwrap();
    let mut kept = backend("Kept", "cargo");
    kept.options.command = Some(there.display().to_string());
    h.add_backend_with(kept).unwrap();
    let mut usual = backend("Unsaved", "cargo");
    usual.options.command = None;
    h.add_backend_with(usual).unwrap();
    let replaced = h.replaced_programs();
    assert_eq!(replaced.get("Usual").map(String::as_str), Some("cargo"));
    assert!(!replaced.contains_key("Nowhere") && !replaced.contains_key("Kept") && !replaced.contains_key("Unsaved"), "{replaced:?}");
}

/// Every known agent with an adapter of its own is offered when adding a coding agent.
#[test]
fn every_agent_with_its_own_adapter_is_offered() {
    let adapters = cli_agents::adapters::AgentAdapters::built_in();
    let own: Vec<&str> = cli_agents::KNOWN.iter().map(|(id, _, _)| *id).filter(|id| adapters.for_agent(id).ids().contains(id)).collect();
    assert!(own.contains(&"opencode"), "{own:?}");
    for id in own {
        assert!(BackendKind::AgentCli.suggested_models().contains(&id), "{id} isn't offered");
    }
}

/// #37: doctor asks a local server for its models instead of trusting an open port.
#[test]
fn a_local_server_is_reachable_only_when_it_lists_models() {
    let (h, _d) = hub();
    add(&h, "Web page", BackendKind::OpenaiCompatible, &serve("404 Not Found", "404 page not found"));
    add(&h, "Real", BackendKind::OpenaiCompatible, &serve("200 OK", r#"{"data":[{"id":"qwen3-8b"}]}"#));
    let reach = h.check_reachability();
    let of = |n: &str| reach.iter().find(|(name, _)| name == n).map(|(_, r)| r.clone()).unwrap();
    assert!(of("Web page").is_err_and(|e| e.contains("404 page not found")), "{reach:?}");
    assert!(of("Real").is_ok(), "{reach:?}");
}

fn chat_sse(chunks: &[Value]) -> String {
    let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    s.push_str("data: [DONE]\n\n");
    s
}

fn hub() -> (AiHub, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::new(craft_anything_engine::testing::session()));
    let h = AiHub::with_stores(engine, dir.path().join("config.toml"));
    (h, dir)
}

/// A named backend stays off for chat, including before API or agent setup can run.
#[test]
fn disabled_backends_are_refused_when_chat_starts() {
    let (h, _dir) = hub();
    for kind in [BackendKind::OpenaiCompatible, BackendKind::AgentCli] {
        let base_url = if kind == BackendKind::OpenaiCompatible { "http://127.0.0.1:not-a-port/v1" } else { "http://127.0.0.1:0/v1" };
        h.add_backend(BackendConfig { name: "Off".into(), kind, model: "no-such-agent".into(), base_url: Some(base_url.into()), enabled: false }).unwrap();
        let error = h.start(Some("Off"), false).err().expect("chat must refuse a disabled backend");
        assert_eq!(error.code, ErrorCode::BadSettings);
        assert!(error.message.contains("Off") && error.message.contains("turned off"), "{error:?}");
        assert!(error.remediation.as_deref().is_some_and(|s| s.contains("Settings → AI")), "{error:?}");
    }
}

/// R2.9: an API backend's kept transcript is resumed only in the mode that saved it.
#[test]
fn an_api_transcript_is_resumed_only_in_its_mode() {
    let (h, dir) = hub();
    h.add_backend(BackendConfig {
        name: "Local".into(),
        kind: BackendKind::OpenaiCompatible,
        model: "test-model".into(),
        base_url: Some("http://127.0.0.1:0/v1".into()),
        enabled: true,
    })
    .unwrap();
    let entry = h.entry("Local").unwrap();
    let path = dir.path().join("transcript.json");
    let history = vec![crate::model::Msg::user_text("a Deep conversation")];
    crate::context::save(&path, &history, true).unwrap();
    assert!(h.start_builder(&entry, false, Some(path.clone()), true, None).unwrap().resumed(), "Deep continues a Deep transcript");
    assert!(!h.start_builder(&entry, false, Some(path.clone()), false, None).unwrap().resumed(), "Clean room starts fresh");
    crate::context::save(&path, &history, false).unwrap();
    assert!(!h.start_builder(&entry, false, Some(path), true, None).unwrap().resumed(), "Deep doesn't continue a Clean room transcript");
}

/// Compare checks either position; enabled named and automatic chat choices still work.
#[test]
fn disabled_backends_are_refused_on_either_side_of_compare() {
    let (h, _dir) = hub();
    for (name, enabled) in [("Off", false), ("On", true), ("Other", true)] {
        h.add_backend(BackendConfig {
            name: name.into(),
            kind: BackendKind::OpenaiCompatible,
            model: "test-model".into(),
            base_url: Some("http://127.0.0.1:0/v1".into()),
            enabled,
        })
        .unwrap();
    }
    for (left, right) in [("Off", "On"), ("On", "Off")] {
        let error = h.compare(left, right, true).err().expect("compare must refuse a disabled backend");
        assert_eq!(error.code, ErrorCode::BadSettings);
        assert!(error.message.contains("Off") && error.message.contains("turned off"), "{error:?}");
    }
    assert!(h.start(Some("On"), false).is_ok());
    assert!(h.start(None, false).is_ok());
    assert!(h.compare("On", "Other", false).is_ok());
    let unknown = h.start(Some("Missing"), false).err().unwrap();
    assert!(unknown.message.contains("No AI backend named"), "{unknown:?}");
}

/// A CLI stand-in checks saved selections, and an explicit one runs natively with our MCP server.
#[cfg(unix)]
#[test]
fn opencode_selection_is_validated_saved_and_run_natively_with_our_mcp_server() {
    use std::os::unix::fs::PermissionsExt;
    let (h, dir) = hub();
    let program = dir.path().join("agent");
    let catalogue = dir.path().join("models.json");
    let seen = dir.path().join("arguments.txt");
    let quote = |p: &std::path::Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\napi) cat {};;\nrun) if [ \"$2\" = '--help' ]; then printf '%s\\n' '--format --standalone'; exit 0; fi; printf '%s\\n' \"$@\" > {}; cat \"$OPENCODE_CONFIG\" >> {}; printf 'done';;\n*) exit 8;;\nesac\n",
        quote(&catalogue),
        quote(&seen),
        quote(&seen)
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let model = json!({"id":"alias","providerID":"test","name":"Test","enabled":true,"type":"chat","variants":[{"id":"high"},{"id":"max"}]});
    std::fs::write(&catalogue, json!({"data":[model]}).to_string()).unwrap();
    let cfg = BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
    h.add_backend_with(BackendEntry {
        config: cfg,
        options: BackendOptions { command: Some(program.display().to_string()), acp: Some(true), ..Default::default() },
    })
    .unwrap();
    assert_eq!(h.model_choices("OpenCode").unwrap(), ["test/alias"]);
    assert!(h.set_agent_model("OpenCode", Some("test/alias"), Some(Effort::Max)).unwrap());
    let saved = AiConfig::from_settings(&Settings::load_from(&dir.path().join("config.toml")));
    assert_eq!(saved.get("OpenCode").unwrap().options.cli_thinking, Some(Effort::Max));
    assert_eq!(saved.get("OpenCode").unwrap().config.model, "opencode");
    let mut conversation = h.start(Some("OpenCode"), false).unwrap();
    conversation.send("test prompt");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    while conversation.is_busy() && Instant::now() < deadline {
        events.extend(conversation.poll());
        std::thread::sleep(Duration::from_millis(10));
    }
    events.extend(conversation.poll());
    events.retain(|event| !matches!(event, AgentEvent::Status { .. }));
    assert!(matches!(events.last(), Some(AgentEvent::TurnDone { .. })), "{events:?}");
    // The arguments, one per line, then the config file the run was handed.
    let ran = std::fs::read_to_string(&seen).unwrap();
    let args: Vec<&str> = ran.lines().collect();
    assert_eq!(args.get(..4), Some(["run", "--standalone", "--model", "test/alias#max"].as_slice()), "{ran}");
    let config: Value = serde_json::from_str(ran.lines().find(|l| l.starts_with("{\"mcp\"")).unwrap()).unwrap();
    assert_eq!(config["mcp"][cli_agents::MCP_NAME]["type"], "local", "the run gets our MCP server: {ran}");
    assert!(h.set_agent_model("OpenCode", Some("test/alias"), Some(Effort::Xhigh)).is_err());
    assert_eq!(h.options()["OpenCode"].cli_thinking, Some(Effort::Max), "a failed validation changes nothing");
    let stale = h.model_context("OpenCode").unwrap();
    h.set_enabled("OpenCode", false).unwrap();
    assert!(h.set_agent_selection(&stale, None, None).is_err(), "a late picker cannot overwrite newer settings");
    std::fs::write(&catalogue, r#"{"data":[]}"#).unwrap();
    assert!(h.set_model("OpenCode", "test/alias").is_err(), "removed models are not offered as a fallback");
    h.set_agent_model("OpenCode", None, None).unwrap();
    assert!(h.options()["OpenCode"].cli_model.is_none());
    assert!(h.options()["OpenCode"].cli_thinking.is_none());
}

/// Contention is an error, while an available session retains its actual optional project and remains saveable.
#[test]
fn model_context_distinguishes_a_busy_session_from_no_project() {
    use craft_anything_engine::project::{Project, Purpose};
    let (h, dir) = hub();
    let backend = BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
    h.add_backend(backend.clone()).unwrap();
    assert_eq!(h.model_context("OpenCode").unwrap().directory, None);
    let root = dir.path().join("test.cany");
    {
        let mut session = h.engine.session();
        session.open_project(Project::create(&root, "test", Purpose::Education).unwrap()).unwrap();
        assert!(h.model_context("OpenCode").is_err(), "lock contention must not capture a missing project");
    }
    let context = h.model_context("OpenCode").unwrap();
    assert_eq!(context.directory.as_ref(), Some(&root));
    assert_eq!(context.backend.config, backend);
    assert!(h.set_agent_selection(&context, None, None).unwrap(), "a capture after contention must remain saveable");
    assert!(h.model_context("missing").is_err());
}

#[test]
fn a_failed_save_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // The settings "file" can't be written: its folder is a file.
    std::fs::write(dir.path().join("blocked"), "").unwrap();
    let engine = Arc::new(Engine::new(craft_anything_engine::testing::session()));
    let h = AiHub::with_stores(engine, dir.path().join("blocked").join("config.toml"));
    let cfg = BackendConfig {
        name: "Kimi".into(),
        kind: BackendKind::OpenaiCompatible,
        model: "m".into(),
        base_url: Some("http://127.0.0.1:9/v1".into()),
        enabled: true,
    };
    assert!(h.add_backend(cfg).is_err());
    assert!(h.backends().is_empty(), "the app shows only what was saved");
}

/// #261: one unreadable entry made the whole [ai] section read as empty, and adding a backend
/// saved that over the backends and roles.
#[test]
fn ai_settings_that_cant_be_read_are_never_saved_over() {
    let (h, d) = hub();
    add(&h, "OpenCode", BackendKind::AgentCli, "http://127.0.0.1:9");
    add(&h, "Kimi K3.1 Pro", BackendKind::OpenaiCompatible, "http://127.0.0.1:9/v1");
    h.set_role(Role::Builder, Some("Kimi K3.1 Pro")).unwrap();
    let file = d.path().join("config.toml");
    let mut bad = h.engine.session().settings.clone();
    bad.ai.insert("backends".into(), toml::Value::String("not a table".into()));
    bad.save_to(&file).unwrap();
    h.engine.session().settings = bad;
    let before = std::fs::read(&file).unwrap();
    let cfg = BackendConfig {
        name: "Other".into(),
        kind: BackendKind::OpenaiCompatible,
        model: "m".into(),
        base_url: Some(serve("200 OK", r#"{"data":[{"id":"m"}]}"#)),
        enabled: true,
    };
    let e = h.add_backend(cfg).unwrap_err();
    assert_eq!(e.code, ErrorCode::BadSettings, "{e:?}");
    assert!(h.set_role(Role::Builder, None).is_err());
    assert!(h.set_enabled("OpenCode", false).is_err());
    assert!(h.remove_backend("OpenCode").is_err());
    assert!(h.set_model("OpenCode", "m").is_err());
    assert_eq!(std::fs::read(&file).unwrap(), before, "the settings file was changed");
}

#[test]
fn the_person_chooses_who_builds() {
    let (h, _d) = hub();
    add(&h, "OpenCode", BackendKind::AgentCli, "http://127.0.0.1:9");
    add(&h, "Kimi K3.1 Pro", BackendKind::OpenaiCompatible, "http://127.0.0.1:9/v1");
    assert_eq!(h.chosen(Role::Builder), None, "automatic until chosen");
    assert!(h.set_role(Role::Builder, Some("Nobody")).is_err(), "only a configured backend");
    h.set_role(Role::Builder, Some("Kimi K3.1 Pro")).unwrap();
    assert_eq!(h.chosen(Role::Builder).as_deref(), Some("Kimi K3.1 Pro"));
    // The extractor is chosen the same way, and has no default.
    assert_eq!(h.chosen(Role::Extractor), None);
    h.set_role(Role::Extractor, Some("Kimi K3.1 Pro")).unwrap();
    assert_eq!(h.chosen(Role::Extractor).as_deref(), Some("Kimi K3.1 Pro"));
    // A removed backend can't stay the builder.
    h.remove_backend("Kimi K3.1 Pro").unwrap();
    assert_eq!((h.chosen(Role::Builder), h.chosen(Role::Extractor)), (None, None));
    h.set_role(Role::Builder, Some("OpenCode")).unwrap();
    h.set_role(Role::Builder, None).unwrap();
    assert_eq!(h.chosen(Role::Builder), None, "back to automatic");
}

/// #53: an agent app installed where it isn't looked for gets its program set (and cleared).
#[test]
fn an_agent_apps_program_is_set_and_cleared() {
    let (h, _d) = hub();
    add(&h, "OpenCode", BackendKind::AgentCli, "http://127.0.0.1:9");
    let program = |h: &AiHub| h.options().get("OpenCode").and_then(|o| o.command.clone());
    assert_eq!(program(&h), None);
    assert!(h.set_command("OpenCode", Some("  /opt/oc/bin/opencode ")).unwrap());
    assert_eq!(program(&h).as_deref(), Some("/opt/oc/bin/opencode"));
    assert!(!h.set_command("Nobody", Some("/x")).unwrap(), "only a configured backend");
    assert!(h.set_command("OpenCode", Some(" ")).unwrap());
    assert_eq!(program(&h), None, "blank finds it by its usual name again");
}

/// #467: a folder or app bundle can't be an agent's program (the file picker returns
/// `Antigravity.app` on a Mac); it's refused and the saved program stays as it was.
#[test]
fn an_app_bundle_is_refused_as_an_agents_program() {
    let (h, d) = hub();
    add(&h, "OpenCode", BackendKind::AgentCli, "http://127.0.0.1:9");
    let program = |h: &AiHub| h.options().get("OpenCode").and_then(|o| o.command.clone());
    let bundle = d.path().join("Antigravity.app");
    std::fs::create_dir_all(bundle.join("Contents")).unwrap();
    let err = h.set_command("OpenCode", Some(&bundle.display().to_string())).unwrap_err();
    assert_eq!(err.code, ErrorCode::BadInput, "{err:?}");
    assert!(err.message.contains("is a folder"), "{}", err.message);
    assert_eq!(program(&h), None, "nothing is saved for a refused folder");
    // A file, and a bare name, are still accepted.
    let file = d.path().join("agy");
    std::fs::write(&file, "#!/bin/sh\n").unwrap();
    assert!(h.set_command("OpenCode", Some(&file.display().to_string())).unwrap());
    assert!(h.set_command("OpenCode", Some("agy")).unwrap());
    assert_eq!(program(&h).as_deref(), Some("agy"));
}

/// Two stand-in agents, one on and one off, that write a marker if run.
#[cfg(unix)]
fn off_and_on_agents() -> (AiHub, tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (h, dir) = hub();
    let marker = dir.path().join("ran.txt");
    let program = |name: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n", marker.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    };
    let agent = |name: &str, enabled: bool| BackendEntry {
        config: BackendConfig { name: name.into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled },
        options: BackendOptions { command: Some(program(name).display().to_string()), ..Default::default() },
    };
    h.add_backend_with(agent("Off", false)).unwrap();
    h.add_backend_with(agent("On", true)).unwrap();
    (h, dir, marker)
}

/// R2.9: `ai off` says nothing uses an AI, so a named chat must not start one that is turned off.
#[cfg(unix)]
#[test]
fn a_turned_off_ai_is_not_used_by_a_named_chat() {
    let (h, _d, marker) = off_and_on_agents();
    let err = h.start(Some("Off"), true).err().expect("the turned-off agent must not start");
    assert_eq!(err.code, ErrorCode::BadSettings, "{err:?}");
    assert!(err.message.contains("turned off"), "{}", err.message);
    assert!(err.remediation.as_deref().is_some_and(|r| r.contains("Settings") && r.contains("ai on")), "{err:?}");
    assert!(!marker.exists(), "the turned-off agent ran");
}

/// The off check covers both names before either comparison conversation runs.
#[cfg(unix)]
#[test]
fn a_comparison_checks_both_names_before_it_starts_either() {
    let (h, _d, marker) = off_and_on_agents();
    for (a, b) in [("Off", "On"), ("On", "Off")] {
        let err = h.compare(a, b, true).err().expect("a comparison with a turned-off name must not start");
        assert_eq!(err.code, ErrorCode::BadSettings, "{err:?}");
        assert!(err.message.contains("turned off"), "{}", err.message);
        assert!(!marker.exists(), "compare started {a} before checking the other name");
    }
}

/// A comparison naming a turned-off agent is refused in either order before the other side is
/// built: the message is about the choice, and no agent process is started.
#[cfg(unix)]
#[test]
fn a_comparison_does_not_build_the_other_backend_before_rejecting_the_off_one() {
    let (h, _d, marker) = off_and_on_agents();
    for (a, b) in [("On", "Off"), ("Off", "On")] {
        let err = h.compare(a, b, true).err().expect("a comparison with a turned-off name must not start");
        assert_eq!(err.code, ErrorCode::BadSettings, "{err:?}");
        assert!(err.message.contains("turned off"), "compare built {a} before checking the off name: {err:?}");
    }
    assert!(!marker.exists(), "no agent was run");
}

/// A named backend that is turned off is refused before anything is asked of it: the message is
/// about the choice, not about the server.
#[test]
fn a_turned_off_api_backend_is_refused_before_its_key() {
    let (h, _d) = hub();
    let off = BackendConfig {
        name: "Off".into(),
        kind: BackendKind::OpenaiCompatible,
        model: "test-model".into(),
        base_url: Some("http://127.0.0.1:9".into()),
        enabled: false,
    };
    h.add_backend(off).unwrap();
    let err = h.start(Some("Off"), true).err().expect("the turned-off API backend must not start");
    assert_eq!(err.code, ErrorCode::BadSettings, "{err:?}");
    assert!(err.message.contains("turned off"), "the server was asked first: {err:?}");
}

/// #423: a saved AI that is switched off isn't set up, so a copy found on the computer is offered
/// again (to be turned on); one that is on is left out.
#[test]
fn a_switched_off_agent_is_found_again() {
    let (h, _d) = hub();
    add(&h, "OpenCode", BackendKind::AgentCli, "http://127.0.0.1:9");
    let saved = h.backends().into_iter().next().unwrap();
    let found = |name: &str| Detected { suggestion: BackendConfig { name: name.into(), ..saved.clone() }, reason: "Found".into() };
    let offered =
        |h: &AiHub| leave_out_set_up(vec![found("OpenCode"), found("Qwen Code")], &h.backends()).into_iter().map(|d| d.suggestion.name).collect::<Vec<_>>();
    assert_eq!(offered(&h), ["Qwen Code"], "on: OpenCode is set up, so it isn't offered");
    h.set_enabled("OpenCode", false).unwrap();
    assert_eq!(offered(&h), ["OpenCode", "Qwen Code"], "off: it's found again, to be turned on");
    assert!(!is_on(&h.backends(), "OpenCode") && !is_on(&h.backends(), "Qwen Code"));
}

/// #123, #127: the model an AI uses is changed.
#[test]
fn an_ais_model_is_changed() {
    let (h, _d) = hub();
    let url = serve("200 OK", r#"{"object":"list","data":[{"id":"nomic-embed-text"},{"id":"qwen3:8b"}]}"#);
    h.add_server("Box", &url, Some("nomic-embed-text")).unwrap();
    assert_eq!(h.model_choices("Box").unwrap(), ["nomic-embed-text", "qwen3:8b"], "the server's own list");
    assert!(h.set_model("Box", " qwen3:8b ").unwrap());
    assert_eq!(h.backends().into_iter().find(|b| b.name == "Box").unwrap().model, "qwen3:8b");
    // An agent app's model is its own choice, validated against what its CLI lists; the picker
    // and the run are covered in opencode_selection_is_validated_saved_and_run_natively_with_our_mcp_server.
    let agent = BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, enabled: true };
    h.add_backend(agent).unwrap();
    assert!(h.set_model("OpenCode", "a-model-its-cli-doesnt-list").is_err(), "an agent app's model is checked against its own list");
}

/// #1813: a model server is sent a reasoning level only once the person chooses one.
#[test]
fn an_openai_style_ais_effort_is_sent_only_once_chosen() {
    use crate::model::{Msg, Stop, TurnRequest};
    let reply = || (200, "text/event-stream", chat_sse(&[json!({"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]})]));
    {
        let (h, _d) = hub();
        let (url, seen) = mock(vec![reply(), reply()]);
        let config = BackendConfig { name: "Box".into(), kind: BackendKind::OpenaiCompatible, model: "m".into(), base_url: Some(url), enabled: true };
        h.add_backend(config).unwrap();
        let ask = |h: &AiHub| {
            let mut slot = h.build_model(&h.entry("Box").unwrap()).unwrap();
            let messages = [Msg::user_text("hi")];
            let request = TurnRequest { system: "S", messages: &messages, tools: &[], effort: prompt::choose_effort(slot.effort), max_tokens: 100 };
            slot.model.turn(&request, &mut |_| {}, &Stop::default()).unwrap();
        };
        let effort = |h: &AiHub| crate::effort_in_use(&h.entry("Box").unwrap().config, h.options().get("Box"));
        assert_eq!(effort(&h), None, "nothing is sent until it's chosen");
        ask(&h);
        assert!(h.set_effort("Box", Some(Effort::Max)).is_err(), "max isn't one of OpenAI's levels");
        assert!(h.set_effort("Box", Some(Effort::Minimal)).unwrap());
        assert_eq!(effort(&h), Some(Effort::Minimal));
        ask(&h);
        let seen = seen.lock().unwrap();
        assert!(seen[0].body.get("reasoning_effort").is_none() && seen[0].body.get("reasoning").is_none(), "{}", seen[0].body);
        assert_eq!(seen[1].body.pointer("/reasoning_effort"), Some(&json!("minimal")), "{}", seen[1].body);
        drop(seen);
        assert!(h.set_effort("Box", None).unwrap());
        assert_eq!(effort(&h), None);
    }
}

/// A stand-in server that answers `GET <path>` from `routes` and 404 otherwise; its `/v1` address.
pub(crate) fn serve_routes(routes: &'static [(&'static str, &'static str)]) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&got);
            let path = head.split_whitespace().nth(1).unwrap_or_default().to_string();
            let (status, body) = routes.iter().find(|(p, _)| *p == path).map_or(("404 Not Found", "not here"), |(_, b)| ("200 OK", *b));
            let _ = write!(s, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    base
}

/// #1434: FastFlowLM's `/models` lists every model it can download; taking the first started a
/// 5.5 GB download and unloaded the model in use. A chat model the server says is loaded comes
/// first; without `/api/ps`, or with nothing loaded, the person chooses between several chat
/// models, and the only one is used.
#[test]
fn a_server_added_without_a_model_gets_the_one_it_has_loaded() {
    let (h, _d) = hub();
    const CATALOGUE: &str = r#"{"object":"list","data":[{"id":"deepseek-r1:8b"},{"id":"gemma3:1b"},{"id":"qwen3.8-mtp-uncensored:27b"}]}"#;
    let flm = serve_routes(&[
        ("/v1/models", CATALOGUE),
        ("/api/ps", r#"{"models":[{"name":"embed","model":"nomic-embed-text"},{"name":"qwen3.8-mtp-uncensored:27b","model":"qwen3.8-mtp-uncensored:27b"}]}"#),
    ]);
    assert_eq!(h.add_server("Npu", &flm, None).unwrap(), "qwen3.8-mtp-uncensored:27b", "the loaded chat model, not an embedding one");
    assert_eq!(h.add_server("Named", &flm, Some("gemma3:1b")).unwrap(), "gemma3:1b", "a named model still wins");
    let idle = serve_routes(&[("/v1/models", CATALOGUE), ("/api/ps", r#"{"models":[]}"#)]);
    let no_ps = serve_routes(&[("/v1/models", CATALOGUE)]);
    for (name, url) in [("Idle", &idle), ("Studio", &no_ps)] {
        let e = h.add_server(name, url, None).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadInput, "{name}: {e:?}");
        assert_eq!(models_to_choose(&e), ["deepseek-r1:8b", "gemma3:1b", "qwen3.8-mtp-uncensored:27b"], "{name}");
        assert!(e.message.contains("lists 3 chat models"), "{e:?}");
        assert!(e.remediation.as_deref().is_some_and(|r| r.contains("deepseek-r1:8b, gemma3:1b")), "{e:?}");
    }
    assert_eq!(h.add_server("Studio", &no_ps, Some("gemma3:1b")).unwrap(), "gemma3:1b", "the chosen one is added");
    // One chat model beside an embedding one: nothing to choose.
    let one = serve_routes(&[("/v1/models", r#"{"object":"list","data":[{"id":"nomic-embed-text"},{"id":"qwen3:8b"}]}"#)]);
    assert_eq!(h.add_server("One", &one, None).unwrap(), "qwen3:8b");
    assert!(models_to_choose(&ToolError::invalid("other")).is_empty(), "other errors offer nothing");
    let names: Vec<_> = h.backends().into_iter().map(|b| b.name).collect();
    assert!(!names.iter().any(|n| n == "Idle"), "nothing added while a choice is owed: {names:?}");
}

/// #54, #98: a server on another computer is added by its address, with a model that can chat
/// when none is named; one that doesn't answer with its models isn't added.
#[test]
fn a_server_is_added_by_its_address() {
    let (h, _d) = hub();
    let url = serve("200 OK", r#"{"object":"list","data":[{"id":"nomic-embed-text"},{"id":"qwen3:8b"}]}"#);
    assert_eq!(h.add_server(" Studio box ", &format!("{url}/"), None).unwrap(), "qwen3:8b");
    let b = h.backends().into_iter().find(|b| b.name == "Studio box").unwrap();
    assert_eq!((b.kind, b.model.as_str(), b.base_url.as_deref()), (BackendKind::OpenaiCompatible, "qwen3:8b", Some(url.as_str())));
    assert_eq!(h.add_server("Named", &url, Some("llama3")).unwrap(), "llama3", "a named model is kept");
    assert!(h.add_server("Web page", &serve("404 Not Found", "nope"), None).is_err(), "not a model server");
    assert!(h.add_server("Empty", &serve("200 OK", r#"{"object":"list","data":[]}"#), None).is_err(), "no models to use");
    let embeddings = serve("200 OK", r#"{"object":"list","data":[{"id":"nomic-embed-text"}]}"#);
    let error = h.add_server("Embeddings", &embeddings, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert!(error.message.contains("model that can chat"));
    assert!(h.add_server("No scheme", "192.168.1.20:11434/v1", None).is_err());
    assert!(h.add_server(" ", &url, None).is_err());
    assert_eq!(h.backends().len(), 2, "only the ones that answered");
}

/// #1429: a server that takes the request and doesn't list its models in time (still starting, or
/// loading a model) is told to wait, not to check its address, and the message isn't repeated.
#[test]
fn a_server_that_was_reached_but_slow_is_told_to_wait() {
    let (h, _d) = hub();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    // Accepts and holds the connection without answering, for longer than the test waits.
    std::thread::spawn(move || {
        let held: Vec<_> = l.incoming().take(1).flatten().collect();
        std::thread::sleep(Duration::from_secs(10));
        drop(held);
    });
    let e = h.add_server_within("Slow box", &url, None, Duration::from_secs(2), &Default::default()).unwrap_err();
    assert_eq!(e.code, ErrorCode::TimedOut, "{e:?}");
    let advice = e.remediation.clone().unwrap_or_default();
    assert!(advice.contains("was reached") && advice.contains("2 seconds") && advice.contains("loading a model"), "{advice}");
    assert!(!advice.contains("Check the address") && !advice.contains(&e.message), "{advice}");
    assert!(h.backends().is_empty(), "nothing added");
    // Nothing listening (port zero refuses): still told to check the address, without the message
    // again in brackets.
    let e = h.add_server("Nobody", "http://127.0.0.1:0/v1", None).unwrap_err();
    let advice = e.remediation.clone().unwrap_or_default();
    assert!(advice.contains("Check the address") && !advice.contains(&e.message), "{advice}");
}

/// #1429: adding a server that was reached but doesn't answer can be stopped while it's asked,
/// instead of waiting out the minute, and nothing is added.
#[test]
fn adding_a_slow_server_can_be_stopped() {
    let (h, _d) = hub();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let held: Vec<_> = l.incoming().take(1).flatten().collect();
        std::thread::sleep(Duration::from_secs(10));
        drop(held);
    });
    let cancel = craft_anything_engine::CancelToken::default();
    let later = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        later.cancel();
    });
    let started = std::time::Instant::now();
    let e = h.add_server_until("Slow box", &url, None, &cancel).unwrap_err();
    assert_eq!(e.code, ErrorCode::Cancelled, "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "stopped at once, not after the wait: {:?}", started.elapsed());
    assert!(e.remediation.is_none(), "a stop isn't a bad address: {e:?}");
    assert!(h.backends().is_empty(), "nothing added");
}

#[test]
fn a_backend_context_budget_reaches_the_model() {
    let (hub, dir) = hub();
    let table: toml::Table = toml::from_str(
        "[[backends]]\nname = \"Local\"\nkind = \"openai_compatible\"\nmodel = \"qwen3:8b\"\nbase_url = \"http://127.0.0.1:9/v1\"\ncontext_tokens = 8000\n",
    )
    .unwrap();
    let entry = AiConfig::from_table(&table).unwrap().backends.remove(0);
    hub.add_backend_with(entry).unwrap();
    let slot = hub.build_model(&hub.entry("Local").unwrap()).unwrap();
    assert_eq!(slot.context_tokens, 8000);
    let saved = AiConfig::from_settings(&Settings::load_from(&dir.path().join("config.toml")));
    assert_eq!(saved.get("Local").unwrap().options.context_tokens, Some(8000));
}

/// #374: a remote OpenAI-compatible service was treated as a local model: a 24K-token context
/// and a cost of nothing. Only a server on this computer or its network is local.
#[test]
fn only_a_server_on_this_computer_or_its_network_is_added() {
    let (h, _d) = hub();
    for (name, base) in [
        ("Ollama", "http://127.0.0.1:11434/v1"),
        ("LM Studio box", "http://192.168.1.20:1234/v1"),
        ("Docker Ollama", "http://ollama:11434/v1"),
        ("IPv6 link-local", "http://[fe80::1]:11434/v1"),
    ] {
        add(&h, name, BackendKind::OpenaiCompatible, base);
        assert!(h.build_model(&h.entry(name).unwrap()).unwrap().local, "{name} at {base}");
    }
    // A server off this network isn't one of yours: adding it is refused, in words.
    for (name, base) in [("Z.ai", "https://api.z.ai/api/coding/paas/v4"), ("Public vLLM", "http://8.8.8.8:8000/v1")] {
        let e = h.add_server(name, base, None).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadInput, "{name} at {base}");
        assert!(e.message.contains("not a server on this computer") && e.remediation.is_some(), "{e:?}");
    }
    h.add_backend(BackendConfig { name: "Default".into(), kind: BackendKind::OpenaiCompatible, model: String::new(), base_url: None, enabled: true }).unwrap();
    assert!(h.build_model(&h.entry("Default").unwrap()).unwrap().local, "no address means Ollama on this computer");
}

fn add(h: &AiHub, name: &str, kind: BackendKind, base: &str) {
    h.add_backend(BackendConfig { name: name.into(), kind, model: String::new(), base_url: Some(base.into()), enabled: true }).unwrap();
}

fn run(c: &mut Box<dyn Conversation>, text: &str) -> Vec<AgentEvent> {
    c.send(text);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut all = Vec::new();
    while Instant::now() < deadline {
        for e in c.poll() {
            let done = matches!(e, AgentEvent::TurnDone { .. });
            all.push(e);
            if done {
                return all;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out: {all:?}");
}

#[test]
fn openai_streaming_tool_loop() {
    let t1 = chat_sse(&[
        json!({"model":"gpt-x","choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"core_session_show","arguments":""}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":3}}),
    ]);
    let t2 = chat_sse(&[json!({"choices":[{"delta":{"content":"Nothing open."},"finish_reason":"stop"}]})]);
    let (url, seen) = mock(vec![(200, "text/event-stream", t1), (200, "text/event-stream", t2)]);
    let (h, _d) = hub();
    add(&h, "GPT", BackendKind::OpenaiCompatible, &url);
    let mut c = h.start(Some("GPT"), true).unwrap();
    let ev = run(&mut c, "status?");
    assert!(ev.iter().any(|e| matches!(e, AgentEvent::TextDelta { text } if text == "Nothing open.")));
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/chat/completions");
    assert_eq!(seen[0].body["stream_options"]["include_usage"], true);
    assert_eq!(seen[0].body["tool_choice"], "auto");
    let msgs = seen[1].body["messages"].as_array().unwrap();
    assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_a");
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[3]["tool_call_id"], "call_a");
}

#[test]
fn native_tool_stop_reasons_are_respected_before_execution() {
    for (finish, run_tool) in [("length", false), ("content_filter", false), ("stop", true), ("tool_calls", true)] {
        let first = chat_sse(&[
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call_a","type":"function","function":{"name":"core_session_show","arguments":"{}"}
            }]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":finish}]}),
        ]);
        let mut responses = vec![(200, "text/event-stream", first)];
        if finish != "content_filter" {
            let last = chat_sse(&[json!({"choices":[{"delta":{"content":"Done."},"finish_reason":"stop"}]})]);
            responses.push((200, "text/event-stream", last));
        }
        let (url, seen) = mock(responses);
        let (h, _dir) = hub();
        add(&h, "GPT", BackendKind::OpenaiCompatible, &url);
        let mut conversation = h.start(Some("GPT"), false).unwrap();
        let events = run(&mut conversation, "status?");
        let started = events.iter().filter(|event| matches!(event, AgentEvent::ToolStarted { .. })).count();
        let completed = events.iter().filter(|event| matches!(event, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "core_session_show")).count();
        assert_eq!(started, usize::from(run_tool), "finish_reason={finish}: {events:?}");
        assert_eq!(completed, usize::from(run_tool), "finish_reason={finish}: {events:?}");
        let seen = seen.lock().unwrap();
        if finish == "content_filter" {
            assert_eq!(seen.len(), 1, "a refused turn must not request a continuation");
            assert!(events.iter().any(|event| matches!(event, AgentEvent::Error { message, .. } if message.contains("declined"))));
        } else {
            assert_eq!(seen.len(), 2);
            let messages = seen[1].body["messages"].as_array().unwrap();
            let result = messages.last().unwrap();
            assert_eq!(result["role"], "tool");
            assert_eq!(result["tool_call_id"], "call_a");
            assert_eq!(result["content"].as_str().unwrap().starts_with("Not run: the reply hit the output limit"), finish == "length");
            assert!(events.iter().any(|event| matches!(event, AgentEvent::TextDelta { text } if text == "Done.")));
        }
    }
}

fn assert_unexecuted_native_tool_calls_are_paired(finish: &str) {
    let first = chat_sse(&[
        json!({"choices":[{"delta":{"content":"Stopped before executing.","tool_calls":[
            {"index":0,"id":"call_a","type":"function","function":{"name":"core_session_show","arguments":"{}"}},
            {"index":1,"id":"call_b","type":"function","function":{"name":"core_session_show","arguments":"{}"}}
        ]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":finish}]}),
    ]);
    let last = chat_sse(&[json!({"choices":[{"delta":{"content":"Done."},"finish_reason":"stop"}]})]);
    let (url, seen) = mock(vec![(200, "text/event-stream", first), (200, "text/event-stream", last)]);
    let (h, _dir) = hub();
    add(&h, "GPT", BackendKind::OpenaiCompatible, &url);
    let mut conversation = h.start(Some("GPT"), false).unwrap();
    let mut events = run(&mut conversation, "status?");
    if finish != "pause_turn" {
        assert_eq!(seen.lock().unwrap().len(), 1, "{finish} must wait for the next user turn");
        events.extend(run(&mut conversation, "Continue when ready."));
    }
    assert!(
        !events.iter().any(|event| matches!(event, AgentEvent::ToolStarted { .. } | AgentEvent::ToolFinished { .. } | AgentEvent::ConsentNeeded { .. })),
        "stopped calls must not run or ask for consent: {events:?}"
    );
    assert!(!events.iter().any(|event| matches!(event, AgentEvent::Error { .. })), "{events:?}");
    assert!(events.iter().any(|event| matches!(event, AgentEvent::TextDelta { text } if text == "Done.")), "{events:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{finish}: one stopped response and one continuation");
    let messages = seen[1].body["messages"].as_array().unwrap();
    let call_at = messages.iter().position(|message| message["tool_calls"].is_array()).unwrap();
    assert_eq!(messages[call_at]["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(messages[call_at]["content"], "Stopped before executing.");
    for (offset, id) in ["call_a", "call_b"].into_iter().enumerate() {
        let result = messages.get(call_at + offset + 1);
        assert_eq!(result.and_then(|message| message["role"].as_str()), Some("tool"), "{finish}: each retained call needs a result: {messages:?}");
        let result = result.unwrap();
        assert_eq!(result["tool_call_id"], id);
        assert!(result["content"].as_str().unwrap().starts_with("Not run:"), "{result:?}");
    }
    if finish == "pause_turn" {
        assert_eq!(messages.last().unwrap()["tool_call_id"], "call_b", "a pause continues without another user request");
    } else {
        assert_eq!(messages.last().unwrap()["role"], "user");
        assert_eq!(messages.last().unwrap()["content"], "Continue when ready.");
    }
}

#[test]
fn paused_native_tool_calls_keep_history_paired() {
    assert_unexecuted_native_tool_calls_are_paired("pause_turn");
}

#[test]
fn sequence_stopped_native_tool_calls_keep_history_paired() {
    assert_unexecuted_native_tool_calls_are_paired("stop_sequence");
}

#[test]
fn provider_stopped_native_tool_calls_keep_history_paired() {
    assert_unexecuted_native_tool_calls_are_paired("provider_stop");
}

#[test]
fn local_server_without_tools_falls_back_to_react() {
    let t1 = chat_sse(&[json!({"choices":[{"delta":{"content":"Thought: check\nAction: core_session_show\nAction Input: {}"},"finish_reason":"stop"}]})]);
    let t2 = chat_sse(&[json!({"choices":[{"delta":{"content":"Final Answer: nothing is open"},"finish_reason":"stop"}]})]);
    let (url, seen) = mock(vec![
        (400, "application/json", r#"{"error":{"message":"registry.ollama.ai/library/tiny does not support tools"}}"#.into()),
        (200, "text/event-stream", t1),
        (200, "text/event-stream", t2),
    ]);
    let (h, _d) = hub();
    add(&h, "Tiny", BackendKind::OpenaiCompatible, &format!("{url}/v1"));
    let mut c = h.start(Some("Tiny"), true).unwrap();
    let ev = run(&mut c, "status?");
    assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "core_session_show")), "{ev:?}");
    assert!(matches!(ev.last(), Some(AgentEvent::TurnDone { tokens_unknown: false, .. })), "{ev:?}");
    let seen = seen.lock().unwrap();
    assert!(seen[0].body.get("tools").is_some());
    assert!(seen[0].header("authorization").is_none());
    assert!(seen[1].body.get("tools").is_none());
    let last = seen[2].body["messages"].as_array().unwrap().last().unwrap().clone();
    assert!(last["content"].as_str().unwrap().starts_with("Observation:"));
}

/// #498: return a field-specific error to the model, then accept its corrected call.
#[test]
fn a_model_can_correct_an_array_sent_to_a_string_parameter() {
    let call = |id: &str, input: Value| {
        chat_sse(&[json!({"choices":[{
            "delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{
                "name":"core_unknown_add","arguments":input.to_string()
            }}]},"finish_reason":"tool_calls"
        }]})])
    };
    let (url, seen) = mock(vec![
        (200, "text/event-stream", call("wrong", json!({"question": ["Where is the loop?"]}))),
        (200, "text/event-stream", call("corrected", json!({"question": "Where is the loop?"}))),
        (200, "text/event-stream", chat_sse(&[json!({"choices":[{"delta":{"content":"Recorded."},"finish_reason":"stop"}]})])),
    ]);
    let (h, _d) = hub();
    add(&h, "Local", BackendKind::OpenaiCompatible, &url);
    let mut c = h.start(Some("Local"), true).unwrap();
    let events = run(&mut c, "Record what remains unknown.");
    let completed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolFinished { tool, ok, .. } if tool == "core_unknown_add" => Some(*ok),
            _ => None,
        })
        .collect();
    assert_eq!(completed, vec![false, true]);
    assert_eq!(h.engine.session().unknowns().count(), 1, "only the corrected call creates a record");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let result = seen[1].body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert_eq!(result["tool_call_id"], "wrong");
    let error: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "bad_input");
    assert_eq!(error["error"]["details"]["parameter_path"], "/question");
    assert!(error["error"]["message"].as_str().unwrap().contains("expected a string"));
    assert!(error["error"]["remediation"].as_str().unwrap().contains("call the tool again"));
}

#[test]
fn json_text_tool_calls_execute_through_both_protocols() {
    for react in [false, true] {
        for call in [
            r#"{"name":"core_session_show","arguments":{}}"#,
            "```json\n{\"name\":\"core_session_show\",\"arguments\":{}}\n````",
            "````json\n{\"name\":\"core_session_show\",\"arguments\":{}}\n````",
        ] {
            let t1 = chat_sse(&[json!({"choices":[{"delta":{"content":call},"finish_reason":"stop"}]})]);
            let t2 = chat_sse(&[json!({"choices":[{"delta":{"content":"Nothing open."},"finish_reason":"stop"}]})]);
            let (url, seen) = mock(vec![(200, "text/event-stream", t1), (200, "text/event-stream", t2)]);
            let (hub, _dir) = hub();
            let config =
                BackendConfig { name: "Local".into(), kind: BackendKind::OpenaiCompatible, model: "scripted".into(), base_url: Some(url), enabled: true };
            hub.add_backend_with(BackendEntry { config, options: BackendOptions { react_fallback: Some(react), ..Default::default() } }).unwrap();
            let mut conversation = hub.start(Some("Local"), true).unwrap();
            let events = run(&mut conversation, "status?");
            assert_eq!(
                events.iter().filter(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "core_session_show")).count(),
                1,
                "react={react}, call={call}: {events:?}"
            );
            assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta { text } if text == "Nothing open.")), "{events:?}");
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            let messages = seen[1].body["messages"].as_array().unwrap();
            let result = messages.last().unwrap();
            if react {
                assert_eq!(result["role"], "user");
                assert!(result["content"].as_str().unwrap().starts_with("Observation:"));
            } else {
                assert_eq!(result["role"], "tool");
                assert_eq!(result["tool_call_id"], messages[2]["tool_calls"][0]["id"]);
                assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "core_session_show");
            }
        }
    }
}

#[test]
fn react_action_errors_still_reach_the_tool_loop() {
    let replies = ["Action: missing_tool\nAction Input: {}", "Action: core_session_show\nAction Input: {}", "Final Answer: Nothing open."]
        .map(|text| (200, "text/event-stream", chat_sse(&[json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})])));
    let (url, seen) = mock(replies.into());
    let (hub, _dir) = hub();
    let config = BackendConfig { name: "Local".into(), kind: BackendKind::OpenaiCompatible, model: "scripted".into(), base_url: Some(url), enabled: true };
    hub.add_backend_with(BackendEntry { config, options: BackendOptions { react_fallback: Some(true), ..Default::default() } }).unwrap();
    let mut conversation = hub.start(Some("Local"), true).unwrap();
    let events = run(&mut conversation, "status?");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: false, .. } if tool == "missing_tool")), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "core_session_show")), "{events:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let correction = seen[1].body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(correction.starts_with("Observation (error):") && correction.contains("No tool named missing_tool"), "{correction}");
}

#[test]
fn fenced_legacy_react_calls_still_execute() {
    for call in [
        "```text\nAction: core_session_show\nAction Input: {}\n```",
        "```text\nAction: core_session_show\nAction Input: {}\n````",
        "````text\nAction: core_session_show\nAction Input: {}\n````",
        "````text\nAction: core_session_show\nAction Input: ```json\n{}\n```\n````",
    ] {
        let replies = [call, "Final Answer: Nothing open."]
            .map(|text| (200, "text/event-stream", chat_sse(&[json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})])));
        let (url, seen) = mock(replies.into());
        let (hub, _dir) = hub();
        let config = BackendConfig { name: "Local".into(), kind: BackendKind::OpenaiCompatible, model: "scripted".into(), base_url: Some(url), enabled: true };
        hub.add_backend_with(BackendEntry { config, options: BackendOptions { react_fallback: Some(true), ..Default::default() } }).unwrap();
        let mut conversation = hub.start(Some("Local"), true).unwrap();
        let events = run(&mut conversation, "status?");
        assert_eq!(
            events.iter().filter(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "core_session_show")).count(),
            1,
            "the fenced legacy call must execute exactly once: {events:?}"
        );
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta { text } if text == "Final Answer: Nothing open.")), "{events:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let observation = seen[1].body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
        assert!(observation.starts_with("Observation:"), "{observation}");
    }
}

#[test]
fn a_qwen_markup_call_to_a_missing_tool_is_answered_and_the_build_goes_on() {
    // A live build stopped here: the server handed back a call to a tool it wasn't offered as
    // text, and the loop took the text for the final answer.
    let missing = "<tool_call>\n<function=web_search>\n<parameter=query>\neframe screenshot example\n</parameter>\n</function>\n</tool_call>";
    let real = "<tool_call>\n<function=core_session_show>\n</function>\n</tool_call>";
    let replies = [missing, real, "Nothing open."]
        .map(|text| (200, "text/event-stream", chat_sse(&[json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})])));
    let (url, seen) = mock(replies.into());
    let (hub, _dir) = hub();
    let config = BackendConfig { name: "Local".into(), kind: BackendKind::OpenaiCompatible, model: "scripted".into(), base_url: Some(url), enabled: true };
    hub.add_backend_with(BackendEntry { config, options: BackendOptions::default() }).unwrap();
    let mut conversation = hub.start(Some("Local"), true).unwrap();
    let events = run(&mut conversation, "status?");
    assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "core_session_show")).count(), 1, "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolStarted { tool, .. } if tool == "web_search")), "{events:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "the turn must go on after the missing tool");
    let told = seen[1].body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(told["role"], "user");
    let told = told["content"].as_str().unwrap();
    assert!(told.contains("`web_search` isn't a tool you can use here") && told.contains("core_session_show"), "{told}");
    // The call that ran is paired with its result in the next request.
    let last = seen[2].body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool", "{last}");
}

#[test]
fn a_picture_reaches_the_model_server_the_way_it_expects() {
    use crate::model::{Block, Effort, Msg, Speaker, Stop, TurnRequest};
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    let data = "iVBORw0KGgoAAAANSUhEUg==";
    let message = |picture: Block| Msg {
        role: Speaker::User,
        blocks: vec![Block::Text { text: "Here's how it looks now. ".into() }, picture, Block::Text { text: "Close the gap.".into() }],
    };
    let shown = message(Block::image("now.png", png).unwrap());
    let resumed = message(Block::Image { media_type: "image/png".into(), name: "now.png".into(), data: String::new() });
    let note = Block::image_note("now.png");

    // OpenAI-style servers (llama.cpp, LM Studio, Ollama, vLLM): the content becomes parts.
    for react in [false, true] {
        let reply = chat_sse(&[json!({"choices":[{"delta":{"content":"Done."},"finish_reason":"stop"}]})]);
        let (url, seen) = mock(vec![(200, "text/event-stream", reply.clone()), (200, "text/event-stream", reply)]);
        let mut model = openai::OpenAi::compatible("Local", &url, None, "scripted");
        model.react = react;
        for messages in [std::slice::from_ref(&shown), std::slice::from_ref(&resumed)] {
            let request = TurnRequest { system: "S", messages, tools: &[], effort: Effort::Low, max_tokens: 100 };
            model.turn(&request, &mut |_| {}, &Stop::default()).unwrap();
        }
        let seen = seen.lock().unwrap();
        let sent = |i: usize| seen[i].body["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            sent(0),
            json!({"role": "user", "content": [
                {"type": "text", "text": "Here's how it looks now. "},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{data}")}},
                {"type": "text", "text": "Close the gap."},
            ]}),
            "react={react}"
        );
        // Once its bytes are gone, the note goes in its place, and the content is a string again.
        assert_eq!(sent(1), json!({"role": "user", "content": format!("Here's how it looks now. {note}Close the gap.")}), "react={react}");
    }
}

#[test]
fn a_message_without_a_picture_is_sent_as_before() {
    use crate::model::{Block, Msg, Speaker};
    // Every request that has no picture keeps its plain-string content.
    let user = Msg { role: Speaker::User, blocks: vec![Block::Text { text: "Hi".into() }] };
    assert_eq!(openai::messages_json(&user, false), [json!({"role": "user", "content": "Hi"})]);
    let results = Msg {
        role: Speaker::User,
        blocks: vec![Block::ToolResult { tool_use_id: "c1".into(), content: "ok".into(), is_error: false }, Block::Text { text: "Next.".into() }],
    };
    assert_eq!(
        openai::messages_json(&results, false),
        [json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}), json!({"role": "user", "content": "Next."})]
    );
    // A picture after tool results goes in the person's message that follows them.
    let mut with_picture = results.clone();
    with_picture.blocks.push(Block::image("now.png", b"\x89PNG\r\n\x1a\n").unwrap());
    let sent = openai::messages_json(&with_picture, false);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["role"], "tool");
    assert_eq!(sent[1]["content"][0], json!({"type": "text", "text": "Next."}));
    assert_eq!(sent[1]["content"][1]["type"], "image_url");
}

#[test]
fn json_text_recovery_preserves_non_actions_and_stop_reasons() {
    use crate::model::{Effort, Msg, Stop, StopReason, ToolDef, TurnRequest};
    let tools = [ToolDef { name: "look".into(), description: "Look at a file".into(), schema: json!({"type":"object"}) }];
    let messages = [Msg::user_text("check")];
    let request = TurnRequest { system: "S", messages: &messages, tools: &tools, effort: Effort::Low, max_tokens: 100 };
    for react in [false, true] {
        for (text, finish, expected) in [
            (r#"{"name":"unknown","arguments":{}}"#, "stop", StopReason::EndTurn),
            (r#"{"name":"look","arguments":{}}"#, "length", StopReason::MaxTokens),
            (r#"{"name":"look","arguments":{}}"#, "content_filter", StopReason::Refusal),
            (r#"{"name":"look","arguments":{}"#, "stop", StopReason::EndTurn),
            (r#"{"answer":42}"#, "stop", StopReason::EndTurn),
            (r#"For example: {"name":"look","arguments":{}}"#, "stop", StopReason::EndTurn),
            ("```text\nAction: look\nAction Input: {}\n```not a close```", "stop", StopReason::EndTurn),
            ("```json\n{\"name\":\"look\",\"arguments\":{}}```", "stop", StopReason::EndTurn),
            ("```text\nAction: look\nAction Input: {}```", "stop", StopReason::EndTurn),
            ("````text\nAction: look\nAction Input: {}\n```", "stop", StopReason::EndTurn),
            ("```text\nAction: look\nAction Input: {}\n```\nThis is only an example.\n```", "stop", StopReason::EndTurn),
        ] {
            let reply = chat_sse(&[json!({"choices":[{"delta":{"content":text},"finish_reason":finish}]})]);
            let (url, _seen) = mock(vec![(200, "text/event-stream", reply)]);
            let mut model = openai::OpenAi::compatible("Local", &url, None, "scripted");
            model.react = react;
            let result = model.turn(&request, &mut |_| {}, &Stop::default()).unwrap();
            assert!(result.message.tool_uses().is_empty(), "{result:?}");
            assert_eq!(result.stop, expected, "{text}");
        }
    }
    let call = r#"{"name":"look","arguments":{}}"#;
    for (automatic, offered) in [(false, tools.as_slice()), (true, &[])] {
        let reply = chat_sse(&[json!({"choices":[{"delta":{"content":call},"finish_reason":"stop"}]})]);
        let (url, _seen) = mock(vec![(200, "text/event-stream", reply)]);
        let mut model = openai::OpenAi::compatible("Local", &url, None, "scripted");
        model.auto_react = automatic;
        let request = TurnRequest { system: "S", messages: &messages, tools: offered, effort: Effort::Low, max_tokens: 100 };
        assert!(model.turn(&request, &mut |_| {}, &Stop::default()).unwrap().message.tool_uses().is_empty());
    }
}

#[test]
fn native_tool_calls_are_not_duplicated_by_json_text() {
    use crate::model::{Effort, Msg, Stop, StopReason, ToolDef, TurnRequest};
    let tools = [ToolDef { name: "look".into(), description: "Look at a file".into(), schema: json!({"type":"object"}) }];
    let messages = [Msg::user_text("check")];
    let request = TurnRequest { system: "S", messages: &messages, tools: &tools, effort: Effort::Low, max_tokens: 100 };
    for react in [false, true] {
        let reply = chat_sse(&[json!({"choices":[{"delta":{
            "content":r#"{"name":"look","arguments":{}}"#,
            "tool_calls":[{"index":0,"id":"native_call","type":"function","function":{"name":"look","arguments":"{}"}}]
        },"finish_reason":"tool_calls"}]})]);
        let (url, _seen) = mock(vec![(200, "text/event-stream", reply)]);
        let mut model = openai::OpenAi::compatible("Local", &url, None, "scripted");
        model.react = react;
        let result = model.turn(&request, &mut |_| {}, &Stop::default()).unwrap();
        assert_eq!(result.message.tool_uses(), vec![("native_call".into(), "look".into(), json!({}))]);
        assert_eq!(result.stop, StopReason::ToolUse);
    }
}

#[test]
fn hub_config_and_test_backend() {
    let t = chat_sse(&[json!({"id":"1","model":"qwen3:8b","choices":[{"delta":{"content":"ready"},"finish_reason":"stop"}]})]);
    let models = json!({"data":[{"id":"qwen3:8b"},{"id":"gemma3:1b"}]}).to_string();
    let models2 = models.clone();
    let (url, seen) = mock(vec![
        (200, "text/event-stream", t),
        (200, "application/json", models.clone()),
        (200, "application/json", models.clone()),
        (200, "application/json", models2),
        (200, "application/json", models),
    ]);
    let (h, d) = hub();
    assert!(h.backends().is_empty());
    assert!(h.start(None, true).is_err());
    add(&h, "Box", BackendKind::OpenaiCompatible, &url);
    add(&h, "Local", BackendKind::OpenaiCompatible, "http://127.0.0.1:9/v1");
    assert_eq!(h.backends().len(), 2);
    let r = h.test_backend("Box").unwrap();
    assert_eq!((r.reply.as_str(), r.version_only), ("ready", false));
    assert_eq!(r.model, "qwen3:8b");
    assert_eq!(h.list_models("Box").unwrap(), vec!["qwen3:8b", "gemma3:1b"]);
    let reach = h.check_reachability();
    assert_eq!(reach.len(), 2);
    assert!(reach[0].1.is_ok(), "{reach:?}");
    assert!(reach[1].1.is_err());
    // settings persisted to the file; reload shows both
    let s = Settings::load_from(&d.path().join("config.toml"));
    assert_eq!(AiConfig::from_settings(&s).backends.len(), 2);
    assert!(h.remove_backend("Box").unwrap());
    assert!(!h.remove_backend("Box").unwrap());
    assert!(h.test_backend("Box").is_err());
    assert!(h.compare("Local", "Local", true).is_err());
    let _ = seen;
}

/// A catalogue that names its API as text keeps its chat models and drops the others; an id with
/// a control character is dropped rather than shown.
#[test]
fn a_model_list_with_a_text_api_keeps_chat_models() {
    let models = json!({"data":[
        {"id":"openai/gpt-4o-mini","api":"chat"},
        {"id":"openai/text-embedding-3-small","api":"embedding"},
        {"id":"bad\u{1b}[31m","api":"chat"},
        {"id":"gpt-5.4","api":{"chat-completions":{}}},
        {"id":"other","api":{"responses":{}}},
    ]})
    .to_string();
    let (url, _) = mock(vec![(200, "application/json", models)]);
    let list = openai::OpenAi::compatible("Router", &url, None, "").list_models(Duration::from_secs(5)).unwrap();
    assert_eq!(list, vec!["openai/gpt-4o-mini", "gpt-5.4"]);
}

/// An entry that says nothing about its API (no "api", or null) is listed; an unknown API text or
/// shape is not. Whitespace-only ids are dropped, and an id repeated with padding is listed once.
#[test]
fn a_model_list_handles_missing_api_and_padded_ids() {
    let models = json!({"data":[
        {"id":"openai/gpt-4o-mini"},
        {"id":"anthropic/claude-sonnet-4-5","api":null},
        {"id":"made/up","api":"responses"},
        {"id":"odd/shape","api":42},
        {"id":"   ","api":"chat"},
        {"id":null,"api":"chat"},
        {"id":" openai/gpt-4o-mini ","api":"chat"},
    ]})
    .to_string();
    let (url, _) = mock(vec![(200, "application/json", models)]);
    let list = openai::OpenAi::compatible("Router", &url, None, "").list_models(Duration::from_secs(5)).unwrap();
    assert_eq!(list, vec!["openai/gpt-4o-mini", "anthropic/claude-sonnet-4-5"]);
}
