//! `render-link mcp`: Model Context Protocol server over stdio exposing the
//! compute pool tools (`pool_*`) to coding agents (Claude Code, Codex, T3 Code).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::pool::{self, membership};
use crate::util::Route;

pub const NAME: &str = "render-link";

const STATELESS_VERSION: &str = "2026-07-28";
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const PROTOCOL_VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

const INSTRUCTIONS: &str = "Render Link schedules heavy commands (renders, bakes, Unreal, encodes, \
builds, test runs, sweeps) across your computers behind shared CPU/GPU locks and a RAM/VRAM load \
guard, using built-in Tailscale discovery and OpenSSH transport. \
Use `pool_workloads` for job kinds, CPU/GPU estimates and examples. Pin model jobs to a prepared target. \
Call `pool_status` first for a one-shot overview of machines, RAM, GPU/VRAM, locks, shared mount, \
active jobs, and recent pool joins. Use `pool_joins` with `after` set to `join_cursor` and a positive `timeout_seconds` to wait for new participants. \
A join does not grant access or guarantee capacity. Check `pool_status` before scheduling. \
For anything longer than ~20 s: `pool_submit` with `out` set to a local folder, then run the \
returned `wait_command` (`rl wait <run_id> --json`) as a background shell command. \
It ends when the job does, which notifies the agent, and prints absolute result paths plus ready \
Markdown image tags. `pool_wait` does the same in calls of at most 540 s; `pool_jobs` shows every \
job with its owner; `pool_logs` and `pool_cancel` take the `run_id`. Give jobs a `timeout_seconds`, \
and pass `owner` (your thread's title) so other agents can tell whose job it is; never cancel a job \
that is not yours. \
Rendering, baking and Unreal jobs sent to `auto` wait for a remote worker and never run on a \
low-memory local machine; pick `local` explicitly to override. \
Single Blender jobs may be delegated through `pool_run` / `pool_submit`, but Blender jobs cannot \
be pooled or fanned out across machines with `pool_map` or pipeline `map` stages.";

type Out = Arc<Mutex<std::io::Stdout>>;
type Running = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

pub fn main() -> Result<()> {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let mut runtime: Option<tokio::runtime::Runtime> = None;
    let running = Running::default();
    let notices = Arc::new(AtomicBool::new(true));
    let mut awaiting_initialized = false;
    let mut listener: Option<tokio::task::JoinHandle<()>> = None;
    log::debug!("Render Link MCP server ready on stdin and stdout");
    for line in std::io::stdin().lock().lines() {
        let line = line.context("could not read from the MCP client")?;
        if line.trim().is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Value>(&line) {
            Ok(message) => message,
            Err(e) => {
                send(
                    &out,
                    &failure(Value::Null, PARSE_ERROR, format!("invalid JSON: {e}")),
                );
                continue;
            }
        };
        let method = message.get("method").and_then(Value::as_str);
        let initialized = awaiting_initialized
            && method == Some("notifications/initialized")
            && message.get("id").is_none();
        if method == Some("notifications/cancelled") {
            let id = message["params"]["requestId"].to_string();
            if let Some(cancel) = lock(&running).remove(&id) {
                let _ = cancel.send(());
            }
        } else if initialized || method == Some("tools/call") {
            let rt = match runtime.as_ref() {
                Some(rt) => rt,
                None => {
                    let rt = runtime.insert(mcp_runtime()?);
                    rt.spawn(membership::monitor());
                    rt
                }
            };
            if initialized {
                awaiting_initialized = false;
                let cursor = membership::changes(None).ok().map(|c| c.cursor);
                listener = Some(rt.spawn(join_notices(out.clone(), notices.clone(), cursor)));
                continue;
            }
            let (out, running) = (out.clone(), running.clone());
            let id = message["id"].to_string();
            let (cancel, cancelled) = oneshot::channel();
            lock(&running).insert(id.clone(), cancel);
            rt.spawn(async move {
                answer(message, cancelled, &out).await;
                lock(&running).remove(&id);
            });
        } else if let Some(reply) = handle_sync(&message) {
            if reply.get("result").is_some() {
                match method {
                    Some("initialize") => {
                        if let Some(task) = listener.take() {
                            task.abort();
                        }
                        notices.store(true, Ordering::Relaxed);
                        awaiting_initialized = true;
                    }
                    Some("logging/setLevel") => {
                        notices.store(
                            matches!(
                                message["params"]["level"].as_str(),
                                Some("debug" | "info" | "notice")
                            ),
                            Ordering::Relaxed,
                        );
                    }
                    _ => {}
                }
            }
            send(&out, &reply);
        }
    }
    for (_, cancel) in lock(&running).drain() {
        let _ = cancel.send(());
    }
    if let Some(rt) = runtime {
        rt.shutdown_timeout(Duration::from_millis(200));
    }
    Ok(())
}

