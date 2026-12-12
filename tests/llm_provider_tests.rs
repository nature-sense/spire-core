// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! **A model with no endpoint and no key**: the on-device provider, and the rules the
//! HTTP wire still keeps.
//!
//! Apple Foundation Models runs in-process on macOS, so the Rust side reaches it through a
//! local helper that reads one JSON object and writes one back. That contract *is* the
//! interface, which is why every test here is offline: a shell script stands in for the
//! helper, and the path exercised is the real one — spawn, write the request, close stdin,
//! read the answer, parse the text and the usage.
//!
//! Two facts are the reason this file exists:
//!
//! - a profile with no `api_key` is no longer refused, because "on device, no account" is
//!   now representable — the guard that used to sit in front of every request asks the
//!   provider whether a key is even part of its wire;
//! - the guard itself was moved, not deleted: an `openai` profile with no key is still
//!   refused, with the sentence it has always given.

use spire_core::actors::{LlmConfig, LlmProvider, LlmRoleConfigs};
use spire_core::subsystems::llm::llm::{LlmActor, LlmModelRole};

/// A config directory of our own, so a request's prompt log is not written into — and
/// pruned out of — the real one.
///
/// `keep_prompt` runs on every completion, and `SPIRE_CONFIG_DIR` is the process-wide
/// override the config store already respects. One directory for the whole binary keeps
/// that override single-valued while the tests run in parallel.
fn config_dir() {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let dir = tempfile::tempdir().expect("temp dir");
        std::env::set_var("SPIRE_CONFIG_DIR", dir.path());
        dir
    });
    assert!(dir.path().exists());
}

/// A profile on the on-device provider whose helper is `bridge`.
///
/// The key is empty on purpose — that is the point of the provider — and `api_url` holds a
/// path rather than a URL: an on-device model's endpoint is a program.
fn on_device(bridge: &str) -> LlmConfig {
    LlmConfig {
        provider: LlmProvider::AppleFoundationModels,
        api_url: bridge.to_string(),
        api_key: String::new(),
        model: "on-device".to_string(),
        ..LlmConfig::default()
    }
}

/// One actor whose every role is `config`.
fn actor(config: LlmConfig) -> LlmActor {
    LlmActor::new(LlmRoleConfigs::all_from(config))
}

/// Write an executable stand-in for the helper and hand back its path.
///
/// `body` is shell; `$0` is the script, so a helper can leave its request next to itself
/// for the test to read.
#[cfg(unix)]
fn helper(body: &str) -> (tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("spire-afm-bridge");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write helper");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (dir, path.to_string_lossy().into_owned())
}

/// The whole path, once: the helper is run, the prompt is what it reads, and its answer
/// comes back as the completion — text and usage both, so a caller can record what the
/// request cost instead of estimating it from characters.
#[cfg(unix)]
#[tokio::test]
async fn the_on_device_backend_runs_its_helper_and_returns_the_answer() {
    config_dir();
    let (dir, bridge) = helper(
        r#"request=$(cat)
printf '%s' "$request" > "$(dirname "$0")/request.json"
printf '{"text":"void AirQuality::on_message() {}","usage":{"prompt_tokens":12,"completion_tokens":34}}'"#,
    );

    let completion = actor(on_device(&bridge))
        .complete_prompt_with_usage("fill the unit", LlmModelRole::Coding)
        .await
        .expect("the helper answered");

    assert_eq!(completion.usage.prompt_tokens, 12);
    assert_eq!(completion.usage.completion_tokens, 34);
    assert_eq!(completion.text, "void AirQuality::on_message() {}");

    // What the model saw: the prompt itself, and the sampling settings of the profile.
    let request = std::fs::read_to_string(dir.path().join("request.json")).expect("request");
    let request: serde_json::Value = serde_json::from_str(&request).expect("request is JSON");
    assert_eq!(request["prompt"], "fill the unit");
    assert_eq!(request["model"], "on-device");
    assert_eq!(request["max_tokens"], 4096);
}

/// A profile with no key is sent, not refused: the failure below is the *missing helper*,
/// which is what a Mac without the bridge would report.
#[cfg(unix)]
#[tokio::test]
async fn a_keyless_profile_is_not_refused_for_having_no_key() {
    config_dir();
    let dir = tempfile::tempdir().expect("temp dir");
    let missing = dir.path().join("no-such-helper");

    let error = actor(on_device(&missing.to_string_lossy()))
        .complete_prompt("fill the unit", LlmModelRole::Coding)
        .await
        .expect_err("there is no helper at that path");

    let message = error.to_string();
    assert!(message.contains("cannot run the local helper"), "{message}");
    assert!(
        !message.contains("API key not configured"),
        "a keyless provider must not be refused for its missing key: {message}"
    );
}

