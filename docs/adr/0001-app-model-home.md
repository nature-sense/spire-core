# ADR 0001 — Home for the shared application-structure model

- **Status:** Accepted
- **Date:** 2026-07-12
- **Deciders:** Spire maintainers
- **Related:** `docs/app-model-roadmap.md`

## Context

`spire-code` and `spire-esp32` are converging on authoring spire applications
from one abstract model (`ApplicationSpec`: board, resources, messages, units,
wiring, facets). The model and its machinery are currently duplicated across two
independent Cargo workspaces. To let `spire-code` author *any* spire application
(including ESP-IDF ones) the model must have a single shared home.

Two candidates were considered:

1. **A new `spire-app-model` crate** — minimal deps (`serde` + `serde_yaml`),
   clean domain boundary, small dependency surface for consumers such as the
   Swift codegen.
2. **`spire-core::app_model`** — the existing shared "common app functionality"
   crate, already depended on by all three apps.

The case for `spire-core` turned out to be stronger than first assumed:

- `spire-core` is *already* the shared crate pulled by every app (code, esp32,
  gis).
- It already depends on `serde`, `serde_json`, and `serde_yaml`, so it can host
  `composition.spire` serialization with no new dependencies.
- Its `build_types.rs` already carries the model's seed: `ProjectStructure`
  enumerates `SpireApp`/`Embedded`/`EmbeddedApp`/`IdfLibrary`/`IdfApplication`,
  and the `IdfApplication` doc literally states *"an application holds the
  composition — which components are used, how the actors are wired, and the
  board facts."* The vocabulary already lives here.
- `build_types.rs` is itself a precedent: its module doc says it exists as *"a
  single source of truth to prevent the per-server structs from diverging (as
  they did historically)."*

The only real argument for a separate crate is dependency weight: `spire-core`
pulls heavy deps (tokenizers, candle, reqwest, geo/mvt/pointy, scraper, lopdf),
so a consumer that only needs the model would transitively compile all of it.
But `spire-core` is *already* an "everything shared" crate, so this is not a
clean low-dependency platform to protect.

## Decision

The shared application-structure model lives in **`spire-core::app_model`** as a
self-contained module.

**Hard rule:** `spire-core::app_model` depends only on `serde`/`serde_yaml` and
the standard library. It must not import other `spire-core` modules (`actors`,
`subsystems`, `graph`, `spatial`, …). Target-specific rendering lives behind a
backend trait (`trait ScaffoldBackend`, Phase 2), not in the model.

The module is structured so that promoting it to its own `spire-app-model` crate
later is a mechanical move (module → crate) if the dependency-weight argument
ever becomes real.

## Consequences

- Single source of truth for the model; no new crate or path-dependency wiring
  across three workspaces today.
- The clean module boundary preserves the option to extract later.
- `spire-core` grows; the first proof-of-pattern is `app_model::spec` (the
  byte-identical `AppSpec`), with `application_spec.rs`/`composition_graph.rs`
  following after their drift is reconciled (Phase 3).

## Status update — 2026-07-12

Phase 1 is landing. `spire-core::app_model` now hosts the byte-identical cluster
`spec`, `spec_md`, `spec_graph`, and `spec_gen` (the latter three depend only on
`spec` + `serde_json`, honoring the hard rule). Each app keeps a re-export shim at
the original path, so there is zero import churn and zero behavior change —
verified: `spire-core` check EXIT 0 + 40 `app_model::*` tests pass; both apps
`cargo check` and `cargo check --tests` EXIT 0. Still deferred to later phases:
`spec_design`/`spec_codegen` (byte-identical but impure — actor/LLM/
`project_creation` deps) and the drifted `composition_graph.rs` /
`application_spec.rs` / `spec_persist.rs` / `composition_persist.rs`.

## Status update — 2026-07-12 (Phase 3: model types)