async fn join_notices(out: Out, notices: Arc<AtomicBool>, mut cursor: Option<u64>) {
    let mut last_stamp = membership::journal_stamp();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let stamp = membership::journal_stamp();
        if cursor.is_some() && stamp == last_stamp {
            continue;
        }
        last_stamp = stamp;
        let Ok(changes) = membership::changes(cursor) else {
            continue;
        };
        if cursor.is_some() && notices.load(Ordering::Relaxed) {
            for join in changes.joins {
                send(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/message",
                        "params": {
                            "level": "notice", "logger": "render-link.pool",
                            "data": { "event": "pool_joined", "message": join.message(), "join": join }
                        }
                    }),
                );
            }
        }
        cursor = Some(changes.cursor);
    }
}

fn mcp_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(8)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

async fn answer(message: Value, cancelled: oneshot::Receiver<()>, out: &Out) {
    let reply = tokio::select! {
        reply = handle(message) => reply,
        Ok(()) = cancelled => return,
    };
    if let Some(reply) = reply {
        send(out, &reply);
    }
}

fn send(out: &Out, message: &Value) {
    let mut out = lock(out);
    let written = serde_json::to_writer(&mut *out, message)
        .map_err(std::io::Error::from)
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
    if let Err(e) = written {
        log::warn!("could not answer the MCP client: {e}");
    }
}

enum ParsedMessage<'a> {
    Reply(Option<Value>),
    Call {
        id: Value,
        params: &'a Value,
        stateless: bool,
    },
}

fn parse_message(message: &Value) -> ParsedMessage<'_> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return ParsedMessage::Reply(
            message
                .get("id")
                .is_none()
                .then(|| failure(Value::Null, INVALID_REQUEST, "expected a JSON-RPC request")),
        );
    };
    let Some(id) = message.get("id").cloned() else {
        return ParsedMessage::Reply(None);
    };
    let params = &message["params"];
    let meta = &params["_meta"];
    let stateless = match meta.get(PROTOCOL_VERSION_META).map(Value::as_str) {
        Some(Some(STATELESS_VERSION)) if meta[CLIENT_CAPABILITIES_META].is_object() => true,
        Some(Some(STATELESS_VERSION)) => {
            return ParsedMessage::Reply(Some(failure(
                id,
                INVALID_PARAMS,
                "clientCapabilities must be an object",
            )));
        }
        Some(Some(version)) if !LEGACY_VERSIONS.contains(&version) => {
            let mut reply = failure(
                id,
                UNSUPPORTED_PROTOCOL_VERSION,
                "Unsupported protocol version",
            );
            reply["error"]["data"] =
                json!({ "supported": supported_versions(), "requested": version });
            return ParsedMessage::Reply(Some(reply));
        }
        Some(None) => {
            return ParsedMessage::Reply(Some(failure(
                id,
                INVALID_PARAMS,
                "protocolVersion must be a string",
            )));
        }
        _ => method == "server/discover",
    };
    if method == "tools/call" {
        return ParsedMessage::Call {
            id,
            params,
            stateless,
        };
    }
    let result = match method {
        "server/discover" => Ok(json!({
            "supportedVersions": supported_versions(),
            "capabilities": { "tools": {} },
            "instructions": INSTRUCTIONS,
        })),
        "initialize" if !stateless => Ok(initialize(params)),
        "logging/setLevel" if !stateless => match params["level"].as_str() {
            Some(
                "debug" | "info" | "notice" | "warning" | "error" | "critical" | "alert"
                | "emergency",
            ) => Ok(json!({})),
            _ => Err((INVALID_PARAMS, "invalid logging level".to_string())),
        },
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "resources/list" => Ok(json!({ "resources": [] })),
        "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
        _ => Err((METHOD_NOT_FOUND, format!("unknown method `{method}`"))),
    };
    ParsedMessage::Reply(Some(format_reply(id, method, stateless, result)))
}

