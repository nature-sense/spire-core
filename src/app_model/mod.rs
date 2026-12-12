// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! # `app_model` — target-agnostic application-structure model
//!
//! The shared, single-source-of-truth model for what a Spire application *is*:
//! its board, resources, messages, units, wiring and facets. It is pure data +
//! validation and knows nothing about any build system (`CMake`, `sdkconfig`),
//! a specific board's pin layout, or a target's rendering. Target rendering
//! lives behind a backend trait, not here — see [`crate::scaffold::ScaffoldBackend`].
//!
//! ## Hard rule: zero coupling to the rest of `spire-core`
//!
//! This module may depend only on `serde`/`serde_yaml` and the standard
//! library. It must **not** import `crate::actors`, `crate::subsystems`,
//! `crate::graph`, `crate::spatial`, etc. Keeping the boundary clean is what
//! lets us, if dependency weight ever justifies it, move this whole module into
//! its own `spire-app-model` crate as a mechanical extraction. See
//! `docs/adr/0001-app-model-home.md` and `docs/app-model-roadmap.md`.
//!
//! ## Modules
//!
//! - [`spec`] — the formal [`spec::AppSpec`] (SwiftUI + Rust actors) bridge
//!   contract. Extracted first as the proof-of-pattern: it was byte-identical
//!   across `spire-code` and `spire-esp32`, so moving it here carries zero
//!   behavior change while establishing the shared home.
//! - [`spec_md`] — Markdown ⇄ [`spec::AppSpec`] serialization.
//! - [`spec_graph`] — decompose [`spec::AppSpec`] into a portable [`spec_graph::SpecGraph`]
//!   and reconstruct it (round-trip is a tested invariant).
//! - [`spec_gen`] — the LLM requirements pass that emits and self-heals a validated
//!   [`spec::AppSpec`] (LLM injected as an async closure, so tests stay offline).
//! - [`application`] — the [`application::ApplicationSpec`] composition model
//!   (units, resources, messages, board, facets) and its inherent `impl`s. Moved
//!   here as the ESP-IDF **superset** so both apps share one type; every ESP-only
//!   field is `#[serde(default)]`.
//! - [`capability_vocabulary`] — the board-capability **vocabulary** (names and
//!   structures a board's facts must use), embedded from the `capabilities.yaml` that
//!   sits beside it. Byte-identical across both apps but for an ESP-only test, so
//!   it moved here as the shared superset.
//!
//! `spec_md`/`spec_graph`/`spec_gen` were also byte-identical across both apps and
//! depend only on `spec` + `serde_json`, so they moved in a single batch.

pub mod application;
pub mod capability_vocabulary;
pub mod spec;
pub mod spec_gen;
pub mod spec_graph;
pub mod spec_md;
