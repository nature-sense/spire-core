// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! Shared knowledge sources about ESP components, used by every spire app.
//!
//! `registry` serves the **ESP Component Registry** (`components.espressif.com`)
//! as the `registry/search` and `registry/component` tools, so a design can name
//! a published component instead of re-describing it. Each app's
//! `crate::build::registry` is a re-export shim onto this module.

pub mod registry;
