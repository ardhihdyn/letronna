//! A direct ACP v1 client. Antigravity owns inference and tools;
//! the host advertises no client tools and asks before granting permissions.
use letronna_core::{cancel::Cancel, chat::Message};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, sync_channel},
    time::{Duration, Instant},
};

fn executable() -> PathBuf {
    // GUI launches on macOS need not inherit the interactive shell's PATH.
    if let Some(home) = std::env::home_dir() {
        let local = home.join(".local/bin/agy");
        if local.is_file() {
            return local;
        }
    }
    "agy".into()
}

struct Client {
    child: Child,
    input: ChildStdin,
    output: Receiver<Result<Value, String>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn start(cwd: &Path) -> Result<Self, String> {
        let mut command = Command::new(executable());
        command
            .args(["acp", "--sandbox"])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The child uses the user's agy configuration, not credentials injected
        // by Letronna. In particular no host provider keys are passed as args.
        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> Result<Self, String> {
        let mut child = command.spawn().map_err(|e| {
            format!("Could not start Antigravity ACP. Install agy on PATH or in ~/.local/bin: {e}")
        })?;
        let input = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (send, output) = sync_channel(64);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let parsed = line.map_err(|e| e.to_string()).and_then(|line| {
                    serde_json::from_str(&line).map_err(|e| format!("Invalid ACP response: {e}"))
                });
                let failed = parsed.is_err();
                if send.send(parsed).is_err() || failed {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            output,
        })
    }

    fn send(&mut self, message: Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.input, &message).map_err(|e| e.to_string())?;
        self.input
            .write_all(b"\n")
            .and_then(|_| self.input.flush())
            .map_err(|e| e.to_string())
    }

    fn request(
        &mut self,
        request: Request<'_>,
        cancel: &Cancel,
        mut chunk: impl FnMut(&str),
        mut ask: impl FnMut(Permission, async_channel::Sender<Option<String>>),
    ) -> Result<Value, String> {
        let Request {
            id,
            method,
            params,
            session,
        } = request;
        if cancel.is_set() {
            return Err("Stopped".into());
        }
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now()
            + if session.is_some() {
                Duration::from_secs(1800)
            } else {
                Duration::from_secs(60)
            };
        let mut stop_by = None;
        let mut pending: Vec<PendingPermission> = Vec::new();
        loop {
            if cancel.is_set() && stop_by.is_none() {
                let Some(session) = session else {
                    return Err("Stopped".into());
                };
                let _ = self.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
                stop_by = Some(Instant::now() + Duration::from_millis(750));
            }
            if stop_by.is_some_and(|by| Instant::now() >= by) {
                return Err("Stopped".into());
            }
            if Instant::now() >= deadline {
                return Err(format!("Antigravity ACP timed out in {method}"));
            }
            let mut at = 0;
            while at < pending.len() {
                let selected = match pending[at].answer.try_recv() {
                    Ok(answer) if !cancel.is_set() => answer,
                    Err(async_channel::TryRecvError::Empty) if !cancel.is_set() => {
                        at += 1;
                        continue;
                    }
                    _ => None,
                };
                let prompt = pending.remove(at);
                let selected = selected.filter(|id| {
                    !cancel.is_set() && prompt.options.iter().any(|option| &option.id == id)
                });
                self.send(permission_reply(&prompt.id, selected.as_deref()))?;
            }
            let message = match self.output.recv_timeout(Duration::from_millis(50)) {
                Ok(message) => message?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("Antigravity ACP disconnected during {method}"));
                }
            };
            if let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) {
                if method == "session/request_permission" {
                    if !cancel.is_set()
                        && let Some(permission) = Permission::parse(&message["params"], session)
                    {
                        let (reply, answer) = async_channel::bounded(1);
                        pending.push(PendingPermission { id: id.clone(), options: permission.options.clone(), answer });
                        ask(permission, reply);
                    } else {
                        self.send(permission_reply(id, None))?;
                    }
                } else {
                    self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Client method not supported"}}))?;
                }
            } else if message.get("method").is_none() && message["id"] == id {
                if cancel.is_set() {
                    return Err("Stopped".into());
                }
                if let Some(result) = message.get("result") {
                    return Ok(result.clone());
                }
                let error = message["error"]["message"]
                    .as_str()
                    .unwrap_or("invalid response");
                let hint = if message["error"]["code"] == -32000 {
                    " If sign-in is needed, run agy acp --login in a terminal."
                } else {
                    ""
                };
                return Err(format!("Antigravity ACP {method}: {error}{hint}"));
            } else if !cancel.is_set()
                && let Some(text) = text_chunk(&message, session)
            {
                chunk(text);
            }
        }
    }
}

