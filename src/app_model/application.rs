// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! `ApplicationSpec` and the `app_model` types it is built from: units,
//! resources, messages, the board choice, and the facets.
//!
//! Deduped out of `spire-code`/`spire-esp32` (Phase 1 -> Phase 3 of
//! `docs/app-model-roadmap.md`). The model here is the **superset**: it carries
//! the ESP-IDF facets the `spire-esp32` copy grew -- `Unit::{type_name,
//! every_ms}`, `BoardChoice::{board, sdkconfig}`, `NetworkFacet::ble` and the
//! `Ble*` types -- every one `#[serde(default)]`, so a host-only design that
//! omits them parses and round-trips unchanged.
//!
//! Depends only on `serde`/`serde_json` + `std` (no `chrono`). The tiny, pure
//! message-name normalisers (`message_type_name` and its `ident_of`/`type_name`
//! steps) live here because `ApplicationSpec::message_set` /
//! `ApplicationSpec::message_decl` encode the model's own message-identity rule (a
//! set's id and its kinds normalise to one C++ name); no rendering lives here. The
//! board/framework readers (`board_from_json`, `declared_framework`,
//! `framework_from_name`) and the structure checks (`is_identifier`, `is_field_name`)
//! are here too, so a spec is read the same way in either app. So is the pure
//! library reconciliation (`component_plan` + its `ComponentPlan`/`ComponentStub`/
//! `PublishedComponent`), whose `notices` list is the ESP-IDF superset.
//!
//! The seven `validate` rules live here too, with the pure graph helpers they use
//! (`find_cycle`/`parse_edge`/`walk`) and -- because `spire-esp32` validates a BLE
//! wire contract -- the `validate_ble_contract`/`validate_ble_facet`/`is_ble_uuid`
//! checks (again the ESP-IDF superset: a host design states no `ble` facet, so the
//! checks never fire). `find_cycle` and `parse_edge` are `pub` because both apps'
//! `idf_projects` read the same edges.
//!
//! The **design brief** and its read/parse/validate machinery live here too, so
//! `spire-code` and `spire-esp32` read a description into a brief and check a
//! reading the same way: `DesignBrief` (carrying the ESP-IDF-only `contracts`
//! facet), `BriefContract`, `BriefPointRead`/`BriefFork`/`BriefChoice`,
//! `BriefPointSpec` with the six `BRIEF_POINTS`, `BRIEF_FORK_CEILING`,
//! `MAX_DESIGN_ATTEMPTS`, and `brief_request`/`parse_brief`/`validate_brief`/
//! `brief_application`. The prompt pieces `spire-esp32`'s compose leg still calls
//! -- `framework_rule`, `repair_request`, `vocabulary_for_prompt` -- are `pub`
//! here for that reason; `brief_points_for_prompt`/`point_ids` stay private.
//! `validate_brief` is the ESP-IDF superset: it also checks every `contracts`
//! entry (a message name and its field names), a check a host brief never
//! triggers because it states no contracts.
//!
//! The two pure **library reconciliation** rules -- `reconcile_sources` (a
//! `stub`/unstated component the library already carries, whose same-named
//! resource is reached `via: library`, becomes `existing`) and `reconcile_types`
//! (a held library component with no `type` takes the class its header declares)
//! -- and their report items `SourceCorrection`/`TypeSettlement` (each with a
//! one-sentence `sentence()`) live here too. Each takes its one tree fact as a
//! closure (`has`/`type_of`), the same structure as `component_plan`'s `has`, so the
//! rule is testable without a tree; the esp32-only `_with_library` wrappers in
//! `idf_projects` stay, because they read the library.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// The `CMakeLists.txt` marker that records an application's framework.
///
/// Stated rather than inferred, for the same reason a component states its kind: a later reader — a
/// prompt, a person, another tool — has to be able to tell what an application is without deducing it
/// from the structure of `main/`.
pub const APPLICATION_FRAMEWORK_KEY: &str = "SPIRE_APPLICATION_FRAMEWORK";

/// The application framework a spec is written for.
///
/// Adding one is adding a variant *and* the three things it implies: a `main/` template, a
/// decomposition idiom, and a host test that can be run on this machine. That is why this is an enum
/// rather than a free string — a framework the tool does not know is a refusal, not a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApplicationFramework {
    /// Synchronous, inline dataflow: a value is pushed through wired stages on the producer's own
    /// stack. Machine timescale.
    Ramen,
    /// A mailbox, a task and `on_message`: units react to messages while holding their own state.
    /// Human timescale.
    Actors,
}

impl ApplicationFramework {
    pub fn as_str(self) -> &'static str {
        match self {
            ApplicationFramework::Ramen => "ramen",
            ApplicationFramework::Actors => "actors",
        }
    }

    /// The kind a unit has under this framework — the one thing the model does not get to choose.
    pub fn unit_kind(self) -> UnitKind {
        match self {
            ApplicationFramework::Ramen => UnitKind::Stage,
            ApplicationFramework::Actors => UnitKind::Actor,
        }
    }

    /// The line an application states its framework with, as the scaffold writes it.
    pub fn marker_line(self) -> String {
        format!("set({APPLICATION_FRAMEWORK_KEY} {})", self.as_str())
    }
}

/// What a unit of work is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitKind {
    /// **Framework-agnostic**: a driver on a bus, or pure code. Knows no pins, no task, no mailbox and
    /// no framework — which is what makes it reusable in an application that chose the other one.
    Component,
    /// A classical actor: a `Message` type, the state behind it, and the refs it sends to.
    Actor,
    /// A ramen dataflow stage: what it pulls and what it pushes.
    Stage,
}

/// What a component *is*, when it is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentRole {
    /// One device on one bus: a protocol, reached through a bus handle. It needs a seam so a host test
    /// can stand in for the device.
    Driver,
    /// Pure code: an algorithm, a filter, a codec. It has no bus and needs no fake.
    Library,
}

/// Where a component's code comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitSource {
    /// Already in the library the application is built against — the composition names it.
    Existing,
    /// Not written yet: a stub to generate and fill, from a datasheet or a description.
    Stub,
    /// **Published on the ESP Component Registry** — not written by this project at all. The
    /// application *depends on* it by its registry name, and the scaffold writes that into the
    /// application's manifest (`main/idf_component.yml`) rather than stubbing it into the library.
    Published,
}

/// One unit of work.
///
/// One struct rather than three, because a spec is read by a person: the fields a kind does not use
/// are `None` or empty, and [`validate`] refuses any field a kind may not carry — so a component
/// cannot quietly grow a `message`, which would make it framework-dependent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    /// The name the spec, the wiring and `uses` refer to it by. Becomes the component
    /// directory or the class name, so it is lower_snake.
    pub id: String,
    pub kind: UnitKind,
    /// The unit in **English**: what this actor (or stage, or driver) does, in the person's own words.
    ///
    /// The per-unit half of [`ApplicationSpec::description`]: the slice of the design that belongs to
    /// this one unit, carried verbatim into the unit's generated header as its doc comment. Optional
    /// because a driver's `provides` line is usually all it needs; an actor almost always has one, since
    /// "what does this actor do on receiving X" is a question the fields — a message type and a state
    /// hint — cannot answer. Prose only: no guard, no arithmetic, no rendering, no page transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Components only: driver or library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ComponentRole>,
    /// Components only: existing, a stub to write, or published upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<UnitSource>,
    /// `published` components only: the fully-qualified registry name (`espressif/esp_lcd_st7701`),
    /// as components.espressif.com names it.
    ///
    /// It is a **managed dependency** of the application, not a component of the library — so it is
    /// resolved at build time by the application's manifest and is never stubbed. The `id` stays the
    /// local name the composition and the wiring speak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// **Components only: the class its own header declares**, namespace-qualified and written exactly as
    /// a caller writes it (`rolling_average::RollingAverage`).
    ///
    /// The tool names the components it scaffolds (`rolling_average` → `RollingAverage`), and a library's
    /// own component need not follow that — `ble` declares `Peripheral`, and `type_name("ble")` would say
    /// `Ble`. A unit that wraps a component **holds a member of that class**, and a member the header does
    /// not declare is state the fill cannot write: the source defines bodies and declares nothing. So the
    /// design states the type rather than the scaffold predicting it from the id.
    ///
    /// Optional because a unit that wraps nothing has nothing to name; [`validate`] refuses it on anything
    /// that is not a component.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    /// One line a reviewer reads: what this unit is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provides: Option<String>,
    /// Drivers only: the bus it is reached through (`i2c`, `spi`, `uart`, `mipi-csi`, `gpio`…).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus: Option<String>,
    /// Actors and stages only: the **components this unit uses**.
    ///
    /// The relationship a composition unit has to the framework-agnostic parts it wraps — an actor
    /// sampling `sps30`, a ramen source reading `camera`. Stated rather than implied, because it is
    /// half of what a reviewer checks ("`air_quality` wraps `rolling_average`") and because it is the
    /// only thing that makes a purely-internal component *referenced*
    /// (see [`validate`]'s last rule).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    /// Actors only: the message type it receives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Actors only: the state it holds between messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Actors only: the units it posts to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sends_to: Vec<String>,
    /// Stages only: the port it pulls from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pulls: Option<String>,
    /// Stages only: the port it pushes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushes: Option<String>,
    /// **Stages only: how often `main/` pumps this stage**, in milliseconds.
    ///
    /// A ramen chain is pumped from outside it, and the pump is a loop `main/` writes: it calls the
    /// source stage's `pump()` once per pass, and a pass runs the whole chain inline before it returns.
    /// The one number such a loop needs is its period — a reading once a second and a frame as fast as
    /// the camera delivers are two different products, not two different code paths — and the design is
    /// where a period belongs.
    ///
    /// It is stated on the stage the chain **starts** from (a stage with no `pulls` — `ramen_chain_source`
    /// in `crate::build::idf_projects` is the one function that answers which), and [`validate`] refuses
    /// it anywhere else: a stage with an in-port is called by whatever pushes into it, so a clock of its
    /// own is a second source of control contradicting the first.
    ///
    /// **Stating nothing is not a gap.** A pump with no period runs as fast as the chain does, which is
    /// exactly what a camera pump wants: `capture` in the worked insect-trap example has no period
    /// because the frames arrive at the camera's rate. `every_ms` is the number a *paced* product states.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_ms: Option<u32>,
    /// **Power facet**: the unit may sleep between messages, which is what makes a budget reachable.
    /// A unit that sleeps is woken by its [`wake`](Unit::wake); an always-on unit that sends to it is
    /// a composition that cannot run, which is a rule [`validate`] will hold.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sleeps: bool,
    /// **Power facet**: what wakes a sleeping unit — `timer@1s`, `gpio@button`, `message`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    /// **Storage facet**: what the unit is *for* in the storage story — `buffer`, `medium`, `source`,
    /// `sink`. A `buffer` is a unit that holds data until another unit drains it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_role: Option<String>,
    /// **Networking facet**: what the unit is *for* in the network story — `uplink`, `server`,
    /// `offline`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_role: Option<String>,
}

/// The board an application is built for: **which board** (a catalogue id), the silicon it carries,
/// its support package, and the abstraction the application is written against.
///
/// The three derived answers used to be the whole object, and that was one answer short: two boards
/// of one family share a chip *and* a BSP — the two ESP32-P4 boards this tree supports both declare
/// `bsp: waveshare/esp32_p4_platform` — so a design naming only `chip`/`bsp` named no board at all,
/// and its resources could not be resolved against the wiring of the board it would run on. `board`
/// is the missing answer: the catalogue id, which is what names one physical board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardChoice {
    /// The **board**, as the catalogue names it — the `id` of a `boards/<id>.yaml` entry
    /// (`m5stack-core-s3`, `waveshare-esp32-p4-wifi6`).
    ///
    /// This is what a design's `resources` are resolved against: the board's `pins`, the parts it
    /// `devices`, the companions it `carries` and the capabilities it `realized`. `chip` and `bsp`
    /// are *derived* answers and cannot play that role — one chip serves several boards, and the BSP
    /// is already shared across a family.
    ///
    /// **Optional in the wire format, refused by the resolution that needs it.** A record written
    /// before this field existed still parses (so an old `SPIRE.application.json` opens), and a spec
    /// that declares no resources depends on no wiring, so it is complete without one. What cannot
    /// be answered without it — "is this part on a bus this board has, at an address nothing else
    /// holds?" — is asked in [`crate::build::board_compat`], which refuses a design that declares
    /// resources and names no board.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board: String,
    /// `esp32s3`, `esp32p4`… — decides the compile target and the IDF version.
    pub chip: String,
    /// The BSP, as the registry names it (`espressif/m5stack_core_s3`, `waveshare/esp32_p4_nano`). It
    /// carries the pins and the dependency set, and it is written **verbatim** as a dependency key in
    /// the application's `main/idf_component.yml`.
    ///
    /// **Optional, and that is not laxity.** Most boards have no published BSP — the catalogue has
    /// `bsp:` on exactly one of ten — and an empty one means *Spire generates its own backend*, which
    /// is a real answer rather than a gap. Requiring it was how a board with none ended up with a
    /// hand-typed name, and a hand-typed name is a manifest key nobody validated.
    ///
    /// `default` so a caller that leaves the key out gets "none" rather than a parse failure; the field
    /// is still **serialized** when empty, because the review screen decodes it as a non-optional
    /// string and an omitted key would be an undecodable spec.
    #[serde(default)]
    pub bsp: String,
    /// The board **abstraction** the application is written against — `m5unified`, `bsp`, or empty for
    /// none. Free rather than an enum: these are vendor names, and a new one costs no code.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hal: String,
    /// Raw `KEY=VALUE` lines this project's `sdkconfig.defaults` needs **beyond its target** — what the
    /// design itself decides for the silicon it will run on (a revision floor, say), written into the
    /// generated `sdkconfig.defaults` so a re-scaffold does not drop them.
    ///
    /// Here rather than in the board catalogue because the fact is **per project**: two applications on
    /// one board may target different silicon, and the revision a given unit carries is the unit's, not
    /// the model's. Empty — the structure every design without a statement has, and what a record written
    /// before this field existed reads as — means the design asks for nothing beyond `CONFIG_IDF_TARGET`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sdkconfig: Vec<String>,
}

/// How a declared [`Resource`] is reached by the composition.
///
/// The three answers are the three places the *code that talks to the part* can be, and they are not
/// interchangeable downstream: a `board` part is reached through the BSP or the board abstraction and
/// generates no component of its own; a `library` part is driven by a component of this project
/// (already in the library, or a stub the design asks to be written); a `published` one is driven by a
/// **managed dependency** the manifest resolves from the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceVia {
    /// A part **of the board** — the BSP or the board abstraction above is what reaches it, so no
    /// component of this project drives it.
    Board,
    /// A part driven by a **component of the library** the application is built against: the one the
    /// design names, or the stub it asks to be written.
    Library,
    /// A part driven by a **published** component — a managed dependency of the application.
    Published,
}

