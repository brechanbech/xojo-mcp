use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::ide::communicator::{Communicator, DO_NOT_QUIT};
use crate::mcp::tool::*;
use crate::tools::*;

// Agentic Mode has had two protocols. Xojo 2026r3 and r3.1 watch the project
// folder: they reload files edited on disk and take a run request from a
// trigger file. Xojo 2026r4 dropped both for a local HTTP "agent server" and
// reloads nothing by itself. The server is tried first; when nothing answers,
// the file protocol is used.

/// Dropped into the project folder to ask a 2026r3.x IDE for a run.
const RUN_TRIGGER: &str = "XojoRunProject.txt";
/// Written beside it by 2026r3.x when that run fails to compile, one error
/// per line.
const COMPILE_ERRORS: &str = "XojoCompileErrors.txt";

/// Written into the project folder by 2026r4 when it opens the project:
/// `{"port":14737,"baseURL":"http://localhost:14737/xojo","xojoVersion":"2026.04"}`.
/// It is left behind when the project closes, so its presence proves nothing.
const SERVER_INFO: &str = "XojoAgentServer.json";
/// The agent server's compile report. `CompileProject` always writes it;
/// `RunProject` writes it only when the compile fails.
const COMPILE_REPORT: &str = "XojoCompileErrors.json";
/// Written by 2026r4 when the running app stops in the debugger.
const STACK: &str = "XojoStack.json";
/// The agent server's port unless the user changed it in Xojo's settings.
const DEFAULT_PORT: u16 = 14737;

/// How long Xojo gets to notice the trigger. 2026r3 took 1.1–2.1 s on a small
/// project; a trigger still there after this means nothing is watching.
const PICKUP_BUDGET: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);
/// The agent server answers a command as soon as it has accepted it, within
/// milliseconds; opening a project that was closed is the slow case.
const REPLY_BUDGET: Duration = Duration::from_secs(60);
/// After `StopApp` Xojo asks for "2 or 3 seconds" before the next command.
const AFTER_STOP: Duration = Duration::from_millis(2500);
/// How long a freshly launched app is watched for an immediate stop in the
/// debugger, such as an exception in `App.Opening`.
const STACK_GRACE: Duration = Duration::from_millis(1500);

/// Whether the saved project file has Agentic Mode on. The IDE writes
/// `AgenticMode=True` into the `.xojo_project` manifest, so this reflects the
/// last save, not a toggle made since.
pub fn agentic_mode_saved(manifest: &str) -> bool {
    manifest
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("AgenticMode=True"))
}

/// Turn the raw contents of `XojoCompileErrors.txt` into a tool message. Each
/// line reads `<location>, line <n>: <message>`; the message can itself
/// contain colons, so lines are passed through whole rather than split.
pub fn format_compile_errors(raw: &str) -> String {
    let errors: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    compile_failure(&errors, &[])
}

/// The message for a failed compile, shared by both protocols.
fn compile_failure(errors: &[String], warnings: &[String]) -> String {
    let noun = if errors.len() == 1 { "error" } else { "errors" };
    let mut msg = format!("Compile failed with {} {noun}:\n", errors.len());
    for e in errors {
        msg.push_str("  ");
        msg.push_str(e);
        msg.push('\n');
    }
    msg.push_str(&warning_lines(warnings));
    msg.push_str(
        "Line numbers count from the first line of the method body. \
         Fix the errors and run again.",
    );
    msg
}

fn warning_lines(warnings: &[String]) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let noun = if warnings.len() == 1 {
        "warning"
    } else {
        "warnings"
    };
    let mut msg = format!("{} {noun}:\n", warnings.len());
    for w in warnings {
        msg.push_str("  ");
        msg.push_str(w);
        msg.push('\n');
    }
    msg
}

/// The errors and warnings of a 2026r4 `XojoCompileErrors.json`, one line
/// each in the shape 2026r3 used: `<location>: <message>: <source line>`.
/// The report's `location` already ends in `, line <n>`.
fn parse_compile_report(raw: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| {
        format!(
            "Could not read {COMPILE_REPORT}: {e}. It held: {}",
            raw.trim()
        )
    })?;
    let lines = |key: &str| -> Vec<String> {
        v.get(key)
            .and_then(Value::as_array)
            .map(|entries| entries.iter().map(report_line).collect())
            .unwrap_or_default()
    };
    Ok((lines("errors"), lines("warnings")))
}

fn report_line(entry: &Value) -> String {
    let field = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("").trim();
    let (location, message, code) = (field("location"), field("message"), field("code"));
    if location.is_empty() && message.is_empty() {
        // Not the shape measured on 2026r4: show it rather than lose it.
        return entry.to_string();
    }
    let mut line = format!("{location}: {message}");
    if !code.is_empty() {
        line.push_str(": ");
        line.push_str(code);
    }
    line
}

/// PIDs of debug builds launched from `dir`. Xojo places the debug app in the
/// project folder as `<Name>.debug.app`, so its executable path starts there.
/// `None` when `pgrep` is unavailable, in which case success is not detected
/// early and the caller falls back to waiting out its budget.
fn debug_app_pids(dir: &Path) -> Option<HashSet<u32>> {
    let pattern = format!("{}/.*\\.debug", dir.display());
    let out = Command::new("pgrep").args(["-f", &pattern]).output().ok()?;
    // pgrep exits 1 when nothing matches, which is an answer, not a failure.
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect(),
    )
}

