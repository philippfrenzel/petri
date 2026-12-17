//! A minimal Agent Client Protocol client over a step's process handle.
//!
//! The agent is a subprocess in the scope environment speaking ACP 1
//! JSON-RPC over stdio, as Claude Code (through the `claude-code-acp`
//! adapter) and Gemini CLI (`gemini --acp`) do: `initialize`, `session/new`
//! (after `authenticate` when the agent asks for it), `session/prompt`, with
//! `session/update` notifications streaming the agent's text, thoughts, tool
//! calls, plan and context usage back, and `session/request_permission`
//! requests answered by the run's tool hooks. Written against the wire
//! protocol rather than the `agent-client-protocol` crate: the subset a turn
//! needs is small, and the transport is Petri's [`ProcessHandle`] rather
//! than a socket the crate owns.
//!
//! Every notification the agent sends is recorded on the step's progress
//! channel as the backend envelope, `kind = "acp"` ([`ENVELOPE_KIND`]), the
//! way the native backend records Pebble's events: `{ kind, node, firing,
//! attempt, scope, event }` with `event` carrying `session_id`, `seq`, the
//! `tool_call_id` when the update names one, and the update itself. A
//! permission request and the answer Petri gave it are recorded the same
//! way. When `session/new` names the model the session runs (its
//! `models.currentModelId`, or a configuration option of category `model`),
//! that is recorded once too, as `{ method: "session/new", result }` with
//! the agent's `agentInfo` and the current model and thought level, so a
//! run says which model each stage ran.
//!
//! Tool hooks map onto the two tool boundaries ACP offers. A
//! `pre_tool_use` hook runs at `session/request_permission`: a block answers
//! with the rejecting option, so the effect does not happen for that call;
//! otherwise the request is allowed, "always" when no `pre_tool_use` hook is
//! configured (nothing needs to see the next call of that kind, as Fabro's
//! client answered) and "once" when one is, so every later call still asks
//! and the hook still runs. `post_tool_use` and `post_tool_use_failure`
//! hooks run when the agent reports a tool call finished (`tool_call_update`
//! with status `completed` or `failed`), with the output or error the update
//! carries; their decisions are ignored, as Fabro ignores them. Both are
//! best effort: the agent decides which calls ask for permission and which
//! it reports. A call seen running or finished without a permission request
//! is warned once per hook and tool, and the client says before the first
//! prompt what each configured hook can and cannot see.
//!
//! Usage from the session usage extension (`unstable_session_usage`: the
//! `usage` a `session/prompt` response carries, and `usage_update`
//! notifications with the context window and the cumulative cost) folds into
//! the stage's `acp.usage` metric as lithos-llm's `Usage`, beside
//! `acp.turns` and the last `acp.context`.
//!
//! The agent process starts in the scope (a host directory or a container)
//! with the scope's environment, the workflow's secrets and the command's
//! own `env` (a value may be a `{"$secret": NAME}` reference, resolved
//! through the run's secrets); no secret it does not name. The session's
//! `cwd` is the scope's workspace.
//!
//! A turn that goes quiet is ended by an idle watchdog: when the agent sends
//! nothing for the idle timeout ([`DEFAULT_IDLE_TIMEOUT`], the node's
//! `acp.idle_timeout`) while none of the turn's tool calls is still running,
//! the client logs it and sends `session/cancel`. A turn that already
//! produced answer text keeps it: the agent finished and only failed to
//! answer `session/prompt` (an adapter holding the turn open for background
//! work whose end it lost, as `claude-agent-acp` can), so the stage
//! completes with that text, after the cancellation's answer or, failing
//! that within the grace period, with the process stopped. A turn with no
//! text fails with [`AcpError::Idle`], which asks for a retry. A tool call
//! reported running (`pending` or `in_progress`) parks the watchdog, since
//! a long build or test run is silent too; the run's stall watchdog still
//! bounds a call whose end is never reported. The clock is monotonic and
//! stops while the host sleeps, so a suspended laptop does not trip it.
//!
//! A host's interrupt (`Interrupt` under `$interrupt`) is `session/cancel`
//! without ending the process: the agent answers the prompt in flight with
//! stop reason `cancelled`, the client reports [`INTERRUPTED_EVENT`], and the
//! session's next prompt is the interrupt's `steer` text, else the next text
//! the host delivers. An interrupted turn's partial text is not the stage's
//! answer. Cancellation (a `Cancel` or `Kill` control, a closed channel) is
//! the same notification followed by stopping the process.

mod command;
mod hooks;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future;
use std::sync::Arc;
use std::time::Duration;

use executor::{
    EnvError, ExitStatus, LineStream, Masker, ProcessHandle, ProcessSpec, Sig, StdinWriter,
};
use ir::{Attempt, Control, FiringId, LogStream, ScopeId, StepEvent, Value};
use lithos_llm::types::{Cost, CostSource, TokenCounts, Usage};
use serde_json::json;
use smol_str::SmolStr;
use steps::{Answer, Interrupt, ProgressSender, Steer};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;
use tokio::time;

pub use self::command::{AgentCommand, EnvValue, resolve_env};
pub use self::hooks::AcpHooks;
use self::hooks::{Finished, ToolCall, tool_output};
use crate::agent::INTERRUPTED_EVENT;
use crate::hooks::WARNING_EVENT;

/// The backend name in hook warnings and the thread event.
pub const BACKEND: &str = "acp";