/// One **resource**: a device the composition may reach, **declared** rather than invented.
///
/// This is the application's contribution to the layer between a board's capabilities and the units
/// that use them. An application does not invent hardware: it says which devices it composes against
/// (`name`), what each one **is** as the capabilities the vocabulary knows (`roles`), and where the
/// code that talks to it comes from ([`ResourceVia`], with the `bus`/`address` when it has them). Every
/// unit's `uses` then reaches a resource *declared here* — so a model that invents a sensor is refused
/// by the check rather than by the board, and the set a person reviews is the set the application has.
///
/// A resource is not a unit. A board's own part (`via: board`) has no component at all, and a part the
/// application adds (`via: library`/`published`) shares its name with the driver that drives it: one
/// device, one word, because that is what a `uses` speaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    /// The word the composition speaks, and what a unit's `uses` names. Lower_snake, and the same word
    /// as its driver component's id when it has one.
    pub name: String,
    /// What the part **is**, as the capability paths the vocabulary knows (`sensing.particulate`,
    /// `media.touch`, `timekeeping.rtc`). A device may be more than one capability at once — the
    /// SHT20 is `sensing.temperature` *and* `sensing.humidity` — which is why this is a **list**: one
    /// device, one resource, every capability it provides. A name the vocabulary does not know is
    /// refused rather than read as "this application has none" — which is the whole reason the
    /// vocabulary exists.
    ///
    /// The wire structure is `roles: [...]`. A bare `role: "sensing.temperature"` is accepted as **sugar**
    /// for a one-element list, so a spec written before multi-role parts still parses.
    #[serde(alias = "role", default, deserialize_with = "de_roles")]
    pub roles: Vec<String>,
    /// Where the code that talks to it comes from — see [`ResourceVia`]. Absent is a problem
    /// [`validate`] states rather than a default, because the choice decides whether a component is
    /// designed at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<ResourceVia>,
    /// The **wiring function** it is reached on (`grove.a`, `i2c_internal`) — a function of the board's
    /// `pins:`, not a protocol. A driver's own `bus` is the protocol it speaks; this is where the wires
    /// are, which is why the two are different fields that never disagree.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bus: String,
    /// Its I²C address, when it has one. The one place a device's address is stated: the driver
    /// component takes a bus handle and knows no address, so the address lives here, in the one place
    /// that knows the product.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub address: String,
}

/// Read a resource's `roles` from either wire structure: the canonical `roles: [a, b]` list, or a bare
/// `role: "a"` — the older, single-capability form — as sugar for `[a]`.
///
/// The two are *one* field, not two: a device that is one capability is the common case, and reading
/// the scalar as a one-element list keeps every spec and fixture written before multi-role parts
/// valid, while the canonical output is always the list. A missing key is handled by `default`
/// (an empty list), which [`validate`] then refuses — a resource that names no capability.
fn de_roles<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(role) => vec![role],
        OneOrMany::Many(roles) => roles,
    })
}

/// The **facets**: power, storage, networking and security, as *lenses* over the composition.
///
/// The composition is one body; a facet is a way of looking at it, not a second artifact. Power is
/// arithmetic and policy — a budget, and which units may sleep; storage, networking and security are
/// policy the composition has to hold. None of them is decided as a decomposition and none of them
/// lands anywhere of its own: a facet **converges into units**, which is why what a unit *does* for a
/// facet is an annotation on that unit (`Unit::sleeps`, `Unit::storage_role`, `Unit::network_role`)
/// and only the product-wide facts live in these blocks.
///
/// Every block is optional and every field is optional: an application that says nothing about power
/// has no power facet, which is a real answer rather than a gap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerFacet {
    /// The energy budget, in mAh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_mah: Option<u32>,
    /// How long the composition must run on that budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_days: Option<u32>,
}

/// The **storage** facet: where the composition keeps things, and for how long.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageFacet {
    /// The medium — `sd`, `flash`, `nvs`, `ram`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<String>,
    /// How long it keeps them — `until_uploaded`, `7d`, `forever`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<String>,
}

/// The **networking** facet: how the composition reaches the world, and how it is provisioned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkFacet {
    /// The transport — `wifi`, `ethernet`, `ble`, `lora`, `cellular`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// How the device is set up — `softap`, `ble`, `dhcp`, `static`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provision: Option<String>,
    /// The **wire contract** a phone talks to, when the transport is `ble`.
    ///
    /// A transport names the radio; it does not name what the product *advertises*. Left unsaid, the
    /// GATT service and its characteristics are a decision that lives nowhere — the design names the
    /// radio, the `ble` component provides the mechanism, and the UUIDs a phone must match are in
    /// neither. So the design states them here, and [`validate`] refuses a `transport: ble` that does
    /// not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ble: Option<BleFacet>,
}

/// The **wire contract of a BLE composition**: the one GATT service a phone discovers, and the
/// characteristics under it.
///
/// This is a *product* fact rather than a component's, which is why it lives in the composition and
/// not in `components/ble`: the library knows how to advertise a service and how to route a write to a
/// message; it cannot know that *this* product's live reading arrives on this UUID. Stated here, the
/// fill and the phone agree by construction; unstated, they agree by coincidence.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BleFacet {
    /// The **service** the peripheral advertises — optional only so a half-written contract *parses*
    /// and is then refused by [`validate`] with a sentence about the service, rather than by `serde`
    /// with a sentence about a missing field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<BleService>,
    /// The **characteristics** under it, in the order the design defines them. At least one: a service
    /// with nothing under it is a service no phone can do anything with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub characteristics: Vec<BleCharacteristic>,
}

/// The **GATT service** a BLE composition advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BleService {
    /// The service's **UUID** — a 16-/32-bit value (`0x181A`) or a 128-bit one
    /// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`). This is what a phone filters discovery by.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uuid: String,
    /// A short human **name** a reviewer reads (`sen66-remote`), never a wire identifier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// One **GATT characteristic**: a wire slot, the messages that flow through it, and which way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BleCharacteristic {
    /// The characteristic's **name** as the design states it (`control`, `sample`) — the label a
    /// reviewer and the source refer to it by. Unique within the service.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Its **UUID** — a 16-/32-bit or 128-bit value, as [`BleService::uuid`]. Unique within the
    /// service, because a phone addresses a characteristic by it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uuid: String,
    /// Which way the messages flow: `write`/`read` is phone → device, `notify`/`indicate` is
    /// device → phone. Required — a wire slot that does not say which way it faces is a slot the fill
    /// has to guess at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<BleDirection>,
    /// The **messages** carried on this characteristic, by the id the design declares them with
    /// (`sample`, `start_sensing`). One characteristic may carry several — a `control` slot carries
    /// every command verb — and each has to be a message in `messages:`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
}

/// Which way a characteristic carries its messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BleDirection {
    /// The phone reads a value the device holds.
    Read,
    /// The phone writes a value the device acts on.
    Write,
    /// The device pushes a value without the phone acknowledging it — the ordinary stream.
    Notify,
    /// The device pushes a value with an acknowledgement — reliable delivery on a lossy link.
    Indicate,
}

/// The **security** facet: the guarantees the composition must hold, named rather than assumed.
///
/// A list rather than a block of fields, because security here is a *policy* — `tls`, `secure_boot`,
/// `encrypted_nvs` — and a policy nobody can read off a list is a policy nobody checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityFacet {
    /// The guarantees the composition must hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// One **declaration** in the `messages:` block: the structure of a message, stated once.
///
/// An actor is *a message type* — one `struct`, one mailbox, one `on_message`. But the structure of that type
/// is a fact about whatever is at the other end of the edge (a device's reading, a frame, a screen's
/// report), so left alone it is written by hand in the fill, inside the stub the scaffold emits. This
/// block is where the design can **state it instead**, so the structure it decided is carried into the stub
/// rather than being re-decided there.
///
/// A declaration is one of two things, and one list holds both — the way [`Unit`] holds components, actors
/// and stages:
///
/// * a **type** — an `id` and its [`fields`](Self::fields): the members the generated `struct` declares,
///   each a `name` and a `type` **carried verbatim**. The `type` is a *hint, not a checked type*: only
///   the field's `name` — a bare identifier, unique within its type — and the declaration's own `id` are
///   validated, because a schema that policed C++ types would either invent a type system or refuse the
///   design's own words for the thing it is describing.
/// * a **set** — an `id` and its [`kinds`](Self::kinds): the several kinds an actor receives, stated as a
///   list. Each kind is a **shared type** the scaffold declares (one `struct` each, in
///   `components/messages/`), and the set itself becomes the `std::variant` of them — so a multi-kind
///   inbox is still `spire::Actor<messages::Supervision>`, one mailbox, dispatching on which kind arrived.
///
/// Both are **shared**, which is why this is a **top-level block** rather than a field on the actor: a
/// type is named by an actor's `message`, by a stage's port, or by a set's `kinds` — the type belongs to
/// the edge rather than to either end of it — and two actors that receive the same kind name one type.
///
/// A declaration may state **neither**: an `id` alone is a **declared stub**, a name the design states
/// outright and the fill writes, exactly as an undeclared bare message is.
///
/// A single-kind message needs no set: `message: Tick` states it directly, and the scaffold writes one
/// `struct`. [`validate`] refuses a set of fewer than two kinds — `message: <kind>` is the shorter way to
/// say one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDecl {
    /// The declaration's **id** — the name an actor's `message` refers to it by, and the name of the C++
    /// type the scaffold derives (`Reading` becomes `messages::Reading`, `supervision` becomes
    /// `messages::Supervision`).
    pub id: String,
    /// The kinds that make up a **set**, in the order they are declared — the order of the variant's
    /// alternatives, which is also the order the scaffold writes the structs in. Empty for a **type**.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    /// The **fields** of a **type**, in the order they are declared — the members of the generated
    /// `struct`, each written with the `///` a person gave it. Empty for a set, and for a declared stub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<MessageField>,
    /// One line a reviewer reads: what this message carries, and what an actor does with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One **field** of a message **type**, as the design declares it.
///
/// A design states a field in one line — `{ name: pm_2_5, type: uint16, description: … }` — and the
/// scaffold writes it into the struct: the `name` a member, the `description` a `///` above it, and the
/// `type` **verbatim**. See [`MessageDecl`] for why the type is a hint rather than a checked type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageField {
    /// The field's **name** — the member of the generated `struct`, and the one thing about a field a
    /// schema can check: a bare identifier, unique within its type.
    pub name: String,
    /// The field's **type**, carried **verbatim** into the stub — `uint16`, `float`,
    /// `enum(tap, long_press)`. Deliberately unchecked: it names the fact about the device, the protocol
    /// or the screen at the other end, which the fill owns and the design only states.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    /// One line a reviewer reads: what this field carries, as the comment above it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The application, decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationSpec {
    /// The application in **English**: what it is for and what it does, in the person's own words.
    ///
    /// This is the half of a composition that is not a graph: a `composition.spire` a person hand-authors
    /// carries both, so the structure and the sentence that explains it cannot drift apart in two files.
    /// It is **prose, not machinery** — carried verbatim into the generated code (the header of `main/`
    /// and of each unit) so a person codes against their own sentence rather than a paraphrase, and
    /// deliberately **not read by [`validate`]**: a rule over free text would be a rule over nothing.
    /// What must *not* live here is computation — a guard, an arithmetic step, a page transition — which
    /// belongs in the unit's code in the language that has to run it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub framework: ApplicationFramework,
    /// One line, for the person confirming the choice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub justification: String,
    pub board: BoardChoice,
    /// The **resources** this application declares: the devices it may reach. Every unit's `uses`
    /// reaches one of these, so a device nobody declared is a device this application does not have —
    /// which is the rule that makes "nothing invented" checkable rather than a hope. See [`Resource`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<Resource>,
    /// The **messages** this application declares: the structure of each message it states, and the inboxes
    /// that take more than one kind of message. Empty for the ordinary case, where every type is written
    /// by hand in the fill. An actor's `message`, a stage's port and a set's `kinds` all **refer** to a
    /// declaration by its id: a **set** becomes the composite `std::variant` of its kinds, a **type** the
    /// `struct` of its fields, and a name the design does not declare stays a **stub** the fill writes.
    /// See [`MessageDecl`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<MessageDecl>,
    pub units: Vec<Unit>,
    /// `from -> to`, by unit id. Stated rather than derived from `sends_to`, because the edges *are*
    /// what a reviewer checks — and because a stage has no `sends_to` to derive them from.
    #[serde(default)]
    pub wiring: Vec<String>,
    /// The **power** facet, when the composition has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerFacet>,
    /// The **storage** facet, when the composition has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageFacet>,
    /// The **networking** facet, when the composition has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkFacet>,
    /// The **security** facet, when the composition has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<SecurityFacet>,
}

impl ApplicationSpec {
    /// The unit with this id, if the spec has one.
    pub fn unit(&self, id: &str) -> Option<&Unit> {
        self.units.iter().find(|u| u.id == id)
    }

    /// A unit's id as a key — the identity a wiring edge and a `uses` refer to.
    pub fn ids(&self) -> BTreeSet<&str> {
        self.units.iter().map(|u| u.id.as_str()).collect()
    }

    /// The resource with this name, if the spec declares one — what a `uses` is checked against.
    pub fn resource(&self, name: &str) -> Option<&Resource> {
        self.resources.iter().find(|r| r.name == name)
    }

    /// The message-**set** an actor's `message` names, if it names one.
    ///
    /// Matched on the **normalised** C++ name, because that is the name the scaffold writes and the name
    /// the membership test is really about: `supervision` and `Supervision` are one set. **Only a
    /// declaration with `kinds` is a set**: a *type* of the same name is not one, because `message:
    /// Reading` means the bare type rather than a `std::variant` of one alternative — and a `message`
    /// that matches no set is a kind, which is the ordinary single-kind form rather than an error.
    pub fn message_set(&self, message: &str) -> Option<&MessageDecl> {
        let name = message_type_name(message);
        if name.is_empty() {
            return None;
        }
        self.messages
            .iter()
            .find(|decl| !decl.kinds.is_empty() && message_type_name(&decl.id) == name)
    }

    /// The declaration with this **normalised** name, if the design states one — a type, a set or a
    /// declared stub.
    ///
    /// What the scaffold reads to write a type's real members instead of an empty stub: the fields, in
    /// the order the design gave them, and the sentence that leads that type's doc comment.
    pub fn message_decl(&self, name: &str) -> Option<&MessageDecl> {
        if name.is_empty() {
            return None;
        }
        self.messages
            .iter()
            .find(|decl| message_type_name(&decl.id) == name)
    }
}

/// `skip_serializing_if` helper: omit a `bool` when it is `false`.
fn is_false(value: &bool) -> bool {
    !*value
}

/// The normalised type name a message id maps to (`supervision` -> `Supervision`),
/// and the identity comparison the model's `message_set`/`message_decl` use.
fn message_type_name(raw: &str) -> String {
    type_name(&ident_of(raw))
}

/// Lower_snake an arbitrary name: alphanumerics are lowercased, every other run
/// collapses to a single `_`, and no leading/trailing `_` remains.
fn ident_of(name: &str) -> String {
    let mut ident = String::with_capacity(name.len());
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            ident.push(ch.to_ascii_lowercase());
        } else if !ident.is_empty() && !ident.ends_with('_') {
            ident.push('_');
        }
    }
    ident.trim_end_matches('_').to_string()
}