type Pids<'a> = &'a dyn Fn(&Path) -> Option<HashSet<u32>>;

/// Read a result file once it has stopped growing, so a run caught mid-write
/// does not report half its errors.
fn read_settled(path: &Path) -> String {
    let mut last = String::new();
    for _ in 0..10 {
        let now = std::fs::read_to_string(path).unwrap_or_default();
        if !now.is_empty() && now == last {
            break;
        }
        last = now;
        std::thread::sleep(Duration::from_millis(200));
    }
    last
}

fn remove_stale(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// The 2026r4 agent server
// ---------------------------------------------------------------------------

/// Why an agent server command did not succeed.
#[derive(Debug, PartialEq)]
enum AgentError {
    /// Nothing that speaks the agent server's protocol answers on the port:
    /// an earlier Xojo, a server that is switched off, or no IDE at all.
    Unreachable(String),
    /// The server answered and said no, or the exchange broke part-way.
    Failed(String),
}

/// The port the project's agent server was last seen on, else the default.
/// Only the port is taken from the file: the address is always this machine,
/// whatever a project folder from elsewhere claims as its `baseURL`.
fn agent_port(dir: &Path) -> u16 {
    std::fs::read_to_string(dir.join(SERVER_INFO))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("port").and_then(Value::as_u64))
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_PORT)
}

/// Send one command for the project in `dir` and return the server's reply
/// when it reports success. The server speaks plain HTTP/1.1 with JSON bodies
/// and closes the connection after each reply, which std can do unaided.
fn agent_post(port: u16, command: &str, dir: &Path, extra: Value) -> Result<Value, AgentError> {
    let mut body = json!({ "projectPath": dir.display().to_string() });
    if let (Some(body), Value::Object(extra)) = (body.as_object_mut(), extra) {
        body.extend(extra);
    }
    let body = body.to_string();

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| AgentError::Unreachable(format!("127.0.0.1:{port}: {e}")))?;
    let broke = |e: std::io::Error| {
        AgentError::Failed(format!(
            "Xojo's agent server on port {port} did not finish answering {command}: {e}"
        ))
    };
    stream.set_read_timeout(Some(REPLY_BUDGET)).map_err(broke)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(broke)?;
    write!(
        stream,
        "POST /xojo/{command} HTTP/1.1\r\nHost: localhost:{port}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .map_err(broke)?;

    let mut raw = Vec::new();
    if let Err(e) = stream.read_to_end(&mut raw)
        && raw.is_empty()
    {
        return Err(broke(e));
    }
    let text = String::from_utf8_lossy(&raw);
    let reply = text
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str::<Value>(body.trim()).ok());
    let Some(ok) = reply
        .as_ref()
        .and_then(|r| r.get("ok"))
        .and_then(Value::as_bool)
    else {
        return Err(AgentError::Unreachable(format!(
            "port {port} is open, but what answers there is not Xojo's agent server"
        )));
    };
    let reply = reply.unwrap_or_default();
    if ok {
        return Ok(reply);
    }
    let error = reply
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("no reason given");
    let mut msg = format!("Xojo's agent server refused {command}: {error}");
    if reply.get("retryAfterSeconds").is_some() {
        // The seconds Xojo names are a fixed guess, not a measurement.
        msg.push_str(
            " The server answers again as soon as the IDE is free, which can be well \
             before the time it names. If the IDE Communicator is what holds it, some \
             program still has a connection open to the IDE's scripting socket.",
        );
    }
    Err(AgentError::Failed(msg))
}

/// What to reload from disk before compiling.
#[derive(Debug, PartialEq)]
enum Reload {
    /// These project items, by name.
    Items(Vec<String>),
    /// The whole project, which also picks up manifest changes.
    Project,
}

/// Read a `reload` argument: `*` (or nothing) for the whole project, else
/// item names separated by commas or newlines. A file name or path stands for
/// its item, so `/p/Window1.xojo_window` means `Window1`.
fn parse_reload(arg: &str) -> Reload {
    let mut items: Vec<String> = Vec::new();
    for part in arg.split([',', '\n']) {
        let part = part.trim();
        if part == "*" {
            return Reload::Project;
        }
        let name = part.rsplit('/').next().unwrap_or(part);
        let name = match name.rsplit_once('.') {
            Some((stem, ext)) if ext.starts_with("xojo_") => stem,
            _ => name,
        };
        if !name.is_empty() && !items.iter().any(|i| i == name) {
            items.push(name.to_string());
        }
    }
    if items.is_empty() {
        Reload::Project
    } else {
        Reload::Items(items)
    }
}

/// Have the IDE re-read `what` from disk, and say what it did.
fn agent_reload(port: u16, dir: &Path, what: &Reload, pids: Pids) -> Result<String, AgentError> {
    match what {
        Reload::Items(items) => {
            for item in items {
                agent_post(port, "ReloadProjectItem", dir, json!({ "itemName": item }))?;
            }
            Ok(format!("Reloaded from disk: {}.", items.join(", ")))
        }
        Reload::Project => {
            // Xojo wants the app stopped before a whole-project reload.
            let stopped = pids(dir).is_some_and(|p| !p.is_empty());
            if stopped {
                agent_post(port, "StopApp", dir, json!({}))?;
                std::thread::sleep(AFTER_STOP);
            }
            agent_post(port, "ReloadProject", dir, json!({}))?;
            Ok(if stopped {
                "Stopped the running app and reloaded the whole project from disk.".to_string()
            } else {
                "Reloaded the whole project from disk.".to_string()
            })
        }
    }
}

