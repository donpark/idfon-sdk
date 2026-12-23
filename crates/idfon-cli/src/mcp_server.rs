//! `idfon mcp server`: idfon as an MCP server over stdio.
//!
//! The commands in [`TOOLS`] are tools, generated from the clap definitions:
//! `peer list` is the tool `peer_list`, a command's positionals and flags are
//! the tool's arguments. A call runs this same
//! binary with those arguments and returns what it printed (`json: true` adds
//! `--json`: the text is then exactly one JSON envelope, errors included). A
//! denied call comes back as a tool error with the daemon's message and hint.
//! Calls get no stdin, so a command that reads it fails ("no data on stdin;
//! pass FILE") rather than sending nothing. The daemon trusts every local
//! caller, so what a call may do is decided here: by that list, and for the
//! files a call names by [`crate::mcp_files`].
//!
//! Speaks MCP `2026-07-28` (`server/discover`, `_meta` on every request) and
//! the older `initialize` handshake, for clients that still use it.

use std::{
    io::{self, BufRead, Read, Write},
    process::{Child, ChildStderr, ChildStdout, Command as StdCommand, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use clap::{ArgAction, CommandFactory};
use serde_json::{json, Map, Value};

use crate::mcp_files::{Files, People};

const MCP_PROTOCOL: &str = "2026-07-28";
/// `initialize` versions answered as asked; anything else gets the first.
const LEGACY_PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_UNSUPPORTED_VERSION: i64 = -32022;

/// The commands a model may run. Any other is not a tool, a new one neither
/// until it is added here. Text from other people reaches the model through
/// these tools, so a call may be a prompt injection: ask what it does for
/// whoever wrote that text. A tool may read, and speak to people who are
/// contacts already. Never one that
///
/// - changes who may reach the user, or whom a name reaches: contacts and their
///   devices, contact requests, blocks, groups and who is in them, grants,
///   tickets and invites (`peer add` and `send` in a row sent anything to
///   anyone);
/// - reconfigures the daemon or goes around the CLI: `rpc`, `config set`,
///   `provider`, `gateway`, `mcp` (with a grant of `mcp.transport`, that
///   handed a peer a shell; `ask.peer` picks who approves; `edge.url` is where
///   the stored tokens go), `shutdown` (others use the daemon too).
///
/// The user runs those in a terminal.
const TOOLS: &[&str] = &[
    "send",
    "inbox",
    "recv",
    "peer list",
    "peer blocked",
    "peer resolve",
    "peer show",
    "peer status",
    "room list",
    "room send",
    "room call join",
    "room call leave",
    "room call status",
    "put",
    "get",
    "live publish",
    "live list",
    "live stop",
    "live watch",
    "call",
    "answer",
    "access check",
    "access list",
    "request list",
    "status",
    "doctor",
    "identity list",
    "identity rename",
    "tag list",
    "tag add",
    "tag remove",
    "tag set",
    "tag rename",
    "tag delete",
    "visibility",
    "card send",
    "card wait",
    "ask",
    "contact export",
    "events",
    "wait",
    "operation get",
    "operation wait",
    "operation cancel",
    "publish",
    "fetch",
    "web open",
    "config path",
    "config show",
];
/// Flags that would block forever under a tool call.
const EXCLUDED_ARGS: &[&str] = &["follow"];
/// (tool, argument) pairs no call may choose: `publish` sends the stored
/// upload token to its `url`.
const EXCLUDED_TOOL_ARGS: &[(&str, &str)] = &[("publish", "url"), ("publish", "token_env")];

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Flag,
    Value,
    List,
}

#[derive(Debug, Clone)]
struct Param {
    name: String,
    long: Option<String>,
    index: Option<usize>,
    kind: Kind,
    help: String,
    required: bool,
    choices: Vec<String>,
    /// The CLI's default, applied when the call leaves the argument out.
    default: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    path: Vec<String>,
    about: String,
    params: Vec<Param>,
}

/// The commands in [`TOOLS`].
pub fn tools() -> Vec<Tool> {
    tools_of(crate::Cli::command())
}

fn tools_of(command: clap::Command) -> Vec<Tool> {
    let mut commands = commands_of(command);
    commands.retain(|tool| TOOLS.contains(&tool.path.join(" ").as_str()));
    commands
}

/// Every command that does something (`peer add`, not `peer`), as the tool it
/// would be.
fn commands_of(mut command: clap::Command) -> Vec<Tool> {
    // Built, so positionals have their indices (globals are propagated too,
    // and skipped below: the server passes its own).
    command.build();
    let mut out = Vec::new();
    collect(&command, &mut Vec::new(), &mut out);
    out
}

fn collect(command: &clap::Command, path: &mut Vec<String>, out: &mut Vec<Tool>) {
    for sub in command.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        path.push(sub.get_name().to_owned());
        if sub.has_subcommands() {
            collect(sub, path, out);
        } else {
            out.push(tool(sub, path));
        }
        path.pop();
    }
}