/// The `kind` of the `StepEvent::Custom` payload every ACP notification and
/// permission exchange is recorded as: `{ kind, node, firing, attempt,
/// scope, event }`, where `event` is `{ session_id, seq, tool_call_id?,
/// method, update }` for a `session/update`, `{ session_id, seq, method,
/// params }` for any other notification, and `{ session_id, seq,
/// tool_call_id?, method, params, outcome }` for a
/// `session/request_permission` with the answer Petri gave.
pub const ENVELOPE_KIND: &str = "acp";

/// How long a turn may stay silent, with no tool call running, before the
/// idle watchdog ends it, when the node sets no `acp.idle_timeout`. Below
/// the run's default stall timeout (30 minutes), so a quiet turn is ended
/// as a stage before the whole run is cancelled.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The JSON-RPC error code ACP reserves for `auth_required`.
const AUTH_REQUIRED: i64 = -32000;

/// Why a turn did not complete.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AcpError {
    #[error("the agent process exited before the protocol completed{0}")]
    ProcessExited(String),
    #[error("the agent sent something that is not JSON-RPC: {0}")]
    Protocol(String),
    #[error("the agent answered `{method}` with an error: {message}")]
    Rejected {
        method:  String,
        message: String,
        code:    Option<i64>,
    },
    #[error("the turn ended with stop reason `{0}`")]
    StopReason(String),
    #[error("the agent cannot run the session on `acp.model`: {0}")]
    ModelUnavailable(String),
    #[error(
        "the agent sent nothing for {}s while no tool call was running and gave no answer \
         (acp.idle_timeout)",
        .0.as_secs()
    )]
    Idle(Duration),
    #[error("cancelled")]
    Cancelled,
}

/// What a completed turn produced.
#[derive(Clone, Debug, Default)]
pub struct Turn {
    pub text: String,
}

/// The stage a client serves, for the events it reports in Petri's own
/// vocabulary, and the mask set its envelopes pass through.
#[derive(Clone, Debug)]
pub struct Stage {
    pub node:    SmolStr,
    pub firing:  FiringId,
    pub attempt: Attempt,
    pub scope:   ScopeId,
    pub masker:  Masker,
}

/// One live connection to an agent process.
pub struct Client {
    handle:       Box<dyn ProcessHandle>,
    stdin:        StdinWriter,
    lines:        LineStream,
    logs:         ProgressSender,
    stage:        Stage,
    next_id:      u64,
    session_id:   Option<String>,
    exited:       bool,
    exit_grace:   Duration,
    stderr_tail:  String,
    hooks:        Option<Arc<AcpHooks>>,
    /// The envelope sequence, per connection.
    seq:          u64,
    /// The `authMethods` the agent advertised at `initialize`.
    auth_methods: Vec<Value>,
    /// The tool calls the agent named, by id.
    tools:        BTreeMap<String, ToolCall>,
    /// The tokens the session's turns used, from the session usage
    /// extension.
    usage:        Usage,
    /// The session's cumulative cost, from its last `usage_update`.
    cost:         Option<Cost>,
    /// The last context window report: tokens used, window size.
    context:      Option<(u64, u64)>,
    /// The tool calls of the current turn reported running and not yet
    /// finished, by id. While any is, the idle watchdog is parked.
    running:      BTreeSet<String>,
    /// The idle watchdog's budget; `None` turns it off.
    idle_timeout: Option<Duration>,
}

/// What arrived from the agent, sorted by JSON-RPC shape.
enum Incoming {
    Response {
        id:     Value,
        result: Option<Value>,
        error:  Option<Value>,
    },
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id:     Value,
        method: String,
        params: Value,
    },
}

impl Client {
    /// Spawn the agent and take both ends of its stdio.
    pub async fn spawn(
        env: &dyn executor::ExecEnv,
        spec: ProcessSpec,
        logs: ProgressSender,
        stage: Stage,
    ) -> Result<Self, AcpError> {
        let program = spec.program.clone();
        let mut handle = env
            .spawn(spec)
            .await
            .map_err(|e| AcpError::ProcessExited(format!(": could not start `{program}`: {e}")))?;
        let stdin = handle
            .stdin()
            .ok_or_else(|| AcpError::Protocol("the executor gave the agent no stdin".into()))?;
        let lines = handle
            .lines()
            .ok_or_else(|| AcpError::Protocol("the executor gave the agent no stdout".into()))?;
        Ok(Self {
            handle,
            stdin,
            lines,
            logs,
            stage,
            next_id: 1,
            session_id: None,
            exited: false,
            exit_grace: env.grace(),
            stderr_tail: String::new(),
            hooks: None,
            seq: 0,
            auth_methods: Vec::new(),
            tools: BTreeMap::new(),
            usage: Usage::default(),
            cost: None,
            context: None,
            running: BTreeSet::new(),
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
        })
    }