fn format_reply(
    id: Value,
    method: &str,
    stateless: bool,
    result: std::result::Result<Value, (i64, String)>,
) -> Value {
    match result {
        Ok(mut result) => {
            if stateless {
                result["resultType"] = "complete".into();
                result["_meta"][SERVER_INFO_META] = server_info();
                if matches!(method, "server/discover" | "tools/list") {
                    result["ttlMs"] = 0.into();
                    result["cacheScope"] = "private".into();
                }
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        Err((code, why)) => failure(id, code, why),
    }
}

fn handle_sync(message: &Value) -> Option<Value> {
    match parse_message(message) {
        ParsedMessage::Reply(reply) => reply,
        ParsedMessage::Call { id, .. } => Some(failure(
            id,
            INVALID_REQUEST,
            "tools/call must be dispatched asynchronously",
        )),
    }
}

async fn handle(message: Value) -> Option<Value> {
    match parse_message(&message) {
        ParsedMessage::Reply(reply) => reply,
        ParsedMessage::Call {
            id,
            params,
            stateless,
        } => {
            let result = call(params).await;
            Some(format_reply(id, "tools/call", stateless, result))
        }
    }
}

fn supported_versions() -> Vec<&'static str> {
    let mut versions = vec![STATELESS_VERSION];
    versions.extend_from_slice(LEGACY_VERSIONS);
    versions
}

fn server_info() -> Value {
    json!({
        "name": NAME,
        "title": "Render Link",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .filter(|v| LEGACY_VERSIONS.contains(v))
        .unwrap_or(LEGACY_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {}, "logging": {} },
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

fn failure(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

fn via_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["auto", "lan", "tailscale"],
        "default": "auto",
        "description": "Network route: auto (prefer direct LAN, fall back to Tailscale), lan, or tailscale.",
    })
}

fn tools() -> Value {
    let mut list = vec![
        json!({
            "name": "pool_workloads",
            "title": "List delegatable workloads",
            "description": "List job kinds and default reservations in MiB. The host needs the executable, model and project data.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_status",
            "title": "Inspect compute pool",
            "description": "One-shot overview of this computer and all enabled compute pool peers: \
                CPU threads, free/effective/reserved RAM, GPU/VRAM, load-guard state, running/waiting \
                jobs with owner & priority, grouped non-pool heavy processes (report-only), shared \
                mount path, excluded devices, and recent pool joins with a cursor for pool_joins.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_joins",
            "title": "Check or wait for render pool joins",
            "description": "Returns the last 32 observed joins on this computer. Pass the returned cursor as after to get only newer events, optionally waiting up to timeout_seconds. A history_gap means refresh pool_status. Unconfigured peers cannot be scheduled here.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "after": { "type": "integer", "minimum": 0 },
                    "timeout_seconds": { "type": "integer", "minimum": 0, "maximum": 540, "default": 0 }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_watch",
            "title": "Wait for load-guard alert",
            "description": "Block quietly until a memory/load-guard alert occurs on any pool machine \
                (low RAM warning/action, pool job paused, unlocked heavy non-pool processes, or queue \
                backlog), or until `timeout_seconds` elapses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 540, "default": 120 },
                },
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_run",
            "title": "Run command on compute pool",
            "description": "Run a command synchronously on the best available machine (`auto`, `local`, \
                or a peer name) with optional workspace sync (`sync_in`, `exclude`, `sync_delete`, `out`, \
                `shared_dir`) and lock-lane routing. For jobs longer than ~20 s, prefer `pool_submit` + `pool_wait`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "target": { "type": "string", "default": "auto" },
                    "via": via_schema(),
                    "job": { "type": "string" },
                    "sync_in": { "type": "array", "items": { "type": "string" } },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "sync_delete": { "type": "boolean", "default": false },
                    "checksum": { "type": "boolean", "default": false },
                    "out": { "type": "string" },
                    "wait_seconds": { "type": "integer", "minimum": 1, "maximum": 604800 },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 604800 },
                    "shared_dir": { "type": "string" },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "lock": { "type": "string", "enum": ["auto", "cpu", "gpu", "none"], "default": "auto" },
                    "gpu_slots": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                    "kind": { "type": "string", "description": "See pool_workloads for scheduling defaults." },
                    "py_env": { "type": "string" },
                    "py_deps": { "type": "array", "items": { "type": "string" } },
                    "dry_run": { "type": "boolean", "default": false },
                },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "pool_submit",
            "title": "Submit detached async compute job",
            "description": "Stage inputs and launch a detached background job on `auto`, `local`, or a \
                pool peer (returns immediately with a `run_id`). Check progress with `pool_jobs` / `pool_logs`, \
                collect outputs with `pool_wait`, or stop with `pool_cancel`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "target": { "type": "string", "default": "auto" },
                    "via": via_schema(),
                    "job": { "type": "string" },
                    "sync_in": { "type": "array", "items": { "type": "string" } },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "sync_delete": { "type": "boolean", "default": false },
                    "checksum": { "type": "boolean", "default": false },
                    "out": { "type": "string" },
                    "wait_seconds": { "type": "integer", "minimum": 1, "maximum": 604800 },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 604800 },
                    "shared_dir": { "type": "string" },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "lock": { "type": "string", "enum": ["auto", "cpu", "gpu", "none"], "default": "auto" },
                    "gpu_slots": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                    "kind": { "type": "string", "description": "See pool_workloads for scheduling defaults." },
                    "py_env": { "type": "string" },
                    "py_deps": { "type": "array", "items": { "type": "string" } },
                },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "pool_jobs",
            "title": "List detached pool jobs",
            "description": "List active and recent detached pool jobs across this computer and online pool peers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 },
                },
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_logs",
            "title": "Read detached pool job logs",
            "description": "Read the latest bounded log lines for a detached pool job by `run_id`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "minLength": 1 },
                    "target": { "type": "string" },
                    "tail": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 80 },
                },
                "required": ["run_id"],
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_wait",
            "title": "Wait for detached pool job",
            "description": "Wait up to `timeout_seconds` (at most 540) for a detached `run_id` to finish and pull `{out}`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "minLength": 1 },
                    "target": { "type": "string" },
                    "out": { "type": "string" },
                    "via": via_schema(),
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 540, "default": 120 },
                    "poll_ms": { "type": "integer", "minimum": 200, "maximum": 10000, "default": 2000 },
                },
                "required": ["run_id"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_cancel",
            "title": "Cancel detached pool job",
            "description": "Cancel a running, waiting, or queued pool job by `run_id` (or unique `job` name).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "minLength": 1 },
                },
                "required": ["target"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_map",
            "title": "Parallel work-stealing map across machines",
            "description": "Fan out a non-Blender command template over items, a file, a glob, or a numeric range across enabled pool machines.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "target": { "type": "string", "default": "auto", "description": "Pin all chunks to local or one worker, overriding split." },
                    "items": { "type": "array", "items": { "type": "string" } },
                    "items_file": { "type": "string" },
                    "glob": { "type": "string" },
                    "range": { "type": "string" },
                    "chunk_size": { "type": "integer", "minimum": 1, "default": 1 },
                    "split": { "type": "boolean", "default": true },
                    "room_workers": { "type": "integer", "minimum": 1, "maximum": 4, "default": 2 },
                    "gpu_slots": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                    "lock": { "type": "string", "enum": ["auto", "cpu", "gpu", "none"], "default": "auto" },
                    "via": via_schema(),
                    "job": { "type": "string" },
                    "sync_in": { "type": "array", "items": { "type": "string" } },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "sync_delete": { "type": "boolean", "default": false },
                    "checksum": { "type": "boolean", "default": false },
                    "wait_seconds": { "type": "integer", "minimum": 1, "maximum": 604800, "default": 300 },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 604800 },
                    "out": { "type": "string" },
                    "shared_dir": { "type": "string" },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "kind": { "type": "string", "description": "See pool_workloads for scheduling defaults." },
                    "py_env": { "type": "string" },
                    "py_deps": { "type": "array", "items": { "type": "string" } },
                    "retries": { "type": "integer", "minimum": 0, "maximum": 5, "default": 0 },
                    "fail_fast": { "type": "boolean", "default": false },
                    "dry_run": { "type": "boolean", "default": false },
                },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "pool_pipeline",
            "title": "Run parallel DAG pipeline across machines",
            "description": "Execute a multi-stage parallel DAG pipeline across enabled pool machines.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pipeline": { "type": "object" },
                    "via": via_schema(),
                    "dry_run": { "type": "boolean", "default": false },
                },
                "required": ["pipeline"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
    ];
    let resource_fields = json!({
        "reserve_ram_mib": { "type": "integer", "minimum": 0 },
        "reserve_vram_mib": { "type": "integer", "minimum": 0 },
        "memory_limit_mib": { "type": "integer", "minimum": 0 },
        "priority": { "type": "integer", "minimum": 0, "maximum": 100 },
        "owner": { "type": "string" },
        "whole_gpu": { "type": "boolean", "default": false },
    });
    for tool in &mut list {
        if matches!(
            tool["name"].as_str(),
            Some("pool_run" | "pool_submit" | "pool_map")
        ) {
            for (name, schema) in resource_fields.as_object().unwrap() {
                tool["inputSchema"]["properties"][name] = schema.clone();
            }
        }
        tool["inputSchema"]["additionalProperties"] = false.into();
    }
    Value::Array(list)
}