struct Request<'a> {
    id: u64,
    method: &'a str,
    params: Value,
    session: Option<&'a str>,
}

#[derive(Clone)]
pub(crate) struct PermissionOption {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: String,
}

pub(crate) struct Permission {
    pub(crate) title: String,
    pub(crate) preview: String,
    pub(crate) options: Vec<PermissionOption>,
}

impl Permission {
    fn parse(params: &Value, session: Option<&str>) -> Option<Self> {
        if params["sessionId"].as_str()? != session? {
            return None;
        }
        let options = params["options"].as_array()?;
        if options.is_empty() {
            return None;
        }
        let mut ids = std::collections::HashSet::new();
        let options = options.iter().map(|option| {
            let id = option["optionId"].as_str()?;
            let name = option["name"].as_str()?;
            let kind = option["kind"].as_str()?;
            (ids.insert(id) && !id.is_empty() && !name.trim().is_empty()
                && matches!(kind, "allow_once" | "allow_always" | "reject_once" | "reject_always"))
                .then(|| PermissionOption { id: id.into(), name: name.into(), kind: kind.into() })
        }).collect::<Option<Vec<_>>>()?;
        let call = params["toolCall"].as_object()?;
        let title = call.get("title").and_then(Value::as_str).unwrap_or("Tool call").into();
        let preview = serde_json::to_string_pretty(call).ok()?;
        Some(Self { title, preview, options })
    }
}

struct PendingPermission {
    id: Value,
    options: Vec<PermissionOption>,
    answer: async_channel::Receiver<Option<String>>,
}

fn permission_reply(id: &Value, option: Option<&str>) -> Value {
    let outcome = match option {
        Some(option) => json!({"outcome":"selected","optionId":option}),
        None => json!({"outcome":"cancelled"}),
    };
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}})
}

fn text_chunk<'a>(message: &'a Value, session: Option<&str>) -> Option<&'a str> {
    let session = session?;
    let params = &message["params"];
    let update = &params["update"];
    (message["method"] == "session/update"
        && params["sessionId"] == session
        && update["sessionUpdate"] == "agent_message_chunk"
        && update["content"]["type"] == "text")
        .then(|| update["content"]["text"].as_str())
        .flatten()
}

// The GUI transcript provides text continuity across restarts, model swaps,
// edits and cancellations. Don't reload opaque agent state (which may no
// longer match the transcript), or send historical tool output or attachments.
pub(crate) fn prompt(messages: &[Message]) -> Result<Vec<Value>, String> {
    let (latest, history) = messages.split_last().ok_or("No ACP prompt was supplied.")?;
    if latest.role != "user" || (latest.content.trim().is_empty() && latest.images.is_empty()) {
        return Err("No ACP prompt was supplied.".into());
    }
    let mut turns = Vec::new();
    let mut size = 0;
    for old in history.iter().rev().filter(|m| {
        matches!(m.role.as_str(), "user" | "assistant") && !m.notice && !m.content.is_empty()
    }) {
        size += old.content.len();
        if size > 48_000 {
            break;
        }
        turns.push(json!({"role":old.role,"text":old.content}));
    }
    turns.reverse();
    let text = if turns.is_empty() {
        latest.content.clone()
    } else {
        format!("Earlier conversation for context (JSON):\n{}\n\nCurrent user message:\n{}", Value::Array(turns), latest.content)
    };
    let mut blocks = Vec::new();
    if !text.trim().is_empty() {
        blocks.push(json!({"type":"text","text":text}));
    }
    let mut encoded_size = 0;
    for path in &latest.images {
        let url = letronna_core::media::data_url(Path::new(path))
            .ok_or("Could not attach an image to Antigravity: unreadable, oversized, or unsupported format.")?;
        let (mime, data) = url.strip_prefix("data:").and_then(|url| url.split_once(";base64,"))
            .ok_or("Could not encode an Antigravity image attachment.")?;
        encoded_size += data.len();
        if encoded_size > 32 * 1024 * 1024 {
            return Err("Antigravity image attachments exceed the combined size limit.".into());
        }
        blocks.push(json!({"type":"image","mimeType":mime,"data":data}));
    }
    Ok(blocks)
}