/// PascalCase an identifier: `pm_sensor` -> `PmSensor`.
fn type_name(ident: &str) -> String {
    ident
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Reading and checking a spec's boundary facts.
//
// Pure functions of a value and its text: a board read from JSON, the framework
// an application states, and the small "is this a name?" checks a composition is
// held to. They lived, byte-for-byte, in both `spire-code`'s and `spire-esp32`'s
// `application_spec.rs`; they are here so the two cannot drift. `serde_json`
// (not `chrono`) is the only extra dependency, which the model's serde+json+std
// rule allows.
// ---------------------------------------------------------------------------

/// Read a [`BoardChoice`] out of the JSON a caller named.
///
/// This refuses what **cannot be a board at all** — no `chip`, a name no manifest could carry —
/// rather than checking that the board *exists*: that needs the registry, which a picker over the
/// catalogue is for.
///
/// * the **chip** decides the compile target, so it is required and must be a bare identifier
///   (`esp32s3`);
/// * the **bsp** is optional (most boards have none, and an empty one means Spire generates its own
///   backend) but, when given, must be a registry component name (`namespace/name` or the SDK's own);
/// * the **board id**, when given, must be a catalogue id (`boards/<id>.yaml`);
/// * every **sdkconfig** line must be one `KEY=VALUE` setting, because each is written verbatim into
///   `sdkconfig.defaults`.
///
/// Each answer is carried **verbatim** afterwards — the chip routes the build, and the bsp/id become
/// keys a manifest or a catalogue read resolves. A trailing comma, a space or a stray slash there is a
/// build that fails *before the compiler sees a line of C++*, which is the failure this refuses.
pub fn board_from_json(value: &serde_json::Value) -> Result<BoardChoice, String> {
    let board: BoardChoice = serde_json::from_value(value.clone()).map_err(|e| {
        format!(
            "`board` is not a board ({e}): it needs a `chip`, and a `bsp` when the board has one"
        )
    })?;
    // The catalogue id, when the caller knows one. The type, not existence: whether *this machine*
    // holds the entry is a catalogue question, asked where the board's wiring is read.
    if !board.board.trim().is_empty() && !is_identifier(board.board.trim()) {
        return Err(format!(
            "`board.board` is not a board id: '{}' — it is the `id` of an entry in the board \
             catalogue (`boards/<id>.yaml`, such as `m5stack-core-s3`), and it is what a design's \
             resources are resolved against",
            board.board.trim()
        ));
    }
    if board.chip.trim().is_empty() {
        return Err(
            "`board` needs a `chip` — it decides the compile target, and a guess at it is a build that \
             fails on hardware. A board with a published BSP wants one too; most have none, and for those \
             Spire generates its own backend"
                .to_string(),
        );
    }
    if !is_identifier(board.chip.trim()) {
        return Err(format!(
            "`board.chip` is not a chip name: '{}' — it is a bare identifier such as `esp32s3`, and it \
             decides the build target",
            board.chip.trim()
        ));
    }
    if !board.bsp.trim().is_empty() && !is_component_name(board.bsp.trim()) {
        return Err(format!(
            "`board.bsp` is not a component name: '{}' — a BSP is a registry component, written \
             `namespace/name` or as the name its SDK uses (`m5stack_core_s3`), and this becomes a key in \
             the application's `main/idf_component.yml`. A comma, a space or a stray slash there is a \
             manifest that cannot resolve",
            board.bsp.trim()
        ));
    }
    // The build facts, copied verbatim into `sdkconfig.defaults`: one `KEY=VALUE` per line, and
    // nothing that could end a line early.
    for line in &board.sdkconfig {
        if !is_kconfig_line(line) {
            return Err(format!(
                "`board.sdkconfig` has a line that is not a Kconfig setting: {line:?} — each is one \
                 `KEY=VALUE` (`CONFIG_ESP32P4_REV_MIN_100=y`), written to `sdkconfig.defaults`, so a \
                 missing `=` or an embedded newline is a build that configures something else"
            ));
        }
    }
    Ok(board)
}

/// Whether `text` is one **Kconfig setting**: `KEY=VALUE`, on one line.
///
/// The generated `sdkconfig.defaults` takes these verbatim, so what is refused here is a line that
/// would not be one setting once written: no `=`, a key that is not a symbol, nothing after the `=`,
/// or a control character (a newline, a tab) that ends the line early and turns the rest into a
/// second symbol.
fn is_kconfig_line(text: &str) -> bool {
    let line = text.trim();
    let Some((key, value)) = line.split_once('=') else {
        return false;
    };
    let key = key.trim();
    !key.is_empty()
        && !value.trim().is_empty()
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
        && !line.chars().any(char::is_control)
}

/// A chip, or one half of a component name: letters, digits, `.`, `_`, `-`. Nothing else.
pub fn is_identifier(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

/// Whether `text` is a **message field's name**: a bare C++ identifier — a letter or `_`, then letters,
/// digits or `_`.
///
/// Stricter than [`is_identifier`], and deliberately: a field's name is the member of a generated
/// `struct`, so a `.` or a `-` in it is not a naming style this check dislikes but a compile error the
/// design would otherwise hand to the fill.
pub fn is_field_name(text: &str) -> bool {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
        }
        _ => false,
    }
}

/// Whether `name` is a registry **component name**: an optional `namespace/`, then a name.
///
/// Deliberately not "must be namespaced": the board catalogue stores the BSP as its SDK writes it
/// (`m5stack_core_s3`) and the registry form adds the namespace (`espressif/m5stack_core_s3`), so both
/// are legitimate answers and refusing either would refuse a board.
fn is_component_name(name: &str) -> bool {
    match name.split_once('/') {
        Some((namespace, rest)) => is_identifier(namespace) && is_identifier(rest),
        None => is_identifier(name),
    }
}

/// The framework an application **states** in its `CMakeLists.txt`, if it states one.
///
/// `Ok(None)` when the file says nothing, which is ordinary: an application made before the design
/// phase existed, or one whose design has not run. `Err` when it states a value this does not know —
/// that is not a missing fact but a *wrong* one, and a reader that quietly ignored it would run a
/// composition the application's own file says it did not choose.
///
/// A **comment** stating a framework is not a statement: `# set(SPIRE_APPLICATION_FRAMEWORK actors)`
/// is a note to a reader, and treating it as a choice would make a comment load-bearing.
pub fn declared_framework(contents: &str) -> Result<Option<ApplicationFramework>, String> {
    let key = format!("set({APPLICATION_FRAMEWORK_KEY}");
    let Some(value) = contents.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(&key)?;
        Some(rest.trim_end_matches(')').trim().to_string())
    }) else {
        return Ok(None);
    };
    framework_from_name(&value).map(Some)
}

/// The framework a caller pinned, by name — or `None` when it left the choice to the design.
///
/// A name this does not know is a refusal here for the same reason an unknown framework is one when a
/// spec is parsed: adding a framework is adding a `main/` template, a decomposition idiom and a host
/// test, so accepting the name would promise something that does not exist.
pub fn framework_from_name(name: &str) -> Result<ApplicationFramework, String> {
    serde_json::from_value(serde_json::Value::String(name.to_string())).map_err(|_| {
        format!("'{name}' is not a framework this knows (actors, ramen), so it is not one to design for")
    })
}

/// Read the model's answer.
///
/// The model returns **JSON** — the same structure the other prompts in this codebase ask for, and for the
/// same reason: a step that can be parsed is a step a tool can check, and `serde` names the field that
/// is wrong when it is. What this deliberately does *not* do is validate: a spec that parses and does
/// not validate is the normal intermediate state, and [`validate`] is a separate answer so a reviewer
/// (or a repair round) sees all of a spec's problems at once rather than one parse error at a time.
pub fn parse_spec(text: &str) -> Result<ApplicationSpec, String> {
    // Models fence their JSON, and a fence is a formatting habit rather than a different answer — so
    // the fence is stripped here rather than being reported as a parse failure about a backtick.
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|rest| rest.trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    serde_json::from_str(body).map_err(|e| {
        format!(
            "the application spec did not parse: {e}. It is JSON of the form {{framework, board, \
             units, wiring}} — see the design request for the exact fields."
        )
    })
}

/// Read a `composition.spire` — the same [`ApplicationSpec`], authored as a **project file**.
///
/// The composition is a file a person opens and edits, so it is **YAML**: the one format here that
/// carries comments (the JSON `APPLICATION_FILE` cannot), that a person can hand-format, and that
/// `serde` already reads elsewhere in this codebase. JSON is a **subset** of YAML, so a
/// fence-wrapped JSON answer parses here too — which keeps a model's output valid when it returns the
/// spec in the structure it always has.
///
/// The parser is strict and it is `serde`'s: a field of the wrong type, an unknown variant or a
/// misindented block is refused, and `serde_yaml` names the line and column. A composition that is
/// not syntactically correct is not a composition, and must not be scaffolded from — which is the
/// whole reason this is a file rather than a value in a wizard.
pub fn parse_composition(text: &str) -> Result<ApplicationSpec, String> {
    // The same fence habit the JSON reader forgives, for the same reason: a fence is formatting, not
    // a different answer.
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```yaml")
        .or_else(|| trimmed.strip_prefix("```json"))
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|rest| rest.trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    serde_yaml::from_str(body).map_err(|e| {
        format!(
            "the composition did not parse: {e}. It is YAML of the form {{framework, board, units, \
             wiring}} — see `composition.spire` in the project, and note that kinds, roles and \
             sources are lowercase (`actors`, `component`, `driver`, `stub`)."
        )
    })
}

/// What a component **is**.
///
/// Stated rather than guessed — the same rule the project follows with `SPIRE_PROJECT_STRUCTURE` — and
/// the one question that decides a component's skeleton: whether it has a seam at all.
///
/// Both kinds are **board-agnostic**. A driver owns a bus *handle* and takes no pins, ports or
/// addresses; a library names no device at all. A board support package is therefore not a kind of
/// component here: nothing in a component library carries a board fact, and where a project needs a
/// board it is an existing ESP-IDF or third-party component included at the *application* level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentKind {
    /// A **protocol driver**: one device, one bus. It gets a seam and a fake bus, because a protocol
    /// is the one layer that talks to something that is not there during a test.
    Driver,
    /// **Pure code**: an algorithm, a filter, a codec, a framework of plain functions. No device, no
    /// bus, no board — so no seam and no fake, and its host test is an ordinary unit test, because
    /// there is nothing to stand in for.
    Library,
    /// An application **actor**: a message, the state behind it and a task of its own. It is a
    /// component because that is what an actor already is — a directory with a manifest, an
    /// `include/`, and a `.cpp` — and it names the `actors` framework rather than a device.
    ///
    /// Emitted by `application_scaffold`, never by `add_component`: an actor belongs to an
    /// application's composition, not to a library's product.
    Actor,
    /// An application **ramen stage**: what it pulls, what it pushes, and the code between them.
    /// Like an actor, it is a component of the *application* and names the `ramen` framework.
    Stage,
}

impl ComponentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ComponentKind::Driver => "driver",
            ComponentKind::Library => "library",
            ComponentKind::Actor => "actor",
            ComponentKind::Stage => "stage",
        }
    }

    /// The kind from its key. Anything else is `None`: an unknown kind is not a default.
    pub fn from_str(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "driver" => Some(ComponentKind::Driver),
            "library" => Some(ComponentKind::Library),
            "actor" => Some(ComponentKind::Actor),
            "stage" => Some(ComponentKind::Stage),
            _ => None,
        }
    }

    /// Whether this kind is one the **library** grows — a directory a user adds with
    /// `add_component`. An actor and a stage are the opposite: the *application's* own units,
    /// written by `application_scaffold` from a reviewed design, and a library that grew one would
    /// be a library no application could reuse.
    pub fn is_library_component(self) -> bool {
        matches!(self, ComponentKind::Driver | ComponentKind::Library)
    }
}

/// The **design's** role vocabulary and the **component's** kind vocabulary are the same two words on
/// purpose, and this is where they must agree: the design's role decides the skeleton
/// `add_component` writes, and the kind is then a fact of the component's own `CMakeLists.txt`. A
/// variant added to one and not the other fails to compile here, which is the point of writing the
/// conversion rather than casting between strings.
///
/// Lives with the two enums (rather than beside `add_component` in the app) because both types are
/// foreign to the app crate: an `impl From<ComponentRole> for ComponentKind` written there would
/// violate the orphan rule.
impl From<ComponentRole> for ComponentKind {
    fn from(role: ComponentRole) -> Self {
        match role {
            ComponentRole::Driver => ComponentKind::Driver,
            ComponentRole::Library => ComponentKind::Library,
        }
    }
}

/// One component a library already has, as the design sees it: its name, and what its own manifest
/// says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryComponent {
    pub name: String,
    /// `None` for a component that states no kind — one written by hand, or by an older version of the
    /// tool. Stated as unknown rather than assumed, because the kind is exactly what a design has to
    /// know to decide whether it is a device driver or pure code.
    pub kind: Option<ComponentKind>,
    /// The **capability paths** its own manifest states (`provides:`), in the order written — empty for
    /// a component that states none.
    ///
    /// This is what lets a design *find* the component it means: a brief that asks for
    /// `radio.bluetooth` can see that the library's `ble` is the thing that provides it, rather than
    /// inventing a `ble_stream` driver for a radio the silicon already has. A name alone cannot say
    /// that, and the kind alone says only *what kind* it is, not *what it does*.
    pub provides: Vec<String>,
}

/// A **component library**, as far as a design needs to know it.
///
/// The design states `"source": "existing"` or `"source": "stub"` about every component it names, and
/// that is a claim about this library — so a design asked for without it is a design inventing which
/// parts already exist. Two of its facts matter:
///
/// * the components it has, which is what makes `existing` true or false;
/// * what its author wrote down about how it is meant to be used (`SPIRE.md`), which is the
///   architecture the design has to respect rather than invent around.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryFacts {
    /// Where it is, for the person reading the request. Not a fact the design acts on.
    pub root: String,
    pub components: Vec<LibraryComponent>,
    pub hints: Option<String>,
}


/// A component a design asks a library to **gain**: a stub to write, with everything
/// `idf_add_component` needs to write it well.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentStub {
    pub name: String,
    /// What it is — which is what decides its skeleton. See `idf_projects::ComponentKind`.
    pub role: ComponentRole,
    /// A driver's bus. Absent for a library, which names no device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus: Option<String>,
}

/// A component the application **depends on** rather than writes: its registry name, and the local
/// name the composition speaks.
///
/// A published component belongs to neither the library nor `main/` — it is a managed dependency, so
/// the scaffold writes it into the application's `main/idf_component.yml` and the library neither
/// owns it nor stubs it. The two names are kept apart because they are different things: `name` is
/// the unit id a reviewer and a `uses` refer to, and `registry` is what the component manager
/// resolves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedComponent {
    /// The local name — the unit id, which is what `uses` and the review speak.
    pub name: String,
    /// The registry's own `namespace/name`, as `idf_component.yml` needs it.
    pub registry: String,
}

/// What a design asks a component library to contain, set against what the library already has.
///
/// Lists rather than a `bool`, because the point is that a design and a library can *disagree* —
/// "the library already has this" when it does not — and which of the two is wrong is a person's
/// call. Filling the gap silently would write a component the design never asked to be written;
/// ignoring it would leave an application that cannot build.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentPlan {
    /// To write: the components the design names and the library does not have.
    pub add: Vec<ComponentStub>,
    /// Already there, so there is nothing to do — the ordinary case for `source: existing`, and the
    /// idempotent case for applying a design twice.
    pub present: Vec<String>,
    /// **Managed dependencies** resolved from the registry: the components the design marked
    /// `published`. They belong to the application's manifest, not to the library.
    pub published: Vec<PublishedComponent>,
    /// The design's `source` claims the library **contradicts** — a component it says it still has to
    /// write, that the library already carries.
    ///
    /// A notice rather than a problem, and the distinction is the whole of it: writing the stub is
    /// *idempotent*, so a design whose stubs were written in an earlier round is in the ordinary state
    /// here and nothing has gone wrong. What is wrong is the word: the scaffold's wiring is written
    /// only for a component that already exists (`idf_projects::unit_devices`), so a design that goes
    /// on calling it a `stub` is how a device loses its handle. Said here — where the library's answer
    /// and the design's claim are both in hand — so the author can state `existing` and
    /// `reconcile_sources` has less to correct.
    #[serde(default)]
    pub notices: Vec<String>,
    /// The design and the library disagree. Stated, never resolved.
    pub problems: Vec<String>,
}

