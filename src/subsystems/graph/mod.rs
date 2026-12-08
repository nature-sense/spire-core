// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! Graph subsystem — persistence for the knowledge graph.
//!
//! Owns the `MemoryGraphActor` (graph database, embeddings, snapshots).
//! Other subsystems reach the graph exclusively through the registry key
//! `"graph.memory"` (compatibility alias `"memory_graph"`).

pub mod memory_graph;
pub use memory_graph::{MemoryGraphActor, MemoryGraphMessage};