The composition model itself is now shared. `app_model::application` holds the
`ApplicationSpec` type graph — units, resources, messages, `BoardChoice`, the four
facets and the `Ble*` types — as the ESP-IDF **superset** (every ESP-only field
`#[serde(default)]`), together with its inherent `impl`s. Both apps re-export it
via `pub use spire_core::app_model::application::*;` and keep only their
`validate` / brief / `board_compat` machinery. Verified green: `spire-core`
`cargo check` + 40 `app_model::*` tests (1 ignored); `spire-esp32`
`application_spec` 106 tests; `spire-code` `application_spec` 72 and
`composition_graph` 17 tests; both apps `cargo check --tests` EXIT 0 — zero
behavior change. The capability **vocabulary** (`app_model::capability_vocabulary`
plus its embedded `capabilities.yaml`, now co-located in
`spire-core/src/app_model/`) is likewise shared as the ESP-IDF superset; each app
keeps only a `pub use spire_core::app_model::capability_vocabulary::*;` shim and
the duplicated `schema/capabilities.yaml` copies are gone. Verified: `spire-core`
`app_model` 61 tests (1 ignored) with the vocabulary's own 21 among them; both
full app suites green (`spire-code` 640, `spire-esp32` 947; 0 failed). Remaining
long pole: the divergent `validate` bodies and the `composition_graph` reconcile.

## Status update — 2026-07-12 (Phase 2: the backend seam)

`trait ScaffoldBackend` now exists in `spire-core::scaffold`, a sibling of
`app_model` (so the model's serde+std-only hard rule is preserved). It provides
`target() -> BackendTarget`, a pure `render(&ApplicationSpec) -> ScaffoldPlan`,
and default `scaffold`/`fill` that materialize files and enforce the plan's
lock/fill-root contract. `NativeBackend` is the host stub that proves the seam
(render → scaffold → guarded fill); 5 `scaffold::*` tests pass and `spire-core`
checks clean. Still open: the IDF backend's placement (recommended
`spire-core::backends::idf`) implementing the trait byte-identically.

## Status update — 2026-07-12 (Phase 3: shared decision record)

The pure "versioned decision" vocabulary — `Decision<S>`, the `Source` trait, the
shared `prop` keys, `fingerprint`, `DesignFreshness`, `freshness` and
`freshness_json` — now lives once in **`spire-core::decision`**, a *sibling* of
`app_model` (like `scaffold`) because it needs `chrono`, so `app_model`'s
serde+std-only hard rule stays intact. Each app's `subsystems/project/decision.rs`
is a `pub use spire_core::decision::*;` shim (esp32 owned it; spire-code used to
carry `fingerprint`/`fnv1a64`/`DesignFreshness` inline in `composition_graph.rs`).
`spire-code`'s `composition_graph.rs` adopted the shared
`DesignRecord { decision: Decision<DesignSource>, framework, justification }`
structure, so the decision layer of both apps' `composition_graph.rs` is identical and
single-sourced with byte-identical record properties. Verified: all three crates
`cargo check --all-targets` EXIT 0, 0 warnings; full app suites green. Remaining
Phase-3 drift is the ESP-facet superset in `composition_graph.rs` and the
`validate` + brief/`board_compat` half of `application_spec.rs`.