/// Reconcile a design's components with the library they belong to.
///
/// `has` answers "does the library already have a component by this name" — a closure rather than a
/// path, because this is a pure function of the design and one fact about the tree, and that is what
/// makes it testable without a library on disk.
///
/// Composing units are not components and are not here: an actor is written into the application's
/// `main/`, not into the library. Neither are a driver's bus and address — a component owns no
/// address, which is the rule that keeps it reusable, so they stay the application's, in the
/// resource that declares the device.
pub fn component_plan(application: &ApplicationSpec, has: impl Fn(&str) -> bool) -> ComponentPlan {
    let mut plan = ComponentPlan::default();
    for unit in application
        .units
        .iter()
        .filter(|unit| unit.kind == UnitKind::Component)
    {
        // A **published** component is a managed dependency, not something the library writes: it is
        // read out of the registry at build time by the application's manifest, so it is never stubbed
        // and the library is never asked for it. Handled before `has`, deliberately — a local component
        // of the same name is a *conflict*, not a reason to skip the dependency.
        if unit.source == Some(UnitSource::Published) {
            match unit.registry.as_deref().map(str::trim) {
                Some(registry) if !registry.is_empty() => {
                    if has(&unit.id) {
                        plan.problems.push(format!(
                            "the design says '{}' is published ({registry}) and the library also has a \
                             component by that name — a managed dependency and a local component cannot \
                             share one name, so one of the two is wrong",
                            unit.id
                        ));
                    } else {
                        plan.published.push(PublishedComponent {
                            name: unit.id.clone(),
                            registry: registry.to_string(),
                        });
                    }
                }
                // `validate` refuses this, so reaching it means a plan was asked for from a spec nobody
                // checked: said rather than guessed.
                _ => plan.problems.push(format!(
                    "'{}' is published but names no registry component, so there is nothing to depend on",
                    unit.id
                )),
            }
            continue;
        }
        let Some(role) = unit.role else {
            // `validate` refuses this, so reaching it means a plan was asked for from a spec nobody
            // checked: said rather than guessed, because the role is what decides the skeleton.
            plan.problems.push(format!(
                "'{}' is a component with no role, so there is no structure to write",
                unit.id
            ));
            continue;
        };
        if has(&unit.id) {
            // The library carries it, so there is nothing to write — and that is the answer whether
            // the design said `existing` or not, because a stub an earlier round wrote is ordinary.
            // What is *not* ordinary is the word the design still uses: the scaffold's wiring is
            // written only for `existing` (`idf_projects::unit_devices`), so a design that goes on
            // calling a component the library carries a `stub` is how a device loses its handle. Said
            // as a notice rather than a problem — nothing here is wrong, and `reconcile_sources` is
            // what settles it — so the author can state `existing` where it is true.
            if unit.source != Some(UnitSource::Existing) {
                plan.notices.push(format!(
                    "the library already contains '{}', but this design marks it as still to be \
                     written — mark it `source: existing` so it gets connected",
                    unit.id
                ));
            }
            plan.present.push(unit.id.clone());
            continue;
        }
        match unit.source {
            Some(UnitSource::Existing) => plan.problems.push(format!(
                "the design says the library already has '{}' and it does not — add it (marking it \
                 `stub`, as one the design asks to be written) or design it out",
                unit.id
            )),
            // `stub` is the plain case. A component whose source was left unstated is treated the
            // same way, deliberately: the alternative is a component nobody ever writes.
            _ => plan.add.push(ComponentStub {
                name: unit.id.clone(),
                role,
                bus: unit.bus.clone(),
            }),
        }
    }
    plan
}