async fn call(params: &Value) -> std::result::Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "tools/call needs a tool name".to_string()))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(args) => args.clone(),
    };
    let outcome = match name {
        "pool_workloads" => {
            with(args, |_: NoArgs| async {
                Reply::json(
                    &json!({
                        "workloads": pool::workloads::PROFILES,
                        "simple_limits": pool::workloads::SimpleJobLimits::DEFAULT,
                    }),
                    false,
                )
            })
            .await
        }
        "pool_status" => with(args, pool_status_tool).await,
        "pool_joins" => with(args, pool_joins_tool).await,
        "pool_watch" => with(args, pool_watch_tool).await,
        "pool_run" => with(args, pool_run_tool).await,
        "pool_submit" => with(args, pool_submit_tool).await,
        "pool_jobs" => with(args, pool_jobs_tool).await,
        "pool_logs" => with(args, pool_logs_tool).await,
        "pool_wait" => with(args, pool_wait_tool).await,
        "pool_cancel" => with(args, pool_cancel_tool).await,
        "pool_map" => with(args, pool_map_tool).await,
        "pool_pipeline" => with(args, pool_pipeline_tool).await,
        _ => return Err((INVALID_PARAMS, format!("unknown tool `{name}`"))),
    };
    let (text, failed) = match outcome {
        Ok(Reply { text, failed }) => (text, failed),
        Err(e) => (format!("{e:#}"), true),
    };
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "isError": failed,
    }))
}