/// What the agent server made of a compile or a run.
#[derive(Debug, PartialEq)]
enum ServerOutcome {
    /// The compile failed: the finished tool message.
    Errors(String),
    /// A compile-only check passed, with these warnings.
    Clean(Vec<String>),
    /// A debug app that was not running before the request appeared.
    Launched,
    /// The app started and stopped in the debugger: the stack file's text.
    Stopped(String),
    /// Neither errors nor a new app within the budget.
    Quiet,
}

/// Ask the agent server on `port` to compile (`compile_only`) or run the
/// project in `dir`, then wait up to `wait` for what appears in the folder.
fn server_run(
    dir: &Path,
    port: u16,
    compile_only: bool,
    wait: Duration,
    pids: Pids,
) -> Result<ServerOutcome, AgentError> {
    let report = dir.join(COMPILE_REPORT);
    let stack = dir.join(STACK);
    let cannot_clear =
        |e: std::io::Error| AgentError::Failed(format!("Could not clear an old result file: {e}"));
    // Leftovers from an earlier run would read as this run's result.
    remove_stale(&report).map_err(cannot_clear)?;
    if !compile_only {
        remove_stale(&stack).map_err(cannot_clear)?;
    }
    let before = pids(dir);
    let command = if compile_only {
        "CompileProject"
    } else {
        "RunProject"
    };
    agent_post(port, command, dir, json!({}))?;

    let deadline = Instant::now() + wait;
    let mut next_pid_check = Instant::now();
    let mut report_read = false;
    loop {
        if !report_read && report.exists() {
            report_read = true;
            let (errors, warnings) =
                parse_compile_report(&read_settled(&report)).map_err(AgentError::Failed)?;
            if !errors.is_empty() {
                return Ok(ServerOutcome::Errors(compile_failure(&errors, &warnings)));
            }
            if compile_only {
                return Ok(ServerOutcome::Clean(warnings));
            }
            // A clean report during a run: the launch is still to come.
        }
        if !compile_only {
            if stack.exists() {
                return Ok(ServerOutcome::Stopped(read_settled(&stack)));
            }
            // pgrep is a process spawn, so ask it less often than the file system.
            if Instant::now() >= next_pid_check {
                next_pid_check = Instant::now() + Duration::from_millis(500);
                if let (Some(before), Some(now)) = (&before, pids(dir))
                    && now.difference(before).next().is_some()
                {
                    let grace = Instant::now() + STACK_GRACE;
                    while Instant::now() < grace {
                        if stack.exists() {
                            return Ok(ServerOutcome::Stopped(read_settled(&stack)));
                        }
                        std::thread::sleep(POLL);
                    }
                    return Ok(ServerOutcome::Launched);
                }
            }
        }
        if Instant::now() >= deadline {
            return Ok(ServerOutcome::Quiet);
        }
        std::thread::sleep(POLL);
    }
}

// ---------------------------------------------------------------------------
// The 2026r3.x file protocol
// ---------------------------------------------------------------------------

/// What a file-triggered run produced.
#[derive(Debug, PartialEq)]
enum RunOutcome {
    /// Xojo never took the trigger; it has been removed again.
    NotPickedUp,
    Errors(String),
    /// A debug app that was not running before the trigger appeared.
    Launched,
    /// Neither errors nor a new app within the budget.
    Quiet,
}

/// Drive one 2026r3.x Agentic Mode run in `dir`: give Xojo `pickup` to take
/// the trigger, then wait up to `wait` for its result.
/// `pids` is how running debug apps are found, injectable so the waiting logic
/// can be tested without Xojo.
fn file_run(
    dir: &Path,
    pickup: Duration,
    wait: Duration,
    pids: Pids,
) -> std::io::Result<RunOutcome> {
    let trigger = dir.join(RUN_TRIGGER);
    let errors = dir.join(COMPILE_ERRORS);

    // A leftover from an earlier run would read as this run's result. Xojo
    // clears it on a clean run, but only once it gets that far.
    remove_stale(&errors)?;
    let before = pids(dir);
    std::fs::write(&trigger, b"")?;

    let deadline = Instant::now() + pickup;
    while trigger.exists() {
        if Instant::now() >= deadline {
            // Left in place, a trigger would fire whenever the mode is next
            // switched on -- an app launch nobody asked for by then.
            let _ = std::fs::remove_file(&trigger);
            return Ok(RunOutcome::NotPickedUp);
        }
        std::thread::sleep(POLL);
    }

    let deadline = Instant::now() + wait;
    let mut next_pid_check = Instant::now();
    loop {
        if errors.exists() {
            return Ok(RunOutcome::Errors(read_settled(&errors)));
        }
        // pgrep is a process spawn, so ask it less often than the file system.
        if Instant::now() >= next_pid_check {
            next_pid_check = Instant::now() + Duration::from_millis(500);
            if let (Some(before), Some(now)) = (&before, pids(dir))
                && now.difference(before).next().is_some()
            {
                return Ok(RunOutcome::Launched);
            }
        }
        if Instant::now() >= deadline {
            return Ok(RunOutcome::Quiet);
        }
        std::thread::sleep(POLL);
    }
}

