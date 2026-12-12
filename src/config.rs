// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! Global (user-level) config store, scoped by **application**.
//!
//! Everything lives under `~/.spire/<app>/`:
//!
//! ```text
//! ~/.spire/<app>/llm-profiles.json   named LLM entries + which one each role uses
//! ~/.spire/<app>/llm-config.json     global keys (web search), and whatever a
//!                                    pre-profile build wrote here
//! ~/.spire/<app>/knowledge/          the global knowledge store (shared RAG corpora)
//! ~/.spire/<app>/platforms/          the board/platform seed (read by `platform`)
//! ~/.spire/<app>/logs/               logs
//! ```
//!
//! An entry in `llm-profiles.json` is **one model connection**: endpoint, key,
//! model, output budget, temperature and the model-behaviour switches. The store
//! also carries an `assignment` naming the entry each of the three roles —
//! `base` (agent loop, chat, tools), `planning` and `coding` — uses, so a user
//! keeps a cloud entry and a local one side by side and points one role at each.
//!
//! `<app>` is the **application's** name, not this library's. `spire-core` is a
//! library: `env!("CARGO_PKG_NAME")` *here* would be `spire-core`, which would
//! scope every application built on it to the library's own name — so the
//! application crate names itself with [`set_app_name`] (the host may pass a name
//! through the FFI instead), and `SPIRE_APP_NAME` overrides either.
//!
//! `SPIRE_CONFIG_DIR` stays a **whole-directory** override — it *is* the config
//! dir, with no `<app>` layer. That is what tests and CI set, and it is the
//! pre-scope layout, so [`migrate_legacy_layout`] has nothing to adopt into it.

use crate::actors::{LlmConfig, LlmProvider, LlmRoleConfigs};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const SPIRE_CONFIG_DIR: &str = "SPIRE_CONFIG_DIR";
const SPIRE_APP_NAME: &str = "SPIRE_APP_NAME";
const SPIRE_KNOWLEDGE_DIR: &str = "SPIRE_KNOWLEDGE_DIR";

/// The shared base every spire application lives under (`~/.spire`).
const SPIRE_BASE: &str = ".spire";

/// Used when nothing has named the application (a bare `spire-core` consumer).
const DEFAULT_APP_NAME: &str = "spire";

/// Flat `deepseek.*` keys that address the **base** entry — the profile the agent
/// loop, chat and tools use.
///
/// `deepseek.*` is the transport namespace, not a provider restriction: the same
/// keys point at a local OpenAI-compatible server. The three `*_profile` keys
/// are the assignment: which named entry each role uses.
pub const DEEPSEEK_KEYS: [&str; 11] = [
    "deepseek.api_key",
    "deepseek.model",
    "deepseek.api_url",
    "deepseek.max_tokens",
    "deepseek.temperature",
    "deepseek.disable_thinking",
    "deepseek.disable_repetition_penalties",
    "deepseek.strict_mode",
    "deepseek.base_profile",
    "deepseek.planning_profile",
    "deepseek.coding_profile",
];

/// The roles a profile can be assigned to, in the order the settings UI lists
/// them.
pub const LLM_ROLES: [&str; 3] = ["base", "planning", "coding"];

/// Web-search API keys (Tavily) — read via get_global_llm_config_key.
pub const WEB_SEARCH_KEYS: [&str; 1] = ["tavily.api_key"];

static APP_NAME: OnceLock<String> = OnceLock::new();

/// Name the application this process is running as.
///
/// First call wins, so the application crate can set it once at startup and a
/// later caller cannot silently re-scope a running process.
pub fn set_app_name(name: &str) {
    let trimmed = name.trim();
    if !trimmed.is_empty() {
        let _ = APP_NAME.set(trimmed.to_string());
    }
}

/// The application's scope name: `SPIRE_APP_NAME` → the name set by
/// [`set_app_name`] → a neutral default. Never this library's crate name (see
/// the module docs).
pub fn app_name() -> String {
    if let Ok(name) = std::env::var(SPIRE_APP_NAME) {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    if let Some(name) = APP_NAME.get() {
        return name.clone();
    }
    DEFAULT_APP_NAME.to_string()
}

/// The `~/.spire` base every application shares.
pub fn spire_base_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(SPIRE_BASE)
}

/// The per-application config directory: `SPIRE_CONFIG_DIR` verbatim, or
/// `~/.spire/<app>`.
pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(SPIRE_CONFIG_DIR) {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    spire_base_dir().join(app_name())
}

pub fn llm_config_path() -> PathBuf {
    config_dir().join("llm-config.json")
}

/// The named LLM profile store: `~/.spire/<app>/llm-profiles.json`.
///
/// Holds every named entry plus the assignment that points each role at one of
/// them, so a user keeps a cloud provider and a local server side by side and
/// swaps a role between them instead of retyping a key and three model names.
/// See [`LlmProfiles`].
pub fn llm_profiles_path() -> PathBuf {
    config_dir().join("llm-profiles.json")
}

/// The user-level KnowledgeStore directory: `~/.spire/<app>/knowledge`.
///
/// Holds the shared platform RAG corpora (one SeleneDB instance) — independent
/// of any project's graph (`$PROJECT/.spire/data`). `SPIRE_KNOWLEDGE_DIR`
/// overrides it outright (mirroring `SPIRE_PLATFORM_DIR`).
pub fn knowledge_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(SPIRE_KNOWLEDGE_DIR) {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    config_dir().join("knowledge")
}

/// Entries a pre-scope layout left directly under `~/.spire/`.
///
/// `logs/` is deliberately absent — a running instance may hold a log file open,
/// and an old log has no value to adopt. Anything not listed here (`gis-data/`)
/// is left exactly where the user put it.
const LEGACY_ENTRIES: [&str; 4] = [
    "platforms",
    "knowledge",
    "llm-config.json",
    "recent-projects.json",
];

/// Adopt a pre-scope `~/.spire/*` layout into this application's scope.
///
/// One-time and idempotent: an entry moves only when the legacy path exists and
/// the scoped path does not, so a second run — or a directory half-migrated by
/// an earlier failure — is a no-op. The move is a `rename` inside `~/.spire`,
/// hence atomic, so an interrupted run leaves each entry in exactly one place.
///
/// `SPIRE_CONFIG_DIR` does nothing here: it is an explicit, whole-directory
/// override with no `<app>` layer to adopt into.
///
/// Returns the entries adopted, for the caller to log.
pub fn migrate_legacy_layout() -> Vec<String> {
    let overridden = std::env::var(SPIRE_CONFIG_DIR)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if overridden {
        return Vec::new();
    }
    migrate_legacy_in(&spire_base_dir(), &config_dir())
}

