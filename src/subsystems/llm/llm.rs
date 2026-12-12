// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! LlmActor — handles LLM completion and streaming requests.
//!
//! This actor sends HTTP requests to the DeepSeek API (or compatible endpoint)
//! for text completions. It supports both single-shot and streaming responses.
//!
//! # DeepSeek Workarounds
//!
//! DeepSeek sometimes returns tool calls in XML/Claude format (in `content`)
//! instead of the native JSON `tool_calls` field. This module implements two
//! workarounds:
//!
//! 1. **XML/Claude format parser** — detects `<｜DSML｜function_calls>` blocks
//!    in the response content and converts them to synthetic OpenAI-format
//!    `tool_calls` so the existing dispatch pipeline works unchanged.
//! 2. **Strict mode** — when enabled, uses the `/beta` API endpoint and sets
//!    `"strict": true` on each tool definition to enforce schema adherence.

use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::actors::{Actor, ActorError, ToolInfo};

/// Per-request budget for a single completion (connect + upload + generation).
///
/// Remote APIs answer in seconds, but a local model served over the LAN (e.g.
/// Rapid-MLX running a 27B model) generates at roughly 60–140 ms/token, so a
/// multi-thousand-token plan legitimately takes minutes and the old 120 s
/// budget aborted those completions mid-flight. This is a *stall* guard, not a
/// speed limit: it only fires when the server stops responding altogether.
pub const LLM_REQUEST_TIMEOUT_SECS: u64 = 900;

/// How many times one completion is sent before a transport failure is final.
///
/// The failure this is built for is a LAN server that is not answering *yet* —
/// typically the Mac Mini still waking from sleep. The first request is refused
/// at connect, a few hundred milliseconds later the socket answers, and the
/// retry lands. Four attempts is enough to ride out that window without turning
/// a genuinely absent server into a minute of silence.
pub const LLM_RETRY_ATTEMPTS: u32 = 4;

/// Delay before the second attempt, in milliseconds; doubled per attempt.
///
/// 250 + 500 + 1000 = 1.75 s of backoff across the three retries. No jitter:
/// `LlmActor` handles one request at a time, so there is no thundering herd to
/// spread out — and a deterministic delay is one a test can assert.
pub const LLM_RETRY_BASE_DELAY_MS: u64 = 250;

/// Budget for the connect phase alone, seconds.
///
/// [`LLM_REQUEST_TIMEOUT_SECS`] bounds the whole request, which is right for
/// generation and wrong for a dead socket: a connect that never completes would
/// otherwise hold the actor for the full 900 s. A LAN endpoint answers in
/// milliseconds and a remote one in under a second, so 15 s is generous for the
/// worst wake-up and still fails fast when nothing is listening.
pub const LLM_CONNECT_TIMEOUT_SECS: u64 = 15;

/// How many of the most recent outgoing prompts are kept on disk.
///
/// A full coding prompt is ~46 k chars, so an archive that grew without bound
/// would fill the disk; the window keeps the recent past — the request that
/// just misbehaved — while staying small enough to ignore.
const KEPT_PROMPTS: usize = 40;

/// Which configuration a completion request uses.
///
/// A role is a *pointer*, not a set of model names: the store assigns each role
/// to one named profile (a model + endpoint + key + settings) and
/// [`LlmRoleConfigs`] is what that resolves to. Two roles may point at the same
/// profile, and one role's profile may be swapped for another without touching
/// the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmModelRole {
    /// Generic/default — the agent loop, tool calls, chat and streaming. Uses
    /// the profile the store assigns to `base`.
    Default,
    /// Planning activities (project creation plans, task decomposition) — the
    /// profile the store assigns to `planning`.
    Planning,
    /// Coding activities (source generation, fixes) — the profile the store
    /// assigns to `coding`.
    Coding,
    /// Free-form conversational design (AppSpec brainstorm turns, summary and
    /// spec.md drafting) — prose/markdown, NOT structured JSON. Follows
    /// `planning`: both are long, low-temperature generation, and a user who
    /// picks a local model for one means it for the other.
    Freeform,
}

/// Messages for the LLM actor.
pub enum LlmMessage {
    /// Complete a prompt (single-shot, non-streaming).
    /// The `role` lets the caller select the planning/coding model.
    Complete {
        prompt: String,
        reply_to: tokio::sync::oneshot::Sender<Result<String, ActorError>>,
        role: LlmModelRole,
    },
    /// Complete a prompt and also return the server's token `usage`. The code-fix paths
    /// use this so a report can record real counts; callers that only need text keep
    /// using `Complete`.
    CompleteWithUsage {
        prompt: String,
        role: LlmModelRole,
        reply_to: tokio::sync::oneshot::Sender<Result<LlmCompletion, ActorError>>,
    },
    /// Complete a prompt (single-shot, non-streaming) without a role.
    /// Kept for callers that only need the default model.
    CompleteDefault {
        prompt: String,
        reply_to: tokio::sync::oneshot::Sender<Result<String, ActorError>>,
    },
    /// Complete with a full messages array (system + history + user).
    CompleteWithMessages {
        messages: Vec<crate::subsystems::chat::chat::ChatMessageData>,
        reply_to: tokio::sync::oneshot::Sender<Result<String, ActorError>>,
    },
    /// Complete with messages AND tool definitions (OpenAI-compatible tools array).
    CompleteWithTools {
        messages: Vec<crate::subsystems::chat::chat::ChatMessageData>,
        tools: Vec<ToolInfo>,
        reply_to: tokio::sync::oneshot::Sender<Result<String, ActorError>>,
    },
    /// Stream a response (returns a receiver for chunks).
    Stream {
        prompt: String,
        reply_to:
            tokio::sync::oneshot::Sender<Result<tokio::sync::mpsc::Receiver<String>, ActorError>>,
    },
    /// Replace the configuration each role uses at runtime.
    ///
    /// One message carries all three entries because they are resolved together
    /// (a profile is saved, a role is re-pointed) and a half-applied swap would
    /// leave two roles on one store state and one on another.
    UpdateConfig {
        configs: LlmRoleConfigs,
        reply_to: tokio::sync::oneshot::Sender<Result<(), ActorError>>,
    },
}

/// The server's own token accounting for one completion, as reported by the provider's
/// `usage` object. A backend that omits `usage` yields zeros.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlmUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl LlmUsage {
    pub fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// A completion and its usage, carried together so a caller can record what a request
/// actually cost rather than estimate it.
#[derive(Debug, Clone)]
pub struct LlmCompletion {
    pub text: String,
    pub usage: LlmUsage,
}

/// Which wire a connection speaks.
///
/// A profile is one model on one endpoint, and *how* to reach that endpoint is not the
/// same question for every model: a hosted or LAN server answers
/// `/v1/chat/completions` over HTTP behind a bearer key, while Apple Foundation Models
/// answers in-process on macOS with no socket and no key at all. The provider belongs
/// beside `api_url` and `api_key` rather than being inferred from them — nothing about
/// an empty key or a non-`http` endpoint *means* "on device", and a guess is exactly
/// the kind of thing that silently sends a prompt to the wrong place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum LlmProvider {
    /// An OpenAI-compatible HTTP endpoint: `api_url` is a URL and `api_key` travels as
    /// `Authorization: Bearer …`. Every profile written before the field existed is
    /// one of these, which is why it is the default.
    #[default]
    #[serde(rename = "openai", alias = "openai_compatible", alias = "deepseek")]
    OpenAi,
    /// Apple Foundation Models — the on-device model, reached through the local helper
    /// named by `api_url` (or `spire-afm-bridge` on `PATH` when it is empty). No
    /// socket and **no key**: `api_key` is ignored. See
    /// [`AppleFoundationModelsBackend`] for the one-JSON-object protocol.
    #[serde(rename = "apple_foundation_models", alias = "afm")]
    AppleFoundationModels,
}

impl LlmProvider {
    /// The name a log line and an error use.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::AppleFoundationModels => "apple_foundation_models",
        }
    }

    /// Does a request to this provider need an `api_key`?
    ///
    /// A key is an HTTP-authentication fact, not a completion fact. The guard that
    /// refused to send anything from a profile with an empty key used to sit in every
    /// request path, which made "on device, no account" unrepresentable; it now lives
    /// in [`OpenAiBackend`], next to the header it protects, and asks this.
    pub fn needs_api_key(&self) -> bool {
        matches!(self, Self::OpenAi)
    }
}