/// Why there is no tool `name`: a model that knows the CLI asks for its other
/// commands too.
fn no_such_tool(name: &str) -> String {
    match commands_of(crate::Cli::command()).iter().find(|tool| tool.name == name) {
        Some(command) => format!(
            "{name} is not a tool: only the user runs `idfon {}`, in a terminal",
            command.path.join(" ")
        ),
        None => format!("Unknown tool: {name}"),
    }
}

fn tool(command: &clap::Command, path: &[String]) -> Tool {
    let tool_name = path.join("_").replace('-', "_");
    let mut params: Vec<Param> = Vec::new();
    for arg in command.get_arguments() {
        let id = arg.get_id().as_str();
        if arg.is_hide_set()
            || arg.is_global_set()
            || id == "help"
            || id == "version"
            || EXCLUDED_ARGS.contains(&id)
            || EXCLUDED_TOOL_ARGS.contains(&(tool_name.as_str(), id))
        {
            continue;
        }
        let kind = match arg.get_action() {
            ArgAction::SetTrue | ArgAction::SetFalse => Kind::Flag,
            ArgAction::Append => Kind::List,
            _ => Kind::Value,
        };
        let default = (kind == Kind::Value)
            .then(|| {
                arg.get_default_values()
                    .first()
                    .map(|value| value.to_string_lossy().into_owned())
            })
            .flatten();
        let long = arg.get_long().map(str::to_owned);
        let mut name = if arg.is_positional() {
            arg.get_value_names()
                .and_then(|names| names.first())
                .map(|name| name.as_str().to_ascii_lowercase())
                .unwrap_or_else(|| id.to_owned())
        } else {
            long.clone().unwrap_or_else(|| id.to_owned())
        }
        .replace('-', "_");
        if params.iter().any(|param| param.name == name) || name == "json" {
            name = id.to_owned();
        }
        params.push(Param {
            name,
            long,
            index: arg.get_index(),
            kind,
            help: arg.get_help().map(|help| help.to_string()).unwrap_or_default(),
            required: arg.is_required_set(),
            choices: arg
                .get_possible_values()
                .iter()
                .filter(|value| !value.is_hide_set())
                .map(|value| value.get_name().to_owned())
                .collect(),
            default,
        });
    }
    Tool {
        name: tool_name,
        path: path.to_vec(),
        about: command.get_about().map(|about| about.to_string()).unwrap_or_default(),
        params,
    }
}