/// The body of [`migrate_legacy_layout`] with explicit directories, so it is
/// testable without touching the process environment.
fn migrate_legacy_in(base: &Path, scoped: &Path) -> Vec<String> {
    if scoped == base {
        return Vec::new();
    }
    let mut adopted = Vec::new();
    for entry in LEGACY_ENTRIES {
        let from = base.join(entry);
        let to = scoped.join(entry);
        if !from.exists() || to.exists() {
            continue;
        }
        if let Some(parent) = to.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(&from, &to).is_ok() {
            adopted.push(entry.to_string());
        }
    }
    adopted
}

fn read_config_map() -> Map<String, Value> {
    let content = match fs::read_to_string(llm_config_path()) {
        Ok(c) => c,
        Err(_) => return Map::new(),
    };
    match serde_json::from_str::<Value>(&content) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn write_config_map(map: &Map<String, Value>) -> Result<(), String> {
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("create config dir: {}", e))?;
    let path = llm_config_path();
    let tmp = path.with_extension("json.tmp");
    let content =
        serde_json::to_string_pretty(map).map_err(|e| format!("serialize config: {}", e))?;
    fs::write(&tmp, content).map_err(|e| format!("write config: {}", e))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename config: {}", e))?;
    Ok(())
}

/// Which named profile each role uses.
///
/// The three roles are the only knobs here, and each is a *profile name* rather
/// than a model: a profile is one model + one endpoint + one key + the settings
/// that go with them, so pointing planning at a local server is one pointer, not
/// four fields that have to agree.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LlmAssignment {
    /// The agent loop, tool calls, chat and streaming.
    pub base: String,
    /// Structured planning (project plans, task decomposition) and Freeform.
    pub planning: String,
    /// Source generation and fixes.
    pub coding: String,
}

/// Every named LLM entry, plus which one each role uses.
///
/// `profiles` is a `BTreeMap` so the settings UI lists the names in a stable
/// order rather than the order the file happens to hold.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LlmProfiles {
    /// Empty only for a store that has never been written;
    /// [`normalized`](Self::normalized) repairs a dangling pointer on read.
    pub assignment: LlmAssignment,
    pub profiles: BTreeMap<String, LlmConfig>,
}

/// The name a pre-profile `llm-config.json` is adopted under.
///
/// The flat store's namespace was always `deepseek.*`, so the settings a user
/// already had keep that name when they become the first profile.
pub const LEGACY_PROFILE_NAME: &str = "deepseek";

impl LlmProfiles {
    /// The profile a named role uses, if the pointer resolves.
    pub fn profile_for_role(&self, role: &str) -> Option<&LlmConfig> {
        self.profiles.get(self.role_name(role))
    }

    /// The roles that use a named profile — empty when nothing points at it.
    pub fn roles_using(&self, name: &str) -> Vec<String> {
        LLM_ROLES
            .iter()
            .filter(|role| self.role_name(role) == name)
            .map(|role| role.to_string())
            .collect()
    }

    /// The profile name a role points at, whichever role spelling is given.
    fn role_name(&self, role: &str) -> &String {
        match role {
            "planning" => &self.assignment.planning,
            "coding" => &self.assignment.coding,
            _ => &self.assignment.base,
        }
    }

    /// The concrete entry each role uses.
    ///
    /// A pointer that names no stored profile resolves to the base entry, which
    /// itself falls back to [`LlmConfig::default`] — so a store that has never
    /// been written, or one whose profile was removed behind the pointer's back,
    /// still leaves every role a working configuration instead of an empty one.
    pub fn resolve(&self) -> LlmRoleConfigs {
        let lookup = |name: &str| -> Option<&LlmConfig> { self.profiles.get(name) };
        let base = lookup(&self.assignment.base).cloned().unwrap_or_default();
        let planning = lookup(&self.assignment.planning)
            .cloned()
            .unwrap_or_else(|| base.clone());
        let coding = lookup(&self.assignment.coding)
            .cloned()
            .unwrap_or_else(|| base.clone());
        LlmRoleConfigs {
            base,
            planning,
            coding,
        }
    }

    /// A store whose every pointer names a real profile.
    ///
    /// A dangling pointer is re-pointed at the profile named after its role if
    /// there is one, otherwise at the first profile in name order; an empty store
    /// keeps empty pointers, so [`resolve`](Self::resolve) gives the defaults.
    fn normalized(mut self) -> Self {
        let repair = |name: &str, profiles: &BTreeMap<String, LlmConfig>| -> String {
            if profiles.contains_key(name) {
                return name.to_string();
            }
            profiles.keys().next().cloned().unwrap_or_default()
        };
        self.assignment.base = repair(&self.assignment.base, &self.profiles);
        self.assignment.planning = repair(&self.assignment.planning, &self.profiles);
        self.assignment.coding = repair(&self.assignment.coding, &self.profiles);
        self
    }
}

/// The structure a profile had before entries were self-contained: one connection
/// carrying a model and a budget per role.
///
/// Only ever *read*, to split a store written by an earlier build into the
/// entries this one keeps. Nothing writes this structure.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
struct SplitRoleConfig {
    api_url: String,
    api_key: String,
    model: String,
    max_tokens: u32,
    coding_max_tokens: u32,
    planning_max_tokens: u32,
    temperature: f32,
    disable_thinking: bool,
    disable_repetition_penalties: bool,
    strict_mode: bool,
    planning_model: String,
    coding_model: String,
}

impl Default for SplitRoleConfig {
    fn default() -> Self {
        let base = LlmConfig::default();
        Self {
            api_url: base.api_url,
            api_key: base.api_key,
            model: base.model,
            max_tokens: base.max_tokens,
            // The per-role budgets the old defaults carried: coding and planning
            // both had more room than a chat turn.
            coding_max_tokens: 8192,
            planning_max_tokens: 8192,
            temperature: base.temperature,
            disable_thinking: base.disable_thinking,
            disable_repetition_penalties: base.disable_repetition_penalties,
            strict_mode: base.strict_mode,
            planning_model: String::new(),
            coding_model: String::new(),
        }
    }
}

/// The pre-entry store: `{"active": name, "profiles": {name: SplitRoleConfig}}`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
struct MultiModelProfiles {
    active: String,
    profiles: BTreeMap<String, SplitRoleConfig>,
}

/// The temperature planning and coding ran at before they became entries.
///
/// Both arms hardcoded 0.2 — a small non-zero value jolts the sampler out of the
/// repetitive-degeneration loop a greedy decode fell into (see `request_body`).
/// Splitting a legacy profile therefore gives its planning and coding entries
/// that temperature, so an upgrade sends the same bodies as before; from then on
/// the value is the entry's own and the user's to change.
const ROLE_TEMPERATURE: f32 = 0.2;