    /// Set the idle watchdog's budget (the node's `acp.idle_timeout`);
    /// `None` turns the watchdog off.
    pub fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.idle_timeout = idle_timeout;
    }

    /// Bind the tool hooks this node configured. Warns about what each
    /// boundary can and cannot see before the first prompt.
    pub async fn with_hooks(&mut self, hooks: Arc<AcpHooks>) {
        for warning in hooks.known_gaps() {
            if let StepEvent::Custom(value) = &warning
                && value["kind"] == WARNING_EVENT
            {
                let _ = self
                    .logs
                    .send(StepEvent::Log {
                        stream: LogStream::Stderr,
                        line:   format!(
                            "hook warning ({}): hook `{}` on `{}`: {}",
                            BACKEND,
                            value["hook"].as_str().unwrap_or("?"),
                            value["event"].as_str().unwrap_or("?"),
                            value["message"].as_str().unwrap_or("")
                        ),
                    })
                    .await;
            }
            let _ = self.logs.send(warning).await;
        }
        self.hooks = Some(hooks);
    }

    /// The stage's ACP metrics: the turns, the usage the session usage
    /// extension reported, and the last context window report.
    pub fn metrics(&self, turns: u64) -> BTreeMap<SmolStr, Value> {
        let usage = Usage {
            tokens: self.usage.tokens,
            cost:   self.cost,
        };
        let mut metrics = BTreeMap::from([
            ("acp.turns".into(), Value::from(turns)),
            ("acp.usage".into(), json!(usage)),
        ]);
        if let Some((used, size)) = self.context {
            metrics.insert("acp.context".into(), json!({ "used": used, "size": size }));
        }
        metrics
    }

    async fn send(&mut self, message: Value) -> Result<(), AcpError> {
        let mut bytes =
            serde_json::to_vec(&message).map_err(|e| AcpError::Protocol(e.to_string()))?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|e| AcpError::ProcessExited(format!(": stdin closed: {e}")))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| AcpError::ProcessExited(format!(": stdin closed: {e}")))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64, AcpError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        Ok(id)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), AcpError> {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    /// The next JSON-RPC message from stdout. Stderr lines are forwarded as
    /// step logs; stdout lines that are not JSON are forwarded too, since an
    /// agent that prints prose over its protocol stream is still worth
    /// hearing from.
    async fn receive(&mut self) -> Result<Incoming, AcpError> {
        loop {
            let Some(line) = self.lines.recv().await else {
                let detail = match time::timeout(self.exit_grace, self.handle.wait()).await {
                    Ok(outcome) => {
                        self.exited = true;
                        exit_detail(outcome)
                    }
                    Err(_) => ": stdout closed before the process exited".to_owned(),
                };
                let detail = if self.stderr_tail.is_empty() {
                    detail
                } else {
                    format!("{detail}; stderr: {}", self.stderr_tail.trim_end())
                };
                return Err(AcpError::ProcessExited(self.stage.masker.mask(&detail)));
            };
            if line.stream == LogStream::Stderr {
                self.log_stderr(line.line).await;
                continue;
            }
            let text = line.line;
            let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
                let _ = self
                    .logs
                    .send(StepEvent::Log {
                        stream: LogStream::Stdout,
                        line:   text,
                    })
                    .await;
                continue;
            };
            let method = value
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_string);
            let id = value.get("id").cloned();
            return Ok(match (method, id) {
                (Some(method), Some(id)) => Incoming::Request {
                    id,
                    method,
                    params: value.get("params").cloned().unwrap_or(Value::Null),
                },
                (Some(method), None) => Incoming::Notification {
                    method,
                    params: value.get("params").cloned().unwrap_or(Value::Null),
                },
                (None, Some(id)) => Incoming::Response {
                    id,
                    result: value.get("result").cloned(),
                    error: value.get("error").cloned(),
                },
                (None, None) => {
                    return Err(AcpError::Protocol(format!(
                        "neither a request nor a response: {text}"
                    )));
                }
            });
        }
    }

    async fn log_stderr(&mut self, line: String) {
        self.stderr_tail.push_str(&self.stage.masker.mask(&line));
        self.stderr_tail.push('\n');
        // Keep a bounded UTF-8 tail for unexpected protocol EOF.
        let mut excess = self.stderr_tail.len().saturating_sub(8 * 1024);
        while !self.stderr_tail.is_char_boundary(excess) {
            excess += 1;
        }
        self.stderr_tail.drain(..excess);
        let _ = self
            .logs
            .send(StepEvent::Log {
                stream: LogStream::Stderr,
                line,
            })
            .await;
    }

    /// Record one ACP exchange on the progress channel as the backend
    /// envelope. `event` is the exchange's own fields; the session and the
    /// sequence are added here.
    async fn record(
        &mut self,
        tool_call_id: Option<&str>,
        mut event: serde_json::Map<String, Value>,
    ) {
        self.seq += 1;
        event.insert("session_id".into(), json!(self.session_id));
        event.insert("seq".into(), json!(self.seq));
        if let Some(id) = tool_call_id {
            event.insert("tool_call_id".into(), json!(id));
        }
        let _ = self
            .logs
            .send(StepEvent::Custom(json!({
                "kind": ENVELOPE_KIND,
                "node": self.stage.node,
                "firing": self.stage.firing,
                "attempt": self.stage.attempt,
                "scope": self.stage.scope,
                "event": self.stage.masker.mask_value(&Value::Object(event)),
            })))
            .await;
    }

    /// Answer a permission request. A blocking `pre_tool_use` hook answers
    /// with the rejecting option, so the call does not happen; otherwise the
    /// call is allowed, always when no `pre_tool_use` hook is configured and
    /// once when one is, so the next call of that kind still asks.
    async fn answer_permission(&mut self, id: Value, params: &Value) -> Result<(), AcpError> {
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let pick = |kind: &str| {
            options
                .iter()
                .find(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
        };
        let named = params.get("toolCall").cloned().unwrap_or(Value::Null);
        // The call is remembered under its id; a request naming no id is
        // answered from what it says and not remembered.
        let mut unnamed = ToolCall::default();
        let call = match named.get("toolCallId").and_then(Value::as_str) {
            Some(id) => self.tools.entry(id.to_owned()).or_default(),
            None => &mut unnamed,
        };
        call.merge(&named);
        call.asked = true;
        let call = call.clone();
        let hooks = self.hooks.clone();
        let blocked = match &hooks {
            Some(hooks) => hooks.pre_tool(&call, &self.logs).await,
            None => None,
        };
        let chosen = if let Some(reason) = &blocked {
            let _ = self
                .logs
                .send(StepEvent::Log {
                    stream: LogStream::Stderr,
                    line:   format!("pre_tool_use hook blocked a permission request: {reason}"),
                })
                .await;
            pick("reject_once").or_else(|| pick("reject_always"))
        } else {
            let allow_always = hooks.as_ref().is_none_or(|hooks| !hooks.has_pre());
            let (first, second) = if allow_always {
                ("allow_always", "allow_once")
            } else {
                ("allow_once", "allow_always")
            };
            pick(first).or_else(|| pick(second)).or_else(|| {
                options.iter().find(|o| {
                    !matches!(
                        o.get("kind").and_then(Value::as_str),
                        Some("reject_once" | "reject_always")
                    )
                })
            })
        };
        let outcome = match chosen.and_then(|o| o.get("optionId")) {
            Some(option) => json!({ "outcome": "selected", "optionId": option }),
            None => json!({ "outcome": "cancelled" }),
        };
        let mut event = serde_json::Map::new();
        event.insert("method".into(), json!("session/request_permission"));
        event.insert("params".into(), params.clone());
        event.insert("outcome".into(), outcome.clone());
        event.insert("blocked".into(), json!(blocked));
        self.record(call.id.as_deref(), event).await;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } }))
            .await
    }

    /// Wait for the response to request `id`, serving what arrives meanwhile.
    async fn response(
        &mut self,
        id: u64,
        method: &str,
        turn: &mut Turn,
    ) -> Result<Value, AcpError> {
        loop {
            match self.receive().await? {
                Incoming::Response {
                    id: got,
                    result,
                    error,
                } if got == json!(id) => {
                    if let Some(error) = error {
                        return Err(rejected(method, &error));
                    }
                    return Ok(result.unwrap_or(Value::Null));
                }
                Incoming::Response { .. } => {}
                Incoming::Notification { method, params } => {
                    self.on_notification(&method, params, turn).await;
                }
                Incoming::Request { id, method, params } => {
                    self.on_request(id, &method, &params).await?;
                }
            }
        }
    }

    async fn on_notification(&mut self, method: &str, params: Value, turn: &mut Turn) {
        if method != "session/update" {
            let mut event = serde_json::Map::new();
            event.insert("method".into(), json!(method));
            event.insert("params".into(), params);
            self.record(None, event).await;
            return;
        }
        let update = params.get("update").cloned().unwrap_or(Value::Null);
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(text) = update.pointer("/content/text").and_then(Value::as_str)
                    && update.pointer("/content/type").and_then(Value::as_str) == Some("text")
                {
                    turn.text.push_str(text);
                }
            }
            "tool_call" | "tool_call_update" => {
                self.track_running(kind, &update);
                self.on_tool_call(&update).await;
            }
            "usage_update" => self.on_usage_update(&update),
            _ => {}
        }
        let tool_call_id = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut event = serde_json::Map::new();
        event.insert("method".into(), json!(method));
        event.insert("update".into(), update);
        self.record(tool_call_id.as_deref(), event).await;
    }

    /// Keep the set of running tool calls: a call reported `pending` or
    /// `in_progress` (a new `tool_call` with no status is pending) runs
    /// until an update reports it `completed` or `failed`.
    fn track_running(&mut self, kind: &str, update: &Value) {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        match update.get("status").and_then(Value::as_str) {
            Some("completed" | "failed") => {
                self.running.remove(id);
            }
            Some(_) => {
                self.running.insert(id.to_owned());
            }
            None if kind == "tool_call" => {
                self.running.insert(id.to_owned());
            }
            None => {}
        }
    }

    /// A `tool_call` or `tool_call_update`: remember the call, warn when it
    /// runs past every `pre_tool_use` hook, and run the post-tool hooks when
    /// it finishes.
    async fn on_tool_call(&mut self, update: &Value) {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let status = update.get("status").and_then(Value::as_str);
        let call = self.tools.entry(id.to_owned()).or_default();
        call.merge(update);
        let Some(hooks) = self.hooks.clone() else {
            return;
        };
        // A call seen running or finished that never asked ran past every
        // `pre_tool_use` hook. Said once per call: the next update of this
        // call is not a second unasked run.
        let unasked = !call.asked && matches!(status, Some("in_progress" | "completed" | "failed"));
        if unasked {
            call.asked = true;
        }
        let call = call.clone();
        if unasked {
            hooks.unintercepted(&call.name, &self.logs).await;
        }
        let finished = match status {
            Some("completed") => Finished::Completed {
                output: tool_output(update),
            },
            Some("failed") => Finished::Failed {
                error: tool_output(update),
            },
            _ => return,
        };
        hooks.post_tool(&call, &finished, &self.logs).await;
    }

    /// A `usage_update`: the context window, and the session's cumulative
    /// cost when it is in US dollars.
    fn on_usage_update(&mut self, update: &Value) {
        if let (Some(used), Some(size)) = (
            update.get("used").and_then(Value::as_u64),
            update.get("size").and_then(Value::as_u64),
        ) {
            self.context = Some((used, size));
        }
        if let Some(cost) = update.get("cost")
            && cost.get("currency").and_then(Value::as_str) == Some("USD")
            && let Some(amount) = cost.get("amount").and_then(Value::as_f64)
            && amount.is_finite()
            && amount >= 0.0
        {
            // A whole number of micros once rounded, and non-negative: the
            // conversion saturates on an absurd amount rather than wrapping.
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "rounded and non-negative; saturates on out-of-range values"
            )]
            let usd_micros = (amount * 1_000_000.0).round() as u64;
            self.cost = Some(Cost {
                usd_micros,
                source: CostSource::Provider,
            });
        }
    }

    /// The `usage` a `session/prompt` response carries, folded into the
    /// session's usage.
    fn fold_turn_usage(&mut self, result: &Value) {
        let Some(usage) = result.get("usage").filter(|u| u.is_object()) else {
            return;
        };
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        let turn = Usage {
            tokens: TokenCounts {
                input:            count("inputTokens"),
                output:           count("outputTokens"),
                reasoning:        count("thoughtTokens"),
                cache_read:       count("cachedReadTokens"),
                cache_write:      count("cachedWriteTokens"),
                // ACP reports cache writes without a cache-lifetime split.
                long_cache_write: 0,
            },
            cost:   None,
        };
        self.usage = self.usage.saturating_add(turn);
    }

    async fn on_request(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
    ) -> Result<(), AcpError> {
        match method {
            "session/request_permission" => self.answer_permission(id, params).await,
            other => {
                self.send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("method not found: {other}") },
                }))
                .await
            }
        }
    }

    /// `initialize` then `session/new` in `cwd`. An agent that answers
    /// `session/new` with `auth_required` is authenticated with the API-key
    /// method it advertised (the key is in its environment), then asked
    /// again.
    ///
    /// `model` is the node's `acp.model`: the session is switched to it
    /// before the first prompt (see [`Client::select_model`]), and an agent
    /// that cannot run it fails the session instead of running its own
    /// default.
    pub async fn open_session(&mut self, cwd: &str, model: Option<&str>) -> Result<(), AcpError> {
        let mut scratch = Turn::default();
        let id = self
            .request("initialize", json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false } },
            }))
            .await?;
        let initialized = self.response(id, "initialize", &mut scratch).await?;
        self.auth_methods = initialized
            .get("authMethods")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let new_session = json!({ "cwd": cwd, "mcpServers": [] });
        let id = self.request("session/new", new_session.clone()).await?;
        let mut result = match self.response(id, "session/new", &mut scratch).await {
            Err(AcpError::Rejected {
                code: Some(AUTH_REQUIRED),
                message,
                ..
            }) => {
                let Some(method) = api_key_method(&self.auth_methods) else {
                    return Err(AcpError::Rejected {
                        method:  "session/new".into(),
                        message: format!(
                            "{message} (the agent requires authentication and advertises no \
                             API-key method)"
                        ),
                        code:    Some(AUTH_REQUIRED),
                    });
                };
                let _ = self
                    .logs
                    .send(StepEvent::Log {
                        stream: LogStream::Stderr,
                        line:   format!("authenticating with the agent's `{method}` method"),
                    })
                    .await;
                let id = self
                    .request("authenticate", json!({ "methodId": method }))
                    .await?;
                self.response(id, "authenticate", &mut scratch).await?;
                let id = self.request("session/new", new_session).await?;
                self.response(id, "session/new", &mut scratch).await?
            }
            other => other?,
        };
        let session = result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpError::Protocol("`session/new` returned no sessionId".into()))?;
        let session = session.to_string();
        self.session_id = Some(session.clone());
        if let Some(wanted) = model {
            self.select_model(&session, wanted, &mut result, &mut scratch)
                .await?;
        }
        if let Some(model) = session_model(&initialized, &result) {
            let mut event = serde_json::Map::new();
            event.insert("method".into(), json!("session/new"));
            event.insert("result".into(), model);
            self.record(None, event).await;
        }
        Ok(())
    }

    /// Switch the session to `wanted`, the node's `acp.model`, and write the
    /// session's model after the switch into `session` (the `session/new`
    /// result), so the run records the model the session really runs.
    ///
    /// The agent's `model` configuration option is set with
    /// `session/set_config_option`; an agent that still speaks the older,
    /// unstable model API (`models.availableModels`) is switched with
    /// `session/set_model`. A choice whose value (or model id) is `wanted`,
    /// else whose display name is `wanted` ignoring case, is sent as that
    /// value, and not at all when the session already runs it. Any other
    /// `wanted` is sent as written, for the agent to resolve: Claude Code's
    /// adapter lists family aliases (`fable`, `opus`) and maps a full model id
    /// such as `claude-fable-5-2` onto the alias row of that version. An agent
    /// that offers no model selection, or refuses the switch, fails with
    /// [`AcpError::ModelUnavailable`] naming what it offers: a stage pinned to
    /// a model never silently runs on another.
    async fn select_model(
        &mut self,
        session: &str,
        wanted: &str,
        result: &mut Value,
        scratch: &mut Turn,
    ) -> Result<(), AcpError> {
        if let Some(option) = model_option(result) {
            let config_id = option
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("model")
                .to_owned();
            let choices = select_choices(&option);
            let current = option.get("currentValue").and_then(Value::as_str);
            let picked = pick_choice(&choices, wanted, "value");
            if picked.is_some() && picked.as_deref() == current {
                self.log_model(current.unwrap_or(wanted)).await;
                return Ok(());
            }
            let value = picked.unwrap_or_else(|| wanted.to_owned());
            let id = self
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session,
                        "configId": config_id,
                        "type": "id",
                        "value": value,
                    }),
                )
                .await?;
            let answer = self
                .response(id, "session/set_config_option", scratch)
                .await
                .map_err(|error| refused(&value, error, &choices, "value"))?;
            match answer.get("configOptions") {
                Some(options @ Value::Array(_)) => result["configOptions"] = options.clone(),
                _ => set_current_value(result, &config_id, &value),
            }
            let running = model_option(result)
                .and_then(|option| {
                    option
                        .get("currentValue")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or(value);
            self.log_model(&running).await;
            return Ok(());
        }
        let available: Vec<Value> = result
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if available.is_empty() {
            return Err(AcpError::ModelUnavailable(format!(
                "the agent offers no model selection, so `{wanted}` cannot be set"
            )));
        }
        let current = result
            .pointer("/models/currentModelId")
            .and_then(Value::as_str);
        let picked = pick_choice(&available, wanted, "modelId");
        if picked.is_some() && picked.as_deref() == current {
            self.log_model(current.unwrap_or(wanted)).await;
            return Ok(());
        }
        let model_id = picked.unwrap_or_else(|| wanted.to_owned());
        let id = self
            .request(
                "session/set_model",
                json!({
                    "sessionId": session,
                    "modelId": model_id,
                }),
            )
            .await?;
        self.response(id, "session/set_model", scratch)
            .await
            .map_err(|error| refused(&model_id, error, &available, "modelId"))?;
        result["models"]["currentModelId"] = json!(model_id);
        self.log_model(&model_id).await;
        Ok(())
    }

    async fn log_model(&mut self, model: &str) {
        let _ = self
            .logs
            .send(StepEvent::Log {
                stream: LogStream::Stderr,
                line:   format!("running the session on model `{model}` (acp.model)"),
            })
            .await;
    }

    /// One prompt turn. `control` delivers steering (`Deliver` text is queued
    /// and sent as a follow-up prompt when the turn ends), an interrupt
    /// (`session/cancel`; the turn ends with `cancelled` and the session
    /// continues with its next input) and cancellation (`session/cancel`,
    /// then the process is stopped).
    pub async fn prompt(
        &mut self,
        text: &str,
        control: &mut mpsc::Receiver<Control>,
        grace: Duration,
    ) -> Result<Turn, AcpError> {
        let session = self
            .session_id
            .clone()
            .ok_or_else(|| AcpError::Protocol("no session".into()))?;
        let mut turn = Turn::default();
        let mut pending = VecDeque::from([text.to_string()]);
        while let Some(prompt) = pending.pop_front() {
            let id = self
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": session,
                        "prompt": [{ "type": "text", "text": prompt }],
                    }),
                )
                .await?;
            // Whether the host interrupted this prompt: its `cancelled` stop
            // reason is then the interrupt landing, not a cancellation.
            let mut interrupted = false;
            // A call left running by an earlier prompt does not park this one.
            self.running.clear();
            // When the idle watchdog ended this prompt (answer text in hand,
            // `session/cancel` sent): the deadline for the agent's answer.
            let mut idle_ended: Option<time::Instant> = None;
            let stop_reason = loop {
                let idle = match idle_ended {
                    Some(deadline) => Some(deadline),
                    None if interrupted || !self.running.is_empty() => None,
                    None => self.idle_timeout.map(|idle| time::Instant::now() + idle),
                };
                tokio::select! {
                    message = self.receive() => match message {
                        // The agent went away after the idle watchdog ended
                        // the turn: its answer text stands.
                        Err(_) if idle_ended.is_some() => {
                            self.terminate(grace).await;
                            return Ok(turn);
                        }
                        Err(error) => return Err(error),
                        Ok(message) => match message {
                        Incoming::Response { id: got, result, error } if got == json!(id) => {
                            if let Some(error) = error {
                                return Err(rejected("session/prompt", &error));
                            }
                            let result = result.unwrap_or(Value::Null);
                            self.fold_turn_usage(&result);
                            break result
                                .get("stopReason")
                                .and_then(Value::as_str)
                                .unwrap_or("end_turn")
                                .to_string();
                        }
                        Incoming::Response { .. } => {}
                        Incoming::Notification { method, params } => self.on_notification(&method, params, &mut turn).await,
                        Incoming::Request { id, method, params } => self.on_request(id, &method, &params).await?,
                        },
                    },
                    ctl = control.recv() => {
                        if let Some(Control::Deliver(value)) = ctl {
                            if let Some(interrupt) = Interrupt::from_value(&value) {
                                if let Some(text) = interrupt.steer {
                                    pending.push_back(text);
                                }
                                if !interrupted {
                                    interrupted = true;
                                    self.notify("session/cancel", json!({ "sessionId": session })).await?;
                                }
                            } else if let Some(text) = steer_text(&value) {
                                pending.push_back(text);
                            }
                        } else {
                            self.cancel(&session, grace).await;
                            return Err(AcpError::Cancelled);
                        }
                    }
                    () = idle_sleep(idle) => {
                        if idle_ended.is_some() {
                            // The agent did not answer the cancellation
                            // either: stop it, the turn's text stands.
                            self.terminate(grace).await;
                            return Ok(turn);
                        }
                        let budget = self.idle_timeout.unwrap_or_default();
                        let answered = !turn.text.trim().is_empty();
                        self.log_idle(budget, answered).await;
                        if !answered {
                            self.cancel(&session, grace).await;
                            return Err(AcpError::Idle(budget));
                        }
                        self.notify("session/cancel", json!({ "sessionId": session })).await?;
                        idle_ended = Some(time::Instant::now() + grace);
                    }
                }
            };
            if idle_ended.is_some() {
                // Whatever the agent answered the cancellation with, the
                // turn's answer is the text it already sent; steering still
                // queued goes to the session as its next prompts.
                continue;
            }
            match stop_reason.as_str() {
                "end_turn" | "refusal" => {}
                "cancelled" if interrupted => {
                    // The interrupted turn produced no answer; what it said
                    // so far is not the stage's text.
                    turn.text.clear();
                    interrupted_event(&self.logs, &self.stage, &session).await;
                    if pending.is_empty() {
                        pending.push_back(self.next_input(control, &session, grace).await?);
                    }
                }
                "cancelled" => return Err(AcpError::Cancelled),
                other => return Err(AcpError::StopReason(other.to_string())),
            }
        }
        Ok(turn)
    }

    /// After a plain interrupt: wait for the next text the host delivers,
    /// which is the session's next prompt. A further interrupt carrying text
    /// supplies it too; one without has nothing to stop. Anything else on
    /// the channel cancels.
    async fn next_input(
        &mut self,
        control: &mut mpsc::Receiver<Control>,
        session: &str,
        grace: Duration,
    ) -> Result<String, AcpError> {
        loop {
            let Some(Control::Deliver(value)) = control.recv().await else {
                self.cancel(session, grace).await;
                return Err(AcpError::Cancelled);
            };
            let text = match Interrupt::from_value(&value) {
                Some(interrupt) => interrupt.steer,
                None => steer_text(&value),
            };
            if let Some(text) = text {
                return Ok(text);
            }
        }
    }

    /// `session/cancel`, a grace period for the agent to wind down, then the
    /// process is stopped: TERM, grace, KILL.
    async fn cancel(&mut self, session: &str, grace: Duration) {
        let _ = self
            .notify("session/cancel", json!({ "sessionId": session }))
            .await;
        let deadline = time::sleep(Duration::from_millis(500));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                message = self.receive() => if message.is_err() { break },
                () = &mut deadline => break,
            }
        }
        self.terminate(grace).await;
    }

    /// Say on the step's log that the idle watchdog ended the turn, and
    /// whether the turn's answer stands.
    async fn log_idle(&mut self, budget: Duration, answered: bool) {
        let outcome = if answered {
            "the answer it already sent stands; cancelling the turn"
        } else {
            "it sent no answer; cancelling the turn for a retry"
        };
        let _ = self
            .logs
            .send(StepEvent::Log {
                stream: LogStream::Stderr,
                line:   format!(
                    "acp idle timeout: the agent sent nothing for {}s while no tool call was \
                     running (acp.idle_timeout); {outcome}",
                    budget.as_secs()
                ),
            })
            .await;
    }

    /// Stop the process: TERM, grace, KILL. Idempotent once it has exited.
    pub async fn terminate(&mut self, grace: Duration) {
        if self.exited {
            return;
        }
        let _ = self.handle.signal(Sig::Term).await;
        if time::timeout(grace, self.handle.wait()).await.is_err() {
            let _ = self.handle.signal(Sig::Kill).await;
            let _ = self.handle.wait().await;
        }
        self.exited = true;
    }
}