**Status update (spec boundary readers → `app_model`).** The pure "read/check a
spec's boundary facts" helpers — `board_from_json` (the ESP-IDF **superset**: a
`board.board` catalogue id and every `sdkconfig` `KEY=VALUE` line, all
`#[serde(default)]` and neutral for a host board that omits them), the structure
checks `is_identifier`/`is_field_name` (now `pub`, shared by both `validate`
bodies), the private `is_component_name`/`is_kconfig_line`, and the framework
readers `declared_framework`/`framework_from_name` — now live once in
**`spire-core::app_model::application`**. They are `serde`/`serde_json`/`std` only
(no `chrono`), so they sit inside the pure model. Each app's
`build/application_spec.rs` dropped its ~115-line copy and relies on the existing
`pub use spire_core::app_model::application::*;`, so every path already spoken
(`application_spec::board_from_json`, `::declared_framework`,
`composition_graph`'s `use ...::{framework_from_name}`) is unchanged. Verified:
all three crates `cargo check --all-targets` EXIT 0, 0 warnings; full app suites
green at their baselines (`spire-code` 640, `spire-esp32` 940, `spire-core`
`app_model` 61). Remaining Phase-3 drift in `application_spec.rs` is now the
`validate` bodies, the brief/compose machinery, `reconcile_sources`/
`reconcile_types`, and the `ComponentPlan.notices` superset.

**Status update (library reconciliation → `app_model`).** The pure "reconcile a
design's components with the library" step — `component_plan` and its
`ComponentPlan`/`ComponentStub`/`PublishedComponent` — now lives once in
**`spire-core::app_model::application`**. The shared `ComponentPlan` carries the
ESP-IDF superset field `notices` (`#[serde(default)]`) and `component_plan` is the
superset body (a notice when the library already has a component the design still
calls a `stub`). Neutral for the host: its `apply_component_plan` never reads
`plan.notices` (only esp32's report does) and nothing serializes a `ComponentPlan`
directly, so the host's plan lists are unchanged. Verified: all three crates
`cargo check --all-targets` EXIT 0, 0 warnings; suites green at baselines
(`spire-code` 640, `spire-esp32` 940, `spire-core` `app_model` 61). Then-remaining
Phase-3 drift was the `validate` bodies (now done — below), the brief/compose
machinery, and `SourceCorrection`/`reconcile_sources` +
`TypeSettlement`/`reconcile_types` (esp32-only, additive to the host rather than a
dedupe).

**Status update (`validate` + graph helpers + BLE checks → `app_model`).** The
seven validation rules now live once in `spire-core::app_model::application` as the
ESP-IDF superset: `validate`, the pure helpers it drives (`unit_kind_str`, `finish`,
`parse_edge`, `find_cycle`, `walk`), and — since `spire-esp32` validates a BLE wire
contract — `is_ble_uuid`/`validate_ble_contract`/`validate_ble_facet`. The esp32-only
rules (a period on a pulling stage, more than one `every_ms`, an unqualified component
`type` or a `type` on a non-component, the BLE contract) are all gated on fields a host
design never states, so `spire-code` is unaffected — its full suite stays green at 640.
`find_cycle`/`parse_edge` are `pub` (both apps' `idf_projects` read the same edges) and
resolve through the existing glob re-export; `is_ble_uuid` is `pub` for esp32's unit
test. Verified: all three crates `cargo check --all-targets` EXIT 0, 0 warnings; suites
green at baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22, `spire-core`
`app_model` 61/0/1), one definition of each moved symbol in core, none in either app.
Remaining Phase-3 drift: the brief/compose machinery, and
`SourceCorrection`/`reconcile_sources` + `TypeSettlement`/`reconcile_types`
(esp32-only, additive to the host).

**Status update (design brief → `app_model`).** The **design brief** and its
read/parse/validate machinery now live once in
**`spire-core::app_model::application`** as the ESP-IDF superset: `DesignBrief`
(carrying the esp32-only `contracts: Vec<BriefContract>` facet, `#[serde(default)]`
so a host brief that states none parses unchanged), `BriefContract`,
`BriefPointRead`/`BriefFork`/`BriefChoice`, `BriefPointSpec` with the six
`BRIEF_POINTS`, `BRIEF_FORK_CEILING`, `MAX_DESIGN_ATTEMPTS`, and
`brief_request`/`parse_brief`/`validate_brief`/`brief_application`. `validate_brief`
is the superset body — it also checks every `contracts` entry (a message name and
field names, via the shared `message_type_name`/`is_field_name`) — but a host brief
states no contracts, so `spire-code`'s fixtures are unaffected. The three prompt
pieces esp32's compose leg still calls (`framework_rule`, `repair_request`,
`vocabulary_for_prompt`) are `pub` so the glob re-export resolves them;
`brief_points_for_prompt`/`point_ids` stay private. Both apps drop their copy and
rely on the existing `pub use spire_core::app_model::application::*;`. Verified: all
three crates `cargo check --all-targets` EXIT 0, 0 warnings; suites green at
baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22, `spire-core` `app_model`
61/0/1); one definition of each moved symbol in core, none in either app. Still
esp32-only (not a dedupe): the compose leg (`brief_for_prompt`, `library_for_prompt`,
`compose_request`, `promote_contracts`, which read `LibraryFacts`/`BoardFacts`) and
`SourceCorrection`/`reconcile_sources` + `TypeSettlement`/`reconcile_types`.

