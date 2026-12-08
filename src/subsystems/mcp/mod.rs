// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! MCP subsystem — MCP client manager (external tool servers).

pub mod mcp_client;
pub use mcp_client::{McpClientActor, McpClientMessage};