/// The project directory: the argument when given, else the folder of the
/// project the IDE has open.
fn resolve_project_dir(
    args: &HashMap<String, Value>,
    ctx: &ToolContext,
) -> Result<PathBuf, ToolResult> {
    let given = arg_str(args, "project_dir", "");
    let dir = if !given.trim().is_empty() {
        PathBuf::from(given.trim())
    } else {
        let r = ide_call_default(ctx, "Print ProjectShellPath");
        if r.is_error {
            return Err(ToolResult::failure(format!(
                "{} — pass project_dir to work without the IDE socket.",
                r.output
            )));
        }
        let path = unescape_shell_path(r.output.trim());
        if path.is_empty() {
            return Err(ToolResult::failure(
                "ProjectShellPath was empty — is a project open in the Xojo IDE?",
            ));
        }
        match Path::new(&path).parent() {
            Some(p) => p.to_path_buf(),
            None => {
                return Err(ToolResult::failure(format!(
                    "No folder for project path '{path}'."
                )));
            }
        }
    };
    if !dir.is_dir() {
        return Err(ToolResult::failure(format!(
            "'{}' is not a directory.",
            dir.display()
        )));
    }
    Ok(dir)
}

/// The refusal both tools give while an earlier IDE request is unanswered.
/// Checked before anything else: with project_dir omitted, the socket call
/// would be refused for the same reason, and passing project_dir would not
/// help, since the open connection blocks both Agentic Mode protocols.
fn refuse_while_unanswered(ctx: &ToolContext, what: &str) -> Option<ToolResult> {
    let summary = ctx.ide.and_then(Communicator::unfinished_requests)?;
    Some(ToolResult::failure(format!(
        "Not {what}: the Xojo IDE has not finished answering an earlier request:\n\
         {summary}\nWhile that request's connection is open, Agentic Mode is paused: \
         Xojo 2026r4's agent server refuses every command, and 2026r3.1 neither reloads \
         edited files nor takes a run request. Usually a build, or a dialog in the IDE \
         waiting for a click, is holding it up. Try again once it finishes. {DO_NOT_QUIT}"
    )))
}

/// Said when a result leaves out disk edits because nothing was reloaded.
const RELOAD_REMINDER: &str = "Xojo 2026r4 compiled the copy the IDE holds: a file edited on \
     disk since it was last loaded is not part of this result unless it is named in reload.";

// ---------------------------------------------------------------------------
// agentic_run
// ---------------------------------------------------------------------------
pub struct AgenticRun;