/// Turn the pre-entry store into one where each role names its own entry.
///
/// Every profile becomes three entries: the connection itself under its own name,
/// a `<name>-planning` entry and a `<name>-coding` entry, each carrying the model,
/// budget and temperature that role used to send. That is what keeps the upgrade
/// behaviour-preserving — a single entry cannot carry `planning_max_tokens` *and*
/// `coding_max_tokens`, which the old structure really did.
fn split_role_profiles(legacy: &MultiModelProfiles) -> LlmProfiles {
    let mut profiles = BTreeMap::new();
    let mut assignment = LlmAssignment::default();
    let mut assigned = false;
    for (name, config) in &legacy.profiles {
        let base = LlmConfig {
            provider: LlmProvider::default(),
            api_url: config.api_url.clone(),
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            disable_thinking: config.disable_thinking,
            disable_repetition_penalties: config.disable_repetition_penalties,
            strict_mode: config.strict_mode,
        };
        let planning = LlmConfig {
            model: non_empty(&config.planning_model).unwrap_or_else(|| config.model.clone()),
            max_tokens: config.planning_max_tokens,
            temperature: ROLE_TEMPERATURE,
            ..base.clone()
        };
        let coding = LlmConfig {
            model: non_empty(&config.coding_model).unwrap_or_else(|| config.model.clone()),
            max_tokens: config.coding_max_tokens,
            temperature: ROLE_TEMPERATURE,
            ..base.clone()
        };
        let base_name = insert_unique(&mut profiles, name.clone(), base);
        let planning_name = insert_unique(&mut profiles, format!("{name}-planning"), planning);
        let coding_name = insert_unique(&mut profiles, format!("{name}-coding"), coding);
        // The active profile's triple is the live one; an empty or dangling
        // `active` falls back to the first profile in name order.
        let is_active = if legacy.active.is_empty() {
            !assigned
        } else {
            name == &legacy.active
        };
        if is_active {
            assignment = LlmAssignment {
                base: base_name,
                planning: planning_name,
                coding: coding_name,
            };
            assigned = true;
        }
    }
    LlmProfiles {
        assignment,
        profiles,
    }
}

/// Insert an entry, suffixing the name rather than overwriting it.
///
/// A profile a user literally called `local-planning` must not swallow the
/// planning entry split out of `local`.
fn insert_unique(
    profiles: &mut BTreeMap<String, LlmConfig>,
    name: String,
    config: LlmConfig,
) -> String {
    let mut candidate = name.clone();
    let mut n = 2;
    while profiles.contains_key(&candidate) {
        candidate = format!("{name}-{n}");
        n += 1;
    }
    profiles.insert(candidate.clone(), config);
    candidate
}

/// `Some(value)` for a non-empty string — the old store wrote `""` to mean
/// "use the base model".
fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_profiles_file() -> Option<(LlmProfiles, bool)> {
    let content = fs::read_to_string(llm_profiles_path()).ok()?;
    let value: Value = serde_json::from_str(&content).ok()?;
    if value.get("assignment").is_some() {
        return serde_json::from_value::<LlmProfiles>(value)
            .ok()
            .map(|profiles| (profiles, false));
    }
    // Anything else is the earlier structure, where one connection carried a model
    // per role. Split it, and report that the structure changed so the caller can
    // write the upgrade back.
    let legacy: MultiModelProfiles = serde_json::from_value(value).ok()?;
    Some((split_role_profiles(&legacy), true))
}

fn write_profiles_file(profiles: &LlmProfiles) -> Result<(), String> {
    let path = llm_profiles_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {}", e))?;
    }
    let tmp = path.with_extension("json.tmp");
    let content = serde_json::to_string_pretty(profiles)
        .map_err(|e| format!("serialize llm profiles: {}", e))?;
    fs::write(&tmp, content).map_err(|e| format!("write llm profiles: {}", e))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename llm profiles: {}", e))?;
    Ok(())
}

/// The entries a pre-profile `llm-config.json` becomes, if there is one to adopt.
///
/// Only a map that actually carries `deepseek.*` settings is adopted: the same
/// file also holds the global `tavily.api_key`, and a file with nothing but that
/// is not a configuration worth naming. The old file is left in place — this is
/// a read-side adoption, not a move, so nothing is destroyed and an older build
/// still finds its settings.
fn adopt_legacy_single_config() -> Option<LlmProfiles> {
    let map = read_config_map();
    if !map.keys().any(|key| key.starts_with("deepseek.")) {
        return None;
    }
    let (base, planning, coding) = legacy_entries_from_map(&map);
    let name = LEGACY_PROFILE_NAME.to_string();
    let planning_name = format!("{name}-planning");
    let coding_name = format!("{name}-coding");
    let mut profiles = BTreeMap::new();
    profiles.insert(name.clone(), base);
    profiles.insert(planning_name.clone(), planning);
    profiles.insert(coding_name.clone(), coding);
    Some(LlmProfiles {
        assignment: LlmAssignment {
            base: name,
            planning: planning_name,
            coding: coding_name,
        },
        profiles,
    })
}

/// The whole profiles store, adopting a pre-profile `llm-config.json` once.
fn load_profiles() -> LlmProfiles {
    if let Some((profiles, migrated)) = read_profiles_file() {
        let profiles = profiles.normalized();
        if migrated {
            // The file was in the structure a build wrote when a profile carried a
            // model per role. The split above is the upgrade; writing it back is
            // what makes it permanent, and it is best effort so a read-only
            // config dir does not turn loading into an error.
            let _ = write_profiles_file(&profiles);
        }
        return profiles;
    }
    if let Some(profiles) = adopt_legacy_single_config() {
        let profiles = profiles.normalized();
        // Best effort: this call returns the adopted store either way, so a
        // read-only config dir must not turn loading into an error. The write is
        // what makes the adoption stick for the next call.
        let _ = write_profiles_file(&profiles);
        return profiles;
    }
    LlmProfiles::default()
}

/// Every named profile, in name order.
pub fn list_llm_profiles() -> Vec<String> {
    load_profiles().profiles.keys().cloned().collect()
}

/// The whole store, for callers that need the names *and* their settings.
pub fn llm_profiles() -> LlmProfiles {
    load_profiles()
}

/// The name of the base profile (`""` when the store has none).
///
/// Kept as the pre-assignment spelling of "which configuration is live": the base
/// entry is the one the agent loop, chat and tools use.
pub fn base_llm_profile_name() -> String {
    load_profiles().assignment.base
}

/// The profile names that use a named profile, by role — empty when nothing does.
pub fn roles_using_llm_profile(name: &str) -> Vec<String> {
    load_profiles().roles_using(name)
}

/// One named profile's settings.
pub fn load_llm_profile(name: &str) -> Option<LlmConfig> {
    load_profiles().profiles.get(name).cloned()
}

/// Create or overwrite a named profile.
///
/// The first profile saved into an empty store is assigned to every role: a store
/// with profiles and no assignment would leave every LLM call on the defaults.
pub fn save_llm_profile(name: &str, config: &LlmConfig) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("profile name must not be empty".to_string());
    }
    let mut profiles = load_profiles();
    profiles.profiles.insert(name.to_string(), config.clone());
    if profiles.assignment.base.is_empty() {
        profiles.assignment.base = name.to_string();
    }
    if profiles.assignment.planning.is_empty() {
        profiles.assignment.planning = name.to_string();
    }
    if profiles.assignment.coding.is_empty() {
        profiles.assignment.coding = name.to_string();
    }
    write_profiles_file(&profiles)
}

