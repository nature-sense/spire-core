# Spire App Structure — Phased Roadmap (rev. 2)

**North star:** `spire-code` authors any spire application from one abstract
model (`ApplicationSpec`: board + resources + messages + units + wiring +
facets), then scaffolds and fills it. `spire-esp32` becomes an *instance* (an
ESP-IDF target) of that model, not a fork of it.

**Resolved decision:** the model lives in **`spire-core::app_model`** — not a new
crate. `spire-core` is already the shared "common app functionality" crate,
already depends on `serde_yaml`, and already contains the seed
(`build_types.rs::ProjectStructure`, whose `IdfApplication` doc states *"an
application holds the composition … board facts"*). A self-contained module keeps
the door open to extract to a future `spire-app-model` crate if dependency weight
ever bites. See `docs/adr/0001-app-model-home.md`.

**Current state acknowledged:** the two apps have drifted —
`application_spec.rs` was 4265 lines (`spire-code`) vs 7130 lines
(`spire-esp32`); `composition_graph.rs` is 1419 vs 1480. The **model types** both
define (`ApplicationSpec`, `Unit`, `Resource`, `MessageDecl`, the facets,
`BoardChoice`, the `Ble*` types) have since been extracted to
`app_model::application` as the ESP-IDF **superset** (see Phase 3 progress), so
`application_spec.rs` is now 3759 vs 6483 lines — what still diverges is the
`validate` / `parse` / brief / `board_compat` machinery. A whole cluster of
`spec_*` files are **byte-identical** across both (moved already — see Phase 1):
`spec.rs` (1124), `spec_md.rs` (1277), `spec_graph.rs` (900), `spec_gen.rs`
(934), `spec_design.rs` (747), `spec_codegen.rs` (726). `spire-idf` is *not* a
Rust crate — it is an ESP-IDF *component library project* (`components/`:
`sht20`, `ft6336`, `actors`, `toolkit`, …), i.e. the concrete `IdfLibrary` half
of the model.

---

## Phase 1 — Extract `spire-core::app_model` (the pure model)

- Add a self-contained module `spire-core/src/app_model/` alongside
  `build_types.rs`.
- Move **in** (target-agnostic): `ApplicationSpec`, `Unit`
  (+ `UnitKind`/`ComponentRole`/`UnitSource`), `Resource`, `MessageDecl`/
  `MessageField`, `BoardChoice`, the four facets, the target-agnostic `validate`
  rules, `composition.spire` (de)serialization, the board-catalogue read
  (`BoardFacts`), the `capabilities.yaml` vocabulary, and the formal `AppSpec`
  bridge contract (`spec`).
- **Hard rule:** `app_model` depends only on `serde`/`serde_yaml` — never on
  other `spire-core` modules.
- **Keep out** (target-specific, Phase 2): C++ name-mangling, CMake/`main.cpp`/
  `sdkconfig`, IDF version logic, `esp_hosted`/BSP resolution.
- **Dedupe in risk order:** `spec.rs` (**done — canary, byte-identical**) →
  **`spec_md.rs` + `spec_graph.rs` + `spec_gen.rs` (done — byte-identical, moved
  as one cluster; only dependency is `spec` + `serde_json`)** →
  `composition_graph.rs` → `capabilities.yaml` → `application_spec.rs`.
  (`spec_design.rs` and `spec_codegen.rs` are also byte-identical *but impure* —
  they pull `crate::actors::Actor`, `tokio`, `MemoryGraph`, and
  `project_creation::CreationStep` — so they do **not** belong in the pure
  `app_model`; they move with the Phase 2 backend / Phase 5 machinery.)

**Phase 1 progress (landed & verified):**
`spire-core::app_model::{spec, spec_md, spec_graph, spec_gen}` now hold the code;
each app's same-named file is a `pub use spire_core::app_model::*::*;` shim, so
every `crate::subsystems::project::{spec,spec_md,spec_graph,spec_gen}::*` path is
unchanged. `spire-core` `cargo check` **EXIT 0** and its 40 `app_model::*` unit
tests pass (1 ignored); `spire-code` and `spire-esp32` both `cargo check` **and**
`cargo check --tests` **EXIT 0**. The shared `spire-gis.appspec.json` fixture now
lives at `spire-core/src/app_model/spire-gis.appspec.json` (the apps' copy under
their own `docs/` is retained — still used by `spec_codegen`/`spec_persist`
tests). Only necessary edits on move: `pub(crate)`→`pub` for
`spec_graph::{prop_str,children,fields_of,rebuild_layout}` and
`spec_gen::example_gis_spec`; test-relative `crate::subsystems::project::…` paths
→ `crate::app_model::…`; the fixture `include_str!` path.
- **Acceptance:** `spire-core` compiles; `app_model::validate` passes the
  existing rules; both apps import the model from `spire_core::app_model::*`
  with **zero behavior change**.

## Phase 2 — Split target rendering behind `trait ScaffoldBackend`

- Define `trait ScaffoldBackend` in `spire-core::app_model` (or a sibling
  `spire-core::scaffold` module): `render(&ApplicationSpec) -> ScaffoldPlan`,
  `scaffold`, `fill`, plus target metadata (`build_system`,
  `structure: native|single_source|hal|idf_application`, `embedded`).
- Move the ESP-IDF rendering Rust (currently `spire-esp32/src/build/
  idf_projects.rs` + `board_compat.rs` + the target-specific half of
  `application_spec.rs`) into **`spire-core::backends::idf`**, implementing the
  trait, so `spire-code` can scaffold IDF apps too. The `spire-idf`
  component-library project stays as-is; the backend renders against it.
- **Acceptance:** `ApplicationSpec` is fully target-agnostic; scaffold/fill output
  is byte-identical for existing apps via the trait; a second **stub** backend
  (Rust-host/`native`) proves the seam.

**Phase 2 progress (landed & verified) — the seam exists:**
`trait ScaffoldBackend` lives in the new **`spire-core::scaffold`** module (a
sibling of `app_model`, not inside it, so the model stays pure per the ADR hard
rule). It exposes `target() -> BackendTarget` (build system, `ProjectStructure`,
embeddedness, platform targets), a **pure** `render(&ApplicationSpec, name) ->
ScaffoldPlan`, and default `scaffold` (materialize files) + `fill` (apply
LLM-proposed writes, enforcing the lock/fill-root contract, returning refused
paths). `ScaffoldPlan` carries the emitted `ScaffoldFile`s plus the
`structural_files`/`fill_roots`/`dependency_sections` contract — target-neutral,
produced before any disk write. **`NativeBackend`** (a host/`native` stub) is the
second implementation that proves the seam: it renders `composition.spire`
(structural) + `README.md` + a fillable `src/main.rs`, and the tests exercise
render → `scaffold` → `fill` including the lock/fill-root guard and trait-object
dispatch. **Verified:** `spire-core` `cargo check` EXIT 0 (0 warnings) and 5
`scaffold::*` tests pass. Still to do for Phase 2: lift the ESP-IDF rendering
(`idf_projects` + `board_compat` + the target half of `application_spec`) into
`spire-core::backends::idf` implementing this trait, and route the apps through
it byte-identically.

## Phase 3 — Reconcile the fork; both apps consume the shared model + backend

- Dedupe `composition_graph.rs` (295-line reconcile) → `capabilities.yaml` →
  `application_spec.rs` (fold esp32's facets + `board_compat` into `app_model`).
- `spire-code` gains `board_compat` and the full `ApplicationSpec` via sharing,
  not re-implementation.
- **Acceptance:** both apps build & pass their suites against `spire-core`; no
  `application_spec.rs`/`composition_graph.rs`/`spec.rs`/`capabilities.yaml`
  remain duplicated in either app.

**Phase 3 progress (landed & verified) — model types shared:**
`app_model::application` now defines the single shared `ApplicationSpec` and every
type it is built from (units, resources, messages, board, facets) as the ESP-IDF
**superset** — `Unit::{type_name, every_ms}`, `BoardChoice::{board, sdkconfig}`,
`NetworkFacet::ble` and the `Ble*` types are all `#[serde(default)]`, so a
host-only design parses unchanged. The types' inherent `impl`s (orphan rule)
moved with them; the five `ApplicationSpec` accessors used across the crate
boundary (`unit`, `ids`, `resource`, `message_set`, `message_decl`) were promoted
`pub`, and the tiny pure name normalisers (`message_type_name`/`ident_of`/
`type_name`) were carried along privately (std-only; no C++ rendering). Each app's
`application_spec.rs` now begins with
`pub use spire_core::app_model::application::*;` and keeps its own
`parse_spec`/`parse_composition`/`validate`/brief machinery (behavior unchanged).
Only necessary edits: `spire-code`'s `composition_graph::spec_from_graph` literals
fill the new fields (`..BoardChoice::default()`, `..NetworkFacet::default()`,
`type_name: None`, `every_ms: None`) so the host round-trip stays neutral, and the
now-dead `is_false` helper was dropped from each app. **Verified:** `spire-core`
`cargo check` EXIT 0 + 40 `app_model::*` tests (1 ignored); `spire-esp32`
`application_spec` **106 passed**; `spire-code` `application_spec` **72 passed**
and `composition_graph` **17 passed**; both apps `cargo check --tests` EXIT 0 —
zero behavior change. Still to reconcile: the divergent `validate` bodies + the
brief/compose half of `application_spec.rs`, and the remaining ESP-facet
superset in `composition_graph.rs` (its decision layer is now shared — see below).

**Phase 3 progress (landed & verified) — capability vocabulary shared:**
`app_model::capability_vocabulary` and its embedded `capabilities.yaml` moved into
`spire-core` as the shared ESP-IDF **superset** (esp32's yaml adds
`sensing.{light,co2,voc,nox}` and a typed `timekeeping.rtc`; spire-code's category
set is unchanged, and no spire-code test relied on the new names being *refused*,
so the superset is behavior-neutral for the host). The 12 public helpers and the
module's own tests moved with it; each app's `capability_vocabulary.rs` is now a
`pub use spire_core::app_model::capability_vocabulary::*;` shim. The `include_str!`
path is now co-located (`app_model/capabilities.yaml`), so data and loader cannot
drift. **Verified:** `spire-core` `cargo check --all-targets` EXIT 0, 0 warnings;
both apps `cargo check --tests` EXIT 0, 0 warnings. This clears the
`capabilities.yaml` dedupe from the Phase-3 acceptance list.

**Phase 3 progress (landed & verified) — design decision record shared (the
`composition_graph` decision layer reconciled):**
The pure "versioned decision" vocabulary — `Decision<S>`, the `Source` trait, the
shared `prop` keys, `fingerprint` (FNV-1a over canonical JSON), `DesignFreshness`
(+ `is_current`/`is_recorded`), `freshness`, and `freshness_json` — now lives once
in **`spire-core::decision`**. It is a *sibling* of `app_model` (not inside it)
precisely because it needs `chrono`, keeping `app_model`'s serde+std-only hard rule
intact — the same reason `scaffold` is a sibling. Each app's
`subsystems/project/decision.rs` is now a `pub use spire_core::decision::*;` shim
(esp32 previously *owned* the module; spire-code previously carried
`fingerprint`/`fnv1a64`/`DesignFreshness` inline in `composition_graph.rs`).
`spire-code`'s `composition_graph.rs` adopted esp32's
`DesignRecord { decision: Decision<DesignSource>, framework, justification }`
structure (a `Source` impl for `DesignSource`; `freshness`/`design_record_node`/
`reconstruct_design_record` delegating to `Decision`), so the decision layer of
both `composition_graph.rs` is now identical and single-sourced, and the record's
node properties (`source_kind`/`design_version`/`decided_at`/`fingerprint`) are
byte-identical in key and order. `composition_persist`/`project_creation` read the
fields through `record.decision.*`. **Verified:** `spire-core`, `spire-esp32` and
`spire-code` all `cargo check --all-targets` EXIT 0 (0 warnings); full app suites
green after the change. This clears the `decision` duplication; what still
diverges in `composition_graph.rs` is only the ESP facet superset
(`board`/`sdkconfig`/`type`/`every_ms`/`ble` property writes the host deliberately
omits) — the remaining step toward a single shared `composition_graph`, alongside
the `validate` + brief/`board_compat` half of `application_spec.rs`.

**Phase 3 progress (landed & verified) — spec boundary readers shared:**
The pure "read/check a spec's boundary facts" helpers moved from each app's
`build/application_spec.rs` onto `app_model::application`: `board_from_json` (the
ESP-IDF **superset** — it also checks a `board.board` catalogue id and every
`sdkconfig` `KEY=VALUE` line, all `#[serde(default)]`, so a host board that omits
them is unchanged), the structure checks `is_identifier`/`is_field_name` (now `pub`,
used by both `validate` bodies), the private `is_component_name`/`is_kconfig_line`,
and the framework readers `declared_framework`/`framework_from_name`. It is
`serde`/`serde_json`/`std` only (no `chrono`), so it stays inside the pure model,
and `board_from_json`'s superset is behavior-neutral for the host (its boards never
carry an id or sdkconfig). Each app's `application_spec.rs` drops its copy (~115
lines) and relies on its existing `pub use spire_core::app_model::application::*;`,
so every path the crates already speak (`application_spec::board_from_json`,
`::declared_framework`, `composition_graph`'s `use ...::{framework_from_name}`) is
unchanged. **Verified:** all three crates `cargo check --all-targets` EXIT 0
(0 warnings); full app suites green at their baselines (`spire-code` 640,
`spire-esp32` 940, `spire-core` `app_model` 61), the moved `board_from_json`/
framework cases among the passing `application_spec` tests. Still divergent in
`application_spec.rs`: the `validate` bodies, the brief/compose machinery
(`DesignBrief`+`BriefContract`, `brief_for_prompt`, `compose_request`,
`promote_contracts`), `SourceCorrection`/`reconcile_sources`,
`TypeSettlement`/`reconcile_types`, and the `ComponentPlan.notices` superset.

**Phase 3 progress (landed & verified) — library reconciliation shared:**
The pure "reconcile a design's components with the library" step moved from each
app's `build/application_spec.rs` onto `app_model::application`: `component_plan`
plus its `ComponentPlan`/`ComponentStub`/`PublishedComponent`. The shared
`ComponentPlan` carries the ESP-IDF **superset** field `notices`
(`#[serde(default)]`) and `component_plan` is the superset body — it pushes a
notice when the library already carries a component the design still marks
non-`existing`. That is behavior-neutral for the host: its `apply_component_plan`
never reads `plan.notices` (only esp32's writes it into the report, in
`idf_projects.rs`), and no app serializes a `ComponentPlan` directly, so the host's
`add`/`present`/`published`/`problems` lists are byte-for-byte unchanged. Both apps
drop their copy and resolve `component_plan`/`ComponentPlan`/`ComponentStub`/
`PublishedComponent` through the existing `pub use ...::*;`. **Verified:** all
three crates `cargo check --all-targets` EXIT 0 (0 warnings); full app suites green
at their baselines (`spire-code` 640, `spire-esp32` 940, `spire-core` `app_model`
61). Then-remaining Phase-3 drift in `application_spec.rs`: the `validate` bodies
(since reconciled — see the next block), the brief/compose machinery
(`DesignBrief`+`BriefContract`, `brief_for_prompt`, `compose_request`,
`promote_contracts`), and
`SourceCorrection`/`reconcile_sources` + `TypeSettlement`/`reconcile_types`
(esp32-only today — moving them is additive to the host, not a dedupe).

**Phase 3 progress (landed & verified) — `validate` + graph helpers + BLE checks shared:**
The seven validation rules moved onto `app_model::application` as the ESP-IDF
**superset**: `validate` plus the pure helpers it uses (`unit_kind_str`, `finish`,
`parse_edge`, `find_cycle`, `walk`) and — because `spire-esp32` validates a BLE wire
contract — `is_ble_uuid`/`validate_ble_contract`/`validate_ble_facet`. The esp32-only
rules (a period on a pulling stage, more than one `every_ms`, an unqualified component
`type` or a `type` on a non-component, the BLE contract) are all gated on fields a host
design never states, so `spire-code`'s fixtures are unaffected — confirmed by its full
suite staying green at 640. `find_cycle`/`parse_edge` are `pub` (both apps' `idf_projects`
read the same edges) and reachable through the existing `pub use ...::*;`; `is_ble_uuid`
is `pub` for esp32's unit test. The one path difference in the moved body is
`super::capability_vocabulary::is_known_path` instead of the app's `crate::` path. Both
apps drop their copy and resolve the rules through the glob re-export. **Verified:** all
three crates `cargo check --all-targets` EXIT 0 (0 warnings); suites green at baselines
(`spire-code` 640/0/12, `spire-esp32` 940/0/22, `spire-core` `app_model` 61/0/1); one
definition of each moved symbol in `spire-core`, none left in either app.

**Phase 3 progress (landed & verified) — design brief shared (read/parse/validate half):**
The **design brief** and its read/parse/validate machinery moved onto
`app_model::application` as the ESP-IDF **superset**: `DesignBrief` (carrying the
esp32-only `contracts: Vec<BriefContract>` facet, `#[serde(default)]` so a host
brief that states none parses unchanged), `BriefContract`, `BriefPointRead`/
`BriefFork`/`BriefChoice`, `BriefPointSpec` with the six `BRIEF_POINTS`,
`BRIEF_FORK_CEILING`, `MAX_DESIGN_ATTEMPTS`, and `brief_request`/`parse_brief`/
`validate_brief`/`brief_application`. `validate_brief` is the superset body — it
also checks every `contracts` entry (a message name and field names, via the
shared `message_type_name`/`is_field_name`) — but a host brief states no
contracts, so `spire-code`'s fixtures are unaffected (its suite stays green at
640). The prompt pieces esp32's compose leg still calls — `framework_rule`,
`repair_request`, `vocabulary_for_prompt` — are `pub` so the glob re-export
resolves them; `brief_points_for_prompt`/`point_ids` stay private. The only path
difference is `super::capability_vocabulary::{categorized_paths,is_known_path}`
instead of the app's `crate::` path, and the `promote_contracts` intra-doc link
became a plain code span (that fn stays esp32-only). Both apps drop their copy and
resolve the brief through the existing `pub use ...::*;`. **Verified:** all three
crates `cargo check --all-targets` EXIT 0 (0 warnings); suites green at baselines
(`spire-code` 640/0/12, `spire-esp32` 940/0/22, `spire-core` `app_model` 61/0/1);
one definition of each moved symbol in `spire-core`, none left in either app.
Still esp32-only (not a dedupe): the compose leg (`brief_for_prompt`,
`library_for_prompt`, `compose_request`, `promote_contracts`, which read
`LibraryFacts`/`BoardFacts`) and `SourceCorrection`/`reconcile_sources` +
`TypeSettlement`/`reconcile_types`.

