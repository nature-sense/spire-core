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

/// Model role for a completion request. When the persisted config has
/// distinct planning/coding models, the caller selects which one to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmModelRole {
    /// Generic/default — uses `config.model`.
    Default,
    /// Planning activities (project creation plans, task decomposition) —
    /// uses `config.planning_model` when set.
    Planning,
    /// Coding activities (source generation, fixes) — uses
    /// `config.coding_model` when set.
    Coding,
    /// Free-form conversational design (AppSpec brainstorm turns, summary and
    /// spec.md drafting) — prose/markdown, NOT structured JSON. Uses
    /// `config.planning_model` when set (the same non-reasoning model).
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
    /// Update the LLM configuration at runtime (e.g. API key, model, URL).
    UpdateConfig {
        config: LlmConfig,
        reply_to: tokio::sync::oneshot::Sender<Result<(), ActorError>>,
    },
}

/// Configuration for the LLM API client.
#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub api_url: String,
    pub api_key: String,
    pub model: String,
    pub max_tokens: u32,
    /// Output token budget for the CODING role (source generation/fixes). Real
    /// HAL module pairs routinely exceed the 4096 `max_tokens` default, so
    /// coding gets its own larger budget — default 8192, deepseek-chat's output
    /// ceiling. Tunable via `deepseek.coding_max_tokens`.
    pub coding_max_tokens: u32,
    pub temperature: f32,
    /// When true, use the DeepSeek beta API endpoint and set `strict: true`
    /// on each tool definition to enforce schema adherence.
    pub strict_mode: bool,
    /// Model used for planning activities (project creation plans, task decomposition).
    pub planning_model: String,
    /// Model used for coding activities (source generation, fixes).
    pub coding_model: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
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
            coding_max_tokens: 8192,
            temperature: 0.7,
            strict_mode: false,
            // Non-reasoning default: structured-JSON planning (our step arrays)
            // must come back in `content`. `deepseek-v4-pro`/`-flash` reasoning
            // models spend the budget in `reasoning_content` and return empty
            // `content` + `finish_reason=length` for these prompts (verified
            // live 2026-08-17), which is unparseable and fell back to a
            // misleading "LLM unavailable" template.
            planning_model: "deepseek-chat".to_string(),
            coding_model: "deepseek-chat".to_string(),
        }
    }
}