/// The seven rules — every one of them a failure that would otherwise reach the compiler or a board.
///
/// Returns every problem rather than the first, because a spec is repaired in one pass: a model (or a
/// person) told all of them at once fixes them together, and one told a rule at a time spends six
/// rounds finding out where it went wrong.
pub fn validate(spec: &ApplicationSpec) -> Result<(), Vec<String>> {
    let mut problems: Vec<String> = Vec::new();
    let ids = spec.ids();

    if spec.units.is_empty() {
        problems.push(
            "the spec has no units — an application is a composition, and this composes nothing"
                .into(),
        );
    }

    // 1. One framework, every unit the kind that framework implies, and **one unit per id**.
    let expected = spec.framework.unit_kind();
    for unit in &spec.units {
        let ok = match unit.kind {
            // A component is the one kind both frameworks share; it is agnostic by construction.
            UnitKind::Component => true,
            kind => kind == expected,
        };
        if !ok {
            problems.push(format!(
                "'{}' is a {} unit in a {} application — one framework per application, and {}. \
                 Mixed applications are deliberately not supported yet.",
                unit.id,
                unit_kind_str(unit.kind),
                spec.framework.as_str(),
                if spec.framework == ApplicationFramework::Actors {
                    "an actors application has no dataflow stages"
                } else {
                    "a ramen application has no actors"
                }
            ));
        }
    }
    // Identity is what the wiring, `uses` and `sends_to` are *by*, so two units with
    // one id make every one of those ambiguous — and `unit(id)` would answer with the first, so the
    // spec would read as though the second did not exist.
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for unit in &spec.units {
        if !seen.insert(unit.id.as_str()) {
            problems.push(format!(
                "'{}' is declared twice — an id is what the wiring, `uses` and \
                 `sends_to` refer to, so two units cannot share one",
                unit.id
            ));
        }
    }

    // 2. Every actor states its message; every stage states a port; and the message-sets hold
    //    together.
    for unit in &spec.units {
        match unit.kind {
            UnitKind::Actor => {
                if unit.message.as_deref().unwrap_or("").trim().is_empty() {
                    problems.push(format!(
                        "'{}' is an actor with no message — an actor *is* a message type, and the \
                         compile cannot infer one (`spire::Actor` is templated on it)",
                        unit.id
                    ));
                }
            }
            // One port or two: a *source* stage (a frame pump reading a camera) has only `pushes`, and
            // a *sink* (the stage acting on the flow's last value) has only `pulls`. A stage with
            // neither is not a stage, it is a unit nobody can place in the chain.
            UnitKind::Stage => {
                let has_pull = !unit.pulls.as_deref().unwrap_or("").trim().is_empty();
                let has_push = !unit.pushes.as_deref().unwrap_or("").trim().is_empty();
                if !has_pull && !has_push {
                    problems.push(format!(
                        "'{}' is a stage with no ports — a ramen stage is defined by what it pulls or \
                         what it pushes, and one with neither is nowhere in the chain",
                        unit.id
                    ));
                }
                // A **period is the pump's**, and the pump drives the stage the chain starts from: a
                // stage with an in-port is called by whatever pushes into it, on the producer's own
                // stack, so a clock of its own is a second source of control that contradicts the first.
                // Refused rather than ignored — an ignored `every_ms` is a number somebody meant.
                if unit.every_ms.is_some() && has_pull {
                    problems.push(format!(
                        "'{}' states `every_ms` and a `pulls` — a stage with an in-port is called by \
                         what pushes into it, so a period there is a clock the chain cannot honour. \
                         State `every_ms` on the stage the chain starts from (the one with only a \
                         `pushes`)",
                        unit.id
                    ));
                }
                // A pump with **no** period runs flat out, which is what a camera wants; `0` is the
                // number that means that, said twice and less clearly.
                if unit.every_ms == Some(0) {
                    problems.push(format!(
                        "'{}' states `every_ms: 0` — a pump with no period runs as fast as the chain \
                         does, and that is what stating **no** `every_ms` says. Zero is not a period",
                        unit.id
                    ));
                }
            }
            UnitKind::Component => {}
        }
    }

    // 2b. **`every_ms` is the pump's**, and a pump is one loop: a period stated by something that is not
    // a stage is a period nothing reads, and two periods are two answers to one question ("how often is
    // the chain pumped?") — the design has to give one, on the stage it means to pump.
    let pumped: Vec<&Unit> = spec
        .units
        .iter()
        .filter(|unit| unit.every_ms.is_some())
        .collect();
    for unit in &pumped {
        if unit.kind != UnitKind::Stage {
            problems.push(format!(
                "'{}' states `every_ms` and is a {} — a period is the pump's: it is how often `main/`'s \
                 loop calls the stage a ramen chain starts from, and no other kind of unit is called by \
                 a clock",
                unit.id,
                unit_kind_str(unit.kind)
            ));
        }
    }
    if pumped.len() > 1 {
        problems.push(format!(
            "{} units state `every_ms` ({}) — one chain is pumped by one loop, so there is one period: \
             keep it on the stage the chain starts from",
            pumped.len(),
            pumped
                .iter()
                .map(|unit| unit.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // The messages a design declares, held together: one id, a structure that is **one** of the two — a set
    // of kinds or a type of fields — and nothing that makes one C++ name mean two things. A
    // declaration's id is the name an actor's `message` refers to it by, and the name of the C++ type
    // the scaffold derives from it: the `std::variant` of a set's kinds, the `struct` of a type's fields.
    let mut decl_ids: BTreeSet<String> = BTreeSet::new();
    // The **sets** among them, by normalised id, for the one-namespace rule below: a set becomes a
    // `std::variant` alias where every other name here becomes a `struct`, and only that pair can
    // collide.
    let mut set_ids: BTreeSet<String> = BTreeSet::new();
    for decl in &spec.messages {
        let id = message_type_name(&decl.id);
        if id.is_empty() {
            problems.push(
                "a message has no `id` — the id is the name an actor's `message` refers to it by, and \
                 the name of the C++ type the scaffold derives from it (`supervision` becomes \
                 `Supervision`)"
                    .into(),
            );
            continue;
        }
        // An id is what a `message` resolves by, so two declarations sharing one would make every
        // `message` that names it ambiguous — and `message_set` and `message_decl` answer with the
        // first, so the second would read as though it were not declared.
        if !decl_ids.insert(id.clone()) {
            problems.push(format!(
                "the message '{}' is declared twice — an id is what an actor's `message` refers to, \
                 so two declarations cannot share one",
                decl.id
            ));
        }
        // A declaration is a **set** or a **type**, never both: a set becomes a `std::variant` and a type
        // a `struct`, and one id cannot be both structures. Stating both asks the scaffold to pick one.
        if !decl.kinds.is_empty() && !decl.fields.is_empty() {
            problems.push(format!(
                "the message '{}' declares both `kinds` and `fields` — a declaration is one or the \
                 other: a **set** (`kinds: [Reading, Command]`) becomes a `std::variant`, and a \
                 **type** (`fields: [...]`) a `struct`",
                decl.id
            ));
        }
        // A **set** is a `std::variant` of the kinds it names, and the only kind of declaration that
        // becomes an *alias* — which is why it alone is recorded for the one-namespace rule below.
        if !decl.kinds.is_empty() {
            set_ids.insert(id.clone());
            // A set is for the actor that receives *more than one* kind of message. One kind is not a
            // set, and writing it as one asks the scaffold for a `std::variant` of a single alternative
            // that `message: <kind>` already says without it.
            if decl.kinds.len() < 2 {
                problems.push(format!(
                    "the message-set '{}' names {} kind(s) — a set is the *several* kinds one actor \
                     receives (`kinds: [Reading, Command, Heartbeat]`), and a single kind is written \
                     `message: <kind>` directly",
                    decl.id,
                    decl.kinds.len()
                ));
            }
            let mut kinds: BTreeSet<String> = BTreeSet::new();
            for kind in &decl.kinds {
                let name = message_type_name(kind);
                if name.is_empty() {
                    problems.push(format!(
                        "the message-set '{}' names a kind '{}' that is not a name — a kind is the \
                         word for one thing the actor receives (`Reading`), and it becomes a `struct`",
                        decl.id, kind
                    ));
                    continue;
                }
                if !kinds.insert(name) {
                    problems.push(format!(
                        "the message-set '{}' names the kind '{}' twice — `kinds` is a list of \
                         distinct kinds, and two entries that mean one name are one kind written twice",
                        decl.id, kind
                    ));
                }
            }
        }
        // A **type** is a `struct` of members, and the members are the one part of it a schema can hold:
        // each `name` is the member the compiler will see, and no two of them are one member written
        // twice. The `type` itself is deliberately **not** read — see [`MessageDecl`].
        let mut members: BTreeSet<String> = BTreeSet::new();
        for field in &decl.fields {
            let name = field.name.trim();
            if !is_field_name(name) {
                problems.push(format!(
                    "the message '{}' declares a field '{}' that is not a name — a field is a member \
                     of the generated `struct`, so it is a bare identifier (`pm_2_5`)",
                    decl.id, field.name
                ));
                continue;
            }
            if !members.insert(name.to_string()) {
                problems.push(format!(
                    "the message '{}' declares the field '{}' twice — `fields` is a list of distinct \
                     members, and two that mean one name are one field written twice",
                    decl.id, field.name
                ));
            }
        }
    }
    // **One namespace.** A set becomes a `std::variant` under its id, and every other name here becomes a
    // `struct` — the kinds, each bare actor `message`, each stage's port value. So a set whose id
    // normalises to one of those would declare the same name twice, once a struct and once an alias, and
    // the actor that named the other would be built against a type of the wrong structure. A kind reused as a
    // bare message is *not* a collision: that is the sharing a set exists for.
    let struct_names: BTreeSet<String> = spec
        .messages
        .iter()
        .flat_map(|decl| decl.kinds.iter().map(|kind| message_type_name(kind)))
        .chain(spec.units.iter().flat_map(|unit| {
            let named: Vec<String> = match unit.kind {
                UnitKind::Actor => vec![message_type_name(
                    unit.message.as_deref().unwrap_or_default(),
                )],
                UnitKind::Stage => vec![
                    message_type_name(unit.pulls.as_deref().unwrap_or_default()),
                    message_type_name(unit.pushes.as_deref().unwrap_or_default()),
                ],
                UnitKind::Component => Vec::new(),
            };
            named
                .into_iter()
                .filter(|name| !name.is_empty() && !set_ids.contains(name))
                .collect::<Vec<String>>()
        }))
        .collect();
    for decl in &spec.messages {
        let id = message_type_name(&decl.id);
        // Only a **set** can collide. It is the one declaration that becomes an *alias* (`set_ids` holds
        // them), and `struct_names` is the round of `struct`s it must not be confused with. A declared
        // **type** is a `struct` under its own id by definition — an actor that says `message: Reading`
        // names the very `struct` the declaration states, which is the sharing the block exists for.
        if !decl.kinds.is_empty() && !id.is_empty() && struct_names.contains(&id) {
            problems.push(format!(
                "the message-set '{}' is named for a type the design already declares — a set becomes \
                 `messages::{}`, a `std::variant`, and a kind, a bare message or a port value of that \
                 name is a `struct`; one name cannot be both. Rename the set",
                decl.id, id
            ));
        }
    }

    // 3. Every edge resolves; wiring connects *composition*, and `uses` reaches a component — or a
    // resource this spec declares, which is how a unit names a part of the board.
    for edge in &spec.wiring {
        match parse_edge(edge) {
            Some((from, to)) => {
                for end in [from, to] {
                    match spec.unit(end) {
                        None => problems.push(format!(
                            "the wiring names '{end}', which is not a unit — every edge has to \
                             resolve, or the composition has a hole in it"
                        )),
                        // The rule that keeps a component framework-agnostic: a driver is *used* by a
                        // unit, never wired into the dataflow or sent to. Wire it and it has ports,
                        // and ports are the framework's.
                        Some(unit) if unit.kind == UnitKind::Component => problems.push(format!(
                            "the wiring connects '{end}', which is a component — a component has no \
                             ports and no mailbox. Wire the unit that *uses* it, and let that unit \
                             list '{}' in its `uses`",
                            end
                        )),
                        Some(_) => {}
                    }
                }
            }
            None => problems.push(format!(
                "'{edge}' is not an edge: write them as `from -> to`, by unit id"
            )),
        }
    }
    for unit in &spec.units {
        for target in &unit.sends_to {
            if !ids.contains(target.as_str()) {
                problems.push(format!(
                    "'{}' sends to '{target}', which is not a unit",
                    unit.id
                ));
            }
        }
        for used in &unit.uses {
            match spec.unit(used) {
                Some(component) if component.kind == UnitKind::Component => {}
                Some(_) => problems.push(format!(
                    "'{}' uses '{used}', which is not a component — a unit *uses* the \
                     framework-agnostic parts and talks to the others through the wiring",
                    unit.id
                )),
                // A `uses` that names no unit may still name a **declared resource**: a part of the
                // board (`display`, `touch`, `rtc`) has no component of this project, and reaching it
                // is a `uses` like any other. Naming a device nobody declared is the refusal — an
                // application composes against the hardware it has, not the hardware it wishes for.
                None if spec.resource(used).is_some() => {}
                None => problems.push(format!(
                    "'{}' uses '{used}', which is neither a component in this spec nor a resource it \
                     declares — declare the device in `resources` first (its `name` is what a `uses` \
                     speaks), because a unit cannot reach hardware this application does not have",
                    unit.id
                )),
            }
        }
    }
    if spec.framework == ApplicationFramework::Ramen {
        if let Some(cycle) = find_cycle(spec) {
            problems.push(format!(
                "the dataflow has a cycle ({}). ramen pushes synchronously, so a cycle is unbounded \
                 recursion on one stack rather than a loop — which is what the actor framework is for",
                cycle.join(" -> ")
            ));
        }
    }

    // 4. A component is framework-agnostic, and its role decides what it may carry.
    for unit in &spec.units {
        let stated_type = unit.type_name.as_deref().map(str::trim).unwrap_or_default();
        if unit.kind != UnitKind::Component {
            // A **type** is a component's own name — the class its header declares — so a unit that is not
            // one states none: an actor is written against the types its design gives it (its message, its
            // ports), and one that names a class for itself names a class nothing declares.
            if !stated_type.is_empty() {
                problems.push(format!(
                    "'{}' states a `type`, and a type is a component's own — a {} is written against the \
                     types its design gives it (its `message`, its ports), never one it names for itself",
                    unit.id,
                    unit_kind_str(unit.kind)
                ));
            }
            continue;
        }
        if !stated_type.is_empty()
            && !(stated_type.contains("::") && stated_type.split("::").all(is_field_name))
        {
            problems.push(format!(
                "'{}' states the type '{stated_type}', which is not a qualified class name — a component's \
                 `type` is what a caller writes, so it carries its namespace \
                 (`rolling_average::RollingAverage`): a bare `RollingAverage` names a class that may \
                 belong to another component entirely",
                unit.id
            ));
        }
        if unit.role.is_none() {
            problems.push(format!(
                "'{}' is a component with no role: `driver` (one device on a bus) or `library` (pure \
                 code), which is what decides its skeleton and its test",
                unit.id
            ));
        }
        match unit.role {
            Some(ComponentRole::Driver) => {
                // A **published** driver is resolved from the registry, not written here: its bus is
                // the registry component's own business, so the design is not asked for one.
                if unit.source != Some(UnitSource::Published)
                    && unit.bus.as_deref().unwrap_or("").trim().is_empty()
                {
                    problems.push(format!(
                        "'{}' is a driver with no bus — a protocol written for the wrong bus never \
                         compiles, so the bus is a device fact the spec has to state",
                        unit.id
                    ));
                }
            }
            Some(ComponentRole::Library) if unit.bus.is_some() => {
                problems.push(format!(
                    "'{}' is a library with a bus — a component that names no device has none, \
                     and a bus here would be a contract that lies",
                    unit.id
                ));
            }
            _ => {}
        }
        // The **source** and the registry name agree with each other. A published component *is* a
        // managed dependency, so it has to say which one — and the two local sources must not carry a
        // registry name, because that would promise a dependency that is not one.
        match unit.source {
            Some(UnitSource::Published)
                if unit.registry.as_deref().unwrap_or("").trim().is_empty() =>
            {
                problems.push(format!(
                    "'{}' is published but names no registry component — a published unit is a \
                     dependency the application declares, so it has to carry the `namespace/name` \
                     the registry knows it by (for example `espressif/esp_lcd_st7701`)",
                    unit.id
                ));
            }
            Some(UnitSource::Existing) | Some(UnitSource::Stub) if unit.registry.is_some() => {
                problems.push(format!(
                    "'{}' carries a registry name but its source is not `published` — a registry \
                     name means the component comes from the registry, so either the source is \
                     `published` or the registry name is a mistake",
                    unit.id
                ));
            }
            _ => {}
        }
        // The whole point of the framework axis: a component that carries composition has stopped
        // being reusable in an application that chose the other framework.
        if unit.message.is_some()
            || unit.state.is_some()
            || unit.pulls.is_some()
            || unit.pushes.is_some()
            || !unit.sends_to.is_empty()
            || !unit.uses.is_empty()
        {
            problems.push(format!(
                "'{}' is a component carrying composition (message/state/ports/sends_to/uses). A \
                 component holds a device or an algorithm; *how it is driven* is the application's — \
                 the rule that keeps it usable under either framework",
                unit.id
            ));
        }
    }

    // 5. Every driver the application has is **declared**: a driver's bus and address live in a
    // `resources` entry of the driver's own name (`via: library`/`published`). That is the one place
    // they are stated, so a driver with no such resource would be a device reached by a `uses` but
    // with nowhere its address is written down.
    for unit in &spec.units {
        if unit.kind == UnitKind::Component && unit.role == Some(ComponentRole::Driver) {
            let declared = spec.resources.iter().any(|resource| {
                resource.name == unit.id
                    && matches!(
                        resource.via,
                        Some(ResourceVia::Library | ResourceVia::Published)
                    )
            });
            if !declared {
                problems.push(format!(
                    "the driver '{}' is not declared as a resource — a driver's bus and address live \
                     in a `resources` entry of its own name (`via: library`/`published`), which is the \
                     one place they are stated",
                    unit.id
                ));
            }
        }
    }

    // 6. Nothing invented and unused.
    let referenced: BTreeSet<&str> = spec
        .wiring
        .iter()
        .filter_map(|e| parse_edge(e))
        .flat_map(|(from, to)| [from, to])
        .chain(
            spec.units
                .iter()
                .flat_map(|u| u.sends_to.iter().map(String::as_str)),
        )
        .chain(
            spec.units
                .iter()
                .flat_map(|u| u.uses.iter().map(String::as_str)),
        )
        .collect();
    for unit in &spec.units {
        if !referenced.contains(unit.id.as_str()) {
            problems.push(format!(
                "'{}' is referenced by no wiring edge, no `sends_to` and no `uses` — an invented \
                 unit nobody uses is either a mistake or work that belongs to another spec",
                unit.id
            ));
        }
    }
    // A message declaration is referenced the way a unit is: a **set** by an actor's `message`, and a
    // **type** — or a declared stub — wherever a message name is used at all: an actor's mailbox, a
    // stage's port, or one kind of a set. One that nothing uses states a type nothing can be sent, which
    // is invented, like a unit nobody wires.
    for decl in &spec.messages {
        let id = message_type_name(&decl.id);
        if id.is_empty() {
            continue; // Refused above, for having no id for anything to name.
        }
        let received = spec.units.iter().any(|unit| {
            unit.kind == UnitKind::Actor
                && message_type_name(unit.message.as_deref().unwrap_or_default()) == id
        });
        if !decl.kinds.is_empty() {
            if !received {
                problems.push(format!(
                    "the message-set '{}' is named by no actor's `message` — a set is what an actor \
                     receives, so one nobody receives is either a mistake or belongs to another spec",
                    decl.id
                ));
            }
            continue;
        }
        // A **type** is shared, which is what the block is for: the three ways a design uses one are the
        // actor that receives it (or the set that carries it as one of its kinds), and the stage that
        // moves it along an edge.
        let carried = spec
            .messages
            .iter()
            .any(|other| other.kinds.iter().any(|kind| message_type_name(kind) == id));
        let ported = spec.units.iter().any(|unit| {
            let ports = [unit.pulls.as_deref(), unit.pushes.as_deref()];
            unit.kind == UnitKind::Stage
                && ports
                    .iter()
                    .any(|port| message_type_name(port.unwrap_or_default()) == id)
        });
        if !received && !carried && !ported {
            problems.push(format!(
                "the message '{}' is declared and used by nothing — a type no actor receives, no stage \
                 carries and no set names is either a mistake or belongs to another spec",
                decl.id
            ));
        }
    }

    // 7. The declared resources hold together: one name for one part, a capability the vocabulary
    // knows, a source that agrees with the composition, and nothing invented.
    let mut declared: BTreeSet<&str> = BTreeSet::new();
    for resource in &spec.resources {
        if !is_identifier(resource.name.trim()) {
            problems.push(format!(
                "'{}' is not a resource name — it is the word a unit's `uses` speaks, so it is a bare \
                 lower_snake identifier (`sps30`, `rtc`)",
                resource.name
            ));
        }
        // A name is what a `uses` resolves *by*, so two resources sharing one would make every `uses`
        // of it ambiguous — and `resource(name)` would answer with the first, so the second would read
        // as though it were not declared.
        if !declared.insert(resource.name.as_str()) {
            problems.push(format!(
                "'{}' is declared twice — a resource name is what a `uses` refers to, so two resources \
                 cannot share one",
                resource.name
            ));
        }
        // The roles are the declaration's whole point: an application says what it needs *by
        // capability*, and each role names one. A resource with none names nothing; a name the
        // vocabulary does not know is a **misspelling** here exactly as it is on a board — the
        // difference between a new thing and a typo is that someone named the former.
        if resource.roles.is_empty() {
            problems.push(format!(
                "the resource '{}' names no capability — `\"roles\"` is what the device *is* \
                 (`sensing.temperature`, `timekeeping.rtc`, and both for a part that is more than one), \
                 and a device nobody can reach by requirement is one no unit can use",
                resource.name
            ));
        }
        for role in &resource.roles {
            if !super::capability_vocabulary::is_known_path(role.trim()) {
                problems.push(format!(
                    "the resource '{}' claims the capability '{}', which is not one the vocabulary \
                     knows — a role is a capability path (`sensing.particulate`, `timekeeping.rtc`), \
                     and one nobody named is a typo rather than a new thing",
                    resource.name, role
                ));
            }
        }
        // The driver, if the application drives this part itself: the component whose `id` *is* the
        // resource name, and whose role has to be `driver` because a device is reached through a bus.
        let driver = spec.units.iter().any(|unit| {
            unit.id == resource.name
                && unit.kind == UnitKind::Component
                && unit.role == Some(ComponentRole::Driver)
        });
        // Any unit at all sharing the name — which a `board` resource may not have: the word then means
        // two things, and because a `uses` resolves a unit before a resource, the *unit* is what it
        // would reach, silently shadowing the part.
        let shadowing = spec.units.iter().any(|unit| unit.id == resource.name);
        match resource.via {
            None => problems.push(format!(
                "the resource '{}' does not say how it is reached — `\"via\"` is `board` (a part of the \
                 board), `library` (a driver this project has or writes) or `published` (a managed \
                 dependency), and the choice decides whether a component is designed at all",
                resource.name
            )),
            // The board reaches it, so the word belongs to the part: a unit of the same name would be
            // reached instead of it, and a part the board already drives needs no component of ours.
            Some(ResourceVia::Board) if shadowing => problems.push(format!(
                "the resource '{}' is `via: board` and the spec also has a unit of that name — the word \
                 means the board's part, and since a `uses` resolves a unit before a resource, '{}' \
                 would reach the unit and never the part. Name the unit after what it does — or declare \
                 this resource `library`/`published` if that unit really is its driver",
                resource.name, resource.name
            )),
            // A part this application drives needs the driver that drives it: the component is where
            // the protocol lives, and its id is the name the resource is declared by.
            Some(ResourceVia::Library | ResourceVia::Published) if !driver => problems.push(format!(
                "the resource '{}' is `via: {}` but no driver component of that name is in the spec — \
                 a `library`/`published` resource *is* its driver's id, so that component has to be \
                 designed too",
                resource.name,
                if resource.via == Some(ResourceVia::Published) { "published" } else { "library" }
            )),
            _ => {}
        }
    }

    // Every declared resource has exactly **one owner** — the unit whose `uses` names it, which is the
    // actor that holds it in its state. A resource nobody owns was declared for nothing; a resource two
    // units own is *shared*, which the actor model forbids: a device has one driver and one place its
    // state lives, so every other unit reaches it by messaging that owner, never by using it too. A
    // `library`/`published` resource shares its name with its driver component, so this one check covers
    // a board part (used directly) and an added part (used through its driver) alike.
    for resource in &spec.resources {
        let owners: Vec<&str> = spec
            .units
            .iter()
            .filter(|unit| unit.uses.iter().any(|used| used == &resource.name))
            .map(|unit| unit.id.as_str())
            .collect();
        match owners.len() {
            0 => problems.push(format!(
                "the resource '{}' is declared but no unit uses it — a resource is owned by one actor, \
                 which holds it in its state, so declare only the devices a unit will reach",
                resource.name
            )),
            1 => {}
            _ => problems.push(format!(
                "the resource '{}' is used by {} units ({}) — a resource has one owner, the actor that \
                 holds it in its state; every other unit reaches it by messaging that owner, not by \
                 using it itself",
                resource.name,
                owners.len(),
                owners.join(", ")
            )),
        }
    }

    // 9. A **BLE composition states its wire contract** — the service a phone discovers and the
    //    characteristics it talks to. Kept in its own function because it is a second subject (the
    //    wire) with its own vocabulary, and `validate` is already long enough to lose a reader.
    validate_ble_contract(spec, &mut problems);

    finish(problems)
}

/// A unit kind as it is written in a spec, for a message a person reads.
fn unit_kind_str(kind: UnitKind) -> &'static str {
    match kind {
        UnitKind::Component => "component",
        UnitKind::Actor => "actor",
        UnitKind::Stage => "stage",
    }
}

/// Is `text` a **Bluetooth UUID** — a 16-/32-bit value (`0x181A`, `0x0000181A`) or a 128-bit one
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`)?
///
/// The *structure* is checked here, and deliberately the wire's structure rather than a canonical spelling: a
/// phone matches the bits, so `0x181A` and the 128-bit alias of it are two spellings of one UUID and
/// the design may write either. What is refused is a value no phone can match — a name, a truncated
/// group, a byte in the wrong place.
pub fn is_ble_uuid(text: &str) -> bool {
    let text = text.trim();
    // A short UUID: `0x` and one to eight hex digits, which the host expands into the Bluetooth base.
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return (1..=8).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    // A 128-bit UUID: five groups of 8-4-4-4-12 hex digits.
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8usize, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()))
}
/// Rule 9 of [`validate`]: a BLE composition **states its wire contract**.
///
/// `transport: ble` says the product speaks Bluetooth; it does not say what it advertises, and the
/// UUIDs a phone must match are a product fact that lives in neither the design (unless stated here)
/// nor the `ble` component (which knows the mechanism, not this product's slots). So the service and
/// its characteristics are stated in the composition, and every characteristic names the messages it
/// carries — each one a message the design declares, because a phone handed a structure nobody declared is
/// a structure nobody can encode.
///
/// The three ways it can be wrong are separate sentences, because they are separate repairs: a BLE
/// transport with no contract (state one), a contract on a transport that is not BLE (the block is for
/// something the product does not do), and a contract with a broken field (fix that field).
fn validate_ble_contract(spec: &ApplicationSpec, problems: &mut Vec<String>) {
    let Some(net) = &spec.network else {
        return;
    };
    match (&net.ble, net.transport.as_deref() == Some("ble")) {
        (None, false) => {}
        (None, true) => problems.push(
            "the composition's `network.transport` is `ble` but it states no wire contract — a BLE \
             product *is* a service and the characteristics under it, and without them the UUIDs a \
             phone must match live in no design at all. State `network.ble.service` (a `uuid` and a \
             `name`) and at least one `characteristics` entry (`name`, `uuid`, `direction`, \
             `messages`), or drop the transport"
                .into(),
        ),
        (Some(_), false) => problems.push(format!(
            "the composition states a `ble` wire contract but its `network.transport` is `{}` — the \
             service and its characteristics are what a **BLE** composition advertises, so either the \
             transport is `ble` or the block is a contract for something the product does not do",
            net.transport.as_deref().unwrap_or("unstated")
        )),
        (Some(ble), true) => validate_ble_facet(spec, ble, problems),
    }
}

/// The inside of rule 9: the **service**, then each **characteristic** under it.
fn validate_ble_facet(spec: &ApplicationSpec, ble: &BleFacet, problems: &mut Vec<String>) {
    match &ble.service {
        None => problems.push(
            "the composition's `ble` contract states no `service` — every characteristic lives under \
             one GATT service, and its `uuid` is what a phone filters discovery by"
                .into(),
        ),
        Some(service) => {
            if service.uuid.trim().is_empty() {
                problems.push(
                    "the `ble.service` states no `uuid` — it is the one value a phone filters the \
                     discovery by, so the product cannot be found without it"
                        .into(),
                );
            } else if !is_ble_uuid(&service.uuid) {
                problems.push(format!(
                    "the `ble.service` uuid '{}' is not a Bluetooth UUID — a UUID is a 16-/32-bit \
                     value (`0x181A`) or a 128-bit one (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`), \
                     and anything else is a value no phone matches",
                    service.uuid
                ));
            }
            if service.name.trim().is_empty() {
                problems.push(
                    "the `ble.service` states no `name` — the name is what a reviewer reads the \
                     contract by (`sen66-remote`), and a contract with no word for its service is \
                     one nobody can review"
                        .into(),
                );
            }
        }
    }
    if ble.characteristics.is_empty() {
        problems.push(
            "the `ble` contract states no `characteristics` — a service with nothing under it is a \
             service no phone can do anything with; name the slots the product publishes and accepts"
                .into(),
        );
    }
    // The messages a characteristic may carry are the ones the design declares — the same set check
    // 6 already holds every declaration to.
    let declared: BTreeSet<String> = spec
        .messages
        .iter()
        .map(|decl| message_type_name(&decl.id))
        .filter(|name| !name.is_empty())
        .collect();
    let mut seen_names: BTreeSet<&str> = BTreeSet::new();
    let mut seen_uuids: BTreeSet<String> = BTreeSet::new();
    for ch in &ble.characteristics {
        let name = ch.name.trim();
        if name.is_empty() {
            problems.push(
                "a `ble` characteristic states no `name` — the name is what the design, the fill and \
                 the phone's own client all refer to the slot by"
                    .into(),
            );
        } else if !seen_names.insert(name) {
            problems.push(format!(
                "the `ble` characteristic '{}' is named twice — a name is how the contract and the \
                 fill refer to a slot, so two slots cannot share one",
                name
            ));
        }
        if ch.uuid.trim().is_empty() {
            problems.push(format!(
                "the `ble` characteristic '{}' states no `uuid` — a phone addresses a characteristic \
                 by its UUID, so a slot without one is unreachable",
                name
            ));
        } else if !is_ble_uuid(&ch.uuid) {
            problems.push(format!(
                "the `ble` characteristic '{}' has the uuid '{}', which is not a Bluetooth UUID — a \
                 UUID is a 16-/32-bit value (`0x181A`) or a 128-bit one \
                 (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`)",
                name, ch.uuid
            ));
        } else if !seen_uuids.insert(ch.uuid.trim().to_ascii_lowercase()) {
            problems.push(format!(
                "two `ble` characteristics share the uuid '{}' — a phone addresses one slot by it, \
                 so two slots under one UUID are one slot it cannot tell apart",
                ch.uuid.trim()
            ));
        }
        if ch.direction.is_none() {
            problems.push(format!(
                "the `ble` characteristic '{}' does not say which way its messages flow — \
                 `direction` is `write`/`read` (phone → device) or `notify`/`indicate` (device → \
                 phone), and a slot that does not say is one the fill has to guess at",
                name
            ));
        }
        if ch.messages.is_empty() {
            problems.push(format!(
                "the `ble` characteristic '{}' carries no messages — a characteristic is a wire slot \
                 for something the product sends or accepts, so name the messages it carries \
                 (`messages: [sample]`)",
                name
            ));
        }
        for message in &ch.messages {
            let normalised = message_type_name(message);
            if normalised.is_empty() {
                problems.push(format!(
                    "the `ble` characteristic '{}' names a message '{}' that is not a name — a \
                     message is named by the id the design declares it with (`sample`, \
                     `start_sensing`)",
                    name, message
                ));
            } else if !declared.contains(&normalised) {
                problems.push(format!(
                    "the `ble` characteristic '{}' names the message '{}', which the design does not \
                     declare — add it to `messages:` (a type or a set) or fix the name; a phone can \
                     only be handed a structure the design states",
                    name, message
                ));
            }
        }
    }
}