/// Sleep until `deadline`, or forever when there is none.
async fn idle_sleep(deadline: Option<time::Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline).await,
        None => future::pending().await,
    }
}

/// How the agent process ended, as a suffix for [`AcpError::ProcessExited`].
fn exit_detail(outcome: Result<ExitStatus, EnvError>) -> String {
    match outcome {
        Err(error) => format!(": {error}"),
        Ok(status) if status.timed_out => ": process timed out".to_owned(),
        Ok(status) => match (status.code, status.signal) {
            (Some(code), _) => format!(": exit code {code}"),
            (_, Some(signal)) => format!(": signal {signal}"),
            _ => ": exit status unavailable".to_owned(),
        },
    }
}

/// A JSON-RPC error answer as the typed rejection.
fn rejected(method: &str, error: &Value) -> AcpError {
    AcpError::Rejected {
        method:  method.to_string(),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string(),
        code:    error.get("code").and_then(Value::as_i64),
    }
}

/// The API-key authentication method among those the agent advertised: the
/// first marked `_meta.api-key` (Gemini CLI marks `gemini-api-key` so), else
/// the first whose id says so.
/// The session's `model` configuration option, the first of category
/// `model`.
fn model_option(session: &Value) -> Option<Value> {
    session
        .get("configOptions")?
        .as_array()?
        .iter()
        .find(|option| option.get("category").and_then(Value::as_str) == Some("model"))
        .cloned()
}