impl Tool for AgenticRun {
    fn name(&self) -> &'static str {
        "agentic_run"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Run in Agentic Mode", false, false)
    }
    // Reloading discards the IDE's unsaved edits to what it reloads, so
    // read-only mode keeps the run and drops the reload.
    fn write_args(&self) -> &'static [&'static str] {
        &["reload"]
    }
    // Without the reload it still launches the app.
    fn reduced_annotations(&self) -> ToolAnnotations {
        self.annotations()
    }
    fn description(&self) -> &'static str {
        "Agentic Mode only (Xojo 2026r3+): runs the project, or with compile_only just \
         compiles it, and returns its compile errors, if any. Unlike run_project, this \
         reports real compiler errors with their locations, and it needs no IDE scripting \
         socket when project_dir is given. Compile errors fail the call, one '<location>, \
         line <n>: <message>: <source line>' per line. A successful run launches the app in \
         the debugger; stop it with stop_project. On Xojo 2026r4 and later it talks to the \
         IDE's agent server, which compiles the copy the IDE holds and reloads nothing by \
         itself: after editing project files on disk, name the edited items in reload (or \
         call agentic_reload first), or the result describes the old code. Reloading an \
         item discards unsaved changes made to it in the IDE and ends a running debug \
         session. On 2026r3.x, where Xojo \
         reloads edited files itself, it drops XojoRunProject.txt into the project folder \
         instead and reads back XojoCompileErrors.txt; compile_only is not available there. \
         If neither answers, the call fails saying so: on 2026r3.x Agentic Mode is off or \
         the project is not open, on 2026r4 the agent server is unreachable, or something \
         holds the IDE's scripting connection. On 2026r4 File > Agentic Mode must be on as \
         well: with it off the agent server still accepts requests, but Xojo reports no \
         compile result, and the call says that nothing came back. While an \
         earlier IDE request is still unanswered (a build, or a dialog waiting for a \
         click), Agentic Mode is paused, so the call fails at once instead. Agentic Mode is \
         the user's opt-in to having the project run to check edits, so this may be called \
         without asking each time."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "project_dir",
                param_type: ParamType::String,
                description: "Absolute path of the folder containing the .xojo_project. Omit to \
                          use the project open in the IDE, which needs the IDE socket.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "reload",
                param_type: ParamType::String,
                description: "Xojo 2026r4+: what to reload from disk before compiling. \
                          Comma-separated project item names or file names ('Window1, \
                          Module1.xojo_code'), or '*' for the whole project, which is needed \
                          after a change to the manifest or to Build Automation and stops a \
                          running app first. Ignored on 2026r3.x, which reloads by itself.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "compile_only",
                param_type: ParamType::Boolean,
                description: "Xojo 2026r4+: check for compile errors and warnings without \
                          running the app (default false).",
                required: false,
                default: None,
            },
            ToolParam {
                name: "wait_seconds",
                param_type: ParamType::Integer,
                description: "How long to wait for errors or a launch once Xojo starts the run (default 15, max 120). Raise it for large projects.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        if let Some(refusal) = refuse_while_unanswered(ctx, "run") {
            return refusal;
        }
        let dir = match resolve_project_dir(args, ctx) {
            Ok(d) => d,
            Err(r) => return r,
        };
        let wait = Duration::from_secs(arg_i64(args, "wait_seconds", 15).clamp(1, 120) as u64);
        let compile_only = arg_bool(args, "compile_only", false);
        // Decided on the key alone, as read-only mode's gate is.
        let reload = args
            .contains_key("reload")
            .then(|| parse_reload(arg_str(args, "reload", "")));
        let port = agent_port(&dir);

        // Lines put before the result: what was reloaded, or why not.
        let mut notes = String::new();
        let mut server_gone = None;
        if let Some(what) = &reload {
            match agent_reload(port, &dir, what, &debug_app_pids) {
                Ok(done) => notes = format!("{done}\n"),
                Err(AgentError::Failed(why)) => return ToolResult::failure(why),
                Err(AgentError::Unreachable(why)) => server_gone = Some(why),
            }
        }
        let outcome = match server_gone {
            Some(why) => Err(AgentError::Unreachable(why)),
            None => server_run(&dir, port, compile_only, wait, &debug_app_pids),
        };
        let reminder = if reload.is_none() {
            format!(" {RELOAD_REMINDER}")
        } else {
            String::new()
        };

        match outcome {
            Ok(ServerOutcome::Errors(msg)) => {
                ToolResult::failure(format!("{notes}{msg}{reminder}"))
            }
            Ok(ServerOutcome::Clean(warnings)) => ToolResult::success(format!(
                "{notes}Compiled cleanly; the app was not run.\n{}{}",
                warning_lines(&warnings),
                reminder.trim_start()
            )),
            Ok(ServerOutcome::Launched) => ToolResult::success(format!(
                "{notes}Compiled cleanly; the app is running in the debugger.{reminder}"
            )),
            Ok(ServerOutcome::Stopped(stack)) => ToolResult::failure(format!(
                "{notes}Compiled cleanly, but the app stopped in the debugger. Xojo wrote \
                 {STACK}:\n{}\nEnd the run with stop_project.",
                stack.trim()
            )),
            // With File > Agentic Mode off the server still accepts every request,
            // but Xojo writes no compile report (seen on 2026r4).
            Ok(ServerOutcome::Quiet) if compile_only => ToolResult::failure(format!(
                "{notes}No result: Xojo accepted the compile request but wrote no \
                 {COMPILE_REPORT} within {} s. A finished compile always writes one, even a \
                 clean one, unless File > Agentic Mode is off for the project: the agent \
                 server keeps answering then, but nothing is reported. Ask the user to turn \
                 it on (get_project_info shows only the saved setting), then run this \
                 again. Otherwise the project is large (raise wait_seconds) or the IDE is \
                 showing a dialog.",
                wait.as_secs()
            )),
            Ok(ServerOutcome::Quiet) => ToolResult::success(format!(
                "{notes}Outcome unknown: Xojo accepted the request, but neither a compile \
                 report nor a new debug app appeared within {} s. If File > Agentic Mode is \
                 off for the project, a compile error is reported nowhere and this is all \
                 that comes back, so ask the user to check it is on (get_project_info shows \
                 only the saved setting). Otherwise the project is large (run again with a \
                 higher wait_seconds) or the IDE is showing a dialog.{reminder}",
                wait.as_secs()
            )),
            Err(AgentError::Failed(why)) => ToolResult::failure(format!("{notes}{why}")),
            Err(AgentError::Unreachable(why)) if compile_only => ToolResult::failure(format!(
                "compile_only needs the agent server of Xojo 2026r4 or later, and none \
                 answered ({why}). Check that Xojo 2026r4 or later is running and its agent \
                 server is on, or leave compile_only out on 2026r3.x."
            )),
            Err(AgentError::Unreachable(why)) => self.run_by_file(&dir, wait, &why),
        }
    }
}