impl Tool {
    fn schema(&self) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for param in &self.params {
            let mut property = match param.kind {
                Kind::Flag => json!({"type": "boolean"}),
                Kind::Value => json!({"type": "string"}),
                Kind::List => json!({"type": "array", "items": {"type": "string"}}),
            };
            if !param.help.is_empty() {
                property["description"] = json!(param.help);
            }
            if !param.choices.is_empty() {
                let target = if param.kind == Kind::List {
                    &mut property["items"]
                } else {
                    &mut property
                };
                target["enum"] = json!(param.choices);
            }
            if let Some(default) = &param.default {
                property["default"] = json!(default);
            }
            properties.insert(param.name.clone(), property);
            if param.required {
                required.push(param.name.clone());
            }
        }
        properties.insert(
            "json".into(),
            json!({"type": "boolean", "description": "Machine output: one JSON envelope ({ok, result} or {ok: false, error: {code, message, next}}) instead of short text"}),
        );
        json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
    }

    fn describe(&self) -> Value {
        json!({
            "name": self.name,
            "description": format!("`idfon {}`: {}", self.path.join(" "), self.about),
            "inputSchema": self.schema(),
        })
    }

    /// The CLI arguments for a call: path, flags, then `--` and positionals
    /// in order (so a value starting with `-` is never read as a flag).
    fn argv(&self, arguments: &Value) -> Result<Vec<String>, String> {
        let arguments = match arguments {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            _ => return Err("arguments must be an object".into()),
        };
        for key in arguments.keys() {
            if key != "json" && !self.params.iter().any(|param| &param.name == key) {
                return Err(format!("unknown argument {key:?} for {}", self.name));
            }
        }
        let mut argv = Vec::new();
        match arguments.get("json") {
            Some(Value::Bool(true)) => argv.push("--json".to_owned()),
            None | Some(Value::Bool(false) | Value::Null) => {}
            Some(_) => return Err("json must be true or false".into()),
        }
        argv.extend(self.path.iter().cloned());
        let mut positionals: Vec<(usize, Vec<String>)> = Vec::new();
        for param in &self.params {
            let Some(value) = arguments.get(&param.name).filter(|value| !value.is_null()) else {
                if param.required {
                    return Err(format!("{} is required", param.name));
                }
                continue;
            };
            let values = match (&param.kind, value) {
                (Kind::Flag, Value::Bool(on)) => {
                    if *on {
                        argv.push(format!("--{}", param.long.as_deref().unwrap_or(&param.name)));
                    }
                    continue;
                }
                (Kind::Flag, _) => return Err(format!("{} must be true or false", param.name)),
                (Kind::List, Value::Array(items)) => items.iter().map(scalar).collect::<Result<Vec<_>, _>>()?,
                (_, value) => vec![scalar(value)?],
            };
            match (param.index, &param.long) {
                (Some(index), _) => positionals.push((index, values)),
                (None, Some(long)) => {
                    for value in values {
                        // An empty value is the bare flag (`--file` reads stdin).
                        argv.push(if value.is_empty() {
                            format!("--{long}")
                        } else {
                            format!("--{long}={value}")
                        });
                    }
                }
                (None, None) => return Err(format!("{} has no flag form", param.name)),
            }
        }
        positionals.sort_by_key(|(index, _)| *index);
        if !positionals.is_empty() {
            argv.push("--".into());
            argv.extend(positionals.into_iter().flat_map(|(_, values)| values));
        }
        Ok(argv)
    }
}

fn scalar(value: &Value) -> Result<String, String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(flag) => Ok(flag.to_string()),
        other => Err(format!("expected a string, got {other}")),
    }
}

/// The server's instructions: how tools map to commands, then the skill.
fn instructions(files: &str) -> String {
    format!(
        "Each tool is an idfon CLI command: `idfon peer show carol` is the tool `peer_show` with \
         `{{\"ref\": \"carol\"}}`; flags are arguments of the same name. The guide below uses \
         CLI syntax and names more commands than there are tools: those that change who can reach \
         the user (adding or removing contacts, contact requests, blocks, groups and their members, \
         access, invites) or idfon's settings are the user's to run, in a terminal. Say which \
         command; don't look for a way around.\n\n{files}\n\n{}",
        crate::SKILL
    )
}

/// The tool calls under way, each with its `idfon` process while that runs. A
/// call the client cancels takes its process with it, and so do all of them
/// when the client is gone: a `card wait` or an `answer` would run on for
/// nobody.
#[derive(Default)]
struct Calls {
    // carried-state: scope=call, ends=finish or cancel removes it, and the end of input cancels them all
    under_way: Mutex<Vec<Call>>,
    started: AtomicU64,
}

struct Call {
    /// Ours: a client may use a request id again.
    number: u64,
    id: Value,
    child: Option<Child>,
}

impl Calls {
    fn lock(&self) -> MutexGuard<'_, Vec<Call>> {
        self.under_way.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn begin(&self, id: &Value) -> u64 {
        let number = self.started.fetch_add(1, Ordering::Relaxed);
        self.lock().push(Call {
            number,
            id: id.clone(),
            child: None,
        });
        number
    }

