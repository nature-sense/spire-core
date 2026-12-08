// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! The project-subsystem actors, shared by every spire app.
//!
//! The `ProjectQueryActor` and the semantic project-query tools it serves over
//! the knowledge graph (`project/getOverview`, `project/getFileTree`, …) are the
//! same in both apps, so they live here once. Each app's
//! `crate::subsystems::project::project_query` is a re-export shim onto this
//! module.

pub mod project_query;
pub use project_query::{ProjectQueryActor, ProjectQueryMessage};