/// A helper that reports a failure is a failed request, and its words are the error — the
/// one place a model saying "unavailable on this device" reaches the caller intact.
#[cfg(unix)]
#[tokio::test]
async fn an_error_from_the_helper_is_the_failure() {
    config_dir();
    let (_dir, bridge) =
        helper(r#"cat > /dev/null; printf '{"error":"model unavailable on this Mac"}'"#);

    let error = actor(on_device(&bridge))
        .complete_prompt("fill the unit", LlmModelRole::Coding)
        .await
        .expect_err("the helper reported an error");

    assert!(
        error.to_string().contains("model unavailable on this Mac"),
        "{error}"
    );
}

/// An answer with no `text` is refused rather than returned as an empty file — the same
/// rule the HTTP path applies to a provider that answers an empty `content`.
#[cfg(unix)]
#[tokio::test]
async fn an_answer_without_text_is_refused() {
    config_dir();
    let (_dir, bridge) = helper(r#"cat > /dev/null; printf '{"usage":{"prompt_tokens":1}}'"#);

    let error = actor(on_device(&bridge))
        .complete_prompt("fill the unit", LlmModelRole::Coding)
        .await
        .expect_err("no text in the answer");

    assert!(error.to_string().contains("no `text`"), "{error}");
}

/// A helper that fails the way the real bridge does — one `error` object on stdout *and* a
/// non-zero exit — keeps its words. This is the structure `spire-afm-bridge` produces when the
/// on-device model is not ready, so the message has to survive the exit status.
#[cfg(unix)]
#[tokio::test]
async fn a_failing_helper_keeps_its_words() {
    config_dir();
    let (_dir, bridge) =
        helper(r#"cat > /dev/null; printf '{"error":"model unavailable: modelNotReady"}'; exit 1"#);

    let error = actor(on_device(&bridge))
        .complete_prompt("fill the unit", LlmModelRole::Coding)
        .await
        .expect_err("the helper failed");

    let message = error.to_string();
    assert!(message.contains("modelNotReady"), "{message}");
    assert!(message.contains("exited"), "{message}");
}

/// The guard that was moved still guards: an `openai` profile with no key is refused before
/// anything is sent, with the sentence the settings UI points at.
#[tokio::test]
async fn an_openai_profile_without_a_key_is_still_refused() {
    config_dir();

    let error = actor(LlmConfig::default())
        .complete_prompt("fill the unit", LlmModelRole::Coding)
        .await
        .expect_err("the default profile has no key");

    assert!(
        error.to_string().contains("API key not configured"),
        "{error}"
    );
}

/// A profile written before the field existed is an HTTP profile — adding a provider did
/// not change what any stored profile does — and the on-device one survives the round trip
/// by name.
#[test]
fn a_profile_without_a_provider_is_an_http_profile() {
    let stored: LlmConfig = serde_json::from_str(
        r#"{"api_url":"http://127.0.0.1:8000/v1/chat/completions","api_key":"sk-x","model":"m"}"#,
    )
    .expect("an old profile still parses");
    assert_eq!(stored.provider, LlmProvider::OpenAi);

    let on_device = LlmConfig {
        provider: LlmProvider::AppleFoundationModels,
        ..LlmConfig::default()
    };
    let json = serde_json::to_string(&on_device).expect("serialize");
    assert!(
        json.contains("\"provider\":\"apple_foundation_models\""),
        "{json}"
    );
    let read_back: LlmConfig = serde_json::from_str(&json).expect("parse");
    assert_eq!(read_back.provider, LlmProvider::AppleFoundationModels);
}

/// The provider survives the profile store, which is the only place a user's choice can
/// live: a saved on-device profile reads back as one, so a restart does not quietly turn
/// it into an HTTP profile with no key (the structure that used to be refused outright).
#[test]
fn a_saved_on_device_profile_reads_back_as_on_device() {
    config_dir();
    let bridge = "/opt/spire/spire-afm-bridge";

    spire_core::config::save_llm_profile("local-on-device", &on_device(bridge))
        .expect("the store accepts the profile");
    let stored = spire_core::config::load_llm_profile("local-on-device").expect("it was saved");

    assert_eq!(stored.provider, LlmProvider::AppleFoundationModels);
    assert_eq!(stored.api_url, bridge);
    assert_eq!(stored.api_key, "");
}