/// Remove a named profile.
///
/// A profile any role is assigned to is refused rather than deleted, so there is
/// never an instant where a delete lands on the live configuration and every LLM
/// call silently falls back to the compiled-in defaults. Assign another first.
pub fn delete_llm_profile(name: &str) -> Result<(), String> {
    let mut profiles = load_profiles();
    if !profiles.profiles.contains_key(name) {
        return Err(format!("unknown profile: {name}"));
    }
    let roles = profiles.roles_using(name);
    if !roles.is_empty() {
        return Err(format!(
            "profile {name} is used by {}; assign another first",
            roles.join(", ")
        ));
    }
    profiles.profiles.remove(name);
    write_profiles_file(&profiles)
}

/// Point one role at a named profile, returning the assignment now in force.
///
/// `role` is `base`, `planning` or `coding`. An assignment is the whole reason a
/// profile exists, so an unknown role or an unknown profile is an error rather
/// than a write that would leave a pointer dangling.
pub fn assign_llm_role(role: &str, name: &str) -> Result<LlmAssignment, String> {
    if !LLM_ROLES.contains(&role) {
        return Err(format!(
            "unknown role: {role} (expected one of {})",
            LLM_ROLES.join(", ")
        ));
    }
    let mut profiles = load_profiles();
    if !profiles.profiles.contains_key(name) {
        return Err(format!("unknown profile: {name}"));
    }
    match role {
        "planning" => profiles.assignment.planning = name.to_string(),
        "coding" => profiles.assignment.coding = name.to_string(),
        _ => profiles.assignment.base = name.to_string(),
    }
    write_profiles_file(&profiles)?;
    Ok(profiles.assignment)
}

/// Point **every** role at one profile — "use this configuration everywhere".
///
/// The pre-entry store had exactly one active profile for all roles; this is that
/// gesture in the new model, and what `config/setActiveProfile` still means.
pub fn assign_all_llm_roles(name: &str) -> Result<LlmAssignment, String> {
    if !load_profiles().profiles.contains_key(name) {
        return Err(format!("unknown profile: {name}"));
    }
    for role in LLM_ROLES {
        assign_llm_role(role, name)?;
    }
    Ok(load_profiles().assignment)
}

/// The settings the base role uses: the profile assigned to `base`.
///
/// Falls back to [`LlmConfig::default`] when the store has no profiles — a fresh
/// install, or a test that never wrote one — which is the behaviour every
/// existing caller already had from an empty flat config file.
pub fn load_global_llm_config() -> LlmConfig {
    resolve_llm_configs().base
}

/// The concrete entry each role uses, for a caller that has to push them into
/// the running actor (startup, the FFI reload path, the settings RPCs).
pub fn resolve_llm_configs() -> LlmRoleConfigs {
    load_profiles().resolve()
}

/// The entries a pre-profile flat `deepseek.*` map becomes: base, planning and
/// coding.
///
/// Split out of [`adopt_legacy_single_config`] so the parsing can be asserted from
/// an in-memory map — no disk, no process environment. The role keys the old store
/// carried (`planning_model`, `coding_model`, `planning_max_tokens`,
/// `coding_max_tokens`) exist only here: they are read to fill the split entries
/// and are not part of the flat key namespace any more.
fn legacy_entries_from_map(map: &Map<String, Value>) -> (LlmConfig, LlmConfig, LlmConfig) {
    let default = LlmConfig::default();
    let get = |key: &str, fallback: &str| -> String {
        map.get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback.to_string())
    };
    // Token budgets accept either a JSON number or a numeric string, so a
    // hand-edited file and the settings UI (which writes strings) both work.
    let get_u32 = |key: &str, fallback: u32| -> u32 {
        match map.get(key) {
            Some(Value::Number(n)) => n.as_u64().map(|n| n as u32).unwrap_or(fallback),
            Some(v) => v
                .as_str()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(fallback),
            None => fallback,
        }
    };
    // Flags accept a JSON bool or the string spellings a hand-edited file / settings UI writes, so
    // `"true"`, `"1"`, `"yes"`, `"on"` all mean on and anything unrecognised falls back to the default.
    let get_bool = |key: &str, fallback: bool| -> bool {
        match map.get(key) {
            Some(Value::Bool(b)) => *b,
            Some(v) => v
                .as_str()
                .map(|s| {
                    matches!(
                        s.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes" | "on"
                    )
                })
                .unwrap_or(fallback),
            None => fallback,
        }
    };
    let base = LlmConfig {
        // The flat store predates providers: every entry in it is an HTTP endpoint.
        provider: LlmProvider::default(),
        api_key: get("deepseek.api_key", ""),
        model: get("deepseek.model", &default.model),
        api_url: get("deepseek.api_url", &default.api_url),
        max_tokens: get_u32("deepseek.max_tokens", default.max_tokens),
        temperature: default.temperature,
        disable_thinking: get_bool("deepseek.disable_thinking", default.disable_thinking),
        disable_repetition_penalties: get_bool(
            "deepseek.disable_repetition_penalties",
            default.disable_repetition_penalties,
        ),
        strict_mode: default.strict_mode,
    };
    // The role entries inherit the connection and differ only in the model, the
    // budget and the temperature the old arms hardcoded.
    let planning = LlmConfig {
        model: get("deepseek.planning_model", &base.model),
        max_tokens: get_u32("deepseek.planning_max_tokens", 8192),
        temperature: ROLE_TEMPERATURE,
        ..base.clone()
    };
    let coding = LlmConfig {
        model: get("deepseek.coding_model", &base.model),
        max_tokens: get_u32("deepseek.coding_max_tokens", 8192),
        temperature: ROLE_TEMPERATURE,
        ..base.clone()
    };
    (base, planning, coding)
}

/// One entry's settings in the flat `deepseek.*` spellings the pre-profile store
/// used.
///
/// The per-key accessors ([`get_global_llm_config_key`] /
/// [`set_global_llm_config_key`]) and the "settings as a flat map" reply
/// ([`global_config_json`]) both predate entries; this is the one place that
/// translates a base entry, so none of them can drift from the others. Values are
/// strings because the flat store is string-valued and its readers round-trip
/// through it. The assignment is added by the callers, not here: a profile on its
/// own does not know which role uses it.
fn llm_config_to_map(config: &LlmConfig) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("deepseek.api_key".to_string(), json!(config.api_key));
    out.insert("deepseek.model".to_string(), json!(config.model));
    out.insert("deepseek.api_url".to_string(), json!(config.api_url));
    out.insert(
        "deepseek.max_tokens".to_string(),
        json!(config.max_tokens.to_string()),
    );
    out.insert(
        "deepseek.temperature".to_string(),
        json!(config.temperature.to_string()),
    );
    out.insert(
        "deepseek.disable_thinking".to_string(),
        json!(config.disable_thinking.to_string()),
    );
    out.insert(
        "deepseek.disable_repetition_penalties".to_string(),
        json!(config.disable_repetition_penalties.to_string()),
    );
    out.insert(
        "deepseek.strict_mode".to_string(),
        json!(config.strict_mode.to_string()),
    );
    out
}