**Status update (library reconciliation → `app_model`).** The two pure library
reconciliation rules — `reconcile_sources` (a `stub`/unstated component the library
already carries, whose same-named resource is reached `via: library`, becomes
`existing`) and `reconcile_types` (a held library component with no `type` takes the
class its header declares) — and their report items `SourceCorrection`/
`TypeSettlement` (each with a one-sentence `sentence()`) now live once in
**`spire-core::app_model::application`**. Each takes its one tree fact as a closure
(`has`/`type_of`), the same structure as `component_plan`'s `has`, so the rule is
testable without a tree; the esp32-only `_with_library` wrappers in `idf_projects`
(which read `set(SPIRE_LIBRARY_DIR …)`) stay. `spire-code` never had these (0
occurrences), so this is additive to the host, not a dedupe — no host test changed,
and esp32's tests stay put and exercise the moved rules through the glob re-export.
Verified: all three crates `cargo check --all-targets` EXIT 0, 0 warnings; suites
green at baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22, `spire-core`
`app_model` 61/0/1); one definition of each moved symbol in core, none in either
app. The only remaining esp32-only `application_spec` machinery is the compose leg
(`brief_for_prompt`, `library_for_prompt`, `compose_request`, `promote_contracts`).

**Status update (`composition_graph` → `spire-core`, the ESP-facet superset reconciled).**
The whole graph-native composition layer — `decompose`/`reconstruct`, the
`CompositionNode`/`CompositionEdge`/`CompositionGraph` specs, the `node::`/`edge::`
taxonomy, `DesignSource`/`DesignRecord`, `design_record_node`/`attach_design_record`/
`reconstruct_design_record`, `freshness`, and the `prop` key vocabulary — now lives
once in **`spire-core::composition_graph`**, a *sibling* of `app_model` (it needs
`chrono` through `crate::decision`, so it cannot sit inside the serde+std-only model —
the same reason `decision`/`scaffold` are siblings). It takes esp32's **superset**: the
ESP-facet properties `board`/`sdkconfig`/`type`/`every_ms`/`ble`. Every superset write
is gated on the field being present (`sdkconfig`/`every_ms`/`ble` on non-empty/`Some`),
and the one unconditional write — the board **catalogue id** — is now written only when
`spec.board.board` is non-empty, so a host graph (which names no board) is
**byte-identical** to the node it always wrote, while every real esp32 board is
unchanged. `reconstruct` reads all five back, so `reconstruct(decompose(spec)) == spec`
stays a hard property in both apps. The few helpers the retained tests reach for
(`prop`, `prop_list`, `resource_node`, the
`P_FRAMEWORK`/`P_FIELDS`/`P_KINDS`/`P_SDKCONFIG`/`P_BLE` keys, and
`CompositionNode::{new,with}`) are `pub` so the glob re-export resolves them; the tests
themselves stay per app (their fixtures `parse_spec` + `examples::PM25_METER` belong to
each crate's `application_spec`, which is still diverged and is the next Phase-3 step).
Both apps' `composition_graph.rs` is now a `pub use spire_core::composition_graph::*;`
shim. Verified: all three crates `cargo check --all-targets` EXIT 0, 0 warnings; suites
green at baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22, `spire-core`
`app_model` 61/0/1); one definition of each moved symbol in core, none in either app.
This clears the last `composition_graph` drift; the remaining Phase-3 item is the
`application_spec.rs` reconcile (the divergent `parse_spec`/`examples`/`validate`/compose
leg + `board_compat`).

**Status update (`application_spec` reconcile, first step — the parsers shared).**
`parse_spec` and `parse_composition` were byte-identical between the two apps, so they now
live once in **`spire-core::app_model::application`** (the model's serde+std rule admits the
readers) and the app copies are deleted. Every call site already resolves through the
existing `pub use spire_core::app_model::application::*;` glob, so no importer changed — a
pure dedupe with zero behaviour change. Verified: all three crates `cargo check --all-targets`
EXIT 0, 0 warnings; suites green at baselines (`spire-code` 640/0/12, `spire-esp32`
940/0/22, `spire-core` `app_model` 61/0/1); one definition of each parser in core, none in
either app.

**Status update (`application_spec` reconcile, second step — the library types shared).**
`ComponentKind`, `LibraryComponent` and `LibraryFacts` now live once in
**`spire-core::app_model::application`** (esp32's superset: `provides: Vec<String>` and
`serde` derives, both additive to the host). `impl ComponentKind` moved with the enum, and
`impl From<ComponentRole> for ComponentKind` moved to core as well — once both enums are
foreign to the app that impl would break the orphan rule and cannot stay beside
`add_component`. The enum's docs dropped their links to the app-local
`add_component`/`application_scaffold`. Each `idf_projects.rs` keeps a
`pub use spire_core::app_model::application::ComponentKind;` re-export so
`crate::build::idf_projects::ComponentKind` still resolves, and `spire-code`'s `library_facts`
literal gained `provides: Vec::new()`. Verified: all three crates `cargo check --all-targets`
EXIT 0, 0 warnings; suites green at baselines (`spire-code` 640/0/12, `spire-esp32`
940/0/22, `spire-core` `app_model` 61/0/1); one definition of each moved symbol in core, none
in either app. Remaining: the divergent `examples`/`validate`, the esp32-only compose leg, and
`board_compat`.