/// Configuration for **one model connection**: the endpoint, the key, the model
/// and the settings that travel with them.
///
/// A named profile in `llm-profiles.json` *is* one of these (see
/// `crate::config`): the same model can appear in several profiles with
/// different budgets or sampling settings — a roomy planning entry and a tighter
/// coding one — and the store's `assignment` names the profile each role uses.
/// Nothing here is role-specific: what a request carries beyond these fields is
/// what the *role* means (the JSON envelope, the anti-repetition guard).
///
/// Serializes cleanly because the profile store persists it as-is.
/// `#[serde(default)]` means a hand-edited profile that omits a field falls back
/// to that field's default instead of failing to parse — the same forgiving rule
/// the flat config store has always used.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Which wire this connection speaks — see [`LlmProvider`].
    ///
    /// Absent from every profile written before the field existed, which deserialises
    /// to [`LlmProvider::OpenAi`]: gaining a provider never changed what an existing
    /// profile does.
    pub provider: LlmProvider,
    pub api_url: String,
    pub api_key: String,
    pub model: String,
    /// Output token ceiling for every request this entry serves.
    ///
    /// Per entry so it can be set per purpose: a fill/creation plan needs more
    /// room than a chat turn, and a local server caps output near 10,000 tokens,
    /// so a planning profile sits at the cap while the base profile stays lower.
    pub max_tokens: u32,
    pub temperature: f32,
    /// When true, every request carries `chat_template_kwargs: {"enable_thinking": false}` **and**
    /// `reasoning_effort: "none"`, so a thinking-capable model (Qwen3-family — the local
    /// `mlx-community/Qwen3.8-27B-4bit` on Rapid-MLX, `qwen3:8b` on Ollama) answers directly
    /// instead of spending the whole output budget on a reasoning trace. The two fields exist
    /// because the backends differ: Rapid-MLX honours `chat_template_kwargs` and ignores
    /// `reasoning_effort`, while Ollama's OpenAI-compatible endpoint does the reverse. Sending
    /// both means whichever server is behind `api_url` gets told to stop thinking.
    ///
    /// This is not cosmetics. Measured live 2026-11-07 against Rapid-MLX on the 27B: with thinking
    /// on, the model emits its reasoning *into `content`* (not `reasoning_content`), so a structured
    /// plan prompt burns every available token on "We need to respond to user: …" and ends at
    /// `finish_reason=length` with no JSON. With `enable_thinking: false` the same prompt returns
    /// the JSON object and `finish_reason=stop` in a few dozen tokens. A server that does not know
    /// the field ignores it, so this is safe to leave on for a local Qwen3 and off for a provider
    /// such as DeepSeek. Tunable via `deepseek.disable_thinking`.
    pub disable_thinking: bool,
    /// When true, the Planning body omits `frequency_penalty`/`presence_penalty`.
    ///
    /// Measured live 2026-11-07 on the local 27B (`mlx-community/Qwen3.8-27B-4bit`, Rapid-MLX),
    /// same 1.7 k-char fill prompt, temperature 0.2, thinking off, differing only in sampling:
    ///   penalties 0.3 → three files of real code, then the same
    ///                   `class AirQuality : public Actor<AirQuality> {` line repeated to
    ///                   `finish_reason=length` at 544 tokens; JSON unparseable
    ///   no penalties  → `finish_reason=stop`, 1,579 tokens, valid JSON, all 7 files written with
    ///                   real code and the promised `// TODO`s
    /// The Qwen3 family's own guidance is to leave repetition penalties off — in a JSON string
    /// (quotes, braces, `\n` escapes) they penalise the most frequent tokens first, which is the
    /// structure of the collapse. DeepSeek's planning loop was cured by the temperature bump and the
    /// doubled budget (see `request_body`), so this stays off by default and is turned ON for a
    /// local Qwen3 profile.
    pub disable_repetition_penalties: bool,
    /// When true, use the DeepSeek beta API endpoint and set `strict: true`
    /// on each tool definition to enforce schema adherence.
    pub strict_mode: bool,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: LlmProvider::default(),
            api_url: "https://api.deepseek.com/v1/chat/completions".to_string(),
            // DeepSeek's v4 generation now runs the REASONING flavor under
            // deepseek-v4-pro / deepseek-v4-flash (verified via curl: HTTP 200,
            // but `content` stays empty and the plan-chunk ends up in
            // `reasoning_content`, hitting finish_reason=length). Structured
            // JSON (our step arrays) must come back in `content`, so the
            // non-reasoning access `deepseek-chat` (which resolves to the same
            // v4-flash weights, non-reasoning) is the default. Config may
            // override via deepseek.model.
            model: "deepseek-chat".to_string(),
            api_key: String::new(),
            max_tokens: 4096,
            temperature: 0.7,
            // Off by default so a provider that does not accept the field (DeepSeek) is untouched;
            // a local Qwen3 turns it on in its profile.
            disable_thinking: false,
            // Off by default: the penalties are the DeepSeek-era guard, and a local Qwen3 turns them
            // off (see the field's note) because they are what made it loop.
            disable_repetition_penalties: false,
            strict_mode: false,
        }
    }
}

/// The profile each role resolves to, as the running actor holds it.
///
/// The store keeps *named* profiles plus the assignment that points at them;
/// this is the resolved answer — one concrete entry per role — pushed into
/// [`LlmActor`] at startup and after every change, so a request never re-reads
/// the disk and never has to know a profile's name.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LlmRoleConfigs {
    /// Agent loop, tool calls, chat and streaming.
    pub base: LlmConfig,
    /// Structured planning — and Freeform, which follows it.
    pub planning: LlmConfig,
    /// Source generation and fixes.
    pub coding: LlmConfig,
}

impl LlmRoleConfigs {
    /// Every role on one entry — what "use this profile for everything" means.
    pub fn all_from(config: LlmConfig) -> Self {
        Self {
            base: config.clone(),
            planning: config.clone(),
            coding: config,
        }
    }

    /// The entry a role's requests use.
    pub fn for_role(&self, role: LlmModelRole) -> &LlmConfig {
        match role {
            LlmModelRole::Default => &self.base,
            LlmModelRole::Planning | LlmModelRole::Freeform => &self.planning,
            LlmModelRole::Coding => &self.coding,
        }
    }
}

/// Apple Foundation Models — the on-device model, with no socket and no key.
///
/// macOS hosts the model in-process, so Rust reaches it through a small local helper:
/// one JSON object in on stdin, one JSON object out on stdout. The model's own context
/// window is the only budget that matters — see `docs/small-model-fill-plan.md`.
///
/// ```text
/// → {"model":"…","prompt":"…","max_tokens":4096,"temperature":0.7}
/// ← {"text":"…","usage":{"prompt_tokens":0,"completion_tokens":0}}
/// ← {"error":"…"}                        any `error` field is a failed request
/// ```
///
/// The helper is named by the profile's `api_url`, which for this provider is a
/// **path**, not a URL: an on-device model's endpoint is a program. An empty field falls
/// back to `spire-afm-bridge` on `PATH`, so the ordinary case needs no configuration at
/// all. Keeping the path in the profile (rather than in an environment variable) means it
/// is chosen per role and persisted like every other connection detail — and it lets a
/// test point the backend at a script instead of installing anything.
///
/// Usage counts come from the helper. Foundation Models exposes no tokenizer, so a helper
/// that cannot count reports nothing and the fields stay 0 — the same rule the HTTP path
/// follows for a server that omits `usage`.
pub struct AppleFoundationModelsBackend;

impl AppleFoundationModelsBackend {
    /// The helper program this profile names.
    fn bridge(config: &LlmConfig) -> PathBuf {
        let named = config.api_url.trim();
        if named.is_empty() {
            PathBuf::from("spire-afm-bridge")
        } else {
            PathBuf::from(named)
        }
    }

    /// What the helper reads: the prompt and the sampling settings that travel with it.
    ///
    /// A role does not change this body — Foundation Models has no json_object envelope to
    /// set and no repetition penalties to drop — so the role only ever reaches the log.
    fn request_body(config: &LlmConfig, prompt: &str) -> Value {
        serde_json::json!({
            "model": config.model,
            "prompt": prompt,
            "max_tokens": config.max_tokens,
            "temperature": config.temperature,
        })
    }

    /// Read the helper's answer: the text plus whatever usage it could count.
    fn reply(stdout: &str) -> Result<LlmCompletion, ActorError> {
        let reply: Value = serde_json::from_str(stdout).map_err(|error| {
            ActorError::Internal(format!(
                "apple_foundation_models: the local helper answered with something that is not \
                 one JSON object ({error}): {}",
                clip(stdout)
            ))
        })?;
        if let Some(error) = reply["error"].as_str() {
            return Err(ActorError::Internal(format!(
                "apple_foundation_models: {error}"
            )));
        }
        let text = reply["text"]
            .as_str()
            .ok_or_else(|| {
                ActorError::Internal(format!(
                    "apple_foundation_models: the local helper's answer has no `text`: {}",
                    clip(stdout)
                ))
            })?
            .trim()
            .to_string();
        // The same refusal the HTTP path makes: an empty answer is a fault, not a result.
        if text.is_empty() {
            return Err(ActorError::Internal(
                "apple_foundation_models: the local helper returned empty content.".to_string(),
            ));
        }
        Ok(LlmCompletion {
            text,
            usage: LlmUsage {
                prompt_tokens: reply["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                completion_tokens: reply["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            },
        })
    }

    /// The most specific thing a failed run said, from its stdout JSON first and its
    /// stderr second.
    ///
    /// The contract's failure structure is a JSON object with `error`, which a helper writes to
    /// stdout *and* accompanies with a non-zero exit — that is what the Swift bridge does,
    /// so reading only stderr would turn "model unavailable: modelNotReady" into an empty
    /// message.
    fn explanation(output: &std::process::Output) -> String {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Ok(reply) = serde_json::from_str::<Value>(stdout.trim()) {
            if let Some(error) = reply["error"].as_str() {
                return error.to_string();
            }
        }
        let stderr = clip(&String::from_utf8_lossy(&output.stderr));
        if stderr.is_empty() {
            "no message".to_string()
        } else {
            stderr
        }
    }

    /// Run the helper for one request and collect its answer.
    ///
    /// `kill_on_drop` means an abandoned wait takes the child with it, so a wedged helper
    /// cannot outlive the request that started it — the process equivalent of the HTTP
    /// timeout.
    async fn run(bridge: &Path, body: &Value) -> Result<std::process::Output, ActorError> {
        use tokio::io::AsyncWriteExt;

        let mut child = tokio::process::Command::new(bridge)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                ActorError::Internal(format!(
                    "apple_foundation_models: cannot run the local helper `{}`: {error}. Build it \
                     from `tools/afm-bridge` (see its README) or point this profile's `api_url` \
                     at the helper.",
                    bridge.display()
                ))
            })?;

        let mut stdin = child.stdin.take().expect("stdin was piped");
        let request = serde_json::to_vec(body)
            .map_err(|error| ActorError::Internal(format!("apple_foundation_models: {error}")))?;
        stdin.write_all(&request).await.map_err(|error| {
            ActorError::Internal(format!(
                "apple_foundation_models: cannot write the request to `{}`: {error}",
                bridge.display()
            ))
        })?;
        // Close stdin: the helper reads to EOF rather than counting bytes.
        drop(stdin);

        child.wait_with_output().await.map_err(|error| {
            ActorError::Internal(format!(
                "apple_foundation_models: `{}` failed: {error}",
                bridge.display()
            ))
        })
    }
}