struct Reply {
    text: String,
    failed: bool,
}

impl Reply {
    fn json<T: serde::Serialize>(value: &T, failed: bool) -> Result<Self> {
        Ok(Self {
            text: serde_json::to_string_pretty(value)?,
            failed,
        })
    }
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("invalid tool arguments")
}

async fn with<T, F, Fut>(args: Value, f: F) -> Result<Reply>
where
    T: serde::de::DeserializeOwned,
    F: FnOnce(T) -> Fut,
    Fut: std::future::Future<Output = Result<Reply>>,
{
    f(parse(args)?).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolRunToolArgs {
    command: Vec<String>,
    target: Option<String>,
    via: Option<String>,
    job: Option<String>,
    #[serde(default)]
    sync_in: Vec<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    sync_delete: bool,
    #[serde(default)]
    checksum: bool,
    wait_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    out: Option<PathBuf>,
    shared_dir: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    lock: Option<String>,
    gpu_slots: Option<u8>,
    kind: Option<String>,
    py_env: Option<String>,
    #[serde(default)]
    py_deps: Vec<String>,
    reserve_ram_mib: Option<u64>,
    reserve_vram_mib: Option<u64>,
    memory_limit_mib: Option<u64>,
    priority: Option<u8>,
    owner: Option<String>,
    #[serde(default)]
    whole_gpu: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolSubmitToolArgs {
    command: Vec<String>,
    target: Option<String>,
    via: Option<String>,
    job: Option<String>,
    #[serde(default)]
    sync_in: Vec<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    sync_delete: bool,
    #[serde(default)]
    checksum: bool,
    wait_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    out: Option<PathBuf>,
    shared_dir: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    lock: Option<String>,
    gpu_slots: Option<u8>,
    kind: Option<String>,
    py_env: Option<String>,
    #[serde(default)]
    py_deps: Vec<String>,
    reserve_ram_mib: Option<u64>,
    reserve_vram_mib: Option<u64>,
    memory_limit_mib: Option<u64>,
    priority: Option<u8>,
    owner: Option<String>,
    #[serde(default)]
    whole_gpu: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolWatchToolArgs {
    timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolJobsToolArgs {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolLogsToolArgs {
    run_id: String,
    target: Option<String>,
    tail: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolWaitToolArgs {
    run_id: String,
    target: Option<String>,
    out: Option<PathBuf>,
    via: Option<String>,
    timeout_seconds: Option<u64>,
    poll_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolCancelToolArgs {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolMapToolArgs {
    target: Option<String>,
    reserve_ram_mib: Option<u64>,
    reserve_vram_mib: Option<u64>,
    memory_limit_mib: Option<u64>,
    priority: Option<u8>,
    owner: Option<String>,
    #[serde(default)]
    whole_gpu: bool,
    command: Vec<String>,
    #[serde(default)]
    items: Vec<String>,
    items_file: Option<String>,
    glob: Option<String>,
    range: Option<String>,
    chunk_size: Option<usize>,
    split: Option<bool>,
    room_workers: Option<usize>,
    gpu_slots: Option<u8>,
    lock: Option<String>,
    via: Option<String>,
    job: Option<String>,
    #[serde(default)]
    sync_in: Vec<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    sync_delete: bool,
    #[serde(default)]
    checksum: bool,
    wait_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    out: Option<PathBuf>,
    shared_dir: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    kind: Option<String>,
    py_env: Option<String>,
    #[serde(default)]
    py_deps: Vec<String>,
    #[serde(default)]
    retries: u32,
    #[serde(default)]
    fail_fast: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolPipelineToolArgs {
    pipeline: Value,
    via: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn pool_status_tool(_args: NoArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let status = pool::gather_status(&cfg).await;
    if let Err(e) = membership::record_workers(&status) {
        log::warn!("Could not record worker participation: {e:#}");
    }
    let mut result = serde_json::to_value(status)?;
    if let Ok(mut changes) = membership::changes(None) {
        changes.joins = changes.joins.into_iter().rev().take(3).collect();
        result["recent_joins"] = json!(changes.joins);
        result["join_cursor"] = json!(changes.cursor);
    }
    Reply::json(&result, false)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolJoinsToolArgs {
    after: Option<u64>,
    #[serde(default)]
    timeout_seconds: u64,
}

async fn pool_joins_tool(args: PoolJoinsToolArgs) -> Result<Reply> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.timeout_seconds.min(540));
    loop {
        let changes = membership::changes(args.after)?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if changes.history_gap || !changes.joins.is_empty() || remaining.is_zero() {
            return Reply::json(&changes, false);
        }
        tokio::time::sleep(remaining.min(Duration::from_secs(1))).await;
    }
}

async fn pool_watch_tool(args: PoolWatchToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let timeout = Duration::from_secs(args.timeout_seconds.unwrap_or(120).clamp(1, 540));
    let alert = pool::guard::watch_alerts(&cfg, timeout).await;
    Reply::json(&alert, false)
}

async fn pool_run_tool(args: PoolRunToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let lock = match args.lock.as_deref() {
        Some(v) => pool::LockMode::parse(v)?,
        None => pool::LockMode::Auto,
    };
    let opts = pool::exec::RunOptions {
        target: args.target.unwrap_or_else(|| "auto".to_owned()),
        via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.exclude,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env: args.env,
        lock,
        gpu_slots: args.gpu_slots.unwrap_or(1),
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        wait_secs: args
            .wait_seconds
            .unwrap_or(pool::exec::RUN_WAIT_SECS)
            .clamp(1, 604_800),
        timeout_secs: args.timeout_seconds,
        local_min_free_mib: cfg.local_min_free_mib,
        reserve_ram_mib: args.reserve_ram_mib,
        reserve_vram_mib: args.reserve_vram_mib,
        memory_limit_mib: args.memory_limit_mib,
        priority: args.priority,
        owner: args.owner,
        whole_gpu: args.whole_gpu,
        keep_remote: false,
        dry_run: args.dry_run,
        capture_output: true,
        command: args.command,
    };
    let rep = pool::exec::run_single(&cfg, opts).await?;
    Reply::json(&rep, rep.exit_code != 0)
}

async fn pool_submit_tool(args: PoolSubmitToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let lock = match args.lock.as_deref() {
        Some(v) => pool::LockMode::parse(v)?,
        None => pool::LockMode::Auto,
    };
    let opts = pool::exec::RunOptions {
        target: args.target.unwrap_or_else(|| "auto".to_owned()),
        via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.exclude,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env: args.env,
        lock,
        gpu_slots: args.gpu_slots.unwrap_or(1),
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        wait_secs: args
            .wait_seconds
            .unwrap_or(pool::exec::SUBMIT_WAIT_SECS)
            .clamp(1, 604_800),
        timeout_secs: args.timeout_seconds,
        local_min_free_mib: cfg.local_min_free_mib,
        reserve_ram_mib: args.reserve_ram_mib,
        reserve_vram_mib: args.reserve_vram_mib,
        memory_limit_mib: args.memory_limit_mib,
        priority: args.priority,
        owner: args.owner,
        whole_gpu: args.whole_gpu,
        keep_remote: true,
        dry_run: false,
        capture_output: true,
        command: args.command,
    };
    let rep = pool::jobs::submit(&cfg, opts).await?;
    Reply::json(&rep, false)
}

async fn pool_jobs_tool(args: PoolJobsToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let rep = pool::jobs::list_jobs(&cfg, args.limit.unwrap_or(20)).await?;
    Reply::json(&rep, false)
}

async fn pool_logs_tool(args: PoolLogsToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let rep = pool::jobs::job_logs(
        &cfg,
        &args.run_id,
        args.target.as_deref(),
        args.tail.unwrap_or(80).clamp(1, 1000),
    )
    .await?;
    Reply::json(&rep, false)
}

async fn pool_wait_tool(args: PoolWaitToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let timeout = args.timeout_seconds.unwrap_or(120).clamp(1, 540);
    let poll_ms = args.poll_ms.unwrap_or(2000).clamp(200, 10_000);
    let rep = pool::jobs::wait_job(
        &cfg,
        &args.run_id,
        args.target.as_deref(),
        args.out.as_deref(),
        via,
        timeout,
        poll_ms,
    )
    .await?;
    let failed = !rep.timed_out && rep.exit_code != Some(0);
    Reply::json(&rep, failed)
}

async fn pool_cancel_tool(args: PoolCancelToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let rep = pool::jobs::cancel_job(&cfg, &args.target).await?;
    Reply::json(&rep, rep.canceled.is_empty() || rep.ambiguous)
}

async fn pool_map_tool(args: PoolMapToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let lock = match args.lock.as_deref() {
        Some(v) => pool::LockMode::parse(v)?,
        None => pool::LockMode::Auto,
    };
    let items = pool::exec::expand_item_list(
        &args.items,
        args.items_file.as_deref(),
        args.glob.as_deref(),
        args.range.as_deref(),
    )?;
    let opts = pool::exec::MapOptions {
        items,
        chunk_size: args.chunk_size.unwrap_or(1),
        split: args.split.unwrap_or(true),
        room_workers: args.room_workers.unwrap_or(2),
        retries: args.retries,
        fail_fast: args.fail_fast,
        run: pool::exec::RunOptions {
            target: args.target.unwrap_or_else(|| "auto".into()),
            reserve_ram_mib: args.reserve_ram_mib,
            reserve_vram_mib: args.reserve_vram_mib,
            memory_limit_mib: args.memory_limit_mib,
            priority: args.priority,
            owner: args.owner,
            whole_gpu: args.whole_gpu,
            gpu_slots: args.gpu_slots.unwrap_or(1),
            lock,
            via,
            job: args.job,
            sync_in: args.sync_in,
            files: args.files,
            excludes: args.exclude,
            sync_delete: args.sync_delete,
            checksum: args.checksum,
            out: args.out,
            shared_dir: args.shared_dir,
            cwd: args.cwd,
            env: args.env,
            kind: args.kind,
            py_env: args.py_env,
            py_deps: args.py_deps,

            wait_secs: args.wait_seconds.unwrap_or(300).clamp(1, 604_800),
            timeout_secs: args.timeout_seconds,
            local_min_free_mib: cfg.local_min_free_mib,
            keep_remote: false,
            dry_run: args.dry_run,
            capture_output: true,
            command: args.command,
        },
    };
    let rep = pool::exec::run_map(&cfg, opts).await?;
    Reply::json(&rep, !rep.ok)
}

async fn pool_pipeline_tool(args: PoolPipelineToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Some(Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?),
        None => None,
    };
    let spec: pool::dag::PipelineSpec =
        serde_json::from_value(args.pipeline).context("invalid pipeline specification")?;
    let rep = pool::dag::run_pipeline(&cfg, spec, args.dry_run, via, true).await?;
    Reply::json(&rep, !rep.ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workload_catalog_and_mapped_reservations_are_available_to_agents() {
        let result = call(&json!({"name":"pool_workloads"})).await.unwrap();
        let catalog: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            catalog["workloads"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["kind"] == "voice")
        );
        let result = call(&json!({"name":"pool_map", "arguments": {
            "target":"local", "kind":"llm", "reserve_vram_mib": 4800, "priority": 41,
            "items":["a","b"], "command":["python","script.py","{item}"], "dry_run":true
        }}))
        .await
        .unwrap();
        let report: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(report["plan"]["reserve_vram_mib"], 4800);
        assert_eq!(report["plan"]["priority"], 41);
        assert_eq!(report["plan"]["lock"], "gpu");
    }

    #[test]
    fn initialize_and_list_tools_expose_all_pool_tools() {
        let init = handle_sync(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" },
        }))
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "render-link");
        assert_eq!(init["result"]["capabilities"]["logging"], json!({}));

        let list = handle_sync(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {},
        }))
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for expected in [
            "pool_workloads",
            "pool_status",
            "pool_joins",
            "pool_watch",
            "pool_run",
            "pool_submit",
            "pool_jobs",
            "pool_logs",
            "pool_wait",
            "pool_cancel",
            "pool_map",
            "pool_pipeline",
        ] {
            assert!(names.contains(&expected), "missing MCP tool {expected}");
        }
    }
}