    /// Starts the call's process; `None` if the call is over already.
    fn start(&self, number: u64, command: &mut StdCommand) -> io::Result<Option<(ChildStdout, ChildStderr)>> {
        let mut calls = self.lock();
        let Some(call) = calls.iter_mut().find(|call| call.number == number) else {
            return Ok(None);
        };
        let child = call.child.insert(command.spawn()?);
        Ok(child.stdout.take().zip(child.stderr.take()))
    }

    /// The call's process, to wait for its exit; `None` if it was killed.
    fn exited(&self, number: u64) -> Option<Child> {
        self.lock().iter_mut().find(|call| call.number == number)?.child.take()
    }

    /// The call is over. False if it was cancelled: it gets no response.
    fn finish(&self, number: u64) -> bool {
        let mut calls = self.lock();
        let before = calls.len();
        calls.retain(|call| call.number != number);
        calls.len() < before
    }

    fn cancel(&self, which: impl Fn(&Value) -> bool) {
        for mut call in self.lock().extract_if(.., |call| which(&call.id)) {
            if let Some(child) = &mut call.child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// Ends the calls when the server's input does.
struct EndCalls(Arc<Calls>);

impl Drop for EndCalls {
    fn drop(&mut self) {
        self.0.cancel(|_| true);
        // Their threads remove what a cut-off save left (`Saves::settle`).
        let deadline = Instant::now() + Duration::from_secs(1);
        while Arc::strong_count(&self.0) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Runs the server until stdin closes. `globals` are the server's own
/// `--profile`/`--socket`/`--identity` flags, passed to every call; `files`
/// limits what the calls do with local files.
pub fn serve<P: People + 'static>(globals: Vec<String>, files: Files<P>) -> io::Result<()> {
    let tools = Arc::new(tools());
    let about_files = files.describe();
    let files = Arc::new(files);
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let globals = Arc::new(globals);
    let calls = Arc::new(Calls::default());
    let _end = EndCalls(Arc::clone(&calls));
    let mut legacy = false;
    // Bytes, not text: one line that isn't UTF-8 ended the server.
    for line in io::stdin().lock().split(b'\n') {
        let line = line?;
        if line.trim_ascii().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_slice(&line) {
            Ok(value) if !Value::is_object(&value) => {
                // A batch, which nothing answered: its client waited for ever.
                write(
                    &stdout,
                    &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "send one request object per line"}}),
                );
                continue;
            }
            Ok(value) => value,
            Err(error) => {
                write(
                    &stdout,
                    &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": error.to_string()}}),
                );
                continue;
            }
        };
        // Notifications (no id) get no response.
        let Some(id) = request.get("id").cloned() else {
            if request["method"] == "notifications/cancelled" {
                calls.cancel(|id| *id == request["params"]["requestId"]);
            }
            continue;
        };
        let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
        if method == "initialize" {
            legacy = true;
            let asked = request["params"]["protocolVersion"].as_str().unwrap_or_default();
            let version = LEGACY_PROTOCOLS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&LEGACY_PROTOCOLS[0]);
            write(
                &stdout,
                &json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": server_info(),
                    "instructions": instructions(&about_files),
                }}),
            );
            continue;
        }
        if !legacy {
            if let Some(error) = validate_meta(&request, &id) {
                write(&stdout, &error);
                continue;
            }
        }
        match method {
            "server/discover" => write(
                &stdout,
                &json!({"jsonrpc": "2.0", "id": id, "result": {
                    "resultType": "complete",
                    "supportedVersions": [MCP_PROTOCOL],
                    "capabilities": {"tools": {}},
                    "instructions": instructions(&about_files),
                    "_meta": server_meta(),
                }}),
            ),
            "ping" => write(&stdout, &json!({"jsonrpc": "2.0", "id": id, "result": {}})),
            "tools/list" => write(
                &stdout,
                &json!({"jsonrpc": "2.0", "id": id, "result": {
                    "resultType": "complete",
                    "tools": tools.iter().map(Tool::describe).collect::<Vec<_>>(),
                    "_meta": server_meta(),
                }}),
            ),
            "tools/call" => {
                // Each call on its own thread: `card wait` may block for
                // minutes while other calls go on.
                let (tools, stdout, globals) = (Arc::clone(&tools), Arc::clone(&stdout), Arc::clone(&globals));
                let (files, calls) = (Arc::clone(&files), Arc::clone(&calls));
                let number = calls.begin(&id);
                std::thread::spawn(move || {
                    let run = |argv: &[String]| run(&globals, argv, &calls, number);
                    let response = call(&tools, &files, &id, &request["params"], run);
                    if calls.finish(number) {
                        write(&stdout, &response);
                    }
                });
            }
            other => write(
                &stdout,
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {other}")}}),
            ),
        }
    }
    Ok(())
}