#[async_trait]
impl CompletionBackend for AppleFoundationModelsBackend {
    fn name(&self) -> &'static str {
        "apple_foundation_models"
    }

    async fn complete(
        &self,
        config: &LlmConfig,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<LlmCompletion, ActorError> {
        let bridge = Self::bridge(config);
        let body = Self::request_body(config, prompt);
        let started = std::time::Instant::now();

        let output = tokio::time::timeout(
            Duration::from_secs(LLM_REQUEST_TIMEOUT_SECS),
            Self::run(&bridge, &body),
        )
        .await
        .map_err(|_| {
            ActorError::Internal(format!(
                "apple_foundation_models: `{}` did not answer within {} s",
                bridge.display(),
                LLM_REQUEST_TIMEOUT_SECS
            ))
        })??;

        if !output.status.success() {
            return Err(ActorError::Internal(format!(
                "apple_foundation_models: `{}` exited {}: {}",
                bridge.display(),
                output.status,
                Self::explanation(&output)
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let completion = Self::reply(stdout.trim())?;
        tracing::info!(
            "[LLM] Complete response: {} chars (role={:?}, provider=apple_foundation_models, prompt_tokens={}, completion_tokens={}, {:.1}s)",
            completion.text.len(),
            role,
            completion.usage.prompt_tokens,
            completion.usage.completion_tokens,
            started.elapsed().as_secs_f64()
        );
        Ok(completion)
    }
}

/// The first line of a helper's output, for an error message.
fn clip(text: &str) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    let clipped: String = first.chars().take(300).collect();
    if clipped.len() < first.len() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

/// How one connection turns a prompt into text.
///
/// The implementations differ in everything that is not the prompt: one opens a socket,
/// waits out a server that is still waking and reads `choices[0].message.content`; the
/// other runs a local helper and reads one JSON object. What a caller sees is the same
/// [`LlmCompletion`], and that is the reason the trait exists — a fill can be measured
/// against either model without knowing which one answered.
#[async_trait]
pub trait CompletionBackend: Send + Sync {
    /// The name this backend logs and reports errors under.
    fn name(&self) -> &'static str;

    /// Complete `prompt` under `config`, returning the text and the backend's own usage.
    async fn complete(
        &self,
        config: &LlmConfig,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<LlmCompletion, ActorError>;
}

/// Every OpenAI-compatible endpoint: a hosted API, or a local server on the LAN.
///
/// This is the codebase's original client — the pooled HTTP client, the retry that rides
/// out a sleeping server, the per-role body, the `choices`/`usage` reply — moved behind
/// [`CompletionBackend`] unchanged. The **key guard and the `Authorization` header live
/// here**, because a bearer key is a property of this wire rather than of asking a model:
/// a guard that could not tell the difference is what made a keyless profile unusable.
pub struct OpenAiBackend {
    client: reqwest::Client,
}

impl OpenAiBackend {
    fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// Refuse a request whose profile carries no key.
    ///
    /// Only an `openai` profile is asked for one; an on-device profile has nothing to
    /// authenticate to.
    fn require_key(config: &LlmConfig) -> Result<(), ActorError> {
        if config.provider.needs_api_key() && config.api_key.is_empty() {
            return Err(ActorError::Internal(
                "LLM API key not configured. Please set your DeepSeek API key in settings."
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Refuse a profile that does not speak this wire, for the request structures only it has.
    ///
    /// `messages`, `tools` and `stream` are OpenAI wire vocabulary. A profile on another
    /// provider is told so in one sentence rather than being sent a request its backend
    /// cannot serve; the one-shot completion, which every provider does have, is the path
    /// that stays open.
    fn require_wire(config: &LlmConfig) -> Result<(), ActorError> {
        if config.provider == LlmProvider::OpenAi {
            Ok(())
        } else {
            Err(ActorError::Internal(format!(
                "LLM: a chat, tool or streaming request needs an OpenAI-compatible `base` profile, \
                 and it is `{}` ({}). Assign an `openai` profile to `base`, or send a one-shot \
                 completion instead.",
                config.provider.as_str(),
                config.model
            )))
        }
    }

    /// A POST whose body is resent while — and only while — nothing was generated.
    ///
    /// Retries the failures a sleeping server produces: connection refused or
    /// reset, a connect that never completes, and the statuses that mean "not
    /// ready yet" (408, 425, 429, 5xx). A definitive answer, error or not, is
    /// returned to the caller unchanged: a 4xx means the server read the request
    /// and refused it, and re-sending a multi-kilobyte prompt would only ask
    /// again for the same refusal.
    ///
    /// `what` names the request in the log and the final error, so the four call
    /// structures stay distinguishable in `llm.log`.
    ///
    /// `api_key` travels with the call rather than being read off the actor: each
    /// role may point at a profile with its own endpoint and its own key.
    async fn post_with_retry(
        &self,
        url: &str,
        api_key: &str,
        body: &Value,
        what: &str,
    ) -> Result<reqwest::Response, ActorError> {
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let sent = self
                .client
                .post(url)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("Content-Type", "application/json")
                .json(body)
                .send()
                .await;

            match sent {
                // A success *or* a definitive error: the caller owns the answer.
                Ok(response) if !Self::is_retryable_status(response.status()) => {
                    return Ok(response);
                }
                Ok(response) => {
                    let status = response.status();
                    // Drain the body so the connection can go back to the pool.
                    // The answer is not what we are retrying for.
                    let _ = response.bytes().await;
                    if attempt >= LLM_RETRY_ATTEMPTS {
                        return Err(ActorError::Internal(format!(
                            "{what} failed: HTTP {status} after {attempt} attempts"
                        )));
                    }
                    let delay = Self::retry_delay_ms(attempt);
                    tracing::warn!(
                        "[LLM] {} got HTTP {} (attempt {}/{}), retrying in {} ms",
                        what,
                        status,
                        attempt,
                        LLM_RETRY_ATTEMPTS,
                        delay
                    );
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(error) if Self::is_retryable_error(&error) => {
                    if attempt >= LLM_RETRY_ATTEMPTS {
                        return Err(ActorError::Internal(format!(
                            "{what} failed: {error} after {attempt} attempts"
                        )));
                    }
                    let delay = Self::retry_delay_ms(attempt);
                    tracing::warn!(
                        "[LLM] {} transport error (attempt {}/{}): {}, retrying in {} ms",
                        what,
                        attempt,
                        LLM_RETRY_ATTEMPTS,
                        error,
                        delay
                    );
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                // A builder error, or a transport error that retrying cannot fix.
                Err(error) => {
                    return Err(ActorError::Internal(format!("{what} failed: {error}")));
                }
            }
        }
    }

    /// A one-shot completion over HTTP.
    ///
    /// `config` is the profile's entry — model, endpoint, key, budget and temperature
    /// all come from it, so a user who points planning at a local server gets the local
    /// endpoint, not just the local model name on the cloud endpoint.
    async fn complete_http(
        &self,
        config: &LlmConfig,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<LlmCompletion, ActorError> {
        // The key guard, moved here from the actor: it protects the `Authorization`
        // header this backend is about to set, and it asks the provider whether a key
        // is even part of its wire.
        Self::require_key(config)?;

        // PLANNING REQUESTS: JSON-Object mode + anti-repetition sampling.
        //
        // History (verified live 2026-08-18):
        // 1. `deepseek-chat` drifted across output structures → pinned to
        //    `response_format: {"type":"json_object"}` with a fixed envelope.
        // 2. With pure `temperature: 0` (greedy), the model entered a
        //    repetitive-degeneration loop (same `use rmcp::service::…` lines
        //    emitted ~200× inside one content string) and exhausted the 4096
        //    token budget — truncated mid-token → invalid JSON → "no usable
        //    steps" (exact body captured in rejected-body.json).
        //
        // Fix: small nonzero temperature (a planning profile is migrated with
        // 0.2) jolts the sampler out of a loop while staying near-deterministic,
        // plus OpenAI-compatible repetition penalties (verified accepted by the
        // API), and a larger output budget so a resolved (non-looping) answer —
        // which routinely outgrows a 4096-token chat budget — never truncates.
        // The envelope stays fixed (json_object): the structure guarantee is
        // preserved. The temperature and the budget are the entry's, so both are
        // still the user's to set per profile.
        let body = request_body_for(config, prompt, role);

        // Time the round trip. A coding prompt here is ~46 k chars and can sit
        // in prefill for a minute; without a duration in the log a slow request
        // and a wedged one are indistinguishable from the outside.
        let started = std::time::Instant::now();
        let response = self
            .post_with_retry(&config.api_url, &config.api_key, &body, "LLM request")
            .await?;

        let status = response.status();
        tracing::info!("[LLM] Response status: {}", status);
        let json: Value = response
            .json()
            .await
            .map_err(|e| ActorError::Internal(format!("LLM response parse failed: {}", e)))?;

        // DIAGNOSTIC: log the finish_reason so truncation (finish_reason=length,
        // the repetitive-degeneration failure mode) is visible in the log
        // instead of being silently swallowed by the "no usable steps" path.
        let finish_reason = json["choices"][0]["finish_reason"]
            .as_str()
            .unwrap_or("")
            .to_string();
        tracing::info!("[LLM] finish_reason: {}", finish_reason);

        // Explicit truncation error: finish_reason == "length" means the model
        // ran out of tokens (verified live: the 14291-char repetitive-gen body
        // was cut off mid-token, producing invalid JSON that simply looked like
        // "no usable steps"). Surface it as a real error so the caller can
        // distinguish a truncated response from a genuine parse failure.
        if finish_reason == "length" {
            return Err(ActorError::Internal(
                "LLM response truncated (finish_reason=length)".to_string(),
            ));
        }

        if !status.is_success() {
            return Err(ActorError::Internal(format!(
                "LLM API error ({}): {}",
                status,
                json.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown")
            )));
        }

        let content = OpenAiBackend::extract_completion_text(&json)
            .ok_or_else(|| ActorError::Internal("LLM response missing content".to_string()))?;

        // Guard: reject empty content responses (DeepSeek sometimes returns "")
        if content.is_empty() {
            // The duration belongs in this line above all: an empty reply after
            // 60 s of prefill is a different fault from an empty reply in 200 ms.
            tracing::error!(
                "[LLM] Empty content response received (role={:?}, prompt_len={}, finish_reason={}, {:.1}s)",
                role,
                prompt.len(),
                finish_reason,
                started.elapsed().as_secs_f64()
            );
            return Err(ActorError::Internal(
                "LLM returned empty response. This may indicate an API key issue or rate limiting."
                    .to_string(),
            ));
        }

        // One line an operator can follow: what came back, how long it took, and
        // what the server says it billed. `usage` is the server's own count —
        // a backend that omits it logs 0 rather than a guess.
        let usage_json = &json["usage"];
        let usage = LlmUsage {
            prompt_tokens: usage_json["prompt_tokens"].as_u64().unwrap_or(0),
            completion_tokens: usage_json["completion_tokens"].as_u64().unwrap_or(0),
        };
        tracing::info!(
            "[LLM] Complete response: {} chars (role={:?}, prompt_tokens={}, completion_tokens={}, finish_reason={}, {:.1}s)",
            content.len(),
            role,
            usage.prompt_tokens,
            usage.completion_tokens,
            finish_reason,
            started.elapsed().as_secs_f64()
        );
        Ok(LlmCompletion {
            text: content,
            usage,
        })
    }

    /// Extract the assistant's textual answer from a chat-completion JSON.
    ///
    /// DeepSeek v4 reasoning models (deepseek-v4-pro / deepseek-v4-flash)
    /// put the chain-of-thought in `reasoning_content` and the final answer
    /// in `content`. NEVER concatenate the two: for planning prompts the
    /// final `content` is a JSON array, and appending the reasoning text
    /// makes the whole string invalid JSON (serde rejects it → template
    /// fallback → "LLM unavailable"). Prefer `content` alone; use
    /// `reasoning_content` only when `content` is empty.
    fn extract_completion_text(json: &Value) -> Option<String> {
        if let Some(c) = json["choices"][0]["message"]["content"].as_str() {
            let c = c.trim();
            if !c.is_empty() {
                return Some(c.to_string());
            }
        }
        if let Some(r) = json["choices"][0]["message"]["reasoning_content"].as_str() {
            let r = r.trim();
            if !r.is_empty() {
                return Some(r.to_string());
            }
        }
        None
    }

    /// Does this status mean "ask again", as opposed to "here is your answer"?
    ///
    /// 429 is a rate limit — the server is up but the request was not served, so
    /// nothing was generated and asking again is the documented response. 408
    /// and 425 are timeout/too-early in the same sense. 5xx other than 501 (not
    /// implemented) are the server saying it could not answer; a server that has
    /// just woken often answers 502/503 until its backend is up.
    fn is_retryable_status(status: reqwest::StatusCode) -> bool {
        matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
    }

    /// Did the request die before the model could have seen it?
    ///
    /// `is_connect` is the wake-from-sleep case — refused, reset, or unreachable
    /// during the handshake. `is_timeout` includes the connect budget above
    /// (`reqwest` does not make those flags exclusive). `is_request` covers a
    /// connection dropped mid-upload and a body interrupted before any response.
    /// In all three no completion was generated, so a resend costs only time.
    fn is_retryable_error(error: &reqwest::Error) -> bool {
        error.is_connect() || error.is_timeout() || error.is_request()
    }

    /// 250, 500, 1000 … — the backoff before the attempt *after* `attempt`.
    ///
    /// The shift is clamped because the exponent comes from a loop counter, and
    /// an unbounded one would overflow before it was ever reached.
    fn retry_delay_ms(attempt: u32) -> u64 {
        LLM_RETRY_BASE_DELAY_MS.saturating_mul(1u64 << attempt.saturating_sub(1).min(10))
    }
}

#[async_trait]
impl CompletionBackend for OpenAiBackend {
    fn name(&self) -> &'static str {
        "openai"
    }

    async fn complete(
        &self,
        config: &LlmConfig,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<LlmCompletion, ActorError> {
        self.complete_http(config, prompt, role).await
    }
}

/// Actor that manages LLM completions.
pub struct LlmActor {
    configs: LlmRoleConfigs,
    /// The HTTP backends' transport. Each role may name a different endpoint, so the
    /// body and the key are read per request; the pooled client is shared.
    openai: OpenAiBackend,
    /// The on-device backend. Stateless: the helper process is per request.
    afm: AppleFoundationModelsBackend,
}

impl LlmActor {
    /// Public one-shot completion used by coordinator-side flows (e.g. HAL
    /// fix propose). Delegates to the internal `complete` so the async HTTP
    /// handling stays in one place.
    pub async fn complete_prompt(
        &self,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<String, crate::actors::ActorError> {
        self.complete(prompt, role).await.map(|c| c.text)
    }

    /// Same one-shot completion as [`Self::complete_prompt`], but returns the provider's
    /// own [`LlmUsage`] alongside the text so a caller can record what the request cost
    /// rather than estimate it from character counts. Used by the live measurement harness.
    pub async fn complete_prompt_with_usage(
        &self,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<LlmCompletion, crate::actors::ActorError> {
        self.complete(prompt, role).await
    }
    pub fn new(configs: LlmRoleConfigs) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(LLM_REQUEST_TIMEOUT_SECS))
            // The total budget is 900 s so a long local generation is not cut
            // off; the connect budget is separate and short so a socket that is
            // not there fails in seconds and the retry below can get on with it.
            .connect_timeout(Duration::from_secs(LLM_CONNECT_TIMEOUT_SECS))
            .build()
            .expect("Failed to create HTTP client");
        Self {
            configs,
            openai: OpenAiBackend::new(client),
            afm: AppleFoundationModelsBackend,
        }
    }

    /// Complete one prompt, on whichever backend the role's profile names.
    ///
    /// Everything provider-neutral happens here, and only once: the prompt is written to
    /// the rolling prompt log — the prompt itself, not its length, because the text is
    /// what shows whether an instruction a reply ignored (`open each bus at the TODO`)
    /// was actually in the payload that went out — and the entry line names the provider
    /// alongside the model and the budget. What is left to a backend is only what its
    /// wire makes of the request.
    async fn complete(
        &self,
        prompt: &str,
        role: LlmModelRole,
    ) -> Result<LlmCompletion, ActorError> {
        let config = self.configs.for_role(role);
        tracing::info!(
            "[LLM] Complete: role={:?}, provider={}, model={}, prompt_len={}, max_tokens={}, endpoint={}",
            role,
            config.provider.as_str(),
            config.model,
            prompt.len(),
            config.max_tokens,
            config.api_url
        );
        if let Some(path) = keep_prompt(role, prompt) {
            tracing::info!("[LLM] prompt saved to {}", path.display());
        }
        self.backend(config).complete(config, prompt, role).await
    }

    /// The backend a profile names.
    ///
    /// The choice is the profile's, not the actor's: two roles can point at two
    /// providers, and one request never has to know which is which beyond this line.
    fn backend(&self, config: &LlmConfig) -> &dyn CompletionBackend {
        match config.provider {
            LlmProvider::OpenAi => &self.openai,
            LlmProvider::AppleFoundationModels => &self.afm,
        }
    }

    /// The body one role sends, with the model, budget and sampling settings of
    /// the profile that role is assigned to.
    ///
    /// Kept on the actor for the sampling tests, which assert the wire body without a
    /// network call (`coding_sends_no_repetition_penalties`, below); the OpenAI backend
    /// builds the same body from the same function.
    #[cfg(test)]
    fn request_body(&self, prompt: &str, role: LlmModelRole) -> Value {
        request_body_for(self.configs.for_role(role), prompt, role)
    }
}

/// The body one role sends, with the model, budget and sampling settings of
/// the profile that role is assigned to.
///
/// Split out of `complete` so the sampling knobs can be asserted without a
/// network call (`coding_sends_no_repetition_penalties`, below).
///
/// Everything that differs *between* profiles — model, output budget,
/// temperature — is read from the entry, never from the role: two profiles
/// may name the same model with different settings, and the user's choice has
/// to be the one that reaches the wire. What stays here is what a role
/// *means*: Planning asks for the JSON envelope and carries the
/// anti-repetition guard.
fn request_body_for(config: &LlmConfig, prompt: &str, role: LlmModelRole) -> Value {
    let mut body = match role {
        // Structured JSON planning: json_object envelope + anti-repetition
        // sampling (see the note in `complete`).
        LlmModelRole::Planning => serde_json::json!({
            "model": config.model,
            "messages": [
                {"role": "user", "content": prompt}
            ],
            "max_tokens": config.max_tokens,
            "temperature": config.temperature,
            "frequency_penalty": 0.3,
            "presence_penalty": 0.3,
            "response_format": { "type": "json_object" },
            "stream": false,
        }),
        // Coding (source generation/fixes), Free-form conversation (AppSpec
        // brainstorm turns + summary/spec drafting) and the Default agent
        // loop are all plain completions: the entry's model, output budget
        // and temperature and nothing else.
        //
        // NO `response_format` — DeepSeek rejects json_object mode whenever
        // the prompt doesn't ask for JSON (HTTP 400 "Prompt must contain the
        // word 'json'..."), which is why only the planning arm carries it.
        //
        // NO repetition penalties here (measured 2026-10-20, Qwen3.8-27B-4bit,
        // rapid-mlx 0.15.7, one 10,575-token file-rewrite prompt, temp 0.2,
        // three runs per arm interleaved, arms differing in nothing else):
        //   no penalties           → 96 lines, longest line 103, byte-identical
        //                            in all three runs
        //   frequency/presence 0.3 → collapsed in all three: a 4,050-char line
        //                            of `using namespace sht_esp_idf_components_
        //                            sensirion_…` repeated, a 1,479-char line of
        //                            literal `\n` escapes, and a 1,337-char line
        //                            carrying 19 code fences
        // The literal `\n` is the tell: the model still wanted a newline, could
        // not emit the newline token, and wrote the two-character escape instead.
        // A frequency penalty is subtracted in proportion to how often the
        // token has already occurred, and in code `\n` occurs more than any
        // other token: by the time a reply is a few thousand tokens old the
        // newline is the most penalised token in the vocabulary, so the model
        // cannot end the line and can only keep appending. That is exactly the
        // structure of the two captured collapses (0 newlines in a 4.4 KB reply;
        // 20 newlines in a 27.5 KB reply) and why they only ever happened to
        // long replies. A loop is the symptom these penalties were meant to
        // cure; in code they are what makes it unescapable.
        //
        // The Planning arm's own history read the other way ("reproduced at temperature 0 on JSON,
        // where there is no newline-saturated distribution to distort"), and that is the reading
        // this measurement corrects: a plan is *code inside JSON strings*, so a newline is the
        // two-character escape and quotes and braces repeat — the same kind of token, the same
        // proportional penalty. Measured 2026-11-07, same 1.7 k-char fill prompt, temp 0.2,
        // thinking off, nothing else differing:
        //   penalties 0.3 → three files of real code, then `class AirQuality : public
        //                   Actor<AirQuality> {` repeated to `finish_reason=length` at 544 tokens,
        //                   JSON unparseable
        //   no penalties  → `finish_reason=stop`, 1,579 tokens, valid JSON, all 7 files real code
        // So Planning carries them as a switch rather than as doctrine:
        // `disable_repetition_penalties` drops them (a local Qwen3 profile sets it)
        // and DeepSeek — whose planning loop they were added for — keeps them.
        LlmModelRole::Coding | LlmModelRole::Freeform | LlmModelRole::Default => {
            serde_json::json!({
                "model": config.model,
                "messages": [
                    {"role": "user", "content": prompt}
                ],
                "max_tokens": config.max_tokens,
                "temperature": config.temperature,
                "stream": false,
            })
        }
    };
    // A thinking-capable model must be told not to reason: its trace lands in `content`, so a
    // structured plan prompt otherwise spends the whole budget on prose and returns no JSON.
    // Servers that do not know the field ignore it, which is why the config, not the model name,
    // decides — see `LlmConfig::disable_thinking`.
    if config.disable_thinking {
        body["chat_template_kwargs"] = serde_json::json!({ "enable_thinking": false });
        // Ollama honours `reasoning_effort` and ignores `chat_template_kwargs`; Rapid-MLX is
        // the reverse. Sending both lets the switch work on whichever backend `api_url` is.
        body["reasoning_effort"] = serde_json::json!("none");
    }
    // The anti-repetition penalties are what make a local Qwen3 loop in JSON
    // string content (measured; see `LlmConfig::disable_repetition_penalties`). Nothing else
    // in the body changes when they are dropped.
    if config.disable_repetition_penalties {
        if let Some(object) = body.as_object_mut() {
            object.remove("frequency_penalty");
            object.remove("presence_penalty");
        }
    }
    body
}

impl LlmActor {
    /// Sanitize a role string to one of the valid OpenAI/DeepSeek API roles.
    /// Maps unknown roles (e.g. "error") to "user" to prevent API rejection.
    fn sanitize_role(role: &str) -> &str {
        match role {
            "system" | "user" | "assistant" | "tool" | "latest_reminder" => role,
            _ => {
                tracing::warn!("LLM: sanitizing unknown role '{}' to 'user'", role);
                "user"
            }
        }
    }

    /// Send a completion request with a full messages array (system + history + user).
    async fn complete_with_messages(
        &self,
        messages: &[crate::subsystems::chat::chat::ChatMessageData],
    ) -> Result<String, ActorError> {
        // The agent loop and chat use the base entry: one connection, one key,
        // one budget for every turn of a conversation.
        let config = &self.configs.base;
        // Only an `openai` profile can serve this structure, and only with a key: `messages`
        // and `tools` are that wire's vocabulary, and the guard that asks for the key
        // belongs to the backend that would send it.
        OpenAiBackend::require_wire(config)?;
        OpenAiBackend::require_key(config)?;

        let api_messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                serde_json::json!({
                    "role": Self::sanitize_role(&m.role),
                    "content": m.content,
                })
            })
            .collect();

        tracing::info!(
            "[LLM] CompleteWithMessages: model={}, msgs={}, url={}",
            config.model,
            api_messages.len(),
            config.api_url
        );
        if let Some(last) = messages.last() {
            tracing::info!(
                "[LLM]   last message: role={}, content={}",
                last.role,
                &last.content.chars().take(200).collect::<String>()
            );
        }

        let mut body = serde_json::json!({
            "model": config.model,
            "messages": api_messages,
            "max_tokens": config.max_tokens,
            "temperature": config.temperature,
            "stream": false,
        });
        // The agent loop runs on the same profile as every other base request, so
        // it obeys the same switch: a thinking-capable model must be told not to
        // reason here too, or the trace crowds the answer out of `content`.
        if config.disable_thinking {
            body["chat_template_kwargs"] = serde_json::json!({ "enable_thinking": false });
            // Ollama honours `reasoning_effort` and ignores `chat_template_kwargs`; Rapid-MLX is
            // the reverse. Sending both lets the switch work on whichever backend `api_url` is.
            body["reasoning_effort"] = serde_json::json!("none");
        }

        let response = self
            .openai
            .post_with_retry(
                &config.api_url,
                &config.api_key,
                &body,
                "LLM completion request",
            )
            .await?;

        let status = response.status();
        tracing::info!("[LLM] Response status: {}", status);
        let json: Value = response
            .json()
            .await
            .map_err(|e| ActorError::Internal(format!("LLM response parse failed: {}", e)))?;

        if !status.is_success() {
            return Err(ActorError::Internal(format!(
                "LLM API error ({}): {}",
                status,
                json.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown")
            )));
        }

        let content = OpenAiBackend::extract_completion_text(&json)
            .ok_or_else(|| ActorError::Internal("LLM response missing content".to_string()))?;

        // Guard: reject empty content responses (DeepSeek sometimes returns "")
        if content.is_empty() {
            tracing::error!("[LLM] Empty content response");
            return Err(ActorError::Internal(
                "LLM returned empty response. This may indicate an API key issue or rate limiting."
                    .to_string(),
            ));
        }

        tracing::info!(
            "[LLM] CompleteWithMessages response: {} chars",
            content.len()
        );
        Ok(content)
    }

    /// Send a completion request with messages AND tool definitions.
    /// Uses the OpenAI-compatible `tools` array that DeepSeek supports.
    /// Returns the raw JSON response so the caller can inspect `tool_calls`.
    async fn complete_with_tools(
        &self,
        messages: &[crate::subsystems::chat::chat::ChatMessageData],
        tools: &[ToolInfo],
    ) -> Result<String, ActorError> {
        // The tool loop is the base role: the profile assigned to `base` owns the
        // endpoint, the key, the model and the strict-mode switch.
        let config = &self.configs.base;
        // Only an `openai` profile can serve this structure, and only with a key: `messages`
        // and `tools` are that wire's vocabulary, and the guard that asks for the key
        // belongs to the backend that would send it.
        OpenAiBackend::require_wire(config)?;
        OpenAiBackend::require_key(config)?;

        let api_messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                serde_json::json!({
                    "role": Self::sanitize_role(&m.role),
                    "content": m.content,
                })
            })
            .collect();

        // Sanitize tool names for the OpenAI/DeepSeek API:
        // The API requires function names to match `^[a-zA-Z0-9_-]+$`,
        // but our tool names use slashes (e.g. "workspace/getFolders").
        // We replace invalid characters with underscores and maintain
        // a reverse map so we can translate tool_calls back to original names.
        let mut name_map: HashMap<String, String> = HashMap::new();

        // Deduplicate tools by sanitized name — the API rejects duplicate names.
        // This is a defensive measure in case the tool list from ToolRouter
        // contains duplicates (e.g. from overlapping MCP server definitions).
        let mut seen_names: HashMap<String, &ToolInfo> = HashMap::new();
        for t in tools {
            let sanitized: String = t
                .name
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            if let Some(existing) = seen_names.get(&sanitized) {
                tracing::warn!(
                    "[LLM] duplicate tool '{}' -> '{}', keeping '{}', dropping '{}'",
                    t.name,
                    sanitized,
                    existing.name,
                    t.name,
                );
                continue;
            }
            seen_names.insert(sanitized.clone(), t);
            name_map.insert(sanitized.clone(), t.name.clone());
        }

        let tool_count = seen_names.len();
        tracing::info!(
            "[LLM] Tool name sanitization: {} unique tools, map: {:?}",
            tool_count,
            name_map
                .iter()
                .map(|(k, v)| format!("{}->{}", k, v))
                .collect::<Vec<_>>()
        );

        let api_tools: Vec<serde_json::Value> = seen_names
            .into_iter()
            .map(|(sanitized, t)| {
                let mut tool_def = serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": sanitized,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                });

                // When strict mode is enabled, add "strict": true to each tool
                // definition and use the beta API endpoint.
                if config.strict_mode {
                    if let Some(func) = tool_def.get_mut("function") {
                        if let Some(obj) = func.as_object_mut() {
                            obj.insert("strict".to_string(), serde_json::json!(true));
                        }
                    }
                }

                tool_def
            })
            .collect();

        tracing::info!(
            "[LLM] CompleteWithTools: model={}, msgs={}, tools={} (unique={}), strict_mode={}",
            config.model,
            api_messages.len(),
            tools.len(),
            api_tools.len(),
            config.strict_mode,
        );
        if let Some(last) = messages.last() {
            tracing::info!(
                "[LLM]   last message: role={}, content={}",
                last.role,
                &last.content.chars().take(200).collect::<String>()
            );
        }

        // Determine the API URL — use beta endpoint when strict mode is enabled
        let api_url = if config.strict_mode {
            // Replace /v1/ with /beta/ in the URL path
            let beta_url = config.api_url.replace("/v1/", "/beta/");
            tracing::info!("[LLM] Strict mode: using beta API endpoint {}", beta_url);
            beta_url
        } else {
            config.api_url.clone()
        };
        tracing::info!("[LLM] API URL selected: {}", api_url);

        let mut body = serde_json::json!({
            "model": config.model,
            "messages": api_messages,
            "max_tokens": config.max_tokens,
            "temperature": config.temperature,
            "stream": false,
        });

        if !api_tools.is_empty() {
            body["tools"] = serde_json::json!(api_tools);
        }
        // Same switch as the one-shot paths: a thinking-capable model must answer
        // directly here too, or its reasoning trace takes the budget the tool call
        // needs.
        if config.disable_thinking {
            body["chat_template_kwargs"] = serde_json::json!({ "enable_thinking": false });
            // Ollama honours `reasoning_effort` and ignores `chat_template_kwargs`; Rapid-MLX is
            // the reverse. Sending both lets the switch work on whichever backend `api_url` is.
            body["reasoning_effort"] = serde_json::json!("none");
        }

        tracing::info!(
            "[LLM] Request body size: {} bytes",
            serde_json::to_string(&body).unwrap_or_default().len()
        );

        // Timed like `complete()`: the chat path holds the same ~50 KB prompt
        // and the same minute-long prefill, and without this the log shows a
        // request body and then silence.
        let started = std::time::Instant::now();
        let response = self
            .openai
            .post_with_retry(&api_url, &config.api_key, &body, "LLM chat request")
            .await?;

        let status = response.status();
        let json: Value = response
            .json()
            .await
            .map_err(|e| ActorError::Internal(format!("LLM response parse failed: {}", e)))?;

        if !status.is_success() {
            let err_msg = json
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            tracing::error!(
                "LLM API error ({}): {} after {:.1}s",
                status,
                err_msg,
                started.elapsed().as_secs_f64()
            );
            return Err(ActorError::Internal(format!(
                "LLM API error ({}): {}",
                status, err_msg
            )));
        }

        // One line per exchange, before the tool-call branches below split into
        // three return paths — so every kind of answer is timed and counted.
        let usage = &json["usage"];
        tracing::info!(
            "[LLM] CompleteWithTools response: status={}, prompt_tokens={}, completion_tokens={}, finish_reason={}, {:.1}s",
            status,
            usage["prompt_tokens"].as_u64().unwrap_or(0),
            usage["completion_tokens"].as_u64().unwrap_or(0),
            json["choices"][0]["finish_reason"].as_str().unwrap_or(""),
            started.elapsed().as_secs_f64()
        );

        // ── Step 1: Check for native JSON tool_calls ──
        if let Some(tool_calls) = json["choices"][0]["message"]["tool_calls"].as_array() {
            if !tool_calls.is_empty() {
                tracing::info!(
                    "[LLM] STEP 1: Found {} native JSON tool_calls",
                    tool_calls.len()
                );
                return self.build_tool_calls_response(&json, &name_map);
            } else {
                tracing::info!("[LLM] STEP 1: tool_calls array present but empty");
            }
        } else {
            tracing::info!("[LLM] STEP 1: No native tool_calls field in response");
        }

        // ── Step 2: Check for XML/Claude-format tool calls in content ──
        if let Some(content) = json["choices"][0]["message"]["content"].as_str() {
            tracing::info!(
                "[LLM] STEP 2: Checking for XML tool calls in content ({} chars)",
                content.len()
            );
            if let Some(xml_tool_calls) = Self::parse_xml_tool_calls(content) {
                tracing::info!(
                    "[LLM] STEP 2: Found {} XML-format tool call(s), converting to synthetic tool_calls",
                    xml_tool_calls.len()
                );

                // Build a synthetic message with tool_calls
                let mut msg = json["choices"][0]["message"].clone();
                msg["tool_calls"] = serde_json::json!(xml_tool_calls);
                // Clear the content since we're treating this as a tool call response
                msg["content"] = serde_json::Value::Null;

                // Translate sanitized function names back to original names
                if let Some(calls) = msg["tool_calls"].as_array_mut() {
                    for tc in calls.iter_mut() {
                        if let Some(sanitized) = tc["function"]["name"].as_str() {
                            if let Some(original) = name_map.get(sanitized) {
                                tc["function"]["name"] = serde_json::json!(original);
                            }
                        }
                    }
                }

                let msg_with_tools = serde_json::to_string(&msg).map_err(|e| {
                    ActorError::Internal(format!("Failed to serialize synthetic tool_calls: {}", e))
                })?;
                return Ok(msg_with_tools);
            } else {
                tracing::info!("[LLM] STEP 2: No XML tool calls found in content");
            }
        }

        // ── Step 3: Normal text response ──
        tracing::info!("[LLM] STEP 3: Normal text response");
        let content = OpenAiBackend::extract_completion_text(&json)
            .ok_or_else(|| ActorError::Internal("LLM response missing content".to_string()))?;

        // Guard: reject empty content responses (DeepSeek sometimes returns "")
        if content.is_empty() {
            tracing::error!("[LLM] Empty content response");
            return Err(ActorError::Internal(
                "LLM returned empty response. This may indicate an API key issue or rate limiting."
                    .to_string(),
            ));
        }

        tracing::info!("[LLM] Text response: {} chars", content.len());
        Ok(content)
    }

    /// Build a tool_calls response string from the JSON response, translating
    /// sanitized function names back to original names.
    fn build_tool_calls_response(
        &self,
        json: &Value,
        name_map: &HashMap<String, String>,
    ) -> Result<String, ActorError> {
        let mut msg = json["choices"][0]["message"].clone();
        if let Some(calls) = msg["tool_calls"].as_array_mut() {
            for tc in calls.iter_mut() {
                if let Some(sanitized) = tc["function"]["name"].as_str() {
                    if let Some(original) = name_map.get(sanitized) {
                        tc["function"]["name"] = serde_json::json!(original);
                    }
                }
            }
        }
        let tool_count = msg["tool_calls"].as_array().map(|a| a.len()).unwrap_or(0);
        let tool_names: Vec<String> = msg["tool_calls"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|tc| tc["function"]["name"].as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        tracing::info!(
            "[LLM] build_tool_calls_response: {} tool calls: {:?}",
            tool_count,
            tool_names
        );
        let msg_with_tools = serde_json::to_string(&msg).map_err(|e| {
            ActorError::Internal(format!("Failed to serialize tool_calls response: {}", e))
        })?;
        Ok(msg_with_tools)
    }

    /// Parse XML/Claude-format tool calls from a response content string.
    ///
    /// DeepSeek sometimes returns tool calls in this format instead of the
    /// native JSON `tool_calls` field:
    ///
    /// ```xml
    /// <｜DSML｜function_calls>
    ///   <｜DSML｜invoke name="get_weather">
    ///     <｜DSML｜parameter name="location" string="true">San Francisco</｜DSML｜parameter>
    ///   </｜DSML｜invoke>
    /// </｜DSML｜function_calls>
    /// ```
    ///
    /// The marker is not stable across models or turns: the wrapper tag may be
    /// `function_calls`, `calls`, or absent; the pipes are sometimes doubled
    /// (`<｜｜DSML｜｜ invoke …>`) and sometimes ASCII; and a space may follow the marker.
    /// Only the `invoke`/`parameter` tags are required, so all of those parse.
    ///
    /// Returns `None` if no XML tool calls are found.
    fn parse_xml_tool_calls(content: &str) -> Option<Vec<Value>> {
        // Every real tool call carries an `invoke` tag; bail early on prose.
        if !content.contains("invoke") {
            return None;
        }

        // DeepSeek emits `<｜DSML｜invoke …>`; observed output also uses doubled
        // full-width pipes and a space (`<｜｜DSML｜｜ invoke …>`), and some models
        // drop the prefix entirely (`<invoke …>`). The optional prefix tolerates
        // all three, plus ASCII pipes.
        const PFX: &str = r"(?:[｜|]{1,2}DSML[｜|]{1,2}\s*)?";

        // Find all invoke blocks
        let mut tool_calls = Vec::new();
        let mut call_id_counter = 0u64;

        // Split on invoke tags to extract each tool call
        let invoke_re = Regex::new(
            r#"(?s)<@P@invoke\s+name\s*=\s*"([^"]+)"\s*>(.*?)</@P@invoke>"#
                .replace("@P@", PFX)
                .as_str(),
        )
        .ok()?;

        for cap in invoke_re.captures_iter(content) {
            let function_name = cap.get(1)?.as_str().to_string();
            let params_body = cap.get(2)?.as_str();

            // Parse parameters
            let param_re = Regex::new(
                r#"(?s)<@P@parameter\s+name\s*=\s*"([^"]+)"(?:\s+string\s*=\s*"(true|false)")?\s*>(.*?)</@P@parameter>"#.replace("@P@", PFX).as_str()
            ).ok()?;

            let mut args = serde_json::Map::new();
            for param_cap in param_re.captures_iter(params_body) {
                let param_name = param_cap.get(1)?.as_str().to_string();
                let param_value = param_cap.get(3)?.as_str().to_string();
                args.insert(param_name, serde_json::json!(param_value));
            }

            call_id_counter += 1;
            tool_calls.push(serde_json::json!({
                "id": format!("call_xml_{}", call_id_counter),
                "type": "function",
                "function": {
                    "name": function_name,
                    "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string()),
                }
            }));
        }

        if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        }
    }

    /// Send a streaming completion request to the LLM API.
    async fn stream_complete(
        &self,
        prompt: &str,
    ) -> Result<tokio::sync::mpsc::Receiver<String>, ActorError> {
        // Streaming is a base-role request: the agent loop's own connection.
        let config = &self.configs.base;
        // SSE is this wire's, and a stream is only worth opening with a key to send.
        OpenAiBackend::require_wire(config)?;
        OpenAiBackend::require_key(config)?;
        let mut body = serde_json::json!({
            "model": config.model,
            "messages": [
                {"role": "user", "content": prompt}
            ],
            "max_tokens": config.max_tokens,
            "temperature": config.temperature,
            "stream": true,
        });
        if config.disable_thinking {
            body["chat_template_kwargs"] = serde_json::json!({ "enable_thinking": false });
            // Ollama honours `reasoning_effort` and ignores `chat_template_kwargs`; Rapid-MLX is
            // the reverse. Sending both lets the switch work on whichever backend `api_url` is.
            body["reasoning_effort"] = serde_json::json!("none");
        }

        let response = self
            .openai
            .post_with_retry(
                &config.api_url,
                &config.api_key,
                &body,
                "LLM stream request",
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            let text = response
                .text()
                .await
                .unwrap_or_else(|_| "unknown".to_string());
            return Err(ActorError::Internal(format!(
                "LLM API error ({}): {}",
                status, text
            )));
        }

        let (tx, rx) = tokio::sync::mpsc::channel(256);

        tokio::spawn(async move {
            let mut stream = response.bytes_stream();
            use futures::StreamExt;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        // Parse SSE format: "data: {...}\n\n"
                        for line in text.lines() {
                            if let Some(data) = line.strip_prefix("data: ") {
                                if data == "[DONE]" {
                                    return;
                                }
                                if let Ok(json) = serde_json::from_str::<Value>(data) {
                                    if let Some(content) =
                                        json["choices"][0]["delta"]["content"].as_str()
                                    {
                                        let _ = tx.send(content.to_string()).await;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("LLM stream error: {}", e);
                        break;
                    }
                }
            }
        });

        Ok(rx)
    }
}

#[async_trait]
impl Actor for LlmActor {
    type Message = LlmMessage;

    async fn handle(&mut self, msg: Self::Message) {
        match msg {
            LlmMessage::Complete {
                prompt,
                role,
                reply_to,
            } => {
                let result = self.complete(&prompt, role).await.map(|c| c.text);
                let _ = reply_to.send(result);
            }
            LlmMessage::CompleteWithUsage {
                prompt,
                role,
                reply_to,
            } => {
                let result = self.complete(&prompt, role).await;
                let _ = reply_to.send(result);
            }
            LlmMessage::CompleteDefault { prompt, reply_to } => {
                let result = self
                    .complete(&prompt, LlmModelRole::Default)
                    .await
                    .map(|c| c.text);
                let _ = reply_to.send(result);
            }
            LlmMessage::CompleteWithMessages { messages, reply_to } => {
                let result = self.complete_with_messages(&messages).await;
                let _ = reply_to.send(result);
            }
            LlmMessage::CompleteWithTools {
                messages,
                tools,
                reply_to,
            } => {
                let result = self.complete_with_tools(&messages, &tools).await;
                let _ = reply_to.send(result);
            }
            LlmMessage::Stream { prompt, reply_to } => {
                let result = self.stream_complete(&prompt).await;
                let _ = reply_to.send(result);
            }
            LlmMessage::UpdateConfig { configs, reply_to } => {
                tracing::info!(
                    "LlmActor: updating config (base={}, planning={}, coding={})",
                    configs.base.model,
                    configs.planning.model,
                    configs.coding.model
                );
                self.configs = configs;
                let _ = reply_to.send(Ok(()));
            }
        }
    }
}

/// Write one outgoing prompt to the rolling prompt log, and return its path.
///
/// The prompt itself, not a summary: the log line in `complete` reports the
/// size, but the text is what shows what was actually asked — an instruction a
/// reply ignored, a component a plan dropped, a `TODO` a fill left in place.
/// When a reply comes back wrong, the question is the first thing to read.
///
/// Best-effort throughout: a diagnostic that cannot be written must never fail
/// the request that was about to send it, so every filesystem error comes back
/// as `None`.
pub(crate) fn keep_prompt(role: LlmModelRole, prompt: &str) -> Option<PathBuf> {
    keep_prompt_under(&prompt_log_root(), role, prompt)
}

/// [`keep_prompt`] against an explicit directory, so a test can read what it wrote.
pub(crate) fn keep_prompt_under(root: &Path, role: LlmModelRole, prompt: &str) -> Option<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // Role and length in the name, so `ls` answers "was this the long coding
    // prompt or the short review one?" without opening anything.
    let path = root.join(format!(
        "{stamp}-{}-{}.txt",
        role_slug(role),
        prompt.chars().count()
    ));
    std::fs::create_dir_all(root).ok()?;
    std::fs::write(&path, prompt).ok()?;
    prune_prompts(root, KEPT_PROMPTS);
    Some(path)
}

/// Where [`keep_prompt`] writes: `<config>/logs/prompts/`, beside the other
/// per-run diagnostics.
fn prompt_log_root() -> PathBuf {
    crate::config::config_dir().join("logs").join("prompts")
}

/// The role as a filename component: `base`, `planning`, `coding`, `freeform`.
fn role_slug(role: LlmModelRole) -> &'static str {
    match role {
        LlmModelRole::Default => "base",
        LlmModelRole::Planning => "planning",
        LlmModelRole::Coding => "coding",
        LlmModelRole::Freeform => "freeform",
    }
}

/// Drop the oldest kept prompts beyond `keep`.
///
/// The filename starts with the epoch millisecond it was written at, so sorting
/// the names sorts them chronologically and no metadata has to be read.
fn prune_prompts(root: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for stale in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(stale);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server's usage, when absent, is zeros — a caller must not mistake a missing
    /// `usage` object for a zero-cost request.
    #[test]
    fn usage_defaults_to_zero() {
        assert_eq!(LlmUsage::default().total(), 0);
        assert_eq!(
            LlmUsage {
                prompt_tokens: 7,
                completion_tokens: 5,
            }
            .total(),
            12
        );
    }

    /// The statuses a waking server produces are retried; a definitive answer
    /// is not. The 4xx arm is the one that matters: a refused prompt must not
    /// be sent again, or a user pays for it twice.
    #[test]
    fn only_not_ready_statuses_are_retried() {
        for retryable in [408, 425, 429, 500, 502, 503, 504] {
            let status = reqwest::StatusCode::from_u16(retryable).unwrap();
            assert!(
                OpenAiBackend::is_retryable_status(status),
                "{retryable} means the request produced nothing and should be retried"
            );
        }

        for final_answer in [200, 201, 400, 401, 402, 403, 404, 422, 501] {
            let status = reqwest::StatusCode::from_u16(final_answer).unwrap();
            assert!(
                !OpenAiBackend::is_retryable_status(status),
                "{final_answer} is the server's answer; resending cannot change it"
            );
        }
    }

    /// The backoff the retry actually sleeps: 250, 500, 1000 — the values a
    /// wake-from-sleep window is sized against.
    #[test]
    fn backoff_doubles_per_attempt() {
        assert_eq!(OpenAiBackend::retry_delay_ms(1), 250);
        assert_eq!(OpenAiBackend::retry_delay_ms(2), 500);
        assert_eq!(OpenAiBackend::retry_delay_ms(3), 1000);
        // Clamped rather than overflowing if the attempt count ever grows.
        assert_eq!(OpenAiBackend::retry_delay_ms(u32::MAX), 250 * 1024);
    }

    #[test]
    fn test_parse_xml_tool_calls_simple() {
        let content = r#"I'll look up the weather for you.

<｜DSML｜function_calls>
  <｜DSML｜invoke name="get_weather">
    <｜DSML｜parameter name="location" string="true">San Francisco</｜DSML｜parameter>
  </｜DSML｜invoke>
</｜DSML｜function_calls>"#;

        let result = LlmActor::parse_xml_tool_calls(content);
        assert!(result.is_some(), "Should parse XML tool calls");
        let calls = result.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        let args: Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["location"], "San Francisco");
    }

    #[test]
    fn test_parse_xml_tool_calls_multiple() {
        let content = r#"Let me check both.

<｜DSML｜function_calls>
  <｜DSML｜invoke name="get_weather">
    <｜DSML｜parameter name="location" string="true">Tokyo</｜DSML｜parameter>
  </｜DSML｜invoke>
  <｜DSML｜invoke name="get_time">
    <｜DSML｜parameter name="timezone" string="true">Asia/Tokyo</｜DSML｜parameter>
  </｜DSML｜invoke>
</｜DSML｜function_calls>"#;

        let result = LlmActor::parse_xml_tool_calls(content);
        assert!(result.is_some());
        let calls = result.unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(calls[1]["function"]["name"], "get_time");
    }

    #[test]
    fn test_parse_xml_tool_calls_no_match() {
        let content = "Hello, how can I help you today?";
        let result = LlmActor::parse_xml_tool_calls(content);
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_xml_tool_calls_multiple_params() {
        let content = r#"<｜DSML｜function_calls>
  <｜DSML｜invoke name="search_files">
    <｜DSML｜parameter name="path" string="true">/src</｜DSML｜parameter>
    <｜DSML｜parameter name="regex" string="true">fn main</｜DSML｜parameter>
    <｜DSML｜parameter name="file_pattern" string="true">*.rs</｜DSML｜parameter>
  </｜DSML｜invoke>
</｜DSML｜function_calls>"#;

        let result = LlmActor::parse_xml_tool_calls(content);
        assert!(result.is_some());
        let calls = result.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "search_files");
        let args: Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["path"], "/src");
        assert_eq!(args["regex"], "fn main");
        assert_eq!(args["file_pattern"], "*.rs");
    }

    /// The exact markup a board capture died on: doubled full-width pipes, a space before
    /// `invoke`, a `calls` wrapper, and a multi-line parameter value.
    ///
    /// This is the second tool round of a real capture. It has to parse here, because the
    /// coordinator executes what this function returns — if it returns `None` the markup is
    /// shown to the user and the workflow stops after its first step.
    #[test]
    fn test_parse_xml_tool_calls_double_pipe_with_space() {
        let content = r#"I'll validate the board.

<｜｜DSML｜｜ calls>
  <｜｜DSML｜｜ invoke name="platform/validate">
    <｜｜DSML｜｜ parameter name="yaml" string="true">id: esp32-s3-devkitc-1
name: ESP32-S3-DevKitC-1
os: esp-idf</｜｜DSML｜｜ parameter>
  </｜｜DSML｜｜ invoke>
</｜｜DSML｜｜ calls>"#;

        let calls = LlmActor::parse_xml_tool_calls(content)
            .expect("the observed DSML must parse into a tool call");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "platform/validate");

        let args: Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(
            args["yaml"], "id: esp32-s3-devkitc-1\nname: ESP32-S3-DevKitC-1\nos: esp-idf",
            "a multi-line parameter value must survive intact"
        );
    }

    /// The prefix is optional: a bare `<invoke>` with a `parameter` that omits
    /// `string="true"` is still a call. Some models drop the marker entirely, and the
    /// parameter type is metadata the parser has never needed.
    #[test]
    fn test_parse_xml_tool_calls_without_prefix_or_string_attr() {
        let content = r#"<invoke name="platform/write">
  <parameter name="kind">board</parameter>
  <parameter name="content">id: x</parameter>
</invoke>"#;

        let calls = LlmActor::parse_xml_tool_calls(content).expect("bare invoke must parse");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "platform/write");

        let args: Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["kind"], "board");
        assert_eq!(args["content"], "id: x");
    }

    /// Prose that happens to contain "invoke" is not markup. `Some([])` or a phantom call
    /// here would replace the model's answer with an empty tool round.
    #[test]
    fn test_parse_xml_tool_calls_prose_is_not_a_call() {
        assert!(
            LlmActor::parse_xml_tool_calls("I will invoke the tool once the YAML validates.")
                .is_none()
        );
    }

    /// The Coding arm must not carry repetition penalties.
    ///
    /// A frequency penalty is subtracted in proportion to how often a token has already occurred,
    /// and in code `\n` occurs more than any other token — so a few thousand tokens into a rewrite
    /// the newline becomes the most penalised token in the vocabulary and the model cannot end the
    /// line (see the measurement in `request_body`). Without this assertion the next "sampling
    /// tidy-up" puts them back and the collapse returns dressed as a model bug.
    #[test]
    fn coding_sends_no_repetition_penalties() {
        let actor = LlmActor::new(LlmRoleConfigs::all_from(one_entry(
            "coding-model",
            8192,
            0.2,
        )));
        let body = actor.request_body("rewrite this file", LlmModelRole::Coding);

        assert!(
            body.get("frequency_penalty").is_none(),
            "coding body must not carry a frequency penalty: {body}"
        );
        assert!(
            body.get("presence_penalty").is_none(),
            "coding body must not carry a presence penalty: {body}"
        );

        // The knobs that *are* deliberate, so this test fails if the arm is gutted instead — and
        // they come from the coding entry, so a profile's own model and budget reach the wire.
        assert_eq!(temperature(&body), 0.2f32 as f64);
        assert_eq!(body["model"], "coding-model");
        assert_eq!(body["max_tokens"], 8192);
    }

    /// Planning keeps both penalties: its loop was reproduced at temperature 0 on JSON output,
    /// where there is no `\n`-saturated token distribution for a frequency penalty to distort.
    /// (A guard against "remove the penalties everywhere" as the fix for the coding collapse.)
    #[test]
    fn planning_still_sends_repetition_penalties() {
        let actor = LlmActor::new(LlmRoleConfigs::all_from(one_entry(
            "planning-model",
            10000,
            0.2,
        )));
        let body = actor.request_body("plan this", LlmModelRole::Planning);

        assert_eq!(body["frequency_penalty"], 0.3);
        assert_eq!(body["presence_penalty"], 0.3);
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["model"], "planning-model");
        // The planning budget is the entry's own, so a truncated plan can be lifted
        // to the server's output ceiling without touching any other role.
        assert_eq!(body["max_tokens"], 10000);
    }

    /// **Each role reads the entry it is assigned to.** The profile assigned to planning may name
    /// a different endpoint, key, model and budget from the base one — that is what "planning runs
    /// on the local server" means — so the resolution is pinned here and a future refactor cannot
    /// quietly collapse the three roles back onto one entry.
    #[test]
    fn each_role_reads_the_entry_it_is_assigned_to() {
        let actor = LlmActor::new(LlmRoleConfigs {
            base: one_entry("base-model", 4096, 0.7),
            planning: one_entry("planning-model", 10000, 0.2),
            coding: one_entry("coding-model", 8192, 0.15),
        });

        let base = actor.request_body("chat", LlmModelRole::Default);
        assert_eq!(base["model"], "base-model");
        assert_eq!(base["max_tokens"], 4096);
        assert_eq!(temperature(&base), 0.7f32 as f64);

        let planning = actor.request_body("plan", LlmModelRole::Planning);
        assert_eq!(planning["model"], "planning-model");
        assert_eq!(planning["max_tokens"], 10000);
        assert_eq!(temperature(&planning), 0.2f32 as f64);

        let coding = actor.request_body("code", LlmModelRole::Coding);
        assert_eq!(coding["model"], "coding-model");
        assert_eq!(coding["max_tokens"], 8192);
        assert_eq!(temperature(&coding), 0.15f32 as f64);

        // Freeform follows planning: brainstorm turns are long, low-temperature
        // generation of the same kind…
        let freeform = actor.request_body("brainstorm", LlmModelRole::Freeform);
        assert_eq!(freeform["model"], "planning-model");
        assert_eq!(freeform["max_tokens"], 10000);
        // …but without the JSON envelope, which would make DeepSeek reject a prose prompt.
        assert!(freeform.get("response_format").is_none());
    }

    /// The body's `temperature` as the number the JSON actually holds.
    ///
    /// A `f32` does not round-trip to the decimal literal once serialized
    /// (`0.2f32` becomes `0.20000000298023224`), so comparisons go through the
    /// same widening the serializer does rather than against the literal.
    fn temperature(body: &Value) -> f64 {
        body["temperature"].as_f64().expect("temperature in body")
    }

    /// A `LlmConfig` carrying the model, budget and temperature a request should send.
    fn one_entry(model: &str, max_tokens: u32, temperature: f32) -> LlmConfig {
        LlmConfig {
            model: model.to_string(),
            max_tokens,
            temperature,
            ..LlmConfig::default()
        }
    }

    /// A thinking-capable model is told not to reason on **every** role when the config asks for it —
    /// and the body is untouched when it does not, so a provider that does not accept the field
    /// (DeepSeek) keeps receiving exactly what it did before.
    ///
    /// This is the switch that stopped the 27B spending a plan's whole output budget on its
    /// reasoning trace (which it writes into `content`) and returning no JSON at
    /// `finish_reason=length`.
    #[test]
    fn disable_thinking_adds_the_chat_template_kwarg_only_when_asked() {
        const ROLES: [LlmModelRole; 4] = [
            LlmModelRole::Planning,
            LlmModelRole::Coding,
            LlmModelRole::Freeform,
            LlmModelRole::Default,
        ];

        let off = LlmActor::new(LlmRoleConfigs::default());
        for role in ROLES {
            let body = off.request_body("x", role);
            assert!(
                body.get("chat_template_kwargs").is_none(),
                "{role:?} must not carry the kwarg unless asked: {body}"
            );
            assert!(
                body.get("reasoning_effort").is_none(),
                "{role:?} must not carry reasoning_effort unless asked: {body}"
            );
        }

        // On for every entry, not just the planning one: the switch belongs to the
        // connection, and each role may be pointed at a different model.
        let on = LlmActor::new(LlmRoleConfigs::all_from(LlmConfig {
            disable_thinking: true,
            ..LlmConfig::default()
        }));
        for role in ROLES {
            let body = on.request_body("x", role);
            assert_eq!(
                body["chat_template_kwargs"]["enable_thinking"],
                serde_json::json!(false),
                "{role:?} must disable thinking when asked: {body}"
            );
            // Ollama ignores `chat_template_kwargs` and honours this field instead, so both must
            // be present for the switch to work on either local backend.
            assert_eq!(
                body["reasoning_effort"],
                serde_json::json!("none"),
                "{role:?} must set reasoning_effort=none when asked: {body}"
            );
        }
    }

    /// Dropping the planning penalties is what stops a local Qwen3 looping in the JSON string it
    /// writes (measured: see `LlmConfig::disable_repetition_penalties`), and it must touch nothing
    /// else — the json_object envelope stays, so a truncated plan is still impossible to mistake
    /// for prose.
    #[test]
    fn disable_repetition_penalties_drops_only_those_two_keys() {
        let on = LlmActor::new(LlmRoleConfigs::all_from(LlmConfig {
            disable_repetition_penalties: true,
            ..one_entry("planning-model", 10000, 0.2)
        }));
        let body = on.request_body("plan this", LlmModelRole::Planning);

        assert!(
            body.get("frequency_penalty").is_none(),
            "frequency penalty must be gone: {body}"
        );
        assert!(
            body.get("presence_penalty").is_none(),
            "presence penalty must be gone: {body}"
        );
        // Everything the planning arm is for survives.
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(temperature(&body), 0.2f32 as f64);
        assert_eq!(body["max_tokens"], 10000);
        assert_eq!(body["model"], "planning-model");

        // And the switch is off by default, so the guard this replaced still holds.
        let off = LlmActor::new(LlmRoleConfigs::all_from(one_entry(
            "planning-model",
            10000,
            0.2,
        )));
        let body = off.request_body("plan this", LlmModelRole::Planning);
        assert_eq!(body["frequency_penalty"], 0.3);
        assert_eq!(body["presence_penalty"], 0.3);
    }

    /// The prompt log keeps the text that was sent — the instruction a wrong
    /// answer ignored is only visible here — and names it so `ls` can tell the
    /// long planning prompt from the short review one.
    #[test]
    fn keep_prompt_writes_the_text_and_names_the_role_and_size() {
        let tmp = tempfile::tempdir().unwrap();
        let path = keep_prompt_under(tmp.path(), LlmModelRole::Planning, "open each bus").unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "open each bus",
            "the file is the prompt verbatim"
        );
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.contains("planning"), "role in the name: {name}");
        assert!(name.contains("-13.txt"), "length in the name: {name}");
    }

    /// The window is what keeps a 46 k-char prompt log from filling the disk:
    /// only the newest `keep` survive, and the timestamp prefix is what makes
    /// "newest" a plain name sort.
    #[test]
    fn prune_prompts_keeps_only_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        for stamp in 1..=6 {
            std::fs::write(tmp.path().join(format!("{stamp:04}-planning-10.txt")), "x").unwrap();
        }

        prune_prompts(tmp.path(), 3);

        let mut names: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "0004-planning-10.txt",
                "0005-planning-10.txt",
                "0006-planning-10.txt",
            ]
        );
    }
}