/// A select option's choices, its groups flattened.
fn select_choices(option: &Value) -> Vec<Value> {
    let mut choices = Vec::new();
    for entry in option
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match entry.get("options").and_then(Value::as_array) {
            Some(group) => choices.extend(group.iter().cloned()),
            None => choices.push(entry.clone()),
        }
    }
    choices
}

/// The `key` (`value` or `modelId`) of the choice `wanted` names: an exact
/// match of the key first, else a display name equal ignoring case.
fn pick_choice(choices: &[Value], wanted: &str, key: &str) -> Option<String> {
    let id = |choice: &Value| choice.get(key).and_then(Value::as_str).map(str::to_owned);
    choices
        .iter()
        .find(|choice| choice.get(key).and_then(Value::as_str) == Some(wanted))
        .and_then(id)
        .or_else(|| {
            choices
                .iter()
                .find(|choice| {
                    choice
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
                })
                .and_then(id)
        })
}

/// The choices the agent offers, by `key` (`value` or `modelId`) and display
/// name, for an error that says what to pin instead.
fn offered(choices: &[Value], key: &str) -> String {
    let offered: Vec<String> = choices
        .iter()
        .filter_map(|choice| {
            let id = choice.get(key).and_then(Value::as_str)?;
            Some(match choice.get("name").and_then(Value::as_str) {
                Some(name) if name != id => format!("`{id}` ({name})"),
                _ => format!("`{id}`"),
            })
        })
        .collect();
    if offered.is_empty() {
        "it lists no models".to_owned()
    } else {
        format!("it offers {}", offered.join(", "))
    }
}