impl AgenticRun {
    /// The 2026r3.x route, taken when no agent server answers.
    fn run_by_file(&self, dir: &Path, wait: Duration, server_gone: &str) -> ToolResult {
        match file_run(dir, PICKUP_BUDGET, wait, &debug_app_pids) {
            Err(e) => {
                ToolResult::failure(format!("Could not drive a run in '{}': {e}", dir.display()))
            }
            Ok(RunOutcome::NotPickedUp) => ToolResult::failure(format!(
                "Xojo is not answering either Agentic Mode route. No agent server (Xojo \
                 2026r4 and later): {server_gone}. And {RUN_TRIGGER} (2026r3.x) was not \
                 picked up within {} s. On 2026r3.x that means Agentic Mode is not on for this \
                 project, the project is not open, or the IDE is busy; on 2026r4 the agent \
                 server is stopped or set to another port in Xojo's settings. Another program \
                 connected to the IDE's scripting socket blocks both routes too. Turn the \
                 mode on with File > Agentic Mode (Xojo 2026r3+), or use run_project.",
                PICKUP_BUDGET.as_secs()
            )),
            Ok(RunOutcome::Errors(raw)) => ToolResult::failure(format_compile_errors(&raw)),
            Ok(RunOutcome::Launched) => {
                ToolResult::success("Compiled cleanly; the app is running in the debugger.")
            }
            Ok(RunOutcome::Quiet) => ToolResult::success(format!(
                "No compile errors reported within {} s. Xojo writes {COMPILE_ERRORS} only \
                 when compilation fails, so this usually means the build succeeded, but the \
                 debug app was not seen starting. If the project is large, run again with a \
                 higher wait_seconds.",
                wait.as_secs()
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// agentic_reload
// ---------------------------------------------------------------------------
pub struct AgenticReload;

impl Tool for AgenticReload {
    fn name(&self) -> &'static str {
        "agentic_reload"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Reload from Disk in Agentic Mode", true, true)
    }
    // It replaces what the IDE holds, unsaved edits included.
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Agentic Mode on Xojo 2026r4 and later: makes the IDE re-read project files that \
         were edited on disk, through the IDE's agent server. Since 2026r4 Xojo no longer \
         notices such edits by itself, so until an item is reloaded the IDE shows, compiles \
         and would save its old copy. Pass the edited items to reload just those; with no \
         items the whole project is reloaded, which is needed after a change to the \
         .xojo_project manifest or to Build Automation and stops a running debug app first. \
         Unsaved changes made in the IDE to whatever is reloaded are discarded, and a \
         running debug session ends. Returns \
         what was reloaded. Not needed on 2026r3.x, where Xojo reloads edited files itself; \
         outside Agentic Mode use revert_project. agentic_run's reload argument does the \
         same thing just before compiling. Fails while an earlier IDE request is still \
         unanswered, since Xojo's agent server refuses commands until then."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "items",
                param_type: ParamType::String,
                description: "Comma-separated project item names or file names ('Window1, \
                          Module1.xojo_code'). Omit, or pass '*', to reload the whole project.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "project_dir",
                param_type: ParamType::String,
                description: "Absolute path of the folder containing the .xojo_project. Omit to \
                          use the project open in the IDE, which needs the IDE socket.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        if let Some(refusal) = refuse_while_unanswered(ctx, "reloaded") {
            return refusal;
        }
        let dir = match resolve_project_dir(args, ctx) {
            Ok(d) => d,
            Err(r) => return r,
        };
        let what = parse_reload(arg_str(args, "items", ""));
        match agent_reload(agent_port(&dir), &dir, &what, &debug_app_pids) {
            Ok(done) => ToolResult::success(done),
            Err(AgentError::Failed(why)) => ToolResult::failure(why),
            Err(AgentError::Unreachable(why)) => ToolResult::failure(format!(
                "Nothing reloaded: Xojo's agent server did not answer ({why}). It exists \
                 from Xojo 2026r4 and may be stopped or on another port in Xojo's settings. On \
                 2026r3.x Agentic Mode reloads edited files by itself; outside Agentic Mode \
                 use revert_project."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "xmcp-agentic-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Stand in for Xojo: take the trigger after `delay`, then run `then`.
    fn fake_ide(dir: &Path, delay: Duration, then: impl FnOnce(&Path) + Send + 'static) {
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            std::fs::remove_file(dir.join(RUN_TRIGGER)).unwrap();
            then(&dir);
        });
    }

    fn no_pids(_: &Path) -> Option<HashSet<u32>> {
        Some(HashSet::new())
    }

    #[test]
    fn saved_flag_is_read_from_the_manifest() {
        assert!(agentic_mode_saved(
            "Type=Desktop\nAgenticMode=True\nMDI=0\n"
        ));
        assert!(!agentic_mode_saved("Type=Desktop\nAgenticMode=False\n"));
        assert!(!agentic_mode_saved("Type=Desktop\nMDI=0\n"));
    }

    #[test]
    fn errors_are_counted_and_passed_through_whole() {
        let raw = "Window1.Opening, line 1: Type mismatch error.  Expected Integer, but got TextLiteral: Dim x As Integer = \"a\"\n\
                   Window1.Opening, line 2: This item does not exist: UndefinedThing";
        let msg = format_compile_errors(raw);
        assert!(msg.starts_with("Compile failed with 2 errors:\n"));
        assert!(
            msg.contains("  Window1.Opening, line 2: This item does not exist: UndefinedThing\n")
        );
        assert!(
            format_compile_errors("A, line 1: x").starts_with("Compile failed with 1 error:\n")
        );
    }

    #[test]
    fn compile_errors_are_returned() {
        let dir = scratch_dir();
        fake_ide(&dir, Duration::from_millis(300), |d| {
            std::fs::write(d.join(COMPILE_ERRORS), "App.Foo, line 1: bad").unwrap();
        });
        let out = file_run(
            &dir,
            Duration::from_secs(2),
            Duration::from_secs(5),
            &no_pids,
        )
        .unwrap();
        assert_eq!(out, RunOutcome::Errors("App.Foo, line 1: bad".into()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_stale_error_file_is_not_mistaken_for_this_run() {
        let dir = scratch_dir();
        std::fs::write(dir.join(COMPILE_ERRORS), "Old.Thing, line 9: stale").unwrap();
        fake_ide(&dir, Duration::from_millis(200), |_| {});
        let out = file_run(
            &dir,
            Duration::from_secs(2),
            Duration::from_secs(1),
            &no_pids,
        )
        .unwrap();
        assert_eq!(out, RunOutcome::Quiet);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unanswered_trigger_is_taken_back() {
        let dir = scratch_dir();
        let out = file_run(
            &dir,
            Duration::from_millis(300),
            Duration::from_secs(1),
            &no_pids,
        )
        .unwrap();
        assert_eq!(out, RunOutcome::NotPickedUp);
        assert!(!dir.join(RUN_TRIGGER).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_a_new_debug_app_counts_as_a_launch() {
        // An app already running before the trigger -- the restart case -- must
        // not end the wait; the PID that replaces it must.
        let dir = scratch_dir();
        let started = Instant::now();
        let pids = move |_: &Path| -> Option<HashSet<u32>> {
            if started.elapsed() < Duration::from_millis(800) {
                Some(HashSet::from([100]))
            } else {
                Some(HashSet::from([200]))
            }
        };
        fake_ide(&dir, Duration::from_millis(200), |_| {});
        let out = file_run(&dir, Duration::from_secs(2), Duration::from_secs(5), &pids).unwrap();
        assert_eq!(out, RunOutcome::Launched);
        assert!(started.elapsed() >= Duration::from_millis(800));
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- the 2026r4 agent server -------------------------------------------

    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    type Handler = dyn Fn(&str, &Value) -> (u16, Value) + Send + 'static;

    /// Stand in for Xojo's agent server: answer `requests` POSTs with what
    /// `handler` makes of the command name and body, and record the commands.
    fn fake_server(requests: usize, handler: Box<Handler>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for _ in 0..requests {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let command = request_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|p| p.strip_prefix("/xojo/"))
                    .unwrap_or("")
                    .to_string();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                log.lock().unwrap().push(command.clone());
                let (status, reply) = handler(&command, &body);
                let reply = reply.to_string();
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
        });
        (port, seen)
    }

    fn ok() -> (u16, Value) {
        (200, json!({ "ok": true, "message": "" }))
    }

    /// The report measured on 2026r4 for one error and one warning.
    const REPORT: &str = r#"{"errorCount":1,"warningCount":1,"errors":[{"type":"Error","location":"Module1.Created, line 1","line":1,"message":"This item does not exist","code":"Return undefinedThing","matchStart":7,"matchLength":14,"match":"undefinedThing"}],"warnings":[{"type":"Warning","location":"Module1.Created, line 2","line":2,"message":"unused is an unused local variable","code":"Dim unused As Integer","matchStart":-1,"matchLength":0,"match":""}]}"#;

    #[test]
    fn the_json_report_reads_like_the_old_error_lines() {
        let (errors, warnings) = parse_compile_report(REPORT).unwrap();
        assert_eq!(
            errors,
            ["Module1.Created, line 1: This item does not exist: Return undefinedThing"]
        );
        assert_eq!(
            warnings,
            ["Module1.Created, line 2: unused is an unused local variable: Dim unused As Integer"]
        );
        let msg = compile_failure(&errors, &warnings);
        assert!(msg.starts_with("Compile failed with 1 error:\n"), "{msg}");
        assert!(
            msg.contains("1 warning:\n  Module1.Created, line 2"),
            "{msg}"
        );
        assert!(parse_compile_report("{\"errorCount\":").is_err());
    }

    #[test]
    fn reload_takes_names_files_and_the_whole_project() {
        assert_eq!(
            parse_reload("Window1, /p/My App/Module1.xojo_code,\nWindow1.xojo_window"),
            Reload::Items(vec!["Window1".into(), "Module1".into()])
        );
        // A dot that is not a Xojo file extension belongs to the name.
        assert_eq!(
            parse_reload("Folder.Item"),
            Reload::Items(vec!["Folder.Item".into()])
        );
        assert_eq!(parse_reload(""), Reload::Project);
        assert_eq!(parse_reload("App, *"), Reload::Project);
    }

    #[test]
    fn the_port_comes_from_the_project_folder_or_the_default() {
        let dir = scratch_dir();
        assert_eq!(agent_port(&dir), DEFAULT_PORT);
        std::fs::write(
            dir.join(SERVER_INFO),
            r#"{"port":15000,"baseURL":"http://elsewhere.example:15000/xojo","xojoVersion":"2026.04"}"#,
        )
        .unwrap();
        assert_eq!(agent_port(&dir), 15000);
        std::fs::write(dir.join(SERVER_INFO), r#"{"port":700000}"#).unwrap();
        assert_eq!(agent_port(&dir), DEFAULT_PORT);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_failed_run_returns_the_servers_report() {
        let dir = scratch_dir();
        // A leftover that must not be read as this run's result.
        std::fs::write(dir.join(COMPILE_REPORT), r#"{"errorCount":0,"errors":[]}"#).unwrap();
        let folder = dir.clone();
        let (port, seen) = fake_server(
            1,
            Box::new(move |_, body| {
                assert_eq!(body["projectPath"], folder.display().to_string());
                std::fs::write(folder.join(COMPILE_REPORT), REPORT).unwrap();
                ok()
            }),
        );
        let out = server_run(&dir, port, false, Duration::from_secs(5), &no_pids).unwrap();
        let ServerOutcome::Errors(msg) = out else {
            panic!("expected errors, got {out:?}");
        };
        assert!(msg.contains("Return undefinedThing"), "{msg}");
        assert_eq!(*seen.lock().unwrap(), ["RunProject"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_clean_compile_only_check_returns_its_warnings() {
        let dir = scratch_dir();
        let folder = dir.clone();
        let (port, seen) = fake_server(
            1,
            Box::new(move |_, _| {
                std::fs::write(
                    folder.join(COMPILE_REPORT),
                    r#"{"errorCount":0,"warningCount":1,"errors":[],"warnings":[{"location":"App.Probe, line 3","message":"x is unused","code":"Dim x As Integer"}]}"#,
                )
                .unwrap();
                ok()
            }),
        );
        let out = server_run(&dir, port, true, Duration::from_secs(5), &no_pids).unwrap();
        assert_eq!(
            out,
            ServerOutcome::Clean(vec![
                "App.Probe, line 3: x is unused: Dim x As Integer".into()
            ])
        );
        assert_eq!(*seen.lock().unwrap(), ["CompileProject"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_debug_app_is_a_launch_and_a_stack_file_is_a_stop() {
        let dir = scratch_dir();
        let (port, _) = fake_server(1, Box::new(|_, _| ok()));
        let started = Instant::now();
        let pids = move |_: &Path| -> Option<HashSet<u32>> {
            if started.elapsed() < Duration::from_millis(400) {
                Some(HashSet::new())
            } else {
                Some(HashSet::from([200]))
            }
        };
        let out = server_run(&dir, port, false, Duration::from_secs(8), &pids).unwrap();
        assert_eq!(out, ServerOutcome::Launched);

        // An old stack file is cleared; one written by this run is reported.
        std::fs::write(dir.join(STACK), "old").unwrap();
        let folder = dir.clone();
        let (port, _) = fake_server(
            1,
            Box::new(move |_, _| {
                assert!(!folder.join(STACK).exists(), "stale stack file survived");
                std::fs::write(folder.join(STACK), r#"{"stoppedBy":"exception"}"#).unwrap();
                ok()
            }),
        );
        let out = server_run(&dir, port, false, Duration::from_secs(5), &no_pids).unwrap();
        assert_eq!(
            out,
            ServerOutcome::Stopped(r#"{"stoppedBy":"exception"}"#.into())
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn items_are_reloaded_one_command_each() {
        let dir = scratch_dir();
        let (port, seen) = fake_server(
            2,
            Box::new(|command, body| {
                assert_eq!(command, "ReloadProjectItem");
                assert!(body["itemName"].is_string());
                ok()
            }),
        );
        let what = Reload::Items(vec!["Window1".into(), "Module1".into()]);
        let done = agent_reload(port, &dir, &what, &no_pids).unwrap();
        assert_eq!(done, "Reloaded from disk: Window1, Module1.");
        assert_eq!(seen.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_whole_project_reload_stops_a_running_app_first() {
        let dir = scratch_dir();
        let (port, seen) = fake_server(2, Box::new(|_, _| ok()));
        let running = |_: &Path| Some(HashSet::from([7]));
        let done = agent_reload(port, &dir, &Reload::Project, &running).unwrap();
        assert!(done.starts_with("Stopped the running app"), "{done}");
        assert_eq!(*seen.lock().unwrap(), ["StopApp", "ReloadProject"]);

        let (port, seen) = fake_server(1, Box::new(|_, _| ok()));
        agent_reload(port, &dir, &Reload::Project, &no_pids).unwrap();
        assert_eq!(*seen.lock().unwrap(), ["ReloadProject"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_busy_server_is_a_failure_not_a_missing_one() {
        let dir = scratch_dir();
        let (port, _) = fake_server(
            1,
            Box::new(|_, _| {
                (
                    503,
                    json!({ "ok": false, "error": "The IDE is currently using IDE Communicator. The Agent Server cannot be used until it disconnects. Try again in 120 seconds.", "retryAfterSeconds": 120 }),
                )
            }),
        );
        let err = server_run(&dir, port, false, Duration::from_secs(1), &no_pids).unwrap_err();
        let AgentError::Failed(msg) = err else {
            panic!("expected a refusal, got {err:?}");
        };
        assert!(msg.contains("refused RunProject"), "{msg}");
        assert!(msg.contains("IDE Communicator"), "{msg}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn no_server_and_a_stranger_on_the_port_are_both_unreachable() {
        let dir = scratch_dir();
        // A port nothing listens on: bound, then released.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = agent_post(free, "RunProject", &dir, json!({})).unwrap_err();
        assert!(matches!(err, AgentError::Unreachable(_)), "{err:?}");

        // Something else on the port, answering in its own way.
        let (port, _) = fake_server(1, Box::new(|_, _| (200, json!({ "hello": "world" }))));
        let err = agent_post(port, "RunProject", &dir, json!({})).unwrap_err();
        assert!(matches!(err, AgentError::Unreachable(_)), "{err:?}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