fn call<P: People>(
    tools: &[Tool],
    files: &Files<P>,
    id: &Value,
    params: &Value,
    run: impl FnOnce(&[String]) -> (String, bool),
) -> Value {
    let name = params["name"].as_str().unwrap_or_default();
    let Some(tool) = tools.iter().find(|tool| tool.name == name) else {
        return json!({"jsonrpc": "2.0", "id": id, "error": {"code": ERR_INVALID_PARAMS, "message": no_such_tool(name)}});
    };
    let (text, is_error) = execute(tool, files, &params["arguments"], run).unwrap_or_else(|message| (message, true));
    json!({"jsonrpc": "2.0", "id": id, "result": {
        "resultType": "complete",
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
        "_meta": server_meta(),
    }})
}

/// Checks a call, then runs it with the paths (and the contact) the check
/// settled on. A malformed call fails before anyone is asked to approve it.
fn execute<P: People>(
    tool: &Tool,
    files: &Files<P>,
    arguments: &Value,
    run: impl FnOnce(&[String]) -> (String, bool),
) -> Result<(String, bool), String> {
    tool.argv(arguments)?;
    let mut arguments = arguments.as_object().cloned().unwrap_or_default();
    let saves = files.check(&tool.name, &mut arguments)?;
    let (text, failed) = match tool.argv(&Value::Object(arguments)) {
        Ok(argv) => run(&argv),
        Err(message) => (message, true),
    };
    saves.settle(failed);
    Ok((text, failed))
}

/// Runs `idfon GLOBALS ARGV` with no stdin; returns stdout plus stderr (hints
/// and errors go there) and whether it failed. With `--json` stdout holds the
/// whole answer (errors too), so stderr's notes are left out of it.
fn run(globals: &[String], argv: &[String], calls: &Calls, number: u64) -> (String, bool) {
    let json = argv.first().is_some_and(|arg| arg == "--json");
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => return (format!("cannot find the idfon binary: {error}"), true),
    };
    let cancelled = || ("cancelled".to_owned(), true);
    let mut command = StdCommand::new(exe);
    command
        .args(globals)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut stdout, mut stderr) = match calls.start(number, &mut command) {
        Ok(Some(pipes)) => pipes,
        Ok(None) => return cancelled(),
        Err(error) => return (format!("cannot run idfon: {error}"), true),
    };
    let errors = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let mut printed = Vec::new();
    let _ = (&mut stdout).take(MAX_PRINTED).read_to_end(&mut printed);
    // The rest too, so the command can end.
    let left_out = io::copy(&mut stdout, &mut io::sink()).unwrap_or(0);
    let stderr = errors.join().unwrap_or_default();
    // Both pipes are closed: it has exited, or is about to.
    let status = match calls.exited(number).map(|mut child| child.wait()) {
        Some(Ok(status)) => status,
        Some(Err(error)) => return (format!("cannot run idfon: {error}"), true),
        None => return cancelled(),
    };
    let mut text = as_text(printed, left_out);
    let stderr = String::from_utf8_lossy(&stderr);
    if !stderr.trim().is_empty() && !(json && !text.trim().is_empty()) {
        text.push_str(&stderr);
    }
    let failed = !status.success();
    if text.trim().is_empty() {
        text = if failed {
            format!("failed ({status})")
        } else {
            "done".into()
        };
    }
    (text.trim_end().to_owned(), failed)
}

/// The most a call returns. What a command prints can be a contact's file,
/// of any size: all of it was held here, and handed to the model.
const MAX_PRINTED: u64 = 4 << 20;