/// One key's value: the base entry's for `deepseek.*`, the flat store's for
/// everything else (`tavily.api_key`).
pub fn get_global_llm_config_key(key: &str) -> Option<String> {
    if let Some(role) = role_of_profile_key(key) {
        let name = role_profile_name(&llm_profiles().assignment, role);
        return if name.is_empty() { None } else { Some(name) };
    }
    if key.starts_with("deepseek.") {
        return llm_config_to_map(&load_global_llm_config())
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
    }
    read_config_map()
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// The role a `deepseek.<role>_profile` key addresses.
fn role_of_profile_key(key: &str) -> Option<&'static str> {
    match key {
        "deepseek.base_profile" => Some("base"),
        "deepseek.planning_profile" => Some("planning"),
        "deepseek.coding_profile" => Some("coding"),
        _ => None,
    }
}

/// The profile name an assignment holds for a role.
fn role_profile_name(assignment: &LlmAssignment, role: &str) -> String {
    match role {
        "planning" => assignment.planning.clone(),
        "coding" => assignment.coding.clone(),
        _ => assignment.base.clone(),
    }
}

/// Apply one `deepseek.*` key to a **base entry**'s settings.
///
/// Parsing mirrors [`legacy_entries_from_map`]: the same bool spellings, the same
/// numeric-string budgets. An unknown key is an error rather than a silent
/// no-op, so a typo in the settings UI surfaces instead of looking saved.
fn apply_llm_key(config: &mut LlmConfig, key: &str, value: &str) -> Result<(), String> {
    let as_bool = |v: &str| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        )
    };
    let as_u32 = |v: &str| {
        v.trim()
            .parse::<u32>()
            .map_err(|_| format!("{key}: not a whole number: {v}"))
    };
    match key {
        "deepseek.api_key" => config.api_key = value.to_string(),
        "deepseek.model" => config.model = value.to_string(),
        "deepseek.api_url" => config.api_url = value.to_string(),
        "deepseek.max_tokens" => config.max_tokens = as_u32(value)?,
        "deepseek.temperature" => {
            config.temperature = value
                .trim()
                .parse::<f32>()
                .map_err(|_| format!("{key}: not a number: {value}"))?
        }
        "deepseek.disable_thinking" => config.disable_thinking = as_bool(value),
        "deepseek.disable_repetition_penalties" => {
            config.disable_repetition_penalties = as_bool(value)
        }
        "deepseek.strict_mode" => config.strict_mode = as_bool(value),
        other => return Err(format!("unsupported config key: {other}")),
    }
    Ok(())
}

/// Set one key and return the **base** entry now in force.
///
/// A `deepseek.*` setting key addresses the base entry, so the pre-profile per-key
/// API (and anything that still writes it) edits whatever configuration the agent
/// loop is on instead of a second, parallel copy of it. A
/// `deepseek.<role>_profile` key is an assignment and re-points that role.
/// Everything else — `tavily.api_key` — stays in the flat store, because a
/// web-search key is not a property of the chosen provider.
pub fn set_global_llm_config_key(key: &str, value: &str) -> Result<LlmConfig, String> {
    if let Some(role) = role_of_profile_key(key) {
        assign_llm_role(role, value.trim())?;
        return Ok(load_global_llm_config());
    }
    if key.starts_with("deepseek.") {
        let mut profiles = load_profiles();
        // A store with no base profile yet (nothing saved since the config dir
        // was created) writes under the adopted name rather than a blank one.
        let base = if profiles.assignment.base.is_empty() {
            LEGACY_PROFILE_NAME.to_string()
        } else {
            profiles.assignment.base.clone()
        };
        let config = profiles.profiles.entry(base.clone()).or_default();
        // An unknown key or a bad number is refused before the write, so a typo
        // surfaces instead of leaving a half-edited store.
        apply_llm_key(config, key, value)?;
        profiles.assignment.base = base.clone();
        write_profiles_file(&profiles)?;
        return profiles
            .profiles
            .get(&base)
            .cloned()
            .ok_or_else(|| format!("unknown profile: {base}"));
    }
    let mut map = read_config_map();
    map.insert(key.to_string(), Value::String(value.to_string()));
    write_config_map(&map)?;
    Ok(load_global_llm_config())
}

pub fn global_config_json() -> Value {
    // The base entry in the flat spellings the settings UI has always read.
    let store = load_profiles();
    let mut out = llm_config_to_map(&store.resolve().base);
    // Web-search API keys (Tavily) — surfaced for the settings UI.
    out.insert(
        "tavily.api_key".to_string(),
        json!(get_global_llm_config_key("tavily.api_key").unwrap_or_default()),
    );
    // Which named profile each role uses, and the names there are to choose
    // between. Kept inside `config` so a reader of the flat map (the pre-profile
    // settings UI) needs no change to keep working.
    out.insert("base_profile".to_string(), json!(store.assignment.base));
    out.insert(
        "planning_profile".to_string(),
        json!(store.assignment.planning),
    );
    out.insert("coding_profile".to_string(), json!(store.assignment.coding));
    // The pre-assignment spelling of "which configuration is live": the base one.
    out.insert("active_profile".to_string(), json!(store.assignment.base));
    out.insert(
        "profiles".to_string(),
        json!(store.profiles.keys().cloned().collect::<Vec<String>>()),
    );
    json!({ "config": out })
}