fn finish(problems: Vec<String>) -> Result<(), Vec<String>> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// `from -> to`, both non-empty.
///
/// `pub` for the same reason [`find_cycle`] is: the scaffold asks the same question of the same
/// edges — it walks them to decide which actors can be handed a ref and which have to resolve a peer by
/// name — and an edge it read differently from `validate` would be a constructor `main/` could not call.
pub fn parse_edge(edge: &str) -> Option<(&str, &str)> {
    let (from, to) = edge.split_once("->")?;
    let (from, to) = (from.trim(), to.trim());
    if from.is_empty() || to.is_empty() {
        None
    } else {
        Some((from, to))
    }
}

/// A cycle in the wiring, as the path that closes it — `None` when the graph is a DAG.
///
/// Depth-first with an on-stack set, which is all a graph this size needs: the point is to catch the
/// mistake, and the *path* is what makes the refusal readable.
///
/// `pub` because the two frameworks read a cycle differently: `validate` **refuses** one for
/// `ramen`, and the fill prompt **names** one for `actors` — where a cycle is legal and is exactly what
/// the name registry resolves (`idf_projects::composition_block`).
pub fn find_cycle(spec: &ApplicationSpec) -> Option<Vec<String>> {
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in &spec.wiring {
        if let Some((from, to)) = parse_edge(edge) {
            edges.entry(from).or_default().push(to);
        }
    }
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for unit in &spec.units {
        let mut path: Vec<&str> = Vec::new();
        let mut on_stack: BTreeSet<&str> = BTreeSet::new();
        if let Some(cycle) = walk(&unit.id, &edges, &mut done, &mut path, &mut on_stack) {
            return Some(cycle.into_iter().map(str::to_string).collect());
        }
    }
    None
}

fn walk<'a>(
    node: &'a str,
    edges: &BTreeMap<&'a str, Vec<&'a str>>,
    done: &mut BTreeSet<&'a str>,
    path: &mut Vec<&'a str>,
    on_stack: &mut BTreeSet<&'a str>,
) -> Option<Vec<&'a str>> {
    if on_stack.contains(node) {
        let start = path.iter().position(|n| *n == node).unwrap_or(0);
        let mut cycle = path[start..].to_vec();
        cycle.push(node);
        return Some(cycle);
    }
    if done.contains(node) {
        return None;
    }
    on_stack.insert(node);
    path.push(node);
    for next in edges.get(node).into_iter().flatten() {
        if let Some(cycle) = walk(next, edges, done, path, on_stack) {
            return Some(cycle);
        }
    }
    path.pop();
    on_stack.remove(node);
    done.insert(node);
    None
}

/// The framework rule, as the **brief request** states it.
///
/// `Some(chosen)` is the pinned case (the caller already decided); `None` is the derived one — which is
/// what the brief asks for, because the person confirms the choice at the board step. A composition
/// states its framework outright, so this rule is only ever spoken to the brief.
pub fn framework_rule(framework: Option<ApplicationFramework>) -> String {
    match framework {
        Some(chosen) => format!(
            "The framework is **{}** — the user chose it, so it is not yours to reconsider. Design \
             the composition for it.",
            chosen.as_str()
        ),
        None => "**Choose the framework** and justify it in one line. The rule:\n\
                 \n\
                 * **human timescale, interactive, command/event-driven -> `actors`** — a touch screen, a\n\
                 menu, a reading that updates once a second, a device reacting to commands and timers\n\
                 while holding state;\n\
                 * **machine timescale, high-rate data flowing through stages -> `ramen`** — video\n\
                 frames, kHz samples, an inference pipeline, where a value is *moved and transformed*\n\
                 rather than *waited on*.\n\
                 \n\
                 A *stream* is a component's job either way (a status channel and a sensor bus are both\n\
                 drivers): what decides the framework is whether the application **reacts** to the data\n\
                 or **pumps** it through stages."
            .to_string(),
    }
}

/// How many times a leg will ask the model before giving up.
///
/// Three, like the AppSpec requirements pass: enough for a model to fix a real mistake it made (a
/// forgotten field, a wiring edge that names nothing), and few enough that a model which *cannot*
/// produce an answer is reported rather than asked forever. Shared by the brief leg and the AppSpec
/// requirements pass so the two cannot drift.
pub const MAX_DESIGN_ATTEMPTS: usize = 3;

/// The repair turn: the same request, the answer that came back, and what is wrong with it.
///
/// Deliberately a whole new message rather than a conversation: the brief keeps no chat state,
/// so a prompt that carries the answer it is asking to fix is self-contained — which is what makes it
/// reproducible, testable, and independent of whatever the LLM service remembers.
pub fn repair_request(request: &str, previous: &str, problems: &[String]) -> String {
    let problems = problems
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{request}\n\n---\n\nYour previous answer was rejected by the checks. Fix it and return the \
         corrected JSON object, and nothing else.\n\n## What you answered\n\n{previous}\n\n## What is \
         wrong with it\n\n{problems}\n"
    )
}

/// The **six points** every description is read against — the fixed structure of a brief's `points`.
///
/// One entry per point: the `id` a `points` entry carries, and the question the request asks about it.
/// Named here, rendered into [`brief_request`] and checked by [`validate_brief`], so the six questions
/// the model is asked, the six entries a brief carries and the six rows a person sees are the same six —
/// the prompt, the check and the screen cannot drift apart.
///
/// It replaces the old `BRIEF_GAP_CEILING`, and the difference is the whole change. That constant capped
/// a **count** — how many questions a brief may ask — and a cap leaves the count the model's judgement
/// about how much a description left open, which live runs measured at 0, 1, 3, 6 and 10 questions for
/// one unchanged text. Six points remove the judgement instead of bounding it: every description is read
/// against all six, so what is *open* is no longer a number the model picks — it is which of the six
/// `decided` cells are filled.
pub const BRIEF_POINTS: [BriefPointSpec; 6] = [
    BriefPointSpec {
        id: "purpose",
        question: "what it does, in a paragraph",
    },
    BriefPointSpec {
        id: "senses",
        question: "what it **senses** (sensors, buttons, network, time — and roughly how fast)",
    },
    BriefPointSpec {
        id: "acts_on",
        question: "what it **acts on** (display, audio, motor, actuator, network)",
    },
    BriefPointSpec {
        id: "reacts_to",
        question: "what it **reacts to over time** (periodic? on-command? on-threshold? on-event?)",
    },
    BriefPointSpec {
        id: "timing",
        question:
            "**timing** — what is parallel, what is a human-rate UI, what is a machine-rate stream",
    },
    BriefPointSpec {
        id: "missing",
        question:
            "what happens **when something is missing** (a sensor absent, WiFi down, battery low)",
    },
];

/// One of [`BRIEF_POINTS`]: the `id` a `points` entry carries, and the question the request asks about
/// it. A struct rather than two parallel arrays, so an id and its question are read — and edited —
/// together.
pub struct BriefPointSpec {
    pub id: &'static str,
    pub question: &'static str,
}

/// Whether `id` is one of the six points — the check that makes an invented id (`purpose2`) a
/// misspelling to correct rather than an eighth point.
pub fn is_known_point(id: &str) -> bool {
    BRIEF_POINTS.iter().any(|point| point.id == id)
}

/// The **ceiling on `forks`**: the genuine either/or decisions a brief may hand back unanswered.
///
/// The successor to `BRIEF_GAP_CEILING`, and small on purpose. A fork is the one place a question
/// survives in a brief, and it survives only where the answer would change which capability or unit the
/// application is given **and** the description cannot settle it — so a brief handing back five has not
/// read the text, it has interviewed the person. Two is enough for the forks that are real (log to an SD
/// card or stream it over WiFi) and tight enough that the model must *decide* the rest and show the
/// decision in `decided`, which is a reading a person can correct by picking rather than by rewriting.
pub const BRIEF_FORK_CEILING: usize = 2;

/// The **design brief** — what a description says the application has to do, before a board is chosen
/// or any of it is decomposed.
///
/// This is the first step of the description-first flow, and it stops deliberately short of the
/// [application spec](ApplicationSpec). It reads a description into six things and no more:
///
/// * a `summary` — the application in a paragraph, for the person to confirm;
/// * a `framework` — derived from the description, and
///   confirmed by the person when they choose a board;
/// * `requires` — the **capabilities** the application needs, as paths the vocabulary knows
///   (`sensing.temperature`, `media.display`). Board-agnostic on purpose: this is what the application
///   has to do, never what a particular board happens to carry, which is the board step's question;
/// * `suggests` — the units the description implies, as bare names for the actor step to start from,
///   naming what it senses **and** what it acts on (a display and a touch screen are units);
/// * `points` — the description read against **each of the six questions** ([`BRIEF_POINTS`]): what the
///   description **said** about the point, and what was **decided** where it said nothing;
/// * `contracts` — the **structure of a message** the brief decided: its name and the fields that cross the
///   edge ([`BriefContract`]), stated in the same schema a `messages:` declaration uses so the compose
///   leg can carry it rather than ask for it again;
///
/// It also carries `forks`: the rare either/or decision the description cannot settle *and* the brief
/// will not settle alone, because the answer changes which capabilities or units the application is
/// given. A fork is a pick between named alternatives ([`BriefFork`]) that carry what they add, never an
/// open question — **the model drafts and the person edits, so the brief never asks the person to
/// enumerate what is missing.**
///
/// What the brief never does is name a board, a resource, a driver, a wiring edge or a *unit's* kind.
/// Those are steps two and three's to decide, and a brief that guessed them would be a decomposition
/// nobody asked for — the exact collision the brief exists to avoid. `contracts` is the one exception,
/// and it is not one in spirit: a message's **structure** is a decision the brief already made in prose
/// ("the structure of a message" is named among the proposals its prompt asks for), and stating it
/// structurally is what stops the fill from making the same decision a third time from memory. A
/// contract names no mailbox, no edge and no unit — it says what one message *is*, never who sends it.
///
/// The brief is a **guide, not a gate**. Its `requires` produces badges, a board-fit readout and soft
/// warnings; a capability nothing in the composition covers is reported, not refused, because the
/// person is mid-design and the rule the core enforces is the *spec's*, not the brief's. What is checked
/// here is what a later stage cannot recover from: each `requires` path is a capability the vocabulary
/// knows, and each contract is a message **name** with **field names** — an unknown path or a field that
/// is not an identifier is a misspelling rather than a new thing, exactly as a device's `roles` and a
/// resource's `roles` are checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignBrief {
    /// The application in a paragraph, in the model's words, for the person to confirm.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// The framework the description points at. Derived rather than pinned — the person confirms it at
    /// the board step, which is where it stops being a suggestion. `None` when the description is too
    /// thin to tell, which is an answer rather than a gap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<ApplicationFramework>,
    /// The **capabilities** the application needs, as paths the vocabulary knows. Board-agnostic:
    /// `sensing.particulate` is what the application must do, not a claim that any board carries it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// The **units** the description implies, as advisory lower_snake names (`sampler`,
    /// `air_quality`). **One per thing the application senses and one per thing it acts on** — a display
    /// (`view`) and a touch screen (`touch`) are units, not one — because a suggestion that named only
    /// the sensing side would leave half the application undesigned. Names only — no kind, no message,
    /// no wiring — because the composition is not designed yet and a suggestion is not a decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggests: Vec<String>,
    /// The description **read against each of the six points** ([`BRIEF_POINTS`]), one entry per point,
    /// each naming the point it answers. This is what replaced `gaps`.
    ///
    /// A `gaps` entry was a question the person had to answer by rewriting their description — coding in
    /// English — which is both the slowest way to answer a question and the only one the old brief
    /// offered. A reading is the inverse: the model answers the point, names the sentence it
    /// answered from in `said`, and where it had to supply the answer itself it says what it supplied in
    /// `decided`. Nothing here is a count, so nothing here can be counted differently twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<BriefPointRead>,
    /// The **message contracts** the brief decided: the structure of a message, stated as the fields that
    /// cross the edge ([`BriefContract`]).
    ///
    /// This is the one **structure** a brief holds, and it is here because the alternative is worse. The
    /// structure of a message is decided at brief time, in the `decided` prose of the `senses` and `acts_on`
    /// points; the decomposition keeps only its *name*; and the fill then re-decides the structure by hand
    /// inside the stub the scaffold wrote. Three statements of one decision, two of them from memory.
    /// A contract states it once, in the same schema a declaration uses, so the compose leg can carry it
    /// into `messages:` instead of asking for it again (`docs/composition-stages.md`).
    ///
    /// It is **not** a decomposition: a contract names no unit, no resource, no board and no edge, and
    /// says nothing about how many messages an inbox takes — a *set* is the decomposition's question. A
    /// contract for a message the composition never uses is not carried at all (see
    /// `promote_contracts`), because a declaration nothing names is refused by [`validate`].
    ///
    /// Empty is the ordinary answer: a brief that decided no message's structure leaves the type to the
    /// fill, exactly as one that decided nothing else leaves its point to the person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<BriefContract>,
    /// The decisions the description cannot settle and the brief will not settle alone — **at most
    /// [`BRIEF_FORK_CEILING`]**, each a pick between named alternatives that carry the `requires` and
    /// `suggests` they would add.
    ///
    /// Empty is the ordinary answer. A fork exists only where a guess would change what the application
    /// *needs* (log to an SD card or stream it over WiFi), where the person's answer is one click and the
    /// model's guess would be a capability they did not ask for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forks: Vec<BriefFork>,
}