**Status update (Phase 5 — `ProjectQueryActor` shared).** With the `app_model` reconcile complete
for everything that can be safely shared (the remaining `examples` genuinely diverge, and the
compose leg is gated on `board_compat`/Phase 2), the next consolidation moves to the *driving
machinery* (roadmap Phase 5). The `ProjectQueryMessage`/`ProjectQueryActor` pair and the twelve
semantic project-query tools it serves (`project/getOverview`, `project/getFileTree`, …) were
**byte-identical** between the two apps and depended only on `spire_core::` +
`tokio`/`tracing`/`async-trait`/`anyhow` — no app-local imports — so the whole module now lives
once in **`spire-core::subsystems::project::project_query`** (`spire-core` already depends on
every crate it needs). Both copies became a
`pub use spire_core::subsystems::project::project_query::*;` shim, so every existing
`crate::subsystems::project::project_query::*` path and the `crate::subsystems::project::{
ProjectQueryActor, ProjectQueryMessage}` re-export in each app's `mod.rs` is unchanged. The only
necessary edit in the moved copy: the `spire_core::…` use paths became `crate::…` (valid inside the
crate). Verified: `spire-core` `cargo check --all-targets` EXIT 0 (0 warnings) + full suite
206/0/1; `spire-code` and `spire-esp32` `cargo check --all-targets` EXIT 0 (0 warnings) with suites
green at their exact baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22); one definition of
`ProjectQueryMessage`/`ProjectQueryActor` in core, none in either app.

**Status update (Phase 5 — board `device` upload helper shared).** The board-facing HTTP upload
helper (`UPLOAD_PATH`, `UPLOAD_TIMEOUT_SECS`, `Uploaded`, `upload_endpoint`, `upload_url`,
`upload_binary`) was **byte-identical** between the two apps and depended only on `std` +
`reqwest` + `serde` (all already `spire-core` deps), so it now lives once in
**`spire-core::device`**. Each app's `device.rs` became a `pub use spire_core::device::*;` shim,
keeping every `crate::device::{upload_endpoint, upload_url, upload_binary}` call site in
`coordinator.rs` unchanged. The module's four unit tests stayed in each app's shim (the
`composition_graph` pattern — they exercise the shared code through the re-export; the test
module gained its own `use std::time::Duration;` because the original relied on the parent's
private import via `use super::*`), so app test counts are unchanged. Verified: all three crates
`cargo check --all-targets` EXIT 0 (0 warnings); suites green at exact baselines (`spire-code`
640/0/12, `spire-esp32` 940/0/22, `spire-core` 206/0/1); one definition of each moved symbol in
core, none in either app.

**Status update (Phase 5 — ESP Component Registry tool shared).** The **ESP Component Registry**
tool (`registry/search`, `registry/component` — `tool_definitions`, `call`, `search`, `component`)
was **byte-identical** between the two apps and depended only on `serde_json` +
`spire_core::actors::ToolInfo` + `reqwest` + `std` (all already `spire-core` deps), so it now lives
once in **`spire-core::components::registry`** (a new `components` module, kept distinct from
`spire-core::actors::tool_providers::registry`, the generic `ToolRegistry` dispatch and a different
concept). Each app's `build/registry.rs` became a
`pub use spire_core::components::registry::*;` shim, keeping every
`crate::build::registry::{tool_definitions, call}` path in `builder.rs` unchanged. Unlike the
`device` move, this module's tests exercise **private** helpers (`summarize`, `resolve`) that a glob
re-export cannot expose, so they moved **with** the code — deduping the 2 passing + 1 ignored tests
that were duplicated in each app into a single copy in core. Verified: all three crates
`cargo check --all-targets` EXIT 0 (0 warnings); suites green at the deduped baselines
(`spire-core` 208/0/2, `spire-code` 638/0/11, `spire-esp32` 938/0/21 — each app down the 2 pass + 1
ignored that now run once in core); one definition of each moved symbol in core, none in either app.