pub(crate) fn turn(
    cwd: Option<&Path>,
    prompt: &[Value],
    cancel: &Cancel,
    chunk: impl FnMut(&str),
    ask: impl FnMut(Permission, async_channel::Sender<Option<String>>),
) -> Result<(), String> {
    if cancel.is_set() {
        return Err("Stopped".into());
    }
    let cwd = match cwd {
        Some(path) => path
            .canonicalize()
            .map_err(|e| format!("Could not open the ACP workspace: {e}"))?,
        None => std::env::temp_dir()
            .canonicalize()
            .map_err(|e| format!("Could not open the ACP temporary directory: {e}"))?,
    };
    let mut client = Client::start(&cwd)?;
    run(&mut client, &cwd, prompt, cancel, chunk, ask)
}

fn run(
    client: &mut Client,
    cwd: &Path,
    prompt: &[Value],
    cancel: &Cancel,
    chunk: impl FnMut(&str),
    ask: impl FnMut(Permission, async_channel::Sender<Option<String>>),
) -> Result<(), String> {
    let hello = client.request(Request { id: 1, method: "initialize", params: json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"Letronna","version":env!("CARGO_PKG_VERSION")}}), session: None }, cancel, |_| {}, |_, _| {})?;
    if hello["protocolVersion"] != 1 {
        return Err("Antigravity did not negotiate ACP v1.".into());
    }
    if prompt.iter().any(|block| block["type"] == "image")
        && hello["agentCapabilities"]["promptCapabilities"]["image"] != true
    {
        return Err("This Antigravity ACP server does not accept image attachments.".into());
    }
    let created = client.request(
        Request {
            id: 2,
            method: "session/new",
            params: json!({"cwd":cwd,"mcpServers":[]}),
            session: None,
        },
        cancel,
        |_| {},
        |_, _| {},
    )?;
    let session = created["sessionId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Antigravity ACP did not return a session ID.")?;
    let end = client.request(
        Request {
            id: 3,
            method: "session/prompt",
            params: json!({"sessionId":session,"prompt":prompt}),
            session: Some(session),
        },
        cancel,
        chunk,
        ask,
    )?;
    match end["stopReason"].as_str() {
        Some("end_turn" | "max_tokens" | "max_turn_requests") => Ok(()),
        Some("cancelled") => {
            cancel.set();
            Err("Stopped".into())
        }
        Some(reason) => Err(format!("Antigravity ACP stopped: {reason}")),
        None => Err("Antigravity ACP returned no stop reason.".into()),
    }
}

#[cfg(test)]
mod acp_tests {
    use super::*;

    #[test]
    fn context_uses_chat_text_not_tools_or_notices() {
        let message = |role: &str, content: &str| Message {
            role: role.into(),
            content: content.into(),
            ..Default::default()
        };
        let notice = Message {
            notice: true,
            ..message("user", "skip notice")
        };
        let text = prompt(&[
            message("user", "first"),
            message("assistant", "reply"),
            message("tool", "skip tool"),
            notice,
            message("user", "follow up"),
        ])
        .unwrap();
        let text = text[0]["text"].as_str().unwrap();
        assert!(text.contains("first") && text.contains("reply") && text.ends_with("follow up"));
        assert!(!text.contains("skip"));
        assert!(
            prompt(&[Message {
                images: vec!["photo.png".into()],
                ..message("user", "photo")
            }])
            .is_err()
        );
    }