/// One point of a brief's reading: **what the description said** about it, and **what was decided** where
/// it said nothing.
///
/// This is a brief's `points` entry and the replacement for a `gaps` line. It is deliberately two cells
/// rather than one: `said` is the model's *reading* of the person's words — the part a person can check
/// against their own text — and `decided` is the model's *draft*, the answer it supplied so that the
/// design could carry on. A brief full of `said` and empty `decided` is a description that said
/// everything; a brief of empty `said` and full `decided` is a thin description the model carried by
/// guessing, and both read the same way on screen because both are prose attached to the point they
/// answer rather than a number attached to the whole.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefPointRead {
    /// Which of [`BRIEF_POINTS`] this is — one of the six ids, spelled exactly. Checked against the
    /// constant, so an invented id is a misspelling to correct rather than an eighth point.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub point: String,
    /// What the description says about the point, in the model's words. Empty when it says nothing —
    /// which is visible on screen as a blank reading and is the honest answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub said: String,
    /// What was **decided** for the point where the description says nothing: the answer the model
    /// supplied, including the proposals a brief was already allowed to make (a screen's look, a
    /// message's structure). Empty exactly when the description answered the point.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decided: String,
}

/// One **message contract** a brief decides: the structure of a message, as the fields that cross the edge.
///
/// The fields are [`MessageField`]s rather than a parallel type, and that is the whole point: the brief
/// and the composition state a field **identically** — `name`, an optional `type` carried verbatim, an
/// optional `description` — so carrying a contract into `messages:` is a move rather than a translation,
/// and the two cannot drift into two spellings of one field.
///
/// A contract is a **type**, never a set: `message` is the id an actor's `message` refers to it by, and
/// `fields` are the members of the `struct` the fill writes. A set is *how many* messages an inbox takes,
/// which is the decomposition's question; the brief decides what one message **is**.
///
/// Checked by [`validate_brief`] for the one thing a later stage cannot recover: `message` is a name (the
/// same rule a declaration's `id` is held to), each field's `name` is a bare identifier, and each is
/// stated once. The `type` is a hint here exactly as it is there — a schema that policed C++ types would
/// invent a type system rather than carry a decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefContract {
    /// The message this contract is about — the id an actor's `message` names it by, and the name of the
    /// C++ type the fill writes (`Reading`, `Gesture`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// One line a reviewer reads: what this message carries, and what an actor does with it. It leads the
    /// generated type's doc comment, exactly as a declaration's `description` does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The fields the message carries, in the order they cross the edge — each a name, a type, and the
    /// line a person reads above the member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<MessageField>,
}

/// A decision the brief could not settle from the description **and** could not settle alone: the answer
/// would change which capabilities or units the application is given.
///
/// This is the only question left in a brief, and it is a *pick* rather than a prompt. Each choice
/// carries the `requires` and `suggests` it would add, so answering a fork is choosing the capabilities —
/// the person edits the structure, and no wording reaches the model that could read three gaps where
/// they meant one.
///
/// Capped by [`BRIEF_FORK_CEILING`] and checked by [`validate_brief`]: a fork needs a known point, a
/// question, at least two choices, and choices that actually differ in what they bring.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefFork {
    /// Which of [`BRIEF_POINTS`] the decision belongs to — one of the six ids.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub point: String,
    /// The decision as the **choice** it is ("log to a card, or stream it over WiFi?"), because a fork
    /// the person cannot answer by picking is not a fork but a question in disguise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub question: String,
    /// The named alternatives — at least two, and at least two of them differing in `requires` or
    /// `suggests`, because a choice whose answers bring the same thing decides nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<BriefChoice>,
}

/// One answer to a [`BriefFork`]: a short name for the alternative and **what it would add** — the
/// capability paths and unit names true of this answer and not of the others.
///
/// The paths are what make a fork answerable in one click instead of in prose, so they are checked
/// against the vocabulary exactly as a brief's own `requires` are: a path nobody knows is a misspelling
/// here too.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefChoice {
    /// The alternative, in a word or three, for a button.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// The **capabilities** this answer needs, as paths the vocabulary knows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// The **units** this answer implies, as advisory lower_snake names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggests: Vec<String>,
}

/// The **brief request**: what the model is asked to read out of a description, before a board exists.
///
/// No board and no library are named, and that is the point: the brief is about what the application
/// *has to do*, and a brief written against a board would smuggle the board step's decision onto the
/// first screen. The six questions are in the prompt for the same reason they are in the design
/// request — a thin description should be reported as thin, question by question, rather than filled
/// with an invented device, address or protocol.
///
/// It also **reads the description against the six points** ([`BRIEF_POINTS`]) and tells the model what
/// to do with each: answer it, showing both the sentence it answered from and the decision it supplied
/// where there is none. That is the change from the brief that asked — a *reporting* brief handed the
/// person a variable number of questions, and live runs measured one unchanged description at 0, 1, 3, 6
/// and 10 of them, because "how much did this leave open" is a judgement and not a fact a request can pin
/// down. Six fixed points take the judgement out: the model reads all six every time, and what is open
/// falls out of which `decided` cells it filled rather than out of how many questions it thought of.
///
/// `forks` is the one place a question survives, and it is stated as a **ceiling the model can count** —
/// [`BRIEF_FORK_CEILING`], and only for a decision that would change what the application is given — so
/// the prompt, [`validate_brief`]'s check and the person's screen all read from the same constant.
///
/// It also asks for **`contracts`**: the structure of a message the brief decided, in the same field schema a
/// `messages:` declaration uses ([`BriefContract`]). That is the one structure a brief holds, and it is
/// asked for beside the `decided` cell it belongs to — the structure was already being decided in prose
/// there, so the request only says where it goes.
pub fn brief_request(description: &str) -> String {
    format!(
        r#"You are reading the **description** of an ESP-IDF application, before a board is chosen
and before any decomposition is designed. The output is a JSON **design brief** that a person reviews
and the board and actor steps are built from.

## What the application has to do

{description}

**Read it against these six points and answer every one — a brief is a reading, not an interview:**

{points}

Each of the six gets one entry in `points`, and each entry has two cells:

* `said` — **what the description says about the point**, in your words. `""` when it says nothing about
  it;
* `decided` — **what you decided for the point** where the description left it open. Decide it yourself:
  the rest of the design is built on this reading, so a decision you can defend is worth more to the
  person than a question they have to answer. Your own proposals belong here too — the look of a screen,
  the structure of a message, the numbers a display shows — so the person reviews a concrete decision rather
  than being asked for one. `decided` is `""` exactly when the description answered the point. When the
  thing you decided is **what a message carries**, state it in `contracts` as well: that structure is the one
  part of a reading that otherwise gets re-decided in code.

**Never hand the person a question to answer in their own words.** A question here means they edit their
description, you read it again, and the answer may differ the next time — the slowest loop there is, and
the one that made this brief ask 0, then 1, then 6 things about the same text. You draft; they edit your
draft. So **decide the point**, and let the person see the decision and correct it if it is wrong.

`forks` is the one exception, and it is a **pick, not a question**: use it only where a decision would
change which capabilities or units the application is given (log to an SD card, or stream it over WiFi)
and the description does not settle it. Each fork has a `question` and at least two named `choices`, and
each choice carries the `requires` and `suggests` it would add — so answering it is choosing the
capabilities in one click. **At most {fork_ceiling}.** If you cannot name the alternatives it is not a
fork: decide it and put the decision in `decided`. Two questions about one point are one fork, and a
point the description already answers is never a fork at all.

A **fork is a requirement decision, never a hardware one.** A hardware fact is never something to ask
for: never ask the person for an I²C address, a pin number, a bus or a protocol — not in `forks`, and
not in `decided` either. A device is **named rather than addressed**: how it is wired and at what
address is resolved from the board and the device-facts store at the board and resource steps, so an
address is a **hardware fact** this step cannot act on. Where the description leaves a hardware fact
open, decide it the way you decide everything else — pick the obvious answer and say so in `decided`.

A **fork is a decision about behaviour, never about appearance.** The one thing you decide *for* the
person about a display is its **function** — how many screens, what each must **show** (which readings or
values) — and what the user can **do** and what it causes; decide those and put them in `decided` or
`summary`. How the UI *looks* is **yours to propose**, never a question for the person: an icon, a
colour, a font, a spacing, a layout, an animation — "how it looks" — belongs in your own words, so the
person reviews a concrete look instead of answering for one. Appearance is **never a fork**, and it is not
a `decided` the person has to supply either — propose it.

## The framework

{framework_rule}

## The capability vocabulary

A `requires` path must be one of these, spelled exactly as written — never a paraphrase, and never a
name that is not on the list (an SD card is `storage.sd`, a real-time clock is `timekeeping.rtc`):

{vocabulary}

## The brief

```json
{{
  "summary": "what this application does, in one paragraph",
  "framework": "actors" | "ramen",
  "requires": ["sensing.temperature", "media.display"],
  "suggests": ["sampler", "air_quality", "view", "touch"],
  "points": [
    {{ "point": "purpose",   "said": "what the description says about it", "decided": "what you decided where it says nothing, or empty" }},
    {{ "point": "senses",    "said": "…", "decided": "…" }},
    {{ "point": "acts_on",   "said": "…", "decided": "…" }},
    {{ "point": "reacts_to", "said": "…", "decided": "…" }},
    {{ "point": "timing",    "said": "…", "decided": "…" }},
    {{ "point": "missing",   "said": "…", "decided": "…" }}
  ],
  "contracts": [
    {{ "message": "Reading", "description": "what this message carries, in one line",
       "fields": [
         {{ "name": "pm_2_5", "type": "uint16", "description": "what the field carries" }},
         {{ "name": "pm_10",  "type": "uint16", "description": "…" }}
       ] }}
  ],
  "forks": [
    {{ "point": "acts_on",
       "question": "the decision you cannot settle, phrased as the choice it is",
       "choices": [
         {{ "label": "a short name for one answer", "requires": ["capability.path"], "suggests": ["unit"] }},
         {{ "label": "the other answer", "requires": ["other.path"], "suggests": ["other_unit"] }}
       ] }}
  ]
}}
```

* `summary` — the application in a paragraph, in your words, for the person to confirm;
* `framework` — the choice from the rule above, derived from the description; the person confirms or
  overrides it when they choose a board;
* `requires` — the **capabilities** the application needs, as paths chosen **exactly** from the
  vocabulary below. Board-agnostic: what the application has to do, never what any particular board
  carries — which board satisfies it is the next step's question;
* `suggests` — the **units** the description implies, as plain lower_snake names (`sampler`,
  `air_quality`), for the actor step to start from. Suggest **one name for each thing the application
  senses and each thing it acts on**: a display is a unit (`view`), a touch screen is a unit (`touch`),
  a speaker is a unit (`audio`) — naming only what it senses leaves half the application undesigned.
  Names only: no kind, no message and no wiring, because the composition is not designed yet;
* `points` — **one entry for each of the six points above, and all six of them**, each
  `{{ "point": "<id>", "said": "…", "decided": "…" }}`. The ids are `purpose`, `senses`, `acts_on`,
  `reacts_to`, `timing` and `missing`, each **exactly once**. `said` is what the description says about
  the point — empty when it says nothing, which is the honest answer and not a failure. `decided` is
  what you decided where it says nothing, empty when the description answered it. A point whose `said`
  is empty is a point the description left open, and the decision you put in `decided` is what carries
  the design forward;
* `contracts` — the **structure of a message** you decided, each `{{ "message": "<a message name>", … }}`. The
  fields are what cross the edge: `{{ "name": "pm_2_5", "type": "uint16", "description": "…" }}`. The
  `type` is a **hint** carried verbatim into the code (`uint16`, `float`, `enum(tap, long_press)`), so
  write the type the thing at the other end really speaks; `name` is a bare identifier and the one part
  checked. A contract is a **type, never a mailbox**: it names no unit, no edge and no board, and says
  nothing about how many messages an inbox takes. State one only where a `decided` cell decided what a
  message *carries* — that decision is otherwise made again, by hand, in the fill. Empty is the ordinary
  answer;
* `forks` — **at most {fork_ceiling}**, and only for a decision that would change which capabilities or
  units the application is given. Each is `{{ "point": "<id>", "question": "…", "choices": [ … ] }}` with
  **at least two choices**, each `{{ "label": "…", "requires": […], "suggests": […] }}`, and at least two
  of the choices must differ in what they bring — a choice whose answers add the same thing decides
  nothing. Every `requires` path inside a choice is checked against the vocabulary exactly as the brief's
  own are, so a path a choice names must be on the list too.

Nothing in a brief is a question the person answers in prose: a **fork is a decision about behaviour**
(points 1–6), and where behaviour is unclear you **decide** it. A **hardware fact** is never a fork,
because **a device is named rather than addressed** — an address, a pin, a bus or a protocol is resolved
from the board and the device-facts store later, not asked here. And an **appearance** fact — an icon, a
colour, a font, a layout — is never a fork either: the look is yours to propose, not the person's to
specify.

Do **not** name a board, a resource, a driver component or a wiring edge: none of those is decided here.

Respond with **only the JSON object**, and nothing else."#,
        fork_ceiling = BRIEF_FORK_CEILING,
        description = description.trim(),
        points = brief_points_for_prompt(),
        framework_rule = framework_rule(None),
        vocabulary = vocabulary_for_prompt(),
    )
}