/// A switch the agent refused, as the reason the model is unavailable, with
/// the choices it offers; a process that died or a cancelled stage stays
/// what it is.
fn refused(model: &str, error: AcpError, choices: &[Value], key: &str) -> AcpError {
    match error {
        AcpError::Rejected { message, .. } => AcpError::ModelUnavailable(format!(
            "the agent refused to switch to `{model}` ({message}); {}",
            offered(choices, key)
        )),
        other => other,
    }
}

/// Record `value` as the current value of configuration option `id` when
/// the agent's answer did not list the options again.
fn set_current_value(session: &mut Value, id: &str, value: &str) {
    if let Some(options) = session
        .get_mut("configOptions")
        .and_then(Value::as_array_mut)
    {
        for option in options {
            if option.get("id").and_then(Value::as_str) == Some(id) {
                option["currentValue"] = json!(value);
            }
        }
    }
}

/// What `session/new` says about the model the session runs, for the run's
/// record: the agent's `agentInfo` from `initialize`, the session's current
/// model (`models.currentModelId`) and its `model` and `thought_level`
/// configuration options with their current values. The lists of models
/// and values to choose from are left out: they are long and say nothing
/// about this run. `None` when the agent reports no model at all, so an
/// agent that says nothing about it records nothing.
fn session_model(initialized: &Value, session: &Value) -> Option<Value> {
    let current = session
        .pointer("/models/currentModelId")
        .filter(|id| id.is_string());
    let options: Vec<Value> = session
        .get("configOptions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|option| {
            matches!(
                option.get("category").and_then(Value::as_str),
                Some("model" | "thought_level")
            )
        })
        .map(|option| {
            let mut kept = serde_json::Map::new();
            for key in ["id", "name", "category", "currentValue"] {
                if let Some(value) = option.get(key) {
                    kept.insert(key.into(), value.clone());
                }
            }
            // The name of the current value, which says more than an alias
            // such as `default` does.
            let chosen = option.get("currentValue");
            if let Some(name) = option
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|choice| choice.get("value") == chosen)
                .and_then(|choice| choice.get("name"))
            {
                kept.insert("currentName".into(), name.clone());
            }
            Value::Object(kept)
        })
        .collect();
    let has_model = options.iter().any(|option| option["category"] == "model");
    if current.is_none() && !has_model {
        return None;
    }
    let mut result = serde_json::Map::new();
    if let Some(info) = initialized.get("agentInfo") {
        result.insert("agentInfo".into(), info.clone());
    }
    if let Some(current) = current {
        result.insert("models".into(), json!({ "currentModelId": current }));
    }
    if !options.is_empty() {
        result.insert("configOptions".into(), Value::Array(options));
    }
    Some(Value::Object(result))
}