/// What a command printed, as text, given how many more bytes came after.
fn as_text(mut printed: Vec<u8>, left_out: u64) -> String {
    let total = printed.len() as u64 + left_out;
    if let (true, Err(error)) = (left_out > 0, std::str::from_utf8(&printed)) {
        // Cut inside a character.
        if error.error_len().is_none() {
            let whole = error.valid_up_to();
            printed.truncate(whole);
        }
    }
    match String::from_utf8(printed) {
        Ok(text) if left_out == 0 => text,
        Ok(text) => {
            format!("{text}\n(cut: {total} bytes in all; pass `out` to save them to a file, or ask for less)\n")
        }
        Err(_) => format!("({total} bytes of binary output; pass `out` to save it to a file)\n"),
    }
}

fn write(stdout: &Mutex<io::Stdout>, value: &Value) {
    let mut stdout = stdout.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

fn server_info() -> Value {
    json!({"name": "idfon", "version": env!("CARGO_PKG_VERSION")})
}

fn server_meta() -> Value {
    json!({META_SERVER_INFO: server_info()})
}

/// MCP 2026-07-28: every request carries `_meta` with the protocol version
/// and client capabilities. Missing fields are `-32602`; another version is
/// `-32022` with the versions this server supports.
fn validate_meta(request: &Value, id: &Value) -> Option<Value> {
    let error = |code: i64, message: &str, data: Option<Value>| {
        let mut error = json!({"code": code, "message": message});
        if let Some(data) = data {
            error["data"] = data;
        }
        json!({"jsonrpc": "2.0", "id": id, "error": error})
    };
    let Some(meta) = request.get("params").and_then(|params| params.get("_meta")) else {
        return Some(error(ERR_INVALID_PARAMS, "missing required _meta", None));
    };
    if meta.get(META_VERSION).is_none() || meta.get(META_CLIENT_CAPABILITIES).is_none() {
        return Some(error(
            ERR_INVALID_PARAMS,
            "missing required _meta fields (protocolVersion, clientCapabilities)",
            None,
        ));
    }
    let requested = meta.get(META_VERSION).and_then(Value::as_str).unwrap_or_default();
    if requested != MCP_PROTOCOL {
        return Some(error(
            ERR_UNSUPPORTED_VERSION,
            "Unsupported protocol version",
            Some(json!({"supported": [MCP_PROTOCOL], "requested": requested})),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_files::FILE_ARGS;

    fn find(name: &str) -> Tool {
        tools()
            .into_iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("no tool {name}"))
    }

    /// Commands that are no tools, and why not is in [`TOOLS`]'s words.
    const LEFT_OUT: &[&str] = &[
        // Who may reach the user, and whom a name reaches.
        "peer add",
        "peer update",
        "peer remove",
        "peer device add",
        "peer device update",
        "peer device remove",
        "peer block",
        "peer unblock",
        "contact import",
        "contact invite",
        "request accept",
        "request decline",
        "request unblock",
        "room create",
        "room add",
        "room remove",
        "room leave",
        "access grant",
        "access revoke",
        "access ticket",
        // The daemon's settings, and ways around the CLI.
        "rpc",
        "config set",
        "config unset",
        "provider start",
        "provider stop",
        "gateway start",
        "gateway stop",
        "mcp listen",
        "mcp configure",
        "shutdown",
        // This server, and what it tells every client already.
        "mcp server",
        "skill",
    ];

    /// Every command is in one of the two lists. A new one is not a tool by
    /// itself; this fails until someone has decided.
    #[test]
    fn every_command_is_a_tool_or_left_out_on_purpose() {
        let commands: Vec<String> = commands_of(crate::Cli::command())
            .iter()
            .map(|tool| tool.path.join(" "))
            .collect();
        for command in &commands {
            let (listed, left_out) = (TOOLS.contains(&command.as_str()), LEFT_OUT.contains(&command.as_str()));
            assert!(
                listed != left_out,
                "`{command}`: put it in TOOLS if a model tricked by someone else's text may run it, else in LEFT_OUT"
            );
        }
        // A renamed command would leave its old name behind.
        for name in TOOLS.iter().chain(LEFT_OUT) {
            assert!(commands.contains(&name.to_string()), "`{name}` is no command");
        }
        assert_eq!(tools().len(), TOOLS.len());
    }

    #[test]
    fn a_new_command_is_not_a_tool() {
        let cli = crate::Cli::command()
            .subcommand(clap::Command::new("wipe"))
            .mut_subcommand("peer", |peer| peer.subcommand(clap::Command::new("export")));
        let all: Vec<String> = commands_of(cli.clone()).into_iter().map(|tool| tool.name).collect();
        assert!(all.contains(&"wipe".into()) && all.contains(&"peer_export".into()));
        // Changing the command moves it, so in no order.
        let names = |tools: Vec<Tool>| {
            let mut names: Vec<String> = tools.into_iter().map(|tool| tool.name).collect();
            names.sort();
            names
        };
        assert_eq!(names(tools_of(cli)), names(tools()));
    }

    /// With `mcp.transport` a peer once got `sh -c`. No tool grants anything,
    /// makes a ticket or an invite, or changes who is a contact or in a group.
    #[test]
    fn tools_cannot_change_who_may_reach_you() {
        for name in [
            "access_grant",
            "access_revoke",
            "access_ticket",
            "contact_invite",
            "contact_import",
            "peer_add",
            "peer_update",
            "peer_device_add",
            "peer_block",
            "peer_unblock",
            "request_accept",
            "request_unblock",
            "room_create",
            "room_add",
            "room_remove",
            "rpc",
            "config_set",
            "mcp_configure",
        ] {
            assert!(tools().iter().all(|tool| tool.name != name), "{name}");
            // Asked for all the same: whose it is to run.
            let answer = no_such_tool(name);
            assert!(answer.contains("only the user runs `idfon "), "{answer}");
        }
        assert_eq!(no_such_tool("peer_ad"), "Unknown tool: peer_ad");
    }

    /// A cancelled call's process ends with it, and it gets no response.
    #[test]
    fn a_cancelled_call_takes_its_process_with_it() {
        let calls = Calls::default();
        let sleep = || {
            let mut command = StdCommand::new("sleep");
            command.arg("30").stdout(Stdio::piped()).stderr(Stdio::piped());
            command
        };
        let started = Instant::now();
        let (one, two) = (calls.begin(&json!(1)), calls.begin(&json!("two")));
        let (mut out, _err) = calls.start(one, &mut sleep()).unwrap().expect("runs");
        let _pipes = calls.start(two, &mut sleep()).unwrap().expect("runs");
        calls.cancel(|id| *id == json!(1));
        // Its output ends: the process is gone.
        out.read_to_end(&mut Vec::new()).unwrap();
        assert!(calls.exited(one).is_none());
        assert!(!calls.finish(one), "no response");
        // Cancelled before it started: it never runs.
        let three = calls.begin(&json!(3));
        calls.cancel(|id| *id == json!(3));
        assert!(calls.start(three, &mut sleep()).unwrap().is_none());
        // The other goes on until the input ends.
        assert!(calls.lock().iter().any(|call| call.number == two));
        drop(EndCalls(Arc::new(calls)));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_huge_output_is_cut_between_characters() {
        assert_eq!(as_text(b"hi\n".to_vec(), 0), "hi\n");
        let cut = as_text("caf\u{e9}".as_bytes()[..4].to_vec(), 10);
        assert!(cut.starts_with("caf\n(cut: 14 bytes in all"), "{cut}");
        assert!(as_text(vec![0xff, 0xfe], 0).starts_with("(2 bytes of binary"));
        assert!(as_text(vec![0xff, b'a'], 5).starts_with("(7 bytes of binary"));
    }

    /// A new file argument must get a rule in `mcp_files::FILE_ARGS`: without
    /// one, a tricked model could send or overwrite any file through it.
    #[test]
    fn every_file_argument_has_a_rule() {
        // Named like files, but not local ones.
        const NOT_FILES: &[(&str, &str)] = &[
            ("recv", "from"),
            ("recv", "since"),
            ("send", "message"),
            ("put", "mime"),
            ("ask", "question"),
            ("contact_export", "peer"),
            ("fetch", "url"),
            ("web_open", "target"),
        ];
        let looks_like_a_file = |param: &Param| {
            let words = format!("{} {}", param.name, param.help).to_lowercase();
            // One of a fixed few values is never a path.
            param.choices.is_empty()
                && (["out", "input"].contains(&param.name.as_str())
                    || ["file", "path", "folder", "director", "save", "write", "photo", "vcf"]
                        .iter()
                        .any(|word| words.contains(word)))
        };
        let mut seen = Vec::new();
        for tool in tools() {
            for param in tool.params.iter().filter(|param| param.kind != Kind::Flag) {
                let pair = (tool.name.as_str(), param.name.as_str());
                let has_rule = FILE_ARGS.iter().any(|(tool, arg, _)| (*tool, *arg) == pair);
                assert!(
                    has_rule || NOT_FILES.contains(&pair) || !looks_like_a_file(param),
                    "{} {}: give it a rule in mcp_files::FILE_ARGS, or list it here",
                    tool.name,
                    param.name
                );
                if has_rule {
                    seen.push((tool.name.clone(), param.name.clone()));
                }
            }
        }
        // A renamed command or flag would leave its rule behind.
        for (tool, arg, _) in FILE_ARGS {
            assert!(
                seen.contains(&(tool.to_string(), arg.to_string())),
                "{tool} {arg} is no tool argument"
            );
        }
    }

    #[test]
    fn publish_cannot_choose_the_server_or_token() {
        let publish = find("publish");
        for name in ["url", "token_env"] {
            assert!(publish.schema()["properties"].get(name).is_none(), "{name}");
            assert!(publish.argv(&json!({"file": "a", name: "x"})).is_err(), "{name}");
        }
    }

    #[test]
    fn schemas_follow_the_flags() {
        let inbox = find("inbox").schema();
        assert!(inbox["properties"].get("follow").is_none(), "follow blocks forever");
        assert_eq!(inbox["properties"]["new"]["type"], "boolean");
        let send = find("send").schema();
        assert_eq!(send["properties"]["peer"]["type"], "string");
        assert_eq!(
            send["properties"]["delivery"]["enum"],
            json!(["failover", "one", "all"])
        );
        assert!(send["properties"].get("stream").is_none(), "hidden flags stay hidden");
        let card = find("card_send").schema();
        assert_eq!(card["properties"]["action"]["type"], "array");
        assert_eq!(card["required"], json!(["peer", "title"]));
    }

    #[test]
    fn wait_tools_always_have_a_deadline() {
        assert_eq!(find("wait").schema()["properties"]["timeout"]["default"], "30s");
        assert_eq!(
            find("operation_wait").schema()["properties"]["timeout"]["default"],
            "60s"
        );
        let argv = find("operation_wait")
            .argv(&json!({"operation_id": "op_1", "timeout": "2m"}))
            .unwrap();
        assert_eq!(argv, ["operation", "wait", "--timeout=2m", "--", "op_1"]);
        // A call that leaves timeout out still gets the CLI's default.
        let argv = find("wait").argv(&json!({"type": "contact.request"})).unwrap();
        let cli =
            <crate::Cli as clap::Parser>::try_parse_from(std::iter::once("idfon".to_owned()).chain(argv)).unwrap();
        let crate::Command::Wait(args) = cli.command else {
            panic!("not wait")
        };
        assert_eq!(args.timeout, std::time::Duration::from_secs(30));
    }

    #[test]
    fn argv_puts_positionals_after_the_flags() {
        let argv = find("send")
            .argv(&json!({"peer": "bob", "message": "-5 degrees", "wait": true, "timeout": "30s"}))
            .unwrap();
        assert_eq!(argv, ["send", "--wait", "--timeout=30s", "--", "bob", "-5 degrees"]);
        let argv = find("card_send")
            .argv(&json!({"peer": "bob", "title": "Lunch?", "action": ["yes=Yes", "no=No"], "json": true}))
            .unwrap();
        assert_eq!(
            argv,
            [
                "--json",
                "card",
                "send",
                "--action=yes=Yes",
                "--action=no=No",
                "--",
                "bob",
                "Lunch?"
            ]
        );
        let argv = find("access_check")
            .argv(&json!({"peer": "bob", "capability": "message.send"}))
            .unwrap();
        assert_eq!(argv, ["access", "check", "--", "bob", "message.send"]);
        assert!(find("send").argv(&json!({"peer": "bob", "bogus": 1})).is_err());
        assert!(
            find("card_send").argv(&json!({"peer": "bob"})).is_err(),
            "title is required"
        );
    }
}