/// The whole profile store as JSON, for the settings UI:
///
/// ```json
/// { "assignment": { "base": "local-qwen", "planning": "local-qwen-planning",
///                   "coding": "local-qwen-coding" },
///   "profiles": [ { "name": "deepseek", "config": { … a full LlmConfig … } } ] }
/// ```
///
/// `config` carries serde field names, because an entry *is* an `LlmConfig`. The
/// flat `deepseek.*` spellings stay in [`global_config_json`] for the per-key
/// writer that predates them.
pub fn llm_profiles_json() -> Value {
    let profiles = load_profiles();
    let entries: Vec<Value> = profiles
        .profiles
        .iter()
        .map(|(name, config)| json!({"name": name, "config": config}))
        .collect();
    json!({ "assignment": profiles.assignment, "profiles": entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny file writer that creates parents, so a test reads as the layout.
    fn put(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// The pre-scope layout is adopted: the listed entries move under the app
    /// scope, and unlisted ones are left exactly where the user put them.
    #[test]
    fn migration_adopts_a_flat_layout_into_the_app_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let scoped = base.join("spire-code");
        put(&base.join("llm-config.json"), r#"{"deepseek.api_key":"k"}"#);
        put(&base.join("platforms/esp32c3.yaml"), "id: esp32c3\n");
        std::fs::create_dir_all(base.join("knowledge")).unwrap();
        std::fs::create_dir_all(base.join("gis-data")).unwrap();

        let adopted = migrate_legacy_in(base, &scoped);

        for entry in ["llm-config.json", "platforms", "knowledge"] {
            assert!(
                adopted.contains(&entry.to_string()),
                "{entry} adopted: {adopted:?}"
            );
            assert!(scoped.join(entry).exists(), "{entry} moved into the scope");
            assert!(!base.join(entry).exists(), "{entry} left the base");
        }
        // A rename, not a copy: the content came with it.
        assert!(scoped.join("platforms/esp32c3.yaml").exists());
        // Not listed → untouched.
        assert!(base.join("gis-data").exists());
        assert!(!scoped.join("gis-data").exists());
    }

    #[test]
    fn migration_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let scoped = base.join("spire-code");
        put(&base.join("llm-config.json"), "{}");

        assert_eq!(
            migrate_legacy_in(base, &scoped),
            vec!["llm-config.json".to_string()]
        );
        assert!(
            migrate_legacy_in(base, &scoped).is_empty(),
            "nothing left to adopt"
        );
        assert!(scoped.join("llm-config.json").exists());
    }

    #[test]
    fn migration_never_clobbers_an_existing_scoped_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let scoped = base.join("spire-code");
        put(&base.join("llm-config.json"), r#"{"legacy":true}"#);
        put(&scoped.join("llm-config.json"), r#"{"scoped":true}"#);

        assert!(migrate_legacy_in(base, &scoped).is_empty());
        assert_eq!(
            std::fs::read_to_string(scoped.join("llm-config.json")).unwrap(),
            r#"{"scoped":true}"#
        );
        // The legacy copy is left alone rather than deleted: a collision is not
        // a licence to destroy data.
        assert!(base.join("llm-config.json").exists());
    }

    #[test]
    fn migration_does_nothing_when_the_scope_is_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        put(&tmp.path().join("llm-config.json"), "{}");
        assert!(migrate_legacy_in(tmp.path(), tmp.path()).is_empty());
        assert!(tmp.path().join("llm-config.json").exists(), "untouched");
    }

    /// `SPIRE_APP_NAME` overrides whatever the application crate set.
    /// Process-global, so the mutation is held under a lock and restored.
    #[test]
    fn app_name_env_overrides_the_application_name() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var(SPIRE_APP_NAME).ok();

        std::env::set_var(SPIRE_APP_NAME, "spire-test-app");
        assert_eq!(app_name(), "spire-test-app");

        match previous {
            Some(v) => std::env::set_var(SPIRE_APP_NAME, v),
            None => std::env::remove_var(SPIRE_APP_NAME),
        }
    }

    /// The role budgets are read from config, accepting either a numeric string
    /// (what the settings UI writes) or a JSON number (a hand edit), and falling
    /// back to the old defaults when absent or unusable. These are the knobs that
    /// lift a big fill plan above the server's 10,000-token output ceiling, and
    /// they now populate the split planning/coding entries.
    #[test]
    fn role_budgets_read_string_or_number_with_a_default() {
        // Absent → the budgets the old defaults carried.
        let (base, planning, coding) = legacy_entries_from_map(&Map::new());
        assert_eq!(planning.max_tokens, 8192);
        assert_eq!(coding.max_tokens, 8192);
        // The base entry keeps the chat budget, and planning/coding carry the
        // temperature their arms used to hardcode.
        assert_eq!(base.max_tokens, LlmConfig::default().max_tokens);
        assert_eq!(planning.temperature, ROLE_TEMPERATURE);
        assert_eq!(coding.temperature, ROLE_TEMPERATURE);
        assert_eq!(base.temperature, LlmConfig::default().temperature);

        // Numeric strings, which the settings UI writes → parsed.
        let mut m = Map::new();
        m.insert(
            "deepseek.planning_max_tokens".to_string(),
            Value::String("10000".to_string()),
        );
        m.insert(
            "deepseek.coding_max_tokens".to_string(),
            Value::String("12000".to_string()),
        );
        let (_, planning, coding) = legacy_entries_from_map(&m);
        assert_eq!(planning.max_tokens, 10000);
        assert_eq!(coding.max_tokens, 12000);

        // JSON numbers, which a hand edit writes → parsed too.
        let mut m = Map::new();
        m.insert("deepseek.planning_max_tokens".to_string(), json!(9000));
        assert_eq!(legacy_entries_from_map(&m).1.max_tokens, 9000);

        // Junk → back to the default rather than a broken request body.
        let mut m = Map::new();
        m.insert(
            "deepseek.planning_max_tokens".to_string(),
            Value::String("lots".to_string()),
        );
        assert_eq!(legacy_entries_from_map(&m).1.max_tokens, 8192);
    }

    /// A flat map's per-role model is what the split planning/coding entries
    /// carry, and an empty one means "same model as the base entry" — the rule the
    /// old `complete()` applied when a role field was blank.
    #[test]
    fn role_models_split_into_their_own_entries() {
        let mut m = Map::new();
        m.insert("deepseek.model".to_string(), json!("base-model"));
        m.insert("deepseek.planning_model".to_string(), json!("plan-model"));
        // `coding_model` deliberately absent.
        let (base, planning, coding) = legacy_entries_from_map(&m);
        assert_eq!(base.model, "base-model");
        assert_eq!(planning.model, "plan-model");
        assert_eq!(coding.model, "base-model", "blank role model follows base");
    }

    /// The model-behaviour switches are read in every spelling a file or the settings UI may write,
    /// and are OFF unless asked for — a provider that does not know a field must keep receiving
    /// exactly the body it received before.
    #[test]
    fn model_switches_read_bool_or_string_and_default_off() {
        fn flag(key: &str, map: &Map<String, Value>) -> bool {
            let (base, planning, coding) = legacy_entries_from_map(map);
            match key {
                "deepseek.disable_thinking" => {
                    // Every split entry inherits the connection's switches.
                    assert_eq!(planning.disable_thinking, base.disable_thinking);
                    assert_eq!(coding.disable_thinking, base.disable_thinking);
                    base.disable_thinking
                }
                "deepseek.disable_repetition_penalties" => {
                    assert_eq!(
                        planning.disable_repetition_penalties,
                        base.disable_repetition_penalties
                    );
                    assert_eq!(
                        coding.disable_repetition_penalties,
                        base.disable_repetition_penalties
                    );
                    base.disable_repetition_penalties
                }
                other => panic!("unhandled switch {other}"),
            }
        }
        fn set(key: &str, value: Value) -> Map<String, Value> {
            let mut m = Map::new();
            m.insert(key.to_string(), value);
            m
        }

        for key in [
            "deepseek.disable_thinking",
            "deepseek.disable_repetition_penalties",
        ] {
            // Absent → off, which is what a provider with no support for the field needs.
            assert!(!flag(key, &Map::new()), "{key} is off unless asked for");

            // A JSON bool, which a hand edit writes.
            assert!(flag(key, &set(key, json!(true))), "{key} accepts a bool");

            // The string spellings the config store and settings UI write.
            for spelling in ["true", "TRUE", "1", "yes", "on"] {
                assert!(
                    flag(key, &set(key, Value::String(spelling.to_string()))),
                    "{key} {spelling:?} means on"
                );
            }

            // Anything unrecognised (or an explicit false) leaves it off.
            for spelling in ["false", "0", "no", "nonsense"] {
                assert!(
                    !flag(key, &set(key, Value::String(spelling.to_string()))),
                    "{key} {spelling:?} is not on"
                );
            }
        }
    }

    /// A config dir for one test, installed through `SPIRE_CONFIG_DIR`.
    ///
    /// The variable is process-global, so mutations are serialised on a lock and
    /// the previous value restored on drop — the same discipline the app-name
    /// test uses.
    struct ConfigDirGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Option<String>,
    }

    static CONFIG_DIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl ConfigDirGuard {
        fn new(dir: &Path) -> Self {
            let lock = CONFIG_DIR_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let previous = std::env::var(SPIRE_CONFIG_DIR).ok();
            std::env::set_var(SPIRE_CONFIG_DIR, dir);
            Self {
                _lock: lock,
                previous,
            }
        }
    }

    impl Drop for ConfigDirGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(SPIRE_CONFIG_DIR, value),
                None => std::env::remove_var(SPIRE_CONFIG_DIR),
            }
        }
    }

    /// A pre-profile `llm-config.json` becomes three entries — the connection
    /// itself plus a planning and a coding entry — assigned to the three roles,
    /// with its settings intact. The Tavily key, which the same file also holds,
    /// stays behind rather than being folded into a provider entry it does not
    /// belong to.
    #[test]
    fn legacy_flat_config_is_adopted_as_three_assigned_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());
        put(
            &tmp.path().join("llm-config.json"),
            r#"{"deepseek.api_key":"sk-legacy","deepseek.model":"deepseek-chat",
                "deepseek.planning_max_tokens":"10000","tavily.api_key":"tvly-x"}"#,
        );

        let roles = resolve_llm_configs();
        assert_eq!(roles.base.api_key, "sk-legacy");
        // The planning budget the old flat store carried is now the planning
        // entry's own, and the coding entry kept the old 8192 default.
        assert_eq!(roles.planning.max_tokens, 10000);
        assert_eq!(roles.coding.max_tokens, 8192);
        assert_eq!(
            list_llm_profiles(),
            vec!["deepseek", "deepseek-coding", "deepseek-planning"]
        );
        let assignment = llm_profiles().assignment;
        assert_eq!(assignment.base, "deepseek");
        assert_eq!(assignment.planning, "deepseek-planning");
        assert_eq!(assignment.coding, "deepseek-coding");
        assert_eq!(base_llm_profile_name(), "deepseek");
        // The adoption is written, so the next call reads the new store.
        assert!(tmp.path().join("llm-profiles.json").exists());
        // The web-search key is not a property of the provider entry.
        assert_eq!(
            get_global_llm_config_key("tavily.api_key").as_deref(),
            Some("tvly-x")
        );
    }

    /// A file with no `deepseek.*` settings is not adopted: there is no
    /// configuration in it to name.
    #[test]
    fn a_config_without_provider_keys_is_not_adopted() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());
        put(
            &tmp.path().join("llm-config.json"),
            r#"{"tavily.api_key":"tvly-x"}"#,
        );

        assert!(list_llm_profiles().is_empty());
        assert_eq!(base_llm_profile_name(), "");
        // Defaults, exactly as an empty store always gave — for every role.
        let roles = resolve_llm_configs();
        assert_eq!(roles.base.model, LlmConfig::default().model);
        assert_eq!(roles.planning.model, LlmConfig::default().model);
        assert_eq!(roles.coding.model, LlmConfig::default().model);
    }

    /// The pre-entry store — one connection per profile with a model and budget
    /// per role — is split on read: each profile becomes three concrete entries
    /// and the active one's triple is assigned. This is what keeps an upgrade of
    /// an existing `llm-profiles.json` sending the bodies it used to.
    #[test]
    fn a_profile_with_a_model_per_role_splits_into_three_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());
        put(
            &tmp.path().join("llm-profiles.json"),
            r#"{"active":"local","profiles":{"local":{
                "api_key":"lan","api_url":"http://10.0.10.131:8000/v1/chat/completions",
                "model":"qwen3.5-4b-4bit","max_tokens":4096,
                "planning_model":"qwen3.8-27b-4bit","planning_max_tokens":10000,
                "coding_model":"qwen3.5-4b-4bit","coding_max_tokens":12000,
                "temperature":0.7,"disable_thinking":true,
                "disable_repetition_penalties":true}}}"#,
        );

        let store = llm_profiles();
        assert_eq!(
            store.profiles.keys().cloned().collect::<Vec<_>>(),
            vec![
                "local".to_string(),
                "local-coding".to_string(),
                "local-planning".to_string()
            ]
        );
        assert_eq!(store.assignment.base, "local");
        assert_eq!(store.assignment.planning, "local-planning");
        assert_eq!(store.assignment.coding, "local-coding");

        let roles = store.resolve();
        // The base entry is the connection as it was.
        assert_eq!(roles.base.model, "qwen3.5-4b-4bit");
        assert_eq!(roles.base.max_tokens, 4096);
        assert_eq!(roles.base.temperature, 0.7);
        assert_eq!(roles.base.api_key, "lan");
        // Planning and coding kept their model, their budget and the 0.2 their
        // arms hardcoded, and inherited the connection's flags.
        assert_eq!(roles.planning.model, "qwen3.8-27b-4bit");
        assert_eq!(roles.planning.max_tokens, 10000);
        assert_eq!(roles.planning.temperature, ROLE_TEMPERATURE);
        assert_eq!(roles.coding.model, "qwen3.5-4b-4bit");
        assert_eq!(roles.coding.max_tokens, 12000);
        assert_eq!(roles.coding.temperature, ROLE_TEMPERATURE);
        for entry in [&roles.planning, &roles.coding] {
            assert!(entry.disable_thinking);
            assert!(entry.disable_repetition_penalties);
            assert_eq!(entry.api_url, roles.base.api_url);
        }
    }

    /// The upgrade is one-way and one-time: reading a store in the old structure
    /// writes the new one back immediately, so a second read must not split it
    /// again and the file on disk is in the entry-per-model structure from then on.
    #[test]
    fn the_split_happens_once_and_the_new_structure_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());
        put(
            &tmp.path().join("llm-profiles.json"),
            r#"{"active":"local","profiles":{"local":{"api_key":"lan","model":"m"}}}"#,
        );

        // The first read splits AND persists, so nothing has to be saved for the
        // upgrade to stick.
        assert_eq!(resolve_llm_configs().base.model, "m");
        let written = std::fs::read_to_string(tmp.path().join("llm-profiles.json")).unwrap();
        assert!(
            written.contains("\"assignment\""),
            "the file is in the new structure: {written}"
        );
        assert!(!written.contains("planning_max_tokens"), "{written}");

        assert_eq!(
            list_llm_profiles(),
            vec!["local", "local-coding", "local-planning"],
            "no second split"
        );
    }

    /// Entries save, list in name order, get assigned to roles and delete; an
    /// entry a role uses is refused by delete so the live configuration cannot
    /// vanish under a call.
    #[test]
    fn profiles_save_assign_and_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());

        let cloud = LlmConfig {
            api_key: "sk-cloud".to_string(),
            ..Default::default()
        };
        let local = LlmConfig {
            api_key: "local".to_string(),
            model: "qwen3.5-4b-4bit".to_string(),
            ..Default::default()
        };
        save_llm_profile("cloud", &cloud).unwrap();
        // The first entry in an empty store is assigned to every role: one
        // connection with nothing pointing at it would leave the defaults live.
        assert_eq!(base_llm_profile_name(), "cloud");
        let first = llm_profiles().assignment;
        assert_eq!(first.planning, "cloud");
        assert_eq!(first.coding, "cloud");

        save_llm_profile("local", &local).unwrap();
        assert_eq!(list_llm_profiles(), vec!["cloud", "local"], "name order");

        // Pointing a role at an entry returns the assignment now in force.
        let assignment = assign_llm_role("planning", "local").unwrap();
        assert_eq!(assignment.planning, "local");
        assert_eq!(assignment.base, "cloud", "other roles untouched");
        // …and the running actor would get exactly this.
        let roles = resolve_llm_configs();
        assert_eq!(roles.base.api_key, "sk-cloud");
        assert_eq!(roles.planning.model, "qwen3.5-4b-4bit");

        // "Use this everywhere" is the pre-entry gesture.
        let assignment = assign_all_llm_roles("local").unwrap();
        assert_eq!(assignment.base, "local");
        assert_eq!(assignment.planning, "local");
        assert_eq!(assignment.coding, "local");
        assert_eq!(load_global_llm_config().model, "qwen3.5-4b-4bit");

        // The reply the settings UI reads: names in order, each with its settings,
        // plus the assignment.
        let payload = llm_profiles_json();
        assert_eq!(payload["assignment"]["base"], json!("local"));
        assert_eq!(payload["assignment"]["planning"], json!("local"));
        let entries = payload["profiles"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], json!("cloud"));
        assert_eq!(entries[1]["name"], json!("local"));
        assert_eq!(entries[1]["config"]["model"], json!("qwen3.5-4b-4bit"));

        // An assigned entry is refused; an unused one deletes.
        assert!(
            delete_llm_profile("local").is_err(),
            "an assigned profile cannot be deleted"
        );
        delete_llm_profile("cloud").unwrap();
        assert_eq!(list_llm_profiles(), vec!["local"]);
        assert!(delete_llm_profile("cloud").is_err(), "already gone");
        assert!(
            assign_llm_role("planning", "nope").is_err(),
            "unknown profile"
        );
        assert!(assign_llm_role("bogus", "local").is_err(), "unknown role");
        assert!(save_llm_profile("   ", &cloud).is_err(), "blank name");
    }

    /// A dangling pointer (a hand-edited file, or an entry removed by some other
    /// means) resolves to a real entry instead of leaving the process on the
    /// compiled-in defaults — and the new structure's assignment is honoured.
    #[test]
    fn a_dangling_assignment_resolves_to_a_real_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());
        put(
            &tmp.path().join("llm-profiles.json"),
            r#"{"assignment":{"base":"gone","planning":"gone","coding":"local"},
                "profiles":{"local":{"api_key":"local","model":"m"}}}"#,
        );

        assert_eq!(base_llm_profile_name(), "local");
        let roles = resolve_llm_configs();
        assert_eq!(roles.base.model, "m");
        // Planning falls back to the base entry, not to the defaults.
        assert_eq!(roles.planning.model, "m");
        assert_eq!(roles.coding.model, "m");
        // The repair is returned, and the next write persists it.
        assert_eq!(llm_profiles().assignment.coding, "local");
    }

    /// The pre-profile per-key writer addresses the **base** entry, so anything
    /// that still writes `deepseek.*` cannot create a second, parallel
    /// configuration that the agent loop never reads — and the `*_profile` keys
    /// are assignments, not settings.
    #[test]
    fn the_per_key_writer_edits_the_base_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let _dir = ConfigDirGuard::new(tmp.path());

        save_llm_profile(
            "cloud",
            &LlmConfig {
                api_key: "sk-cloud".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        save_llm_profile(
            "local",
            &LlmConfig {
                api_key: "local".to_string(),
                model: "before".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        assign_all_llm_roles("local").unwrap();

        let updated = set_global_llm_config_key("deepseek.model", "qwen3.5-4b-4bit").unwrap();
        assert_eq!(updated.model, "qwen3.5-4b-4bit");
        assert_eq!(load_global_llm_config().model, "qwen3.5-4b-4bit");
        // The other entry is untouched.
        assert_eq!(
            load_llm_profile("cloud").unwrap().model,
            LlmConfig::default().model
        );
        // Budgets, flags and temperature parse the way a hand-edited file does.
        set_global_llm_config_key("deepseek.max_tokens", "10000").unwrap();
        set_global_llm_config_key("deepseek.temperature", "0.2").unwrap();
        set_global_llm_config_key("deepseek.disable_thinking", "yes").unwrap();
        let cfg = load_global_llm_config();
        assert_eq!(cfg.max_tokens, 10000);
        assert_eq!(cfg.temperature, 0.2);
        assert!(cfg.disable_thinking);

        // A `*_profile` key re-points a role instead of editing an entry.
        set_global_llm_config_key("deepseek.planning_profile", "cloud").unwrap();
        assert_eq!(llm_profiles().assignment.planning, "cloud");
        assert_eq!(resolve_llm_configs().planning.api_key, "sk-cloud");
        assert_eq!(
            get_global_llm_config_key("deepseek.planning_profile").as_deref(),
            Some("cloud")
        );

        // A typo surfaces instead of looking saved.
        assert!(set_global_llm_config_key("deepseek.bogus", "1").is_err());
        assert!(set_global_llm_config_key("deepseek.max_tokens", "lots").is_err());
        assert!(set_global_llm_config_key("deepseek.coding_profile", "nope").is_err());
    }
}