fn api_key_method(methods: &[Value]) -> Option<String> {
    let id_of = |method: &Value| method.get("id").and_then(Value::as_str).map(str::to_owned);
    methods
        .iter()
        .find(|method| method.pointer("/_meta/api-key").is_some())
        .and_then(id_of)
        .or_else(|| {
            methods.iter().find_map(|method| {
                let id = id_of(method)?;
                let lower = id.to_ascii_lowercase();
                (lower.contains("api-key") || lower.contains("api_key") || lower.contains("apikey"))
                    .then_some(id)
            })
        })
}

/// The stage's report that a host's interrupt stopped its turn.
async fn interrupted_event(logs: &ProgressSender, stage: &Stage, session: &str) {
    let _ = logs
        .send(StepEvent::Custom(json!({
            "kind": INTERRUPTED_EVENT,
            "node": stage.node,
            "firing": stage.firing,
            "attempt": stage.attempt,
            "backend": BACKEND,
            "session": session,
        })))
        .await;
}

/// The guidance a delivered value carries: a core [`Steer`], or the older
/// answer-shaped spelling (a bare string, or `text`/`choice` fields).
fn steer_text(value: &Value) -> Option<String> {
    if let Some(steer) = Steer::from_value(value) {
        return Some(steer.text);
    }
    let answer = Answer::from_value(value)?;
    answer
        .text
        .and_then(|text| text.as_str().map(str::to_string))
        .or(answer.choice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_key_method_is_the_marked_one_else_the_named_one() {
        let gemini = json!([
            { "id": "oauth-personal", "name": "Log in with Google" },
            { "id": "gemini-api-key", "name": "Gemini API key", "_meta": { "api-key": { "provider": "google" } } },
            { "id": "vertex-ai", "name": "Vertex AI" },
        ]);
        assert_eq!(
            api_key_method(gemini.as_array().expect("array")).as_deref(),
            Some("gemini-api-key")
        );
        let named = json!([{ "id": "login" }, { "id": "my_api_key" }]);
        assert_eq!(
            api_key_method(named.as_array().expect("array")).as_deref(),
            Some("my_api_key")
        );
        let claude = json!([{ "id": "claude-login", "name": "Log in with Claude Code" }]);
        assert_eq!(api_key_method(claude.as_array().expect("array")), None);
    }
}