    #[cfg(unix)]
    fn fake(script: &str) -> Client {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-ec")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        Client::spawn(command).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn streams_own_session_and_denies_agent_client_requests() {
        let mut client = fake(
            r#"
            read -r req; case "$req" in *'"method":"initialize"'*) ;; *) exit 1;; esac
            echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
            read -r req; case "$req" in *'"method":"session/new"'*) ;; *) exit 1;; esac
            echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"one"}}'
            read -r req; case "$req" in *'"method":"session/prompt"'*'"sessionId":"one"'*) ;; *) exit 1;; esac
            echo '{"jsonrpc":"2.0","id":"perm","method":"session/request_permission","params":{"options":[{"optionId":"yes","kind":"allow_always"}]}}'
            read -r req; case "$req" in *'"id":"perm"'*'"outcome":"cancelled"'*) ;; *) exit 1;; esac
            echo '{"jsonrpc":"2.0","id":"fs","method":"fs/read_text_file"}'
            read -r req; case "$req" in *'"code":-32601'*) ;; *) exit 1;; esac
            case "$req" in *'"id":"fs"'*) ;; *) exit 1;; esac
            echo '{"method":"session/update","params":{"sessionId":"other","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"wrong"}}}}'
            echo '{"method":"session/update","params":{"sessionId":"one","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"right"}}}}'
            echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
        "#,
        );
        let mut text = String::new();
        run(
            &mut client,
            Path::new("/"),
            &[json!({"type":"text","text":"hello"})],
            &Cancel::default(),
            |s| text.push_str(s),
            |_, _| panic!("unexpected permission request"),
        )
        .unwrap();
        assert_eq!(text, "right");
    }

    #[cfg(unix)]
    #[test]
    fn permission_answers_preserve_ids_and_fail_closed() {
        for (choice, stop, expected) in [
            (Some("opaque / reject 7"), false, true),
            (Some("not-offered"), false, false),
            (None, false, false),
            (Some("opaque / reject 7"), true, false),
        ] {
            let mut client = fake(&format!(r#"
                read -r req
                echo '{{"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{{"sessionId":"one","toolCall":{{"toolCallId":"tool","title":"Example"}},"options":[{{"optionId":"opaque / reject 7","name":"Reject","kind":"reject_once"}}]}}}}'
                read -r req
                case "$req" in *'"method":"session/cancel"'*) read -r req;; esac
                case "$req" in *'{expected_outcome}'*) ;; *) exit 1;; esac
                echo '{{"jsonrpc":"2.0","id":3,"result":{{"stopReason":"end_turn"}}}}'
            "#, expected_outcome = if expected { "\"optionId\":\"opaque / reject 7\"" } else { "\"outcome\":\"cancelled\"" }));
            let cancel = Cancel::default();
            let mut shown = false;
            let result = client.request(
                Request { id: 3, method: "session/prompt", params: json!({}), session: Some("one") },
                &cancel,
                |_| {},
                |permission, reply| {
                    shown = true;
                    assert_eq!(permission.options[0].id, "opaque / reject 7");
                    reply.try_send(choice.map(str::to_owned)).unwrap();
                    if stop { cancel.set(); }
                },
            );
            assert!(shown);
            if stop { assert_eq!(result.unwrap_err(), "Stopped"); } else { result.unwrap(); }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_notifies_agent_and_discards_late_chunks() {
        let mut client = fake(
            r#"
            read -r req
            echo '{"method":"session/update","params":{"sessionId":"one","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial"}}}}'
            read -r req; case "$req" in *'"method":"session/cancel"'*'"sessionId":"one"'*) ;; *) exit 1;; esac
            echo '{"method":"session/update","params":{"sessionId":"one","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"late"}}}}'
            echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}'
        "#,
        );
        let cancel = Cancel::default();
        let mut text = String::new();
        let result = client.request(
            Request {
                id: 3,
                method: "session/prompt",
                params: json!({}),
                session: Some("one"),
            },
            &cancel,
            |s| {
                text.push_str(s);
                cancel.set();
            },
            |_, _| panic!("unexpected permission request"),
        );
        assert_eq!(result.unwrap_err(), "Stopped");
        assert_eq!(text, "partial");
    }
}
