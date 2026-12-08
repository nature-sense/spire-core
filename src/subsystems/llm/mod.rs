// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! LLM subsystem — language-model client + prompt management.

pub mod llm;
pub use llm::{
    AppleFoundationModelsBackend, CompletionBackend, LlmActor, LlmConfig, LlmMessage, LlmProvider,
    LlmRoleConfigs,
};
