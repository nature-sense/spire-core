// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! Actor modules grouped by functional domain.
//!
//! Each folder holds the actors for one domain (graph, llm, tools, mcp, chat)
//! and re-exports them; `actors/mod.rs` re-exports these under the old flat
//! paths for compatibility.

pub mod chat;
pub mod graph;
pub mod llm;
pub mod mcp;
pub mod project;
pub mod tools;