**Phase 3 progress (landed & verified) — library reconciliation rules shared (`reconcile_sources` + `reconcile_types`):**
The two pure **library reconciliation** rules moved from esp32's
`application_spec.rs` onto `app_model::application`, each taking its one tree fact
as a closure so the rule is testable without a tree (the same structure as
`component_plan`'s `has`): `reconcile_sources(&mut ApplicationSpec, has: impl
Fn(&str) -> bool) -> Vec<SourceCorrection>` — every `stub`/unstated **component**
whose same-named resource is reached `via: library` and that `has` confirms, set
to `existing`; and `reconcile_types(&mut ApplicationSpec, type_of: impl Fn(&str)
-> Option<String>) -> Vec<TypeSettlement>` — every **held** library component
(named in an actor/stage `uses`) whose `type` is unstated takes the class `type_of`
reads from the header. `SourceCorrection`/`TypeSettlement`, each with its
one-sentence `sentence()`, are the report items. These are the rules
`idf_projects::reconcile_sources_with_library`/`reconcile_types_with_library` drive
with the tree (`set(SPIRE_LIBRARY_DIR …)`); those wrappers stay esp32-only because
they read the library. `spire-code` never had these (0 occurrences), so this is
**additive to the host, not a dedupe** — no host test changed. Both apps resolve
the items through the existing `pub use ...::*;`; esp32's tests stay put and
exercise the moved rules through the glob, and the only esp32 edit besides the
deletion was dropping its now-unused `use std::collections::BTreeSet;`.
**Verified:** all three crates `cargo check --all-targets` EXIT 0 (0 warnings);
suites green at baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22,
`spire-core` `app_model` 61/0/1); one definition of each moved symbol in
`spire-core`, none in either app. This clears the reconcile item; the only
remaining esp32-only `application_spec` machinery is the compose leg
(`brief_for_prompt`, `library_for_prompt`, `compose_request`, `promote_contracts`),
which reads `LibraryFacts`/`BoardFacts`.

**Phase 3 progress (landed & verified) — composition graph shared (the ESP-facet superset reconciled):**
The graph-native composition layer moved from each app's
`subsystems/project/composition_graph.rs` into **`spire-core::composition_graph`** — a
*sibling* of `app_model` (it uses `chrono` via `crate::decision`, so it cannot live in
the serde+std-only model, the same reason `decision`/`scaffold` are siblings). It
carries the whole module: `decompose`/`reconstruct`, `CompositionNode`/`CompositionEdge`/
`CompositionGraph`, the `node::`/`edge::` taxonomy, `DesignSource`/`DesignRecord`,
`design_record_node`/`attach_design_record`/`reconstruct_design_record`, `freshness`,
and the `prop` key vocabulary. It is esp32's **superset** — the ESP-facet properties
`board`/`sdkconfig`/`type`/`every_ms`/`ble` — but every write is gated on the field
being present, and the board **catalogue id** is now written only when
`spec.board.board` is non-empty, so a host graph (no board id) is byte-identical to the
node it always wrote while every real esp32 board survives unchanged; `reconstruct` reads
all five back, so `reconstruct(decompose(spec)) == spec` holds in both apps. The helpers
the retained tests reach for (`prop`, `prop_list`, `resource_node`, the
`P_FRAMEWORK`/`P_FIELDS`/`P_KINDS`/`P_SDKCONFIG`/`P_BLE` keys, `CompositionNode::{new,with}`)
are `pub` so the glob re-export resolves them. Each app's `composition_graph.rs` is now a
`pub use spire_core::composition_graph::*;` shim, and its tests stay per app (their
fixtures `parse_spec` + `examples::PM25_METER` belong to each crate's still-diverged
`application_spec`). **Verified:** all three crates `cargo check --all-targets` EXIT 0
(0 warnings); suites green at baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22,
`spire-core` `app_model` 61/0/1); one definition of each moved symbol in `spire-core`,
none in either app. This clears the last `composition_graph.rs` drift; the remaining
Phase-3 item is the `application_spec.rs` reconcile (`parse_spec`/`examples`/`validate`/
compose leg + `board_compat`).
**Phase 3 progress (landed & verified) — `application_spec` reconcile, first step: the parsers shared:**
`parse_spec` and `parse_composition` were **byte-identical** between the two apps, so they
moved into **`spire-core::app_model::application`** (the model's rule permits `serde`/
`serde_yaml`/std, so the readers belong there) as the first step of the `application_spec`
reconcile. The app copies were deleted; every call site already resolves through the
existing `pub use spire_core::app_model::application::*;` glob, so **no importer edits** were
needed — pure dedupe, zero behaviour change. **Verified:** all three crates
`cargo check --all-targets` EXIT 0 (0 warnings); suites green at baselines (`spire-code`
640/0/12, `spire-esp32` 940/0/22, `spire-core` `app_model` 61/0/1); one definition of each
parser in core, none in either app. The remaining `application_spec` reconcile — the divergent `examples`, `validate`, the
esp32-only compose leg, and `board_compat` — is deliberately held for follow-up increments.

**Phase 3 progress (landed & verified) — `application_spec` reconcile, second step: the library types shared:**
`ComponentKind`, `LibraryComponent` and `LibraryFacts` moved from both apps'
`application_spec`/`idf_projects` into **`spire-core::app_model::application`**, as esp32's
**superset** (`provides: Vec<String>` on `LibraryComponent`, `serde` derives on
`ComponentKind` — both additive to the host). The `impl ComponentKind` helpers moved with the
enum, and — the non-obvious part — **`impl From<ComponentRole> for ComponentKind` moved to
core too**: once both enums are foreign to the app, that impl would violate the orphan rule,
so it cannot stay beside `add_component`. The enum's docs dropped their intra-doc links to
the app-local `add_component`/`application_scaffold` (plain code spans now). Each app's
`idf_projects.rs` keeps a `pub use spire_core::app_model::application::ComponentKind;`
re-export (so `crate::build::idf_projects::ComponentKind` — used 139× in `spire-code`'s
`idf_projects` and by `build_manager` — still resolves), and `spire-code`'s `library_facts`
literal gained `provides: Vec::new()` (the host reads no `provides`). The esp32 test helper
that builds a `LibraryFacts` and the whole esp32 compose leg now use the core types through
the existing glob. **Verified:** all three crates `cargo check --all-targets` EXIT 0 (0
warnings); suites green at baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22,
`spire-core` `app_model` 61/0/1); one definition of each moved symbol (enum, `impl`, `From`,
both structs) in core, none in either app, one re-export per app. The last `application_spec`
items remain the divergent `examples`/`validate`, the esp32-only compose leg, and
`board_compat`.



**Phase 3 progress (landed & verified) — the vocabulary takes a runtime overlay:**
`app_model::capability_vocabulary` gained the additive half its file header promised. `merged(base,
additions)` is the rule as a **pure** function of two trees: an overlay may add a category, add a name
under a category, and widen an `enum[...]` option on a name it has — and may not retype a property, add
a property to a known structure, or remove anything, because absence is omission rather than instruction, so
"forget this" has no spelling. `install(additions)` parses, merges and publishes the result behind a
`RwLock<Option<Value>>`, whole or not at all (a refusal returns the paths and leaves the floor standing);
an empty document is how the embedded grammar is restored. `embedded()` caches the parse in a
`OnceLock` and `vocabulary()` — the one reader every other helper goes through — now clones that or the
installed tree, so `is_known_path` no longer re-parses the yaml once per device role. Embedded stays the
floor, so the skew this module was bought to prevent is still impossible: a file written against an
older release can only ask for *more* than the running binary knows, never for less. The 28 existing
tests are untouched. **Verified:** `spire-core` `cargo test` every target EXIT 0 (lib 179 passed, 2
ignored; the new `tests/capability_overlay_tests.rs` 2 passed; doc-tests 0), `cargo clippy --lib
--tests` EXIT 0 with no lint on a new line, `rustfmt --check` clean. Measured, not assumed: the two
`install` tests are a test binary of their own because `install` writes a process-global and
`the_catalogue_carries_each_paths_structure` reads a catalogue and then `is_known_path` on every path in it
— as lib unit tests, an install landing between those reads made one test see two grammars. The merge
rule stays a unit test because `merged` is pure. Both apps' `capability_vocabulary.rs` shims gain the
three functions for free (they glob re-export the module).



## Phase 4 — Derive the Swift authoring model from the shared schema

- Emit **JSON Schema** from the `app_model` serde types (`schemars` or a build
  script), generate Swift `Codable` structs, share via a Swift package both UIs
  depend on.
- Replace the hand-kept `ApplicationDesign`, `ComposedComposition`,
  `ScaffoldSpec`, `BoardResource`, `ActorAssignment`, `CapabilityBlocks`, etc.
- **Acceptance:** a Rust model change surfaces in Swift via codegen; both UIs
  compile and pass `SpireUITests`.

## Phase 5 — Dedup the driving machinery (orchestrators + coordinator + FFI)

- Unify `PlanOrchestrator` (single-owner `&mut self`; parameterize the one
  diverging prompt) and share it in `spire-core`.
- Extract the shared `createProject/*` router + pipeline and the FFI composition
  root (`ffi.rs`, `CoordinatorActor`) into `spire-core`, parameterized by a
  backend + app config.
- **Acceptance:** both apps shrink to thin `main.rs` + config + backend; a new
  spire app = *author an `ApplicationSpec` in `spire-code` → scaffold/fill via the
  shared pipeline → run against a backend*.

**Phase 5 progress (landed & verified) — `ProjectQueryActor` shared:**
With the `app_model` reconcile complete for everything that can be safely shared
(the divergent `examples` are a genuine per-crate fork and the compose leg is gated
on `board_compat`/Phase 2), consolidation moves to the *driving machinery*. The
`ProjectQueryMessage`/`ProjectQueryActor` pair and the twelve semantic project-query
tools it serves (`project/getOverview`, `project/getFileTree`, …) were
**byte-identical** between the two apps and depended only on `spire_core::` +
`tokio`/`tracing`/`async-trait`/`anyhow` (no app-local imports), so the whole module
now lives once in **`spire-core::subsystems::project::project_query`** — `spire-core`
already depends on every crate it needs, so this added no dependency. Both copies
became a `pub use spire_core::subsystems::project::project_query::*;` shim, so every
`crate::subsystems::project::project_query::*` path (and the `mod.rs` re-export of
`ProjectQueryActor`/`ProjectQueryMessage`) is unchanged. The only edit in the moved
copy: `spire_core::…` use paths became `crate::…` (valid inside the crate). **Verified:**
`spire-core` `cargo check --all-targets` EXIT 0 (0 warnings) + full suite 206/0/1;
`spire-code` and `spire-esp32` `cargo check --all-targets` EXIT 0 (0 warnings) with
suites green at their exact baselines (`spire-code` 640/0/12, `spire-esp32`
940/0/22); one definition of each moved symbol in core, none in either app.

**Phase 5 progress (landed & verified) — `device` upload helper shared:**
The board-facing HTTP upload helper (`UPLOAD_PATH`, `UPLOAD_TIMEOUT_SECS`,
`Uploaded`, `upload_endpoint`, `upload_url`, `upload_binary`) was **byte-identical**
between the two apps and depended only on `std` + `reqwest` + `serde` (all already
`spire-core` deps), so it now lives once in **`spire-core::device`**. Each app's
`device.rs` became a `pub use spire_core::device::*;` shim, keeping every
`crate::device::{upload_endpoint, upload_url, upload_binary}` call site in
`coordinator.rs` working unchanged. The module's four unit tests stayed in each
app's shim (the `composition_graph` pattern — they exercise the shared code through
the re-export; the test module gained its own `use std::time::Duration;` because the
original relied on the parent's private import via `use super::*`), so app test
counts are unchanged. **Verified:** `spire-core` `cargo check --all-targets` EXIT 0
(0 warnings) + full suite 206/0/1; `spire-code` and `spire-esp32`
`cargo check --all-targets` EXIT 0 (0 warnings) with suites green at their exact
baselines (`spire-code` 640/0/12, `spire-esp32` 940/0/22); one definition of each
moved symbol in core, none in either app.

**Phase 5 progress (landed & verified) — ESP Component Registry tool shared:**
The **ESP Component Registry** tool (`registry/search`, `registry/component` —
`tool_definitions`, `call`, `search`, `component`) was **byte-identical** between the
two apps and depended only on `serde_json` + `spire_core::actors::ToolInfo` +
`reqwest` + `std` (all already `spire-core` deps), so it now lives once in
**`spire-core::components::registry`** (a new `components` module — kept distinct
from `spire-core::actors::tool_providers::registry`, which is the generic
`ToolRegistry` dispatch and a different concept). Each app's `build/registry.rs`
became a `pub use spire_core::components::registry::*;` shim, keeping every
`crate::build::registry::{tool_definitions, call}` path in `builder.rs` unchanged.
Unlike the `device` move, this module's tests exercise **private** helpers
(`summarize`, `resolve`) that a glob re-export cannot expose, so they moved
**with** the code rather than staying in the app — deduping the 2 passing + 1
ignored tests that were duplicated in each app into a single copy in core.
**Verified:** `spire-core` `cargo check --all-targets` EXIT 0 (0 warnings) + full
suite 208/0/2; `spire-code` and `spire-esp32` `cargo check --all-targets` EXIT 0
(0 warnings) with suites green at the deduped baselines (`spire-code` 638/0/11,
`spire-esp32` 938/0/21 — each app down the 2 pass + 1 ignored that now run once in
core); one definition of each moved symbol in core, none in either app.

---

## Sequencing & risks

- **Long pole = Phase 3 drift reconcile** (the `application_spec.rs` gap), not
  the extraction — hence Phase 1 keeps zero behavior change.
- **`spec.rs` was the canary** (byte-identical) — deduped first to prove the
  pattern cheaply; the byte-identical `spec_md`/`spec_graph`/`spec_gen` cluster
  followed immediately (three files, ~3.1k lines per app, no reconcile needed).
- **Independent workspaces** (`spire-code`/`spire-esp32`/`spire-core` are separate
  repos with path deps) mean the shared module needs a versioning/CI story.
- **Swift codegen (Phase 4)** adds a build step; isolate it so a Rust-only change
  can't break the UI toolchain.

## Phase 2 open sub-choice

The IDF backend is large (3000+ lines), target-specific, and only apps that
scaffold IDF need it — the one spot where a separate crate is more defensible
than the model itself was. Recommended: **`spire-core::backends::idf`** for
consistency (a future extraction candidate to `spire-backend-idf` if weight
bites). Alternative: `spire-backend-idf` crate now.

**Update:** the *trait* home is settled — `spire-core::scaffold` (a sibling of
`app_model`, keeping the model pure), with the `NativeBackend` stub landed. The
IDF backend's own placement remains the open sub-choice above; the recommendation
is unchanged: `spire-core::backends::idf` implementing `ScaffoldBackend`.