/// The six points rendered for the brief prompt: the numbered list a description is read against, built
/// from [`BRIEF_POINTS`] so the questions the model is asked and the ids its `points` must carry are the
/// same six. Each line leads with the **id**, because the id is what an answer is keyed by — the one on
/// the screen, the one [`validate_brief`] checks, and the one a person's edit is recorded against.
fn brief_points_for_prompt() -> String {
    BRIEF_POINTS
        .iter()
        .enumerate()
        .map(|(index, point)| format!("{}. `{}` — {}", index + 1, point.id, point.question))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The capability vocabulary, rendered for the brief prompt: every known path grouped by its
/// category, so the model picks an exact name (`storage.sd`, `timekeeping.rtc`) instead of
/// paraphrasing one (`storage.sdcard`, `time.rtc`).
pub fn vocabulary_for_prompt() -> String {
    super::capability_vocabulary::categorized_paths()
        .into_iter()
        .map(|(category, paths)| format!("- {category}: {}", paths.join(", ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read a brief out of the model's answer — the same fence-forgiving JSON reader the spec uses, for the
/// same reason: a fence is a formatting habit rather than a different answer.
pub fn parse_brief(text: &str) -> Result<DesignBrief, String> {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|rest| rest.trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    serde_json::from_str(body).map_err(|e| {
        format!(
            "the design brief did not parse: {e}. It is JSON of the form {{summary, framework, \
             requires, suggests, points, contracts, forks}} — see the brief request for the exact \
             fields."
        )
    })
}

/// The rules a brief is held to: every `requires` path — the brief's own and the ones its forks offer —
/// is a capability the **vocabulary** knows; every `points` entry names one of the six points
/// ([`BRIEF_POINTS`]) and names it once; every `contracts` entry names a message and gives it fields that
/// are field names, each stated once; and `forks` keeps to its ceiling ([`BRIEF_FORK_CEILING`]) with
/// choices that actually differ.
///
/// Returns every problem rather than the first, exactly as [`validate`] does, so a repair round can fix
/// as much as it can in one turn. The rest of a brief is prose — a `summary`, a `said`, a `decided`, a
/// name — and **prose is not checked**: the brief guides a person, it does not gate them. A contract is
/// the exception because it is not prose: it becomes a `struct` in the generated code, so its names are
/// the compiler's to read and are checked here, where the model can still be told.
///
/// What *is* checked is what a person **cannot see from the screen**. A misspelled capability reads as a
/// capability. An entry pointing at `purpose2` reads as a reading that simply never appeared beside the
/// point it belongs to. Two entries for `timing` read as one point with two answers and no way to tell
/// which the design used. A fork offering the same capabilities twice reads as a choice where there is
/// none. Each is a mistake to correct rather than a reading to show.
///
/// What is deliberately **not** checked is a point the model left out. Under the old `gaps` a missing
/// question was invisible — the count moved and nothing on screen said which reading was short — which is
/// why the count itself had to be checked. A missing point is now a **blank row among six labelled
/// ones**: the label is on the screen, the reading is not, and the person sees exactly which question
/// went unread. A check a person can perform by looking is not the code's to perform, and failing a brief
/// over a visible gap would turn a reading into a dead step.
pub fn validate_brief(brief: &DesignBrief) -> Result<(), Vec<String>> {
    let mut problems: Vec<String> = Vec::new();

    // The brief's own capabilities and the ones its forks offer: the same check, because an unknown path
    // is a misspelling wherever it is written.
    for path in brief.requires.iter().chain(
        brief
            .forks
            .iter()
            .flat_map(|fork| &fork.choices)
            .flat_map(|choice| &choice.requires),
    ) {
        if !super::capability_vocabulary::is_known_path(path) {
            problems.push(format!(
                "'{path}' is not a capability the vocabulary knows — a `requires` entry is a \
                 capability path like `sensing.particulate` or `media.display`, and a name nobody \
                 named is a misspelling rather than a new capability"
            ));
        }
    }

    // **The six points, once each.** An id nobody knows is a seventh point no row on screen can show,
    // and a repeated id is two readings of one point with nothing to say which the design used.
    let mut seen: Vec<&str> = Vec::new();
    for read in &brief.points {
        if !is_known_point(&read.point) {
            problems.push(format!(
                "`points` names '{}', which is not one of the six points — the ids are {}",
                read.point,
                point_ids()
            ));
        } else if seen.contains(&read.point.as_str()) {
            problems.push(format!(
                "`points` reads '{}' twice — the six points are one entry each, and two entries about \
                 one point are one point asked twice",
                read.point
            ));
        } else {
            seen.push(&read.point);
        }
        // A listed point with nothing in either cell is a point claimed and not read: the row would be
        // blank under a label that promises a reading.
        if read.said.trim().is_empty() && read.decided.trim().is_empty() {
            problems.push(format!(
                "`points` lists '{}' with nothing in `said` or `decided` — a point is read by saying \
                 what the description says about it (`said`) or by deciding it (`decided`), and an \
                 entry with neither has read nothing",
                read.point
            ));
        }
    }

    // **The message contracts.** A contract is the one *structure* a brief holds, so it is the one part of
    // a brief a later stage must not have to re-decide — which means it has to be legible to that stage:
    // a message **name**, and fields that are field names, because those fields become the members of the
    // `struct` the fill writes (`validate`'s own rule, applied one stage earlier so the model is told in
    // the turn that wrote it rather than in the compose turn that carries it).
    let mut contracted: BTreeSet<String> = BTreeSet::new();
    for (index, contract) in brief.contracts.iter().enumerate() {
        let position = index + 1;
        let message = message_type_name(contract.message.trim());
        if message.is_empty() {
            problems.push(format!(
                "contract {position} names no message — a contract is `{{ \"message\": \"Reading\", \
                 \"fields\": [ … ] }}`, and the message is the id an actor's `message` refers to it by \
                 (`Reading`, `reading`)"
            ));
            continue;
        }
        if !contracted.insert(message.clone()) {
            problems.push(format!(
                "contract {position} states the message '{}' twice — a message has one structure, and two \
                 contracts for one message are two answers with nothing to say which the design used",
                contract.message
            ));
        }
        // A contract with no fields decides no *structure* — a name with nothing under it is a **declared
        // stub**, which is what the decomposition already states by naming the message at all. Refused
        // rather than carried, because an empty declaration in the brief reads as a decision that was
        // made and would arrive in `messages:` looking like one.
        if contract.fields.is_empty() {
            problems.push(format!(
                "contract {position} ('{}') states no `fields` — a contract is the *structure* of a message, \
                 and a message whose structure is not decided is a name the decomposition states on its own",
                contract.message
            ));
        }
        let mut members: BTreeSet<String> = BTreeSet::new();
        for field in &contract.fields {
            let name = field.name.trim();
            if !is_field_name(name) {
                problems.push(format!(
                    "contract {position} ('{}') has a field '{}' that is not a name — a field is a member \
                     of the generated `struct`, so it is a bare identifier (`pm_2_5`)",
                    contract.message, field.name
                ));
                continue;
            }
            if !members.insert(name.to_string()) {
                problems.push(format!(
                    "contract {position} ('{}') states the field '{}' twice — `fields` is a list of \
                     distinct members, and two that mean one name are one field written twice",
                    contract.message, field.name
                ));
            }
        }
    }

    // **The forks.** The ceiling is stated in the request from this same constant, and the rest is what
    // makes a fork answerable in one click: two alternatives that bring different things.
    if brief.forks.len() > BRIEF_FORK_CEILING {
        problems.push(format!(
            "`forks` has {} entries, but a fork is kept for a decision that changes what the \
             application is given: keep at most {BRIEF_FORK_CEILING} and decide the rest yourself, \
             stating each decision in `decided`",
            brief.forks.len()
        ));
    }
    for (index, fork) in brief.forks.iter().enumerate() {
        let position = index + 1;
        if !is_known_point(&fork.point) {
            problems.push(format!(
                "fork {position} names '{}', which is not one of the six points — the ids are {}",
                fork.point,
                point_ids()
            ));
        }
        if fork.question.trim().is_empty() {
            problems.push(format!(
                "fork {position} has no `question` — the decision, phrased as the choice it is"
            ));
        }
        if fork.choices.len() < 2 {
            problems.push(format!(
                "fork {position} offers {} choice(s) — a fork is a pick between at least two named \
                 alternatives, and one answer is not a choice",
                fork.choices.len()
            ));
        }
        if fork
            .choices
            .iter()
            .any(|choice| choice.label.trim().is_empty())
        {
            problems.push(format!(
                "fork {position} has a choice with no `label` — each alternative needs the short name \
                 its button carries"
            ));
        }
        // Two choices that bring the same capabilities and units are one answer written twice: the person
        // would be picking between identical outcomes, and nothing about the application would change.
        let distinct = fork
            .choices
            .iter()
            .map(|choice| (&choice.requires, &choice.suggests))
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        if !fork.choices.is_empty() && distinct < 2 {
            problems.push(format!(
                "fork {position} offers choices that bring the same capabilities and units — a fork \
                 exists because the answer changes what the application is given, and identical \
                 answers change nothing"
            ));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The six point ids, rendered for a refusal — `purpose`, `senses`, … — so a repair turn can name the
/// vocabulary rather than say "not one of the six" and leave the model to guess which one it invented.
fn point_ids() -> String {
    BRIEF_POINTS
        .iter()
        .map(|point| format!("`{}`", point.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The **brief phase's LLM stage**: ask, parse, check `requires` against the vocabulary, and repair.
///
/// Structured like the AppSpec requirements pass — the LLM is an injected async `call`, the repair turn is
/// a whole self-contained message, and the attempts are bounded — so the brief is tested on canned
/// answers with no live actor and no network, and a model that cannot produce one is reported rather
/// than asked forever.
pub async fn brief_application<F, Fut>(description: &str, call: F) -> Result<DesignBrief, String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let request = brief_request(description);
    let mut prompt = request.clone();
    let mut last_problems: Vec<String> = Vec::new();

    for attempt in 1..=MAX_DESIGN_ATTEMPTS {
        let answer = call(prompt.clone()).await.map_err(|e| {
            format!(
                "the brief request was not answered (attempt {attempt} of {MAX_DESIGN_ATTEMPTS}): {e}"
            )
        })?;
        let problems = match parse_brief(&answer) {
            // A parse failure is a problem like any other, so a model that answered in prose gets told
            // so and asked again rather than failing the whole brief phase on a formatting habit.
            Err(parse_problem) => vec![parse_problem],
            Ok(brief) => match validate_brief(&brief) {
                Ok(()) => return Ok(brief),
                Err(problems) => problems,
            },
        };
        prompt = repair_request(&request, &answer, &problems);
        last_problems = problems;
    }

    Err(format!(
        "the brief phase produced no valid brief in {MAX_DESIGN_ATTEMPTS} attempts. The last \
         answer's problems were:\n  - {}",
        last_problems.join("\n  - ")
    ))
}

/// One `source` claim a library **contradicted**: the component, and what the design said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCorrection {
    /// The unit, as `uses`, the wiring and the component directory spell it.
    pub id: String,
    /// What the design said before it was corrected — `Some(Stub)`, or `None` for a component whose
    /// source was left unstated. Never `existing` or `published`: neither is a claim about this
    /// library. Kept so the report can say *what* was wrong rather than only that something was.
    pub stated: Option<UnitSource>,
}

impl SourceCorrection {
    /// The rule, in one sentence — one wording, so the wizard, the log and the author's next read all
    /// say the same thing about the same correction.
    ///
    /// Plain words, deliberately: the person reading this is not the person who wrote the enum. What
    /// the design said, what is true, the one word to change — and, once, *why the word matters*,
    /// because "a component left as a `stub` is never connected" is the reason this is not cosmetic.
    pub fn sentence(&self) -> String {
        let stated = match self.stated {
            Some(UnitSource::Stub) => "`stub` (\"still to be written\")",
            None => "with no `source` stated",
            // Not reachable: `reconcile_sources` only corrects a claim that is not already `existing`
            // and never touches a `published` dependency. Stated rather than panicked, because a
            // report is not a place to fail a build.
            Some(UnitSource::Existing | UnitSource::Published) => "`existing`",
        };
        format!(
            "`{}` is marked {stated} in the design, but the library already contains a component \
             with that name — so it is `existing`. Change its `source` to `existing`: a component \
             left as a `stub` is never connected, so the device it names would be silently missing.",
            self.id
        )
    }
}

/// **Set a design's `source` claims against the library it is built against**, and say what moved.
///
/// A design states, for every component it names, whether the library already has it (`existing`) or
/// whether it is a `stub` to be written. That is a claim about a tree, and a claim can be wrong. The
/// expensive direction is the one this fixes: a component the library **does** carry, that the design
/// calls a stub. Nothing refuses it — a stub an earlier round wrote is an ordinary state — but the
/// scaffold's wiring is written only for a component that exists (`idf_projects::unit_devices`), so
/// the device silently loses its handle and the application compiles against a constructor nothing
/// calls. That is not a wording problem; it is a product that cannot reach its own hardware.
///
/// So every **component** unit that
///
/// * is not already `existing` and is not `published`,
/// * whose same-named resource is reached `via: library`, and
/// * whose name `has` says the library carries,
///
/// is set to `existing`, and returned so the caller can say so rather than correct it in silence.
///
/// Two things are deliberately out of reach. A `published` component is a **managed dependency**, not
/// a component of this library, so a library that has a directory by that name is a *conflict*
/// [`component_plan`] reports — not a `source` to rewrite. And a resource reached any other way
/// (`via: board`, or a unit with no resource at all) makes no claim about this library.
pub fn reconcile_sources(
    application: &mut ApplicationSpec,
    has: impl Fn(&str) -> bool,
) -> Vec<SourceCorrection> {
    // Read before the mutable walk: a unit's resource is what decides whether its `source` is a claim
    // about this library at all, and the two lists cannot be borrowed at once.
    let library_parts: Vec<String> = application
        .resources
        .iter()
        .filter(|resource| resource.via == Some(ResourceVia::Library))
        .map(|resource| resource.name.clone())
        .collect();

    let mut corrected = Vec::new();
    for unit in &mut application.units {
        if unit.kind != UnitKind::Component
            || unit.source == Some(UnitSource::Existing)
            || unit.source == Some(UnitSource::Published)
        {
            continue;
        }
        if !library_parts.iter().any(|name| *name == unit.id) || !has(&unit.id) {
            continue;
        }
        corrected.push(SourceCorrection {
            id: unit.id.clone(),
            stated: unit.source,
        });
        unit.source = Some(UnitSource::Existing);
    }
    corrected
}

/// One `type` a library **answered**: the component, and the class its header declares.
///
/// The design states a component's type when its author knows it (`type: rolling_average::RollingAverage`),
/// and a composed design usually does not: the model that wrote the decomposition named a component the
/// library carries, and the class is in the library's own file. So the answer is read from there — the same
/// "read the header, never predict the id" rule `idf_projects::qualified_types` already follows — and this
/// is what the report says when it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeSettlement {
    /// The component, as `uses` and the component directory spell it.
    pub id: String,
    /// The class its header declares, namespaced as a caller writes it.
    pub type_name: String,
}

impl TypeSettlement {
    /// The rule in one sentence, in the voice [`SourceCorrection::sentence`] uses: what was missing, what
    /// the library says, and why the word matters.
    pub fn sentence(&self) -> String {
        format!(
            "`{}` states no `type`, and the library's `{}.hpp` declares `{}` — so it is that. Add \
             `type: {}` to `{}` in the design: a unit holds the component it wraps as a member of that \
             class, and a component whose class is not stated is held by nothing, so the actor that \
             uses it has nowhere to keep it.",
            self.id, self.id, self.type_name, self.type_name, self.id
        )
    }
}

/// **Set a wrapped component's `type` from the library's own header**, and say what moved.
///
/// `type_of` answers "which class does the library's `<id>.hpp` declare" — a closure rather than a path,
/// for the reason [`component_plan`]'s `has` is one: this is a pure function of the design and one fact
/// about a tree, so it is testable without a tree.
///
/// Only what is *held* is settled: a **library** component that some actor or stage names in `uses`. A
/// driver is not here — its class reaches the application through a `BusHandle` the device scaffolding
/// writes, and `rolling_average`-style holding is not its structure. And a component whose type the design
/// **does** state is left exactly as it is: the design's word wins over the library's file, because a
/// person who wrote a class name has a reason the scaffold cannot see.
pub fn reconcile_types(
    application: &mut ApplicationSpec,
    type_of: impl Fn(&str) -> Option<String>,
) -> Vec<TypeSettlement> {
    let held: BTreeSet<String> = application
        .units
        .iter()
        .filter(|unit| matches!(unit.kind, UnitKind::Actor | UnitKind::Stage))
        .flat_map(|unit| unit.uses.iter().cloned())
        .collect();
    let mut settled = Vec::new();
    for unit in &mut application.units {
        if unit.kind != UnitKind::Component
            || unit.role != Some(ComponentRole::Library)
            || !held.contains(&unit.id)
        {
            continue;
        }
        if unit
            .type_name
            .as_deref()
            .map(str::trim)
            .is_some_and(|stated| !stated.is_empty())
        {
            continue;
        }
        let Some(type_name) = type_of(&unit.id) else {
            continue;
        };
        settled.push(TypeSettlement {
            id: unit.id.clone(),
            type_name: type_name.clone(),
        });
        unit.type_name = Some(type_name);
    }
    settled
}