/// Actor that manages LLM completions.
pub struct LlmActor {
    config: LlmConfig,
    client: reqwest::Client,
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
        self.complete(prompt, role).await
    }
    pub fn new(config: LlmConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(LLM_REQUEST_TIMEOUT_SECS))
            // The total budget is 900 s so a long local generation is not cut
            // off; the connect budget is separate and short so a socket that is
            // not there fails in seconds and the retry below can get on with it.
            .connect_timeout(Duration::from_secs(LLM_CONNECT_TIMEOUT_SECS))
            .build()
            .expect("Failed to create HTTP client");
        Self { config, client }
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
    /// shapes stay distinguishable in `llm.log`.
    async fn post_with_retry(
        &self,
        url: &str,
        body: &Value,
        what: &str,
    ) -> Result<reqwest::Response, ActorError> {
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let sent = self
                .client
                .post(url)
                .header("Authorization", format!("Bearer {}", self.config.api_key))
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

    /// The body one role sends, with the model already resolved.
    ///
    /// Split out of `complete` so the sampling knobs can be asserted without a network call
    /// (`coding_sends_no_repetition_penalties`, below).
    fn request_body(&self, prompt: &str, role: LlmModelRole, model: &str) -> Value {
        match role {
            // Structured JSON planning: json_object envelope + anti-repetition
            // sampling (see the note in `complete`) + the doubled 8192 budget.
            LlmModelRole::Planning => serde_json::json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": prompt}
                ],
                "max_tokens": 8192,
                "temperature": 0.2,
                "frequency_penalty": 0.3,
                "presence_penalty": 0.3,
                "response_format": { "type": "json_object" },
                "stream": false,
            }),
            // Coding (source generation/fixes): real implementations need a
            // LARGER output budget than the 4096 default (a HAL module pair can
            // be 13 KB+).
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
            // shape of the two captured collapses (0 newlines in a 4.4 KB reply;
            // 20 newlines in a 27.5 KB reply) and why they only ever happened to
            // long replies. A loop is the symptom these penalties were meant to
            // cure; in code they are what makes it unescapable. The Planning arm
            // keeps them — its loop was reproduced at temperature 0 on JSON, where
            // there is no `\n`-saturated token distribution to distort.
            LlmModelRole::Coding => serde_json::json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": prompt}
                ],
                "max_tokens": self.config.coding_max_tokens,
                "temperature": 0.2,
                "stream": false,
            }),
            // Free-form conversation (AppSpec brainstorm turns + summary/spec
            // drafting): prose/markdown. NO `response_format` — DeepSeek rejects
            // json_object mode whenever the prompt doesn't ask for JSON (HTTP
            // 400 "Prompt must contain the word 'json'..."). Config temperature
            // keeps ideation lively; the 8192 budget stops long design replies
            // from truncating.
            LlmModelRole::Freeform => serde_json::json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": prompt}
                ],
                "max_tokens": 8192,
                "temperature": self.config.temperature,
                "stream": false,
            }),
            LlmModelRole::Default => serde_json::json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": prompt}
                ],
                "max_tokens": self.config.max_tokens,
                "temperature": self.config.temperature,
                "stream": false,
            }),
        }
    }

    /// Send a completion request to the LLM API.
    /// `role` selects the model: Planning → `planning_model`, Coding →
    /// `coding_model`, Default → `model` (falling back to `model` whenever the
    /// role-specific field is stale/empty).
    async fn complete(&self, prompt: &str, role: LlmModelRole) -> Result<String, ActorError> {
        // Guard: reject requests when no API key is configured
        if self.config.api_key.is_empty() {
            return Err(ActorError::Internal(
                "LLM API key not configured. Please set your DeepSeek API key in settings."
                    .to_string(),
            ));
        }

        // The persisted role-specific model is used whenever non-empty — NO
        // comparison against the default. (A prior guard compared against
        // `LlmConfig::default().planning_model`, which evaluated false when the
        // user had "saved" the default value, silently falling back to
        // `config.model`. That's why the app kept sending `deepseek-chat` even
        // though `deepseek.planning_model` was set to `deepseek-v4-pro`.)
        //
        // NOTE (verified live 2026-08-17): `deepseek-v4-pro` puts its entire
        // token budget into `reasoning_content` and returns EMPTY `content`
        // with `finish_reason=length` for the structured-JSON planning prompt
        // (4096/4096 tokens were reasoning). It therefore CANNOT produce the
        // JSON step array. The planning/coding defaults are the non-reasoning
        // `deepseek-chat`, which returns the JSON in `content`.
        let model = match role {
            LlmModelRole::Planning if !self.config.planning_model.is_empty() => {
                self.config.planning_model.clone()
            }
            LlmModelRole::Coding if !self.config.coding_model.is_empty() => {
                self.config.coding_model.clone()
            }
            LlmModelRole::Freeform if !self.config.planning_model.is_empty() => {
                self.config.planning_model.clone()
            }
            _ => self.config.model.clone(),
        };

        // Log the budget the body actually carries. A Coding request sends `coding_max_tokens`, so
        // printing `max_tokens` here reported a smaller number than the model was given, and a
        // truncated coding reply looked like it had room to spare.
        let budget = match role {
            LlmModelRole::Coding => self.config.coding_max_tokens,
            LlmModelRole::Planning | LlmModelRole::Freeform => 8192,
            LlmModelRole::Default => self.config.max_tokens,
        };

        tracing::info!(
            "[LLM] Complete: role={:?}, model={}, prompt_len={}, max_tokens={}",
            role,
            model,
            prompt.len(),
            budget
        );

        // PLANNING REQUESTS: JSON-Object mode + anti-repetition sampling.
        //
        // History (verified live 2026-08-18):
        // 1. `deepseek-chat` drifted across output shapes → pinned to
        //    `response_format: {"type":"json_object"}` with a fixed envelope.
        // 2. With pure `temperature: 0` (greedy), the model entered a
        //    repetitive-degeneration loop (same `use rmcp::service::…` lines
        //    emitted ~200× inside one content string) and exhausted the 4096
        //    token budget — truncated mid-token → invalid JSON → "no usable
        //    steps" (exact body captured in rejected-body.json).
        //
        // Fix: small nonzero temperature (0.2) jolts the sampler out of a loop
        // while staying near-deterministic, plus OpenAI-compatible repetition
        // penalties (verified accepted by the API), and a 2× planning budget so
        // a resolved (non-looping) answer never truncates. The envelope stays
        // fixed (json_object) — the shape guarantee is preserved.
        let body = self.request_body(prompt, role, &model);

        // Time the round trip. A coding prompt here is ~46 k chars and can sit
        // in prefill for a minute; without a duration in the log a slow request
        // and a wedged one are indistinguishable from the outside.
        let started = std::time::Instant::now();
        let response = self
            .post_with_retry(&self.config.api_url, &body, "LLM request")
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

        let content = Self::extract_completion_text(&json)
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
        let usage = &json["usage"];
        tracing::info!(
            "[LLM] Complete response: {} chars (role={:?}, prompt_tokens={}, completion_tokens={}, finish_reason={}, {:.1}s)",
            content.len(),
            role,
            usage["prompt_tokens"].as_u64().unwrap_or(0),
            usage["completion_tokens"].as_u64().unwrap_or(0),
            finish_reason,
            started.elapsed().as_secs_f64()
        );
        Ok(content)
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
        // Guard: reject requests when no API key is configured
        if self.config.api_key.is_empty() {
            return Err(ActorError::Internal(
                "LLM API key not configured. Please set your DeepSeek API key in settings."
                    .to_string(),
            ));
        }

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
            self.config.model,
            api_messages.len(),
            self.config.api_url
        );
        if let Some(last) = messages.last() {
            tracing::info!(
                "[LLM]   last message: role={}, content={}",
                last.role,
                &last.content.chars().take(200).collect::<String>()
            );
        }

        let body = serde_json::json!({
            "model": self.config.model,
            "messages": api_messages,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "stream": false,
        });

        let response = self
            .post_with_retry(&self.config.api_url, &body, "LLM completion request")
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

        let content = Self::extract_completion_text(&json)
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
        // Guard: reject requests when no API key is configured
        if self.config.api_key.is_empty() {
            return Err(ActorError::Internal(
                "LLM API key not configured. Please set your DeepSeek API key in settings."
                    .to_string(),
            ));
        }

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
                if self.config.strict_mode {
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
            self.config.model,
            api_messages.len(),
            tools.len(),
            api_tools.len(),
            self.config.strict_mode,
        );
        if let Some(last) = messages.last() {
            tracing::info!(
                "[LLM]   last message: role={}, content={}",
                last.role,
                &last.content.chars().take(200).collect::<String>()
            );
        }

        // Determine the API URL — use beta endpoint when strict mode is enabled
        let api_url = if self.config.strict_mode {
            // Replace /v1/ with /beta/ in the URL path
            let beta_url = self.config.api_url.replace("/v1/", "/beta/");
            tracing::info!("[LLM] Strict mode: using beta API endpoint {}", beta_url);
            beta_url
        } else {
            self.config.api_url.clone()
        };
        tracing::info!("[LLM] API URL selected: {}", api_url);

        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": api_messages,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "stream": false,
        });

        if !api_tools.is_empty() {
            body["tools"] = serde_json::json!(api_tools);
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
            .post_with_retry(&api_url, &body, "LLM chat request")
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
        // three return paths — so every shape of answer is timed and counted.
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
        let content = Self::extract_completion_text(&json)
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
    /// Returns `None` if no XML tool calls are found.
    fn parse_xml_tool_calls(content: &str) -> Option<Vec<Value>> {
        // The full-width vertical line character (U+FF5C) used by DeepSeek
        // We also accept standard ASCII variants for robustness.
        let _tag_prefix = "｜DSML｜";
        let tag_prefix_alt = "function_calls";

        // Check if the content contains function_calls markup
        if !content.contains(tag_prefix_alt) && !content.contains("function_calls") {
            return None;
        }

        // Build a regex that matches either the full-width or ASCII variant
        // Pattern: <(?:｜DSML｜)?function_calls> ... <(?:｜DSML｜)?invoke name="..."> ...
        let _re = Regex::new(
            r#"(?s)<(?:｜DSML｜)?function_calls\s*>.*?(?:<(?:｜DSML｜)?invoke\s+name\s*=\s*"([^"]+)">)"#
        ).ok()?;

        // Find all invoke blocks
        let mut tool_calls = Vec::new();
        let mut call_id_counter = 0u64;

        // Split on invoke tags to extract each tool call
        let invoke_re = Regex::new(
            r#"(?s)<(?:｜DSML｜)?invoke\s+name\s*=\s*"([^"]+)">(.*?)</(?:｜DSML｜)?invoke>"#,
        )
        .ok()?;

        for cap in invoke_re.captures_iter(content) {
            let function_name = cap.get(1)?.as_str().to_string();
            let params_body = cap.get(2)?.as_str();

            // Parse parameters
            let param_re = Regex::new(
                r#"<(?:｜DSML｜)?parameter\s+name\s*=\s*"([^"]+)"(?:\s+string\s*=\s*"(true|false)")?\s*>(.*?)</(?:｜DSML｜)?parameter>"#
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
        let body = serde_json::json!({
            "model": self.config.model,
            "messages": [
                {"role": "user", "content": prompt}
            ],
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "stream": true,
        });

        let response = self
            .post_with_retry(&self.config.api_url, &body, "LLM stream request")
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
                let result = self.complete(&prompt, role).await;
                let _ = reply_to.send(result);
            }
            LlmMessage::CompleteDefault { prompt, reply_to } => {
                let result = self.complete(&prompt, LlmModelRole::Default).await;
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
            LlmMessage::UpdateConfig { config, reply_to } => {
                tracing::info!(
                    "LlmActor: updating config (model={}, url={}, strict_mode={})",
                    config.model,
                    config.api_url,
                    config.strict_mode
                );
                self.config = config;
                let _ = reply_to.send(Ok(()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The statuses a waking server produces are retried; a definitive answer
    /// is not. The 4xx arm is the one that matters: a refused prompt must not
    /// be sent again, or a user pays for it twice.
    #[test]
    fn only_not_ready_statuses_are_retried() {
        for retryable in [408, 425, 429, 500, 502, 503, 504] {
            let status = reqwest::StatusCode::from_u16(retryable).unwrap();
            assert!(
                LlmActor::is_retryable_status(status),
                "{retryable} means the request produced nothing and should be retried"
            );
        }

        for final_answer in [200, 201, 400, 401, 402, 403, 404, 422, 501] {
            let status = reqwest::StatusCode::from_u16(final_answer).unwrap();
            assert!(
                !LlmActor::is_retryable_status(status),
                "{final_answer} is the server's answer; resending cannot change it"
            );
        }
    }

    /// The backoff the retry actually sleeps: 250, 500, 1000 — the values a
    /// wake-from-sleep window is sized against.
    #[test]
    fn backoff_doubles_per_attempt() {
        assert_eq!(LlmActor::retry_delay_ms(1), 250);
        assert_eq!(LlmActor::retry_delay_ms(2), 500);
        assert_eq!(LlmActor::retry_delay_ms(3), 1000);
        // Clamped rather than overflowing if the attempt count ever grows.
        assert_eq!(LlmActor::retry_delay_ms(u32::MAX), 250 * 1024);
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

    /// The Coding arm must not carry repetition penalties.
    ///
    /// A frequency penalty is subtracted in proportion to how often a token has already occurred,
    /// and in code `\n` occurs more than any other token — so a few thousand tokens into a rewrite
    /// the newline becomes the most penalised token in the vocabulary and the model cannot end the
    /// line (see the measurement in `request_body`). Without this assertion the next "sampling
    /// tidy-up" puts them back and the collapse returns dressed as a model bug.
    #[test]
    fn coding_sends_no_repetition_penalties() {
        let actor = LlmActor::new(LlmConfig::default());
        let body = actor.request_body("rewrite this file", LlmModelRole::Coding, "coding-model");

        assert!(
            body.get("frequency_penalty").is_none(),
            "coding body must not carry a frequency penalty: {body}"
        );
        assert!(
            body.get("presence_penalty").is_none(),
            "coding body must not carry a presence penalty: {body}"
        );

        // The knobs that *are* deliberate, so this test fails if the arm is gutted instead.
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["model"], "coding-model");
        assert_eq!(body["max_tokens"], LlmConfig::default().coding_max_tokens);
    }

    /// Planning keeps both penalties: its loop was reproduced at temperature 0 on JSON output,
    /// where there is no `\n`-saturated token distribution for a frequency penalty to distort.
    /// (A guard against "remove the penalties everywhere" as the fix for the coding collapse.)
    #[test]
    fn planning_still_sends_repetition_penalties() {
        let actor = LlmActor::new(LlmConfig::default());
        let body = actor.request_body("plan this", LlmModelRole::Planning, "planning-model");

        assert_eq!(body["frequency_penalty"], 0.3);
        assert_eq!(body["presence_penalty"], 0.3);
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["model"], "planning-model");
    }
}
