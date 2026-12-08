// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! Tools subsystem — tool orchestration, providers, watcher.

pub mod file_watcher;
pub use file_watcher::{
    FileChangeKind, FileChangeNotification, FileEventBatch, FileEventInfo, FileWatcherActor,
    FileWatcherMessage,
};
pub mod tool_orchestrator;
pub use tool_orchestrator::{ToolOrchestrator, ToolOrchestratorMessage};
