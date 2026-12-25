//! The board-capability **vocabulary**: the names and structures a board's facts must use.
//!
//! Not a board's facts — the grammar they are written in. It exists so that
//! `media.video.encode.h264` means the same thing on a bare-metal board and on a Linux SBC, and so a
//! **misspelling** can be told from a **new thing** rather than being read as "this board has none".
//!
//! Two rules, and they are the whole discipline:
//!   * **Strict on structure** — a capability whose fields do not match the grammar is refused.
//!   * **Open on vocabulary** — a new name under a category is legal, *because* it is one line in
//!     the overlay. It is still refused from a board entry, so a typo cannot become a silent
//!     absence: the difference between *new* and *misspelled* is that someone added the former to
//!     this vocabulary.
//!
//! The vocabulary **ships embedded**, and an overlay may be **installed** over it while the app is
//! running — see [`install`]. Embedded is the floor: a file a person writes can add a name, an
//! `enum[...]` option or a whole category, and can never remove anything, or change the structure
//! of a capability, that the binary already validates against. So the skew this module was bought
//! to prevent still cannot happen — a file written against an older release can only ask for
//! *more* than the running binary knows, never for less.

use serde_json::{Map, Value};
use std::sync::{OnceLock, RwLock};

/// The vocabulary, compiled in. The path is relative to this file: the yaml sits beside it in
/// `app_model/`, so the data and the loader travel together. An overlay may be layered over it, and
/// may only ever add to it.
const EMBEDDED: &str = include_str!("capabilities.yaml");

/// The embedded vocabulary, parsed once — a [`OnceLock`] rather than a parse per reader.
static EMBEDDED_TREE: OnceLock<Value> = OnceLock::new();

/// The vocabulary installed over the embedded one, if any. `None` before any [`install`] and after
/// an install of an empty document, which is how the embedded grammar is restored.
static INSTALLED: RwLock<Option<Value>> = RwLock::new(None);

/// The embedded vocabulary, parsed — `categories: { radio: { wifi: {…}, … }, … }`.
fn embedded() -> &'static Value {
    EMBEDDED_TREE
        .get_or_init(|| serde_yaml::from_str(EMBEDDED).expect("the embedded vocabulary parses"))
}

/// The vocabulary in force — the embedded one, or the tree [`install`] accepted.
///
/// The one reader every other function in the module goes through, and the reason it hands back a
/// parsed tree rather than parsing on every call: `is_known_path` runs once per device role a board
/// states, and the document is not small.
fn vocabulary() -> Value {
    match INSTALLED
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        Some(installed) => installed.clone(),
        None => embedded().clone(),
    }
}

/// `vocabulary` with `additions` layered over it — **pure**, so the merge rule is a function of two
/// values rather than of a process-global, and a refusal is a return rather than a log line.
///
/// One-directional, which is the whole rule. The overlay may add a **category**, add a **name** under
/// a category the grammar has, and **widen an `enum[...]`** on a name it has — a new option is a new
/// spelling of a thing already named. It may not retype a property, add a property to a capability
/// it names, or take anything away: absence is omission rather than instruction, so "forget this
/// name" is not expressible. A document that tries is refused **whole**, with the path and the
/// property named, because a half-applied grammar is a grammar nobody wrote.
///
/// ```text
/// categories:
///   sensing:
///     pressure: { unit: "enum[kpa, hpa]" }   # a name the grammar does not have, with its fields
/// ```
pub fn merged(vocabulary: &Value, additions: &Value) -> Result<Value, Vec<String>> {
    let Some(additions) = additions.as_object() else {
        return if additions.is_null() {
            // An empty document is an empty overlay — the grammar, not an empty grammar.
            Ok(vocabulary.clone())
        } else {
            Err(vec![
                "(not a mapping: an overlay is a `categories:` document)".to_string(),
            ])
        };
    };
    let mut refusals: Vec<String> = additions
        .keys()
        .filter(|key| key.as_str() != "categories")
        .map(|key| format!("{key}: not a key of an overlay (only `categories:` is)"))
        .collect();
    let mut layered = vocabulary.clone();
    let Some(base) = layered.get_mut("categories").and_then(Value::as_object_mut) else {
        return Err(vec!["(the vocabulary has no `categories:`)".to_string()]);
    };
    if let Some(categories) = additions.get("categories").and_then(Value::as_object) {
        for (category, names) in categories {
            let Some(names) = names.as_object() else {
                refusals.push(format!("{category}: a category is a mapping of names"));
                continue;
            };
            match base.get_mut(category) {
                None => {
                    base.insert(
                        category.clone(),
                        merge_names(&Value::Object(Map::new()), names, category, &mut refusals),
                    );
                }
                Some(existing) => {
                    let merged_category = merge_names(existing, names, category, &mut refusals);
                    *existing = merged_category;
                }
            }
        }
    }
    if refusals.is_empty() {
        Ok(layered)
    } else {
        refusals.sort();
        Err(refusals)
    }
}

/// Install an overlay for this process, **all-or-nothing**: an `Err` carries the refused paths and
/// leaves the vocabulary exactly as it was.
///
/// `additions` is the yaml document a person wrote — the same file, the same shorthand. An empty
/// document installs **nothing**, which is also how the embedded grammar is restored: the overlay is
/// a document that may be absent, so "gone" has to mean "gone" rather than "last time's names".
pub fn install(additions: &str) -> Result<(), Vec<String>> {
    let additions: Value =
        serde_yaml::from_str(additions).map_err(|err| vec![format!("(not a document: {err})")])?;
    install_value(additions)
}

/// [`install`] for an overlay that is **already a tree** rather than text.
///
/// The graph's add path (`capabilities/add` in `spire-esp32`) holds a person's additions as a JSON
/// value on a graph node, not as YAML on disk, so it has no text to hand this module. Everything
/// else — the merge rule, the all-or-nothing refusal, the empty document restoring the embedded
/// grammar — is [`install`]'s, because this *is* [`install`] with the parse lifted out of it.
pub fn install_value(additions: Value) -> Result<(), Vec<String>> {
    let tree = merged(embedded(), &additions)?;
    let installed = if additions.is_null() {
        None
    } else {
        Some(tree)
    };
    *INSTALLED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = installed;
    Ok(())
}

/// What [`install_value`] would do, **without doing it**: the refusal check for a caller that has to
/// persist a document before putting it in force.
///
/// The graph's add path writes the accumulated overlay to its node and then installs it; checking
/// first is what keeps a refused document out of the graph rather than leaving a node the next
/// startup would refuse and drop.
pub fn check_value(additions: &Value) -> Result<(), Vec<String>> {
    merged(embedded(), additions).map(|_| ())
}

/// One additions document with another **folded into it** — the graph's accumulator, so that N calls
/// to `capabilities/add` are one overlay document rather than N layers over the grammar.
///
/// Right-biased and structure-preserving: a name or property only the new document states is added,
/// one both state is folded (`{a: …}` into `{a: …}`), and a leaf the new document restates replaces
/// the old one. **No rule is enforced here** — the fold is arithmetic, not judgement. What a person
/// may add is decided by [`merged`] against the embedded grammar, which runs on the accumulated
/// document; so a fold that produced a retype or an invented property is refused by that call and
/// nothing is installed.
///
/// `null` on either side is the identity: no additions.
pub fn accumulated(overlay: &Value, additions: &Value) -> Value {
    fn fold(base: &Value, top: &Value) -> Value {
        match (base, top) {
            (Value::Object(base), Value::Object(top)) => {
                let mut out = base.clone();
                for (key, value) in top {
                    let folded = match out.get(key) {
                        Some(existing) => fold(existing, value),
                        None => value.clone(),
                    };
                    out.insert(key.clone(), folded);
                }
                Value::Object(out)
            }
            _ => top.clone(),
        }
    }
    if additions.is_null() {
        return overlay.clone();
    }
    if overlay.is_null() {
        return additions.clone();
    }
    fold(overlay, additions)
}

/// A level of **names** — a category's capabilities, or the capabilities under a grouping — merged
/// one name at a time: a name the grammar does not have is added as written, and a name it does have
/// is checked against what it already says.
fn merge_names(
    base: &Value,
    additions: &Map<String, Value>,
    prefix: &str,
    out: &mut Vec<String>,
) -> Value {
    let mut merged = base.as_object().cloned().unwrap_or_default();
    for (name, node) in additions {
        let path = format!("{prefix}.{name}");
        // A capability is presence *with its details* — the same rule the validator applies, so a
        // bare value cannot slip into the grammar and then be unrepresentable in a board.
        if !node.is_object() {
            out.push(format!(
                "{path}: a capability is a mapping, not {}",
                value_type_name(node)
            ));
            continue;
        }
        match merged.get(name) {
            None => {
                merged.insert(name.clone(), node.clone());
            }
            Some(existing) => {
                let existing = existing.clone();
                let capability = merge_capability(&existing, node, &path, out);
                merged.insert(name.clone(), capability);
            }
        }
    }
    Value::Object(merged)
}

/// One known name against the overlay's statement of it: a **grouping** merges name by name, a
/// **capability with fields** merges property by property, and a name that is one in the grammar and
/// the other in the file is refused — a capability cannot become a category, or a category a
/// capability.
fn merge_capability(base: &Value, additions: &Value, path: &str, out: &mut Vec<String>) -> Value {
    let (base_grouping, added_grouping) = (is_grouping(base), is_grouping(additions));
    if base_grouping != added_grouping {
        out.push(format!(
            "{path}: the grammar has {}, this file has {}",
            if base_grouping {
                "a grouping of names"
            } else {
                "a capability with fields"
            },
            if added_grouping {
                "a grouping of names"
            } else {
                "a capability with fields"
            }
        ));
        return base.clone();
    }
    if base_grouping {
        let empty = Map::new();
        let names = additions.as_object().unwrap_or(&empty);
        return merge_names(base, names, path, out);
    }
    merge_structure(base, additions, path, out)
}

/// A structure node against the overlay's statement of it: the same node, or a refusal pushed onto `out`
/// and the grammar's node left as it was. `{ <name>: T }` recurses on the *value* type, a block
/// compares property by property, and everything else is a scalar spec ([`merge_scalar`]).
fn merge_structure(base: &Value, additions: &Value, path: &str, out: &mut Vec<String>) -> Value {
    let (Some(base_map), Some(added_map)) = (base.as_object(), additions.as_object()) else {
        return merge_scalar(base, additions, path, out);
    };
    if is_map_notation(base_map) && is_map_notation(added_map) {
        let value = merge_structure(
            &base_map["str"],
            &added_map["str"],
            &format!("{path}.<name>"),
            out,
        );
        let mut node = Map::new();
        node.insert("str".to_string(), value);
        return Value::Object(node);
    }
    let mut merged = base_map.clone();
    for (property, spec) in added_map {
        let at = format!("{path}.{property}");
        match merged.get(property) {
            None => out.push(format!(
                "{path}: unknown property `{property}` (the grammar does not name it)"
            )),
            Some(existing) => {
                let existing = existing.clone();
                let agreed = merge_structure(&existing, spec, &at, out);
                merged.insert(property.clone(), agreed);
            }
        }
    }
    Value::Object(merged)
}

/// The leaves of the grammar: `str`, `int`, `bool`, `float`, a list, or an `enum[...]`. Equal specs
/// agree, and an `enum[...]` is **widened** — an option is a *name*, and a new spelling of a thing
/// already named is the one thing an overlay may add to a capability the grammar has. Anything else
/// is a change of structure rather than an addition to it, and is refused.
fn merge_scalar(base: &Value, additions: &Value, path: &str, out: &mut Vec<String>) -> Value {
    if let (Some(options), Some(more)) = (
        base.as_str().and_then(enum_options),
        additions.as_str().and_then(enum_options),
    ) {
        let mut widened = options;
        for option in more {
            if !widened.contains(&option) {
                widened.push(option);
            }
        }
        return Value::String(render_enum(&widened));
    }
    if base == additions {
        return base.clone();
    }
    out.push(format!(
        "{path}: the grammar has `{}`, this file has `{}`",
        render_structure(base),
        render_structure(additions)
    ));
    base.clone()
}

/// The options written back, in the order they were read — the grammar's first, then what the
/// overlay added, so the served order stays the one a person's file was written against.
fn render_enum(options: &[String]) -> String {
    format!("enum[{}]", options.join(", "))
}

/// The `{ <name>: T }` notation: one key named `str`, meaning "any key, this value type". One
/// definition, used by [`render_structure`], [`validate_properties`] and the merge, so the notation
/// cannot come to mean two things.
fn is_map_notation(map: &Map<String, Value>) -> bool {
    map.len() == 1 && map.contains_key("str")
}

/// Every category, and the names directly beneath it, both sorted.
///
/// One level deep, because that is where the discipline bites: a category is a *kind* of capability
/// and the names under it are the things a board may declare. A name whose value is itself a block
/// (`radio.ieee802154`) is a name here; its children are checked when they are used.
pub fn categories() -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = vocabulary()["categories"]
        .as_object()
        .map(|cats| {
            cats.iter()
                .map(|(category, names)| {
                    let mut names: Vec<String> = names
                        .as_object()
                        .map(|n| n.keys().cloned().collect())
                        .unwrap_or_default();
                    names.sort();
                    (category.clone(), names)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Whether `name` is a known capability under `category`.
pub fn is_known(category: &str, name: &str) -> bool {
    categories()
        .iter()
        .any(|(c, names)| c == category && names.iter().any(|n| n == name))
}

/// The capability paths in `caps` the vocabulary does not know, as `category.name` — the
/// misspellings, and any category that is not one of ours.
///
/// Empty means every declared name is known. An empty *tree* is also empty: a board declaring no
/// capabilities is not an error, it is a board with no declared capabilities.
pub fn unknown_names(caps: &Value) -> Vec<String> {
    let known = categories();
    let Some(obj) = caps.as_object() else {
        return vec!["(not a mapping)".to_string()];
    };
    let mut out = Vec::new();
    for (category, names) in obj {
        let Some((_, known_names)) = known.iter().find(|(c, _)| c == category) else {
            out.push(format!("{category} (unknown category)"));
            continue;
        };
        if let Some(names) = names.as_object() {
            for name in names.keys() {
                if !known_names.iter().any(|n| n == name) {
                    out.push(format!("{category}.{name}"));
                }
            }
        }
    }
    out.sort();
    out
}

/// Every **capability path** in a declared tree, sorted — the names a seeder makes nodes for.
///
/// The rule is structural, and it needs no vocabulary lookup: **a key whose value is a mapping is a
/// capability; a scalar or a list is a property *of* the enclosing capability.** A mapping whose
/// children are themselves *all* mappings is instead a **path segment** — its children are the
/// capabilities (`radio.ieee802154` → zigbee/thread, `media.video` → encode/decode) — which is how
/// `compute.ml` stays a capability while holding the mapping `accelerator` as a property. So
///
/// ```text
/// media: { video: { encode: { codec: h264 } }, camera: { interface: mipi-csi } }
/// ```
///
/// yields `media.camera` and `media.video.encode` — *not* `media.video.encode.h264`, because `codec`
/// is a property and `h264` is its value. That distinction was wrong in an earlier hand-written
/// example, and this is the function that settles it rather than a convention.
///
/// A capability that carries nothing else is emitted as itself (`zigbee: {}` → `radio.ieee802154.
/// zigbee`), and an intermediate that only holds capabilities (`radio`, `radio.ieee802154`) is a
/// *path segment*, not a thing a board declares.
pub fn capability_paths(tree: &Value) -> Vec<String> {
    fn walk(value: &Value, prefix: &str, out: &mut Vec<String>) {
        let Some(obj) = value.as_object() else {
            return;
        };
        for (key, child) in obj {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            // A scalar or list is a property, not a capability: it names no node.
            let Some(child) = child.as_object() else {
                continue;
            };
            // The **top level is the category level** — the vocabulary's own structure — so a category is
            // always a path segment and never a thing a board declares. That is the whole difference
            // between an empty `radio: {}` (which names nothing) and an empty `zigbee: {}` (which
            // names a capability that carries nothing else).
            if prefix.is_empty() {
                walk(&Value::Object(child.clone()), &path, out);
                continue;
            }
            // A **grouping** is a non-empty mapping whose children are all mappings — its names are
            // the capabilities (`radio.ieee802154` → zigbee/thread, `media.video` → encode/decode).
            // A mapping with any scalar or list child is a **leaf**: that child is a *property* of
            // it (`compute.ml` → runtime beside accelerator), so the name itself is what a board
            // declares. An empty mapping is a leaf too — `zigbee: {}` is a capability that carries
            // nothing else. The test is `all`, not `any`: with `any`, `compute.ml` descended into
            // `accelerator` and named `compute.ml.accelerator.tops`, a property's precision.
            if !child.is_empty() && child.values().all(Value::is_object) {
                walk(&Value::Object(child.clone()), &path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, "", &mut out);
    out.sort();
    out
}

#[cfg(test)]
mod capability_path_tests {
    use super::*;

    /// A capability is a mapping; a property is what its leaves hold. The example that was wrong in
    /// the notes is the first thing this pins.
    #[test]
    fn a_property_is_not_a_capability_path() {
        let media = serde_json::json!({
            "media": {
                "video": { "encode": { "codec": "h264", "max": "1080p30" } },
                "camera": { "interface": "mipi-csi" }
            }
        });
        assert_eq!(
            capability_paths(&media),
            vec!["media.camera", "media.video.encode"],
            "`codec: h264` is a property of `media.video.encode`, not a capability called `h264`"
        );
    }

    /// The nesting the vocabulary was designed around: one radio, three protocol families, and an
    /// empty block that is still a capability.
    #[test]
    fn nesting_and_empty_blocks_are_both_capabilities() {
        let radio = serde_json::json!({
            "radio": {
                "ieee802154": { "zigbee": {}, "thread": {} },
                "wifi": { "standard": "802.11ax", "bands": ["2.4g"] }
            }
        });
        assert_eq!(
            capability_paths(&radio),
            vec![
                "radio.ieee802154.thread",
                "radio.ieee802154.zigbee",
                "radio.wifi",
            ],
            "`radio` and `radio.ieee802154` are path segments; the leaves are what a board declares"
        );

        assert!(capability_paths(&serde_json::json!({})).is_empty());
        assert!(
            capability_paths(&serde_json::json!({ "radio": {} })).is_empty(),
            "a declared-but-empty category names nothing"
        );
    }

    /// A capability that holds a **map-valued property** is still one capability. `compute.ml`
    /// carries the scalar `runtime` beside the mapping `accelerator`, and the earlier `any`-based
    /// rule descended into `accelerator` and named `compute.ml.accelerator.tops` — a property's
    /// precision — instead of `compute.ml`.
    #[test]
    fn a_map_valued_property_does_not_become_a_capability() {
        let ml = serde_json::json!({
            "compute": {
                "ml": {
                    "accelerator": { "kind": "npu", "tops": { "int8": 3.0 } },
                    "runtime": "rknn"
                }
            }
        });
        assert_eq!(
            capability_paths(&ml),
            vec!["compute.ml"],
            "`accelerator`/`tops`/`runtime` are properties of `compute.ml`, not capabilities under it"
        );

        // A **grouping** — a mapping whose children are all mappings — is unaffected.
        let video = serde_json::json!({
            "media": { "video": { "encode": { "codec": "h264" }, "decode": { "codec": "hevc" } } }
        });
        assert_eq!(
            capability_paths(&video),
            vec!["media.video.decode", "media.video.encode"],
            "`media.video` is only a path segment; its all-mapping children are the capabilities"
        );
    }

    /// `io.buses` is a leaf whose children are all scalars, so it is named itself — the schema was
    /// flattened out of `{ instances: { i2c, spi, uart } }` (all mappings, which read as a grouping)
    /// into the counts directly, the one case the structural rule cannot disambiguate.
    #[test]
    fn a_leaf_whose_children_are_scalars_is_named_itself() {
        let buses = serde_json::json!({ "io": { "buses": { "i2c": 2, "spi": 2, "uart": 2 } } });
        assert_eq!(capability_paths(&buses), vec!["io.buses"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vocabulary loads from the embedded file — so the file and the loader cannot drift, and a
    /// capability added there is a capability the loader knows.
    #[test]
    fn the_embedded_vocabulary_loads() {
        let names: Vec<String> = categories().into_iter().map(|(c, _)| c).collect();
        assert_eq!(
            names,
            vec![
                "compute",
                "io",
                "media",
                "power",
                "radio",
                "sensing",
                "storage",
                "timekeeping"
            ]
        );
        assert!(is_known("radio", "wifi"));
        assert!(
            is_known("radio", "ieee802154"),
            "a name whose value is a block"
        );
        assert!(is_known("compute", "ml"));
        assert!(
            !is_known("radio", "wiffi"),
            "a misspelling is not a capability"
        );
        assert!(!is_known("wireless", "wifi"), "nor is an unknown category");
    }

    /// The device roles a board's `devices:` block names — added so a board can say *which part*
    /// realizes a capability, not only that it has one. Each is a name like any other: known here,
    /// refused from a board that misspells it.
    #[test]
    fn the_device_roles_are_known() {
        for (category, name) in [
            ("media", "touch"),
            ("io", "expander"),
            ("power", "pmu"),
            ("sensing", "magnetometer"),
            ("sensing", "proximity"),
            ("sensing", "particulate"),
            ("storage", "nvram"),
            ("timekeeping", "rtc"),
        ] {
            assert!(
                is_known(category, name),
                "{category}.{name} is a device role and must be known"
            );
        }
        // `media.audio` already carried both directions as properties (`in`/`out`), so the audio
        // question — one role or two — needed no new line: the schema had already answered it.
        assert!(is_known("media", "audio"));
    }

    /// The point of the validator: a misspelled capability is **refused**, not read as "this board
    /// has none". That distinction is the whole reason the vocabulary is data.
    #[test]
    fn a_misspelled_capability_is_refused() {
        let good: Value = serde_json::json!({
            "radio": { "ieee802154": { "thread": {} } },
            "media": { "camera": { "interface": "mipi-csi" } }
        });
        assert!(
            unknown_names(&good).is_empty(),
            "known names pass: {:?}",
            unknown_names(&good)
        );

        assert_eq!(
            unknown_names(&serde_json::json!({ "radio": { "wiffi": {} } })),
            vec!["radio.wiffi"]
        );
        assert_eq!(
            unknown_names(&serde_json::json!({ "wireless": { "wifi": {} } })),
            vec!["wireless (unknown category)"]
        );

        // Declaring nothing, or nothing at all, is a board with no capabilities — not an error.
        assert!(unknown_names(&serde_json::json!({ "radio": {} })).is_empty());
        assert!(unknown_names(&serde_json::json!({})).is_empty());
    }
}

/// The capabilities a block declares, each with the mapping written under it — what a seeder turns
/// into a node (the path) and an edge (the `via`/`firmware` inside it).
///
/// Built on [`capability_paths`] so the naming rule keeps **one** implementation: the paths come
/// from there, and each one's properties are found by following it back down the tree (`a.b` →
/// `tree["a"]["b"]`), which needs no second walk and so cannot disagree with the first.
///
/// The input is a block, and a block is **category-rooted** — a chip's `capabilities:` and a board's
/// `realized:` are the same structure, which is the point: a board says it realizes `media.camera`, and a
/// chip says its silicon *is* `media.camera`.
pub fn realizations(tree: &Value) -> Vec<(String, Value)> {
    capability_paths(tree)
        .into_iter()
        .map(|path| {
            let mut node = tree;
            for part in path.split('.') {
                node = &node[part];
            }
            (path, node.clone())
        })
        .collect()
}

#[cfg(test)]
mod realization_tests {
    use super::*;

    /// The leaf's own mapping comes back with its path — the `via:` a seeder makes an edge from — and
    /// the path is the *same* path `capability_paths` would give, because it is literally the same
    /// rule with the properties kept.
    #[test]
    fn a_realization_carries_the_properties_written_under_it() {
        let board = serde_json::json!({
            "media": { "camera": { "via": "esp32p4", "connector": "csi0" } },
            "io": { "ethernet": { "via": "esp32p4" } }
        });
        let got = realizations(&board);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "io.ethernet", "sorted by path");
        assert_eq!(got[0].1["via"], "esp32p4");
        assert_eq!(got[1].0, "media.camera");
        assert_eq!(got[1].1["connector"], "csi0");

        // The names are the same ones the path rule produces, always.
        let names: Vec<String> = got.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(names, capability_paths(&board));
    }
}

/// The silicon a board **carries** beside its host — a board's `companions:` as seeder input: each
/// companion's chip id, with the rest of its mapping (`role`, `link`, `firmware`) beside it.
///
/// A **list**, not a tree, and that is the point: a board carries a *set* of companions, not a
/// taxonomy of them. `companions:` holds the silicon that *can* be attached — the ESP32-C6 on the
/// Stamp-P4 — while which ones *are* attached belongs to a project, which is why this produces an
/// edge per companion rather than a property of the board.
///
/// No block, an empty list, or an entry with no `chip:` all mean the same thing: nothing to carry.
/// And an entry without a chip names no silicon, so it is dropped rather than written as an edge to
/// nothing — the same refusal as everywhere else, applied to a list instead of a name.
pub fn carries(companions: Option<&Value>) -> Vec<(String, Value)> {
    companions
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|entry| {
                    let chip = entry.get("chip")?.as_str()?.to_string();
                    // The chip id is the edge's *target*, so it is not also a property of it: what
                    // travels beside it is the **rest** of the entry (`role`, `link`, `firmware`).
                    // Leaving `chip` in would store it twice — as the endpoint and as a property —
                    // and read it back as a redundant field.
                    let mut properties = entry.as_object()?.clone();
                    properties.remove("chip");
                    Some((chip, Value::Object(properties)))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod carries_tests {
    use super::*;

    /// The chip id is the edge's target; everything else written beside it (`role`, `link`,
    /// `firmware`) travels as the edge's properties.
    #[test]
    fn a_board_carries_companion_chips() {
        let companions = serde_json::json!([{
            "chip": "esp32c6",
            "role": "radio",
            "link": { "bus": "uart" },
            "firmware": "esp-hosted"
        }]);
        let got = carries(Some(&companions));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "esp32c6");
        assert_eq!(got[0].1["role"], "radio");
        assert_eq!(got[0].1["link"]["bus"], "uart");
        assert_eq!(got[0].1["firmware"], "esp-hosted");

        // Nothing declared, nothing carried.
        assert!(carries(None).is_empty());
        assert!(carries(Some(&serde_json::json!([]))).is_empty());
        assert!(
            carries(Some(&serde_json::json!([{ "role": "radio" }]))).is_empty(),
            "an entry with no chip names no silicon to carry"
        );
    }
}

/// The **pin functions** a board declares, flattened: each function path and the mapping written
/// for it — the assignment a BSP addresses.
///
/// A function is a name, not a taxonomy: `grove: { a: …, b: … }` is two functions (`grove.a`,
/// `grove.b`), while `grove: { i2c: […] }` is one — the same leaf/grouping test
/// [`capability_paths`] uses. A **bare list** is a set of pins with no per-pin attributes
/// (`strapping: [GPIO2, GPIO8, GPIO9]`); it is wrapped under `pins:` rather than dropped, because an
/// edge property map has to have a key and the list *is* the whole assignment.
pub fn pin_functions(tree: &Value) -> Vec<(String, Value)> {
    fn walk(value: &Value, prefix: &str, out: &mut Vec<(String, Value)>) {
        let Some(obj) = value.as_object() else {
            return;
        };
        for (key, child) in obj {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match child {
                Value::Object(m) if !m.is_empty() && m.values().all(Value::is_object) => {
                    walk(child, &path, out);
                }
                Value::Object(_) => out.push((path, child.clone())),
                other => out.push((path, serde_json::json!({ "pins": other }))),
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, "", &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The **devices** a board declares, flattened: each device's name and the mapping written under it
/// (`roles`, `part`, `bus`, `address`, …) — the parts the board carries, which is the layer between
/// `realized:` (*what* the board can do) and `pins:` (*how* the parts are wired).
///
/// A **set keyed by name**, not a taxonomy, for the same reason `companions:` is a list: a board
/// carries a set of parts, and the name (`display`, `rtc`) is what an application's `resources:`
/// refers to. The roles are **normalized to a list** here (see [`device_roles`]) so a caller reads one
/// structure, whatever the board wrote. An entry with no role names no capability, so it is dropped rather
/// than written as an edge to nothing — the same refusal as everywhere else. No block, or an empty
/// one, yields nothing.
pub fn devices(tree: &Value) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = tree
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(name, entry)| {
                    let roles = device_roles(entry);
                    if roles.is_empty() {
                        return None;
                    }
                    let mut normalized = entry.clone();
                    if let Some(object) = normalized.as_object_mut() {
                        object.remove("role");
                        object.insert(
                            "roles".to_string(),
                            Value::Array(roles.into_iter().map(Value::String).collect()),
                        );
                    }
                    Some((name.clone(), normalized))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The **roles** a device entry names, normalized to a list.
///
/// `roles: [a, b]` is the canonical form — a part that *is* more than one capability at once (the
/// SHT20 is `sensing.temperature` *and* `sensing.humidity`). A bare `role: a` is accepted as sugar for
/// `[a]`, because a single-role part is the common case and reading `role` as "the same thing, once"
/// keeps every board and fixture written that way valid. An entry naming neither — or naming an empty
/// list — yields nothing: a device with no role names no capability.
fn device_roles(entry: &Value) -> Vec<String> {
    if let Some(list) = entry.get("roles").and_then(Value::as_array) {
        return list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    entry
        .get("role")
        .and_then(Value::as_str)
        .map(|role| vec![role.to_string()])
        .unwrap_or_default()
}

/// Whether `path` is a capability path the vocabulary knows — at **any** depth, so `media.display`,
/// `media.video.encode` and `timekeeping.rtc` are all names a device's `roles:` may take. This is the
/// nested form of [`is_known`], which knows only the names directly under a category.
pub fn is_known_path(path: &str) -> bool {
    capability_paths(&vocabulary()["categories"])
        .iter()
        .any(|known| known == path)
}

/// The capability paths a device `roles:` may name, grouped by their **category** — the catalogue an
/// application's non-board resources are picked from.
///
/// The grouping lives here, beside the walk that produces the paths, so a picker and the validator
/// cannot disagree: every path returned is one [`is_known_path`] accepts, because both are
/// [`capability_paths`] over the same embedded vocabulary. Categories with no paths are omitted, and
/// each group's paths are sorted, so a picker's sections are stable.
pub fn categorized_paths() -> Vec<(String, Vec<String>)> {
    let mut groups: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for path in capability_paths(&vocabulary()["categories"]) {
        let category = path.split('.').next().unwrap_or(&path).to_string();
        groups.entry(category).or_default().push(path);
    }
    groups.into_iter().collect()
}

/// Every capability path with its **structure**, in the shorthand the vocabulary is written in —
/// `("io.usb", "{ ports: int, role: enum[host, device, otg] }")`.
///
/// This is what a capture prompt hands the model so it writes a name *and* a structure the validator
/// accepts, rather than inventing one and learning about the refusal a round later. Built from
/// [`capability_paths`] over the same embedded vocabulary as [`unknown_names`] and
/// [`malformed_capabilities`], so the catalogue and the checks cannot disagree.
pub fn capability_catalog() -> Vec<(String, String)> {
    let categories = &vocabulary()["categories"];
    capability_paths(categories)
        .into_iter()
        .map(|path| {
            let mut node = categories;
            for part in path.split('.') {
                node = &node[part];
            }
            (path, render_structure(node))
        })
        .collect()
}

/// A structure node as the shorthand the vocabulary is written in: `str`/`int`/`enum[...]` stay as they
/// are, a list is `[T]`, a nested block is `{ key: T, ... }`, and the `{ str: T }` map notation is
/// spelled `{ <name>: T }` so it reads as "any key, this value type".
fn render_structure(value: &Value) -> String {
    match value {
        Value::Object(map) if map.is_empty() => "{}".to_string(),
        Value::Object(map) if is_map_notation(map) => {
            format!("{{ <name>: {} }}", render_structure(&map["str"]))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .into_iter()
                .map(|(key, spec)| format!("{key}: {}", render_structure(spec)))
                .collect();
            format!("{{ {} }}", inner.join(", "))
        }
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(render_structure).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::String(spec) => spec.clone(),
        other => other.to_string(),
    }
}

/// The device roles in a `devices:` block the vocabulary does not know, as `name (role …)` — a
/// device claiming to *be* a capability nobody named.
///
/// A device's `role:`/`roles:` are capability paths, so an unknown one is refused exactly as an
/// unknown capability is: a part that claims a thing the vocabulary never named is a **misspelling**,
/// not a new thing, until the name is added to the vocabulary's overlay. Reported **per role**, so a
/// multi-role device with one bad name says which one.
pub fn unknown_device_roles(tree: &Value) -> Vec<String> {
    let Some(map) = tree.as_object() else {
        return vec!["(not a mapping)".to_string()];
    };
    let mut out: Vec<String> = Vec::new();
    for (name, entry) in map {
        for role in device_roles(entry) {
            if !is_known_path(&role) {
                out.push(format!("{name} (role {role})"));
            }
        }
    }
    out.sort();
    out
}

/// The capability values in `tree` whose **structure** the vocabulary refuses: a stated property of
/// the wrong type, a property the structure does not name, or a bare value where a mapping belongs.
///
/// The other half of "strict on structure" beside [`unknown_names`]: that function refuses a *name* the
/// vocabulary does not know, this one refuses a *value* the name does not take. The walk follows the
/// **vocabulary** tree, so a name it does not know is left to [`unknown_names`] rather than reported
/// twice.
///
/// Properties are optional — absence is omission — so only a property that *is* stated can be wrong.
/// The two realization keys (`via: <chip>`, `firmware: <what runs>`) may ride on any capability: they
/// say which chip realizes it, not what the capability is.
///
/// `tree` is a `capabilities:` or a `realized:` block — the same structure, which is what lets a chip and
/// a board be checked by one function.
pub fn malformed_capabilities(tree: &Value) -> Vec<String> {
    if tree.as_object().is_none() {
        return vec!["(not a mapping)".to_string()];
    }
    let vocab = vocabulary();
    let mut out = Vec::new();
    validate_level(tree, &vocab["categories"], "", &mut out);
    out.sort();
    out
}

/// Walk a declared block beside the vocabulary tree, one level at a time.
///
/// At the top the level is the **category** level; below a name the vocabulary marks as a
/// **grouping** ([`is_grouping`]) it is the name level again (`radio.ieee802154` → `zigbee`); below a
/// leaf it is the structure, which [`validate_leaf`] checks. A name the vocabulary does not know is
/// skipped: refusing it is [`unknown_names`]' job.
fn validate_level(declared: &Value, vocab: &Value, prefix: &str, out: &mut Vec<String>) {
    let Some(declared) = declared.as_object() else {
        if !prefix.is_empty() {
            out.push(format!("{prefix}: must be a mapping"));
        }
        return;
    };
    let Some(vocab) = vocab.as_object() else {
        return;
    };
    for (name, child) in declared {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let Some(vocab_child) = vocab.get(name) else {
            continue;
        };
        if is_grouping(vocab_child) {
            validate_level(child, vocab_child, &path, out);
        } else {
            validate_leaf(&path, vocab_child, child, out);
        }
    }
}

/// A mapping whose children are all mappings is a **path segment** — `radio.ieee802154` and
/// `media.video` are segments, and their children are the capabilities. The same test
/// [`capability_paths`] uses, so the two walks agree on what a capability is.
fn is_grouping(node: &Value) -> bool {
    node.as_object()
        .is_some_and(|map| !map.is_empty() && map.values().all(Value::is_object))
}

/// One declared capability against its vocabulary structure. The value has to be a mapping — a
/// capability is presence *with its details*, never a bare boolean — and every property it states
/// has to be one the structure names, with the structure's type. `via`/`firmware` are allowed on any
/// capability and are checked as strings.
fn validate_leaf(path: &str, structure: &Value, value: &Value, out: &mut Vec<String>) {
    let Some(properties) = value.as_object() else {
        out.push(format!(
            "{path}: a capability is a mapping, not {}",
            value_type_name(value)
        ));
        return;
    };
    let mut stated = Map::new();
    for (key, val) in properties {
        if key == "via" || key == "firmware" {
            if !val.is_string() {
                out.push(format!("{path}.{key}: must be a string"));
            }
        } else {
            stated.insert(key.clone(), val.clone());
        }
    }
    validate_properties(path, structure, &stated, out);
}

/// Stated properties against a structure node: `{}` takes none, `{ str: T }` takes any key with value
/// type `T`, and a set of named fields takes those fields, each of its type.
fn validate_properties(
    at: &str,
    structure: &Value,
    properties: &Map<String, Value>,
    out: &mut Vec<String>,
) {
    let Some(fields) = structure.as_object() else {
        return;
    };
    if fields.is_empty() {
        if let Some(first) = properties.keys().next() {
            out.push(format!(
                "{at}: takes no properties, found `{first}` (write `{at}: {{}}`)"
            ));
        }
        return;
    }
    if is_map_notation(fields) {
        let value_type = &fields["str"];
        for (key, val) in properties {
            validate_type(value_type, val, &format!("{at}.{key}"), out);
        }
        return;
    }
    for (key, val) in properties {
        match fields.get(key) {
            Some(spec) => validate_type(spec, val, &format!("{at}.{key}"), out),
            None => {
                let mut allowed: Vec<&str> = fields.keys().map(String::as_str).collect();
                allowed.sort();
                out.push(format!(
                    "{at}: unknown property `{key}` (allowed: {})",
                    allowed.join(", ")
                ));
            }
        }
    }
}

/// A value against one type spec — a scalar type (`str`, `int`, `bool`, `float`), an `enum[...]`, a
/// list (`[T]`), or a nested block.
fn validate_type(spec: &Value, value: &Value, at: &str, out: &mut Vec<String>) {
    match spec {
        Value::String(spec) => validate_scalar(spec, value, at, out),
        Value::Array(items) => {
            let Some(inner) = items.first() else {
                return;
            };
            let Some(list) = value.as_array() else {
                out.push(format!("{at}: expected a list"));
                return;
            };
            for (index, item) in list.iter().enumerate() {
                validate_type(inner, item, &format!("{at}[{index}]"), out);
            }
        }
        Value::Object(_) => {
            let Some(properties) = value.as_object() else {
                out.push(format!("{at}: expected a mapping"));
                return;
            };
            validate_properties(at, spec, properties, out);
        }
        _ => {}
    }
}

/// A scalar type name or an `enum[a, b, c]` — the whole leaf end of the grammar.
fn validate_scalar(spec: &str, value: &Value, at: &str, out: &mut Vec<String>) {
    match spec {
        "str" => {
            if !value.is_string() {
                out.push(format!("{at}: expected a string"));
            }
        }
        "int" => {
            if value.as_i64().is_none() && value.as_u64().is_none() {
                out.push(format!("{at}: expected an integer"));
            }
        }
        "bool" => {
            if !value.is_boolean() {
                out.push(format!("{at}: expected a bool"));
            }
        }
        "float" => {
            if !value.is_number() {
                out.push(format!("{at}: expected a number"));
            }
        }
        other => {
            let Some(options) = enum_options(other) else {
                return;
            };
            match value.as_str() {
                Some(chosen) if options.iter().any(|option| option == chosen) => {}
                Some(chosen) => out.push(format!(
                    "{at}: `{chosen}` is not one of {}",
                    options.join(", ")
                )),
                None => out.push(format!("{at}: expected one of {}", options.join(", "))),
            }
        }
    }
}

/// The options of an `enum[a, b, c]` spec, or `None` for any other spelling (a type name).
fn enum_options(spec: &str) -> Option<Vec<String>> {
    let inner = spec.strip_prefix("enum[")?.strip_suffix(']')?;
    Some(
        inner
            .split(',')
            .map(|option| option.trim().to_string())
            .collect(),
    )
}

/// What a declared value is, for the refusal that says a capability must be a mapping.
fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a bool",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "a mapping",
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// A board's `devices:` flatten to a name and its whole mapping — the name for the `Device`
    /// node, the `roles` for the edges to the capabilities it is, and the rest for that edge's values.
    /// A bare `role:` is normalized to `roles: [a]`, the canonical form, and an entry with no role at
    /// all is dropped rather than written as an edge to nothing.
    #[test]
    fn a_board_declares_named_devices_with_roles() {
        let block = serde_json::json!({
            "display": { "role": "media.display", "part": "ILI9342C", "bus": "display" },
            "rtc": { "role": "timekeeping.rtc", "part": "BM8563", "bus": "i2c_internal", "address": "0x51" }
        });
        let got = devices(&block);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "display", "sorted by name");
        assert_eq!(
            got[0].1["roles"],
            serde_json::json!(["media.display"]),
            "a bare `role:` is normalized to a one-role list"
        );
        assert!(
            got[0].1.get("role").is_none(),
            "the scalar form does not survive normalization"
        );
        assert_eq!(got[1].0, "rtc");
        assert_eq!(got[1].1["address"], "0x51");

        // An entry with no role names no capability, so it is dropped — and every role here is
        // known, so nothing is refused.
        let mixed = serde_json::json!({
            "display": { "role": "media.display" },
            "mystery": { "part": "X" }
        });
        assert_eq!(devices(&mixed).len(), 1);
        assert!(unknown_device_roles(&mixed).is_empty());
    }

    /// A **multi-role** device — the SHT20 is temperature *and* humidity — keeps both, in one entry.
    /// This is the case Phase 0 exists for: one part, several capabilities, one `Device` node with a
    /// `role` edge per capability.
    #[test]
    fn a_multi_role_device_keeps_every_role() {
        let block = serde_json::json!({
            "sht20": { "roles": ["sensing.temperature", "sensing.humidity"],
                       "part": "SHT20", "bus": "i2c_internal", "address": "0x40" }
        });
        let got = devices(&block);
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].1["roles"],
            serde_json::json!(["sensing.temperature", "sensing.humidity"])
        );
        assert!(
            unknown_device_roles(&block).is_empty(),
            "both roles are named"
        );

        let seeded = seeder_input(&serde_json::json!({ "devices": block }));
        assert_eq!(
            seeded["devices"][0]["roles"],
            serde_json::json!(["sensing.temperature", "sensing.humidity"])
        );
        // The device's capability nodes are both named, so both `role` edges land on something.
        assert_eq!(
            seeded["capabilities"],
            serde_json::json!(["sensing.humidity", "sensing.temperature"])
        );
    }

    /// A multi-role device with **one** bad name keeps its good roles and refuses only the bad one —
    /// the same per-name discipline a board's `realized:` block gets.
    #[test]
    fn a_multi_role_device_refuses_only_the_unknown_role() {
        let block = serde_json::json!({
            "sht20": { "roles": ["sensing.temperature", "sensing.humidty"] }
        });
        assert_eq!(
            unknown_device_roles(&block),
            vec!["sht20 (role sensing.humidty)"]
        );
        let seeded = seeder_input(&serde_json::json!({ "devices": block }));
        assert_eq!(
            seeded["devices"][0]["roles"],
            serde_json::json!(["sensing.temperature"]),
            "the good role survives; the typo is refused"
        );
    }

    /// A role the vocabulary does not name is refused — the same discipline a misspelled capability
    /// gets, because a device's role *is* a capability path.
    #[test]
    fn an_unknown_device_role_is_refused() {
        let bad = serde_json::json!({
            "display": { "role": "media.disply" },
            "rtc": { "role": "timekeeping.rtc" }
        });
        assert_eq!(
            unknown_device_roles(&bad),
            vec!["display (role media.disply)"]
        );
    }

    /// `seeder_input` carries the devices in the structure the seeder writes: the name, the `roles` (the
    /// capabilities it *is*), and the rest as edge properties — and it names each role's capability node
    /// too, so a `role` edge never points at nothing even when the board omits the part from
    /// `realized:`.
    #[test]
    fn seeder_input_carries_devices_and_names_their_roles() {
        let block = serde_json::json!({
            "devices": {
                "display": { "role": "media.display", "part": "ILI9342C", "bus": "display" }
            }
        });
        let got = seeder_input(&block);
        assert_eq!(got["devices"][0]["device"], "display");
        assert_eq!(
            got["devices"][0]["roles"],
            serde_json::json!(["media.display"])
        );
        assert_eq!(got["devices"][0]["properties"]["part"], "ILI9342C");
        assert_eq!(got["devices"][0]["properties"]["bus"], "display");
        assert!(
            got["devices"][0]["properties"].get("role").is_none()
                && got["devices"][0]["properties"].get("roles").is_none(),
            "the role is the edge's endpoint, not also a property: {got}"
        );
        assert_eq!(
            got["capabilities"],
            serde_json::json!(["media.display"]),
            "a device's role is also named as a capability node"
        );
    }

    /// A device whose role the vocabulary never named is refused from the payload — it cannot *be* a
    /// capability that does not exist.
    #[test]
    fn a_device_with_an_unknown_role_is_refused_from_seeder_input() {
        let block = serde_json::json!({
            "devices": {
                "display": { "role": "media.disply", "part": "ILI9342C" },
                "rtc": { "role": "timekeeping.rtc", "part": "BM8563" }
            }
        });
        let got = seeder_input(&block);
        let devices = got["devices"].as_array().expect("devices survive");
        assert_eq!(
            devices.len(),
            1,
            "only the known-role device survives: {got}"
        );
        assert_eq!(devices[0]["device"], "rtc");
    }
}

/// A declared block as **seeder input**: what a graph writer needs, with no tree left in it.
///
/// Flattened here, on this side of the message, because it cannot be flattened on the other:
/// `spire-core` is what this crate depends on, so a seeder there can only be handed names and
/// properties. What it is handed:
///
/// * `capabilities` — every path the entry declares, as node names. A chip's `capabilities:` and a
///   board's `realized:` are deliberately the same structure, so both contribute here.
/// * `realizes` — a board's realization edges: the path, and the values written under it.
/// * `provides` — a chip's capability edges: the path, and the silicon's own values under it — the
///   mirror of `realizes`, so the chip-side facts (`interface`, `cores`, `tops`, …) are stored too.
/// * `carries` — a board's companion edges: the chip, and what is written beside it.
/// * `pins` — a board's wiring: each function (`led`, `grove.a`) and its assignment, for the seeder
///   to write as `Pin` nodes and `pins` edges.
/// * `devices` — a board's parts: each name, the `roles` capabilities it *is*, and the rest of its
///   mapping (`part`, `bus`, `address`), for the seeder to write as `Device` nodes, a `devices` edge
///   from the board, and a `role` edge per capability.
///
/// Keys with nothing in them are omitted, so an entry that declares nothing produces nothing — and
/// a caller can tell that from `null` without inspecting four empty containers.
pub fn seeder_input(blocks: &Value) -> Value {
    let mut out = Map::new();
    let mut names: Vec<String> = Vec::new();

    // A chip's `capabilities:` is a **`provides`** list — the silicon's own values for each
    // capability — beside the names it contributes. A board's `realized:` is the same structure on the
    // other side of the ledger, which is why both go through `realizations`.
    if let Some(caps) = blocks.get("capabilities") {
        let provided = realizations(caps);
        names.extend(provided.iter().map(|(path, _)| path.clone()));
        if !provided.is_empty() {
            out.insert(
                "provides".into(),
                Value::Array(
                    provided
                        .into_iter()
                        .map(|(capability, properties)| {
                            serde_json::json!({ "capability": capability, "properties": properties })
                        })
                        .collect(),
                ),
            );
        }
    }
    if let Some(realized) = blocks.get("realized") {
        let edges = realizations(realized);
        names.extend(edges.iter().map(|(path, _)| path.clone()));
        if !edges.is_empty() {
            out.insert(
                "realizes".into(),
                Value::Array(
                    edges
                        .into_iter()
                        .map(|(capability, properties)| {
                            serde_json::json!({ "capability": capability, "properties": properties })
                        })
                        .collect(),
                ),
            );
        }
    }
    if let Some(companions) = blocks.get("companions") {
        let carried = carries(Some(companions));
        if !carried.is_empty() {
            out.insert(
                "carries".into(),
                Value::Array(
                    carried
                        .into_iter()
                        .map(|(chip, properties)| {
                            serde_json::json!({ "chip": chip, "properties": properties })
                        })
                        .collect(),
                ),
            );
        }
    }
    // A board's `pins:` are **functions and their assignments** — wiring that gets its own `Pin`
    // nodes and `pins` edges in the graph, not a blob on the board. Flattened to function paths
    // here, for the same reason the capabilities are.
    if let Some(pins) = blocks.get("pins") {
        let functions = pin_functions(pins);
        if !functions.is_empty() {
            out.insert(
                "pins".into(),
                Value::Array(
                    functions
                        .into_iter()
                        .map(|(function, properties)| {
                            serde_json::json!({ "function": function, "properties": properties })
                        })
                        .collect(),
                ),
            );
        }
    }

    // A board's `devices:` are the **parts it carries**, each named, and each naming the capability —
    // or **capabilities** — it *is* (`roles`). Flattened like everything else: the name for a `Device`
    // node, the `roles` for the edges to those capabilities, and the rest (`part`, `bus`, `address`)
    // for the `devices` edge's values. An unknown role is refused — a device cannot *be* a capability
    // the vocabulary never named — and every known one also names its capability node, so a `role`
    // edge never points at nothing even when a board omits the part from `realized:`. Reported per
    // role, so a multi-role device keeps its good names and loses only the bad one.
    if let Some(devices_block) = blocks.get("devices") {
        let mut placed: Vec<Value> = Vec::new();
        let mut refused: Vec<String> = Vec::new();
        for (name, entry) in devices(devices_block) {
            let roles: Vec<String> = entry
                .get("roles")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let (known, unknown): (Vec<String>, Vec<String>) =
                roles.into_iter().partition(|role| is_known_path(role));
            for role in &unknown {
                refused.push(format!("{name} (role {role})"));
            }
            if known.is_empty() {
                continue;
            }
            names.extend(known.iter().cloned());
            let mut properties = entry.as_object().cloned().unwrap_or_default();
            properties.remove("role");
            properties.remove("roles");
            placed.push(serde_json::json!({
                "device": name,
                "roles": known,
                "properties": properties,
            }));
        }
        if !refused.is_empty() {
            tracing::warn!(
                refused = ?refused,
                "device roles not in the vocabulary - refused; add them to the vocabulary if they are real"
            );
        }
        if !placed.is_empty() {
            out.insert("devices".into(), Value::Array(placed));
        }
    }

    names.sort();
    names.dedup();
    // A name the vocabulary does not know is **refused here**, where the names are: a typo (`wiffi`
    // for `wifi`) must not become a silent absence that reads exactly like a board with no radio.
    // Refused from the *names* rather than rewritten out of the tree — one place, and the declared
    // facts stay intact for the diagnostic that has to name them.
    let mut refused: Vec<String> = Vec::new();
    for key in ["capabilities", "realized"] {
        if let Some(block) = blocks.get(key) {
            refused.extend(unknown_names(block));
        }
    }
    if !refused.is_empty() {
        names.retain(|name| !refused.contains(name));
        tracing::warn!(
            refused = ?refused,
            "capabilities not in the vocabulary - refused; add them to the vocabulary if they are real"
        );
    }
    if !names.is_empty() {
        out.insert("capabilities".into(), serde_json::json!(names));
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

#[cfg(test)]
mod seeder_input_tests {
    use super::*;

    /// A chip contributes names and nothing else; a board contributes names, its realization edges,
    /// its companion edges — and its wiring as functions, each with the assignment a BSP addresses.
    #[test]
    fn a_declared_block_becomes_seeder_input() {
        let chip = serde_json::json!({
            "capabilities": { "media": { "video": { "encode": { "codec": "h264" } } } }
        });
        assert_eq!(
            seeder_input(&chip)["capabilities"],
            serde_json::json!(["media.video.encode"]),
            "a chip names nodes; it has no edges"
        );
        assert!(seeder_input(&chip).get("realizes").is_none());

        let board = serde_json::json!({
            "realized": { "media": { "camera": { "via": "esp32p4" } } },
            "companions": [{ "chip": "esp32c6", "role": "radio" }],
            "pins": { "led": { "pin": "GPIO48" } }
        });
        let got = seeder_input(&board);
        assert_eq!(got["capabilities"], serde_json::json!(["media.camera"]));
        assert_eq!(got["realizes"][0]["capability"], "media.camera");
        assert_eq!(got["realizes"][0]["properties"]["via"], "esp32p4");
        assert_eq!(got["carries"][0]["chip"], "esp32c6");
        assert_eq!(got["carries"][0]["properties"]["role"], "radio");
        assert_eq!(got["pins"][0]["function"], "led");
        assert_eq!(got["pins"][0]["properties"]["pin"], "GPIO48");

        assert!(
            seeder_input(&serde_json::json!({})).is_null(),
            "nothing declared, nothing sent"
        );
    }

    /// A chip names nodes **and** states each capability's values: `capabilities:` becomes a
    /// `provides` list (path + the values written under it), which is where the chip-side facts live
    /// on the graph. It is the mirror of a board's `realizes` and keeps `capabilities` as names.
    #[test]
    fn a_chip_capability_becomes_a_provides_edge_with_its_values() {
        let chip = serde_json::json!({
            "capabilities": { "media": { "camera": { "interface": "mipi-csi" } } }
        });
        let got = seeder_input(&chip);
        assert_eq!(got["capabilities"], serde_json::json!(["media.camera"]));
        assert_eq!(got["provides"][0]["capability"], "media.camera");
        assert_eq!(got["provides"][0]["properties"]["interface"], "mipi-csi");
        assert!(
            got.get("realizes").is_none(),
            "a chip realizes nothing - it provides"
        );
    }
}

#[cfg(test)]
mod pin_function_tests {
    use super::*;

    /// A grouping flattens to dotted function paths and a leaf keeps its assignment — the same
    /// leaf/grouping test the capability walk uses, because a pin block nests the same way.
    #[test]
    fn grouping_and_leaves_flatten_to_function_paths() {
        let pins = serde_json::json!({
            "led": { "pin": "GPIO8", "addressable": true },
            "i2c_internal": { "sda": "GPIO12", "scl": "GPIO11" },
            "grove": { "a": { "i2c": ["GPIO2", "GPIO1"] }, "b": { "gpio": ["GPIO9", "GPIO8"] } }
        });
        let got = pin_functions(&pins);
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["grove.a", "grove.b", "i2c_internal", "led"]);
        let led = got.iter().find(|(n, _)| n == "led").expect("led");
        assert_eq!(led.1["pin"], "GPIO8");
        assert_eq!(led.1["addressable"], true);
        let grove_a = got.iter().find(|(n, _)| n == "grove.a").expect("grove.a");
        assert_eq!(grove_a.1["i2c"], serde_json::json!(["GPIO2", "GPIO1"]));
    }

    /// A bare list is a set of pins with no per-pin attributes; it is wrapped under `pins:` so it
    /// survives as an edge property rather than being dropped for having no key.
    #[test]
    fn a_bare_list_of_pins_is_wrapped() {
        let pins = serde_json::json!({ "strapping": ["GPIO2", "GPIO8", "GPIO9"] });
        let got = pin_functions(&pins);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "strapping");
        assert_eq!(
            got[0].1,
            serde_json::json!({ "pins": ["GPIO2", "GPIO8", "GPIO9"] })
        );
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    /// The refusal is the whole point: a misspelled capability is dropped from the node names while
    /// a known one beside it survives — so a typo cannot be read back as "this board has none".
    #[test]
    fn a_typod_capability_is_refused_and_a_known_one_survives() {
        let block = serde_json::json!({
            "capabilities": {
                "radio": { "wiffi": {}, "wifi": { "standard": "802.11ax" } }
            }
        });
        let got = seeder_input(&block);
        assert_eq!(
            got["capabilities"],
            serde_json::json!(["radio.wifi"]),
            "`radio.wiffi` is refused; `radio.wifi` survives"
        );

        // A block that is entirely misspelled refuses everything and names nothing — which is the
        // distinction that matters: nothing, not a wrong something.
        let bad = serde_json::json!({ "capabilities": { "radio": { "wiffi": {} } } });
        let got = seeder_input(&bad);
        assert!(
            got.get("capabilities").is_none(),
            "all refused, nothing named: {got}"
        );
    }
}

#[cfg(test)]
mod catalogue_tests {
    use super::*;

    /// The catalogue a resource's `role` is picked from: every path a device may name, grouped by
    /// category and sorted. It has to be the **same walk** [`is_known_path`] uses, or a picker could
    /// offer a name the writer refuses — so every listed path is checked against the validator.
    #[test]
    fn the_catalogue_groups_known_paths_by_category() {
        let catalogue = categorized_paths();
        assert!(!catalogue.is_empty(), "the vocabulary is not empty");

        let categories: Vec<&str> = catalogue.iter().map(|(c, _)| c.as_str()).collect();
        let mut sorted = categories.clone();
        sorted.sort();
        assert_eq!(categories, sorted, "categories are sorted");
        assert!(
            catalogue.iter().all(|(_, paths)| !paths.is_empty()),
            "no category is offered empty"
        );

        // Offer and accept are one source: nothing in the catalogue may be refused by the validator.
        for (_, paths) in &catalogue {
            for path in paths {
                assert!(is_known_path(path), "`{path}` is offered and must be known");
            }
        }

        // The nesting rule is the walk's: `media.video.encode` is a path, `media.video` is not.
        let media = catalogue
            .iter()
            .find(|(c, _)| c == "media")
            .expect("media is a category");
        assert!(media.1.iter().any(|p| p == "media.video.encode"));
        assert!(media.1.iter().any(|p| p == "media.display"));
        assert!(!media.1.iter().any(|p| p == "media.video"));

        // A light sensor names the role the VEML7700 needs: `sensing.light` is what a driver
        // provides, and `sensing.proximity` is the LTR553's other half beside it.
        let sensing = catalogue
            .iter()
            .find(|(c, _)| c == "sensing")
            .expect("sensing is a category");
        assert!(sensing.1.iter().any(|p| p == "sensing.light"));
        assert!(sensing.1.iter().any(|p| p == "sensing.proximity"));
    }
}

#[cfg(test)]
mod structure_tests {
    use super::*;

    /// The structure rule the whole vocabulary is written around: `io.usb` takes `ports`/`role`, so
    /// `{ device: true }` — the fields the board-capture model invented — is refused, and the refusal
    /// names the properties that *are* allowed.
    #[test]
    fn a_property_the_structure_does_not_name_is_refused() {
        let block = serde_json::json!({ "io": { "usb": { "device": true } } });
        let refusals = malformed_capabilities(&block);
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(
            refusals[0].contains("io.usb: unknown property `device`"),
            "the refusal names the refused property: {refusals:?}"
        );
        assert!(
            refusals[0].contains("role"),
            "the refusal names the allowed properties: {refusals:?}"
        );
    }

    /// A property of the wrong type is refused — `version: "5"` is not `version: 5`.
    #[test]
    fn a_property_of_the_wrong_type_is_refused() {
        let block = serde_json::json!({ "radio": { "bluetooth": { "version": "5" } } });
        assert_eq!(
            malformed_capabilities(&block),
            vec!["radio.bluetooth.version: expected an integer"]
        );
    }

    /// An `enum[...]` is closed: a value outside its spellings is refused, and the refusal lists
    /// them so the next round can choose one.
    #[test]
    fn an_enum_value_outside_its_options_is_refused() {
        let block = serde_json::json!({ "io": { "usb": { "role": "gadget" } } });
        let refusals = malformed_capabilities(&block);
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(
            refusals[0].contains("`gadget` is not one of host, device, otg"),
            "{refusals:?}"
        );
    }

    /// A capability is never a bare value: `radio.wifi: true` is refused, because presence has to
    /// carry its details and a bare boolean cannot say *what* is present.
    #[test]
    fn a_bare_value_where_a_mapping_belongs_is_refused() {
        let block = serde_json::json!({ "radio": { "wifi": true } });
        assert_eq!(
            malformed_capabilities(&block),
            vec!["radio.wifi: a capability is a mapping, not a bool"]
        );
    }

    /// Every structure the shipped catalogue actually writes validates — the reference the validator
    /// has to be true to. `{}` is a capability with no properties, `via:` rides on any of them, and a
    /// nested map-valued property (`tops`) and a list (`bands`) are properties of the capability.
    #[test]
    fn the_catalogue_structures_validate() {
        let board = serde_json::json!({
            "media": {
                "display": { "interface": "spi" },
                "camera": { "interface": "parallel" },
                "audio": { "in": true, "out": true }
            },
            "sensing": { "imu": {} },
            "io": {
                "usb": { "ports": 1, "role": "otg" },
                "ethernet": { "phy": "IP101GRI", "speed": "100m" },
                "buses": { "i2c": 1, "spi": 1, "uart": 1 }
            },
            "storage": { "sd": { "interface": "spi" }, "nvram": {} },
            "power": { "battery": { "charger": true } },
            "timekeeping": { "rtc": { "via": "esp32p4", "source": "rc", "backup": true } }
        });
        assert_eq!(malformed_capabilities(&board), Vec::<String>::new());

        let chip = serde_json::json!({
            "radio": {
                "wifi": { "standard": "802.11bgn", "bands": ["2.4g"] },
                "bluetooth": { "version": 5, "le": true },
                "ieee802154": { "zigbee": {}, "thread": {}, "matter": { "over": ["thread"] } }
            },
            "compute": {
                "ml": {
                    "accelerator": { "kind": "npu", "tops": { "int8": 8.0 } },
                    "runtime": "esp-dl",
                    "imports": ["onnx"]
                }
            }
        });
        assert_eq!(malformed_capabilities(&chip), Vec::<String>::new());
    }

    /// An unknown **name** is not a structure refusal: [`unknown_names`] owns it, and the two checks
    /// must not report the same line twice.
    #[test]
    fn an_unknown_name_is_left_to_unknown_names() {
        let block = serde_json::json!({ "radio": { "wiffi": { "anything": "goes" } } });
        assert_eq!(malformed_capabilities(&block), Vec::<String>::new());
        assert_eq!(unknown_names(&block), vec!["radio.wiffi"]);
    }

    /// The catalogue the prompt hands the model: every path with its structure, so it can write
    /// `io.usb: { role: device }` rather than inventing `{ device: true }`. Every offered path is one
    /// the validator accepts, or a prompt would be teaching a refusal.
    #[test]
    fn the_catalogue_carries_each_paths_structure() {
        let catalogue = capability_catalog();
        let structure = |path: &str| {
            catalogue
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, s)| s.clone())
                .unwrap_or_else(|| panic!("{path} is in the catalogue"))
        };
        assert_eq!(
            structure("io.usb"),
            "{ ports: int, role: enum[host, device, otg] }"
        );
        assert_eq!(structure("radio.wifi"), "{ bands: [str], standard: str }");
        assert_eq!(structure("radio.ieee802154.zigbee"), "{}");
        // `ml` is the capability; `accelerator` is a *property* of it, and its nested `tops` map is
        // rendered in the `{ <name>: T }` notation.
        let ml = structure("compute.ml");
        assert!(
            ml.contains(
                "accelerator: { kind: enum[npu, vector-coprocessor, gpu], tops: { <name>: float } }"
            ),
            "{ml}"
        );
        assert!(ml.contains("runtime: enum["), "{ml}");
        for (path, _) in &catalogue {
            assert!(is_known_path(path), "`{path}` is offered and must be known");
        }
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    /// The rule table, row by row, on a grammar small enough to read: two capabilities (`io.usb` with an
    /// `enum[...]`, `io.buses` with both properties being costs), one **grouping**
    /// (`radio.ieee802154` → `zigbee`/`thread`), and one capability that takes no properties. Written
    /// here rather than loaded, so a row cannot start passing because the shipped vocabulary changed.
    fn grammar() -> Value {
        serde_json::json!({
            "categories": {
                "io": {
                    "usb": { "ports": "int", "role": "enum[host, device]" },
                    "buses": { "i2c": "int" }
                },
                "radio": {
                    "ieee802154": { "zigbee": {}, "thread": {} }
                },
                "sensing": { "light": {} }
            }
        })
    }

    /// An overlay adds a category, adds a name, widens an `enum[...]` — and cannot retype a property,
    /// cannot add one to a known capability, and cannot remove anything, because "forget this" has no
    /// spelling here: absence is omission. An empty document is the grammar, not an empty grammar.
    #[test]
    fn an_overlay_adds_names_and_never_takes_one_away() {
        let additions = serde_json::json!({
            "categories": {
                "io": {
                    "usb": { "role": "enum[host, device, otg]" },
                    "buses": { "i2c": "int" }
                },
                "sensing": { "pressure": { "unit": "enum[kpa, hpa]" } },
                "power": { "battery": { "charger": "bool" } },
                "radio": { "ieee802154": { "matter": { "over": "[str]" } } }
            }
        });
        let layered = merged(&grammar(), &additions).expect("every row here is additive");

        // A category the grammar does not have, with everything under it.
        assert_eq!(layered["categories"]["power"]["battery"]["charger"], "bool");
        // A name under a category it does have, with its structure.
        assert_eq!(
            layered["categories"]["sensing"]["pressure"]["unit"],
            "enum[kpa, hpa]"
        );
        // An `enum[...]` widened: the grammar's options first, then the one the file adds.
        assert_eq!(
            layered["categories"]["io"]["usb"]["role"],
            "enum[host, device, otg]"
        );
        // Nothing subtracted: a name the file restates unchanged, and one it never mentions.
        assert_eq!(layered["categories"]["io"]["buses"]["i2c"], "int");
        assert_eq!(
            layered["categories"]["sensing"]["light"],
            serde_json::json!({})
        );
        // A **grouping** merged name by name: `matter` joins the two protocols already there.
        assert_eq!(
            layered["categories"]["radio"]["ieee802154"]["matter"]["over"],
            "[str]"
        );
        assert_eq!(
            layered["categories"]["radio"]["ieee802154"]["zigbee"],
            serde_json::json!({})
        );

        // The added names are *names* — the same walk a board's roles are resolved through. `io.buses`
        // is, and `io.buses.i2c` is not: `i2c` is a property of the capability.
        let paths = capability_paths(&layered["categories"]);
        assert!(paths.iter().any(|path| path == "io.buses"), "{paths:?}");
        assert!(
            paths.iter().any(|path| path == "power.battery"),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|path| path == "radio.ieee802154.matter"),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|path| path == "radio.ieee802154.zigbee"),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|path| path == "sensing.pressure"),
            "{paths:?}"
        );

        // A document that says nothing is no instruction: `{}`, and a category with no names.
        assert_eq!(merged(&grammar(), &serde_json::json!({})), Ok(grammar()));
        assert_eq!(
            merged(
                &grammar(),
                &serde_json::json!({ "categories": { "sensing": {} } })
            ),
            Ok(grammar())
        );

        // A retype is a change of structure, and the refusal names the path and the property.
        let retyped = serde_json::json!({ "categories": { "io": { "usb": { "ports": "str" } } } });
        let refusals = merged(&grammar(), &retyped).expect_err("a retype is not an addition");
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(refusals[0].contains("io.usb.ports"), "{refusals:?}");
        assert!(refusals[0].contains("`int`"), "{refusals:?}");

        // A property the grammar does not name is the other half of the same rule.
        let invented = serde_json::json!({ "categories": { "io": { "usb": { "speed": "str" } } } });
        let refusals = merged(&grammar(), &invented).expect_err("the capability takes no `speed`");
        assert!(
            refusals[0].contains("io.usb") && refusals[0].contains("`speed`"),
            "{refusals:?}"
        );

        // A capability cannot become a grouping, and a `null` is not a removal — both are refused
        // rather than read as "nothing to say", which is what makes removal unexpressible.
        assert!(merged(
            &grammar(),
            &serde_json::json!({ "categories": { "io": { "buses": "str" } } })
        )
        .is_err());
        assert!(merged(
            &grammar(),
            &serde_json::json!({ "categories": { "sensing": { "light": null } } })
        )
        .is_err());

        // The same line from the other side: `io.usb` is a capability with fields, so a file that states it as a block
        // of names is refused rather than silently re-read as one.
        let regrouped =
            serde_json::json!({ "categories": { "io": { "usb": { "ports": { "x": "int" } } } } });
        let refusals = merged(&grammar(), &regrouped)
            .expect_err("usb is a capability with fields, not a grouping");
        assert!(refusals[0].contains("io.usb"), "{refusals:?}");
    }

    /// The accumulator behind the graph's add path: N calls fold into **one** additions document,
    /// and the fold loses nothing a previous call added. A `null` on either side is the identity, so
    /// the first add and the absent overlay are the same arithmetic.
    #[test]
    fn accumulated_additions_fold_into_one_document() {
        let first = serde_json::json!({
            "categories": { "sensing": { "pressure": { "unit": "enum[kpa, hpa]" } } }
        });
        let second = serde_json::json!({
            "categories": {
                "sensing": { "light": {} },
                "power": { "battery": { "charger": "bool" } }
            }
        });
        let folded = accumulated(&first, &second);
        // A name only the second call states, under a category both calls name.
        assert_eq!(folded["categories"]["sensing"]["light"], serde_json::json!({}));
        // A name only the first call states survives the second.
        assert_eq!(
            folded["categories"]["sensing"]["pressure"]["unit"],
            "enum[kpa, hpa]"
        );
        // A whole category the second call adds travels too.
        assert_eq!(
            folded["categories"]["power"]["battery"]["charger"],
            "bool"
        );
        // Folding the same document again changes nothing — one additions document, not N layers.
        assert_eq!(accumulated(&folded, &first), folded);

        // `null` is no additions, on either side.
        assert_eq!(accumulated(&serde_json::Value::Null, &first), first);
        assert_eq!(accumulated(&first, &serde_json::Value::Null), first);

        // The fold is arithmetic, not judgement: a retype survives the fold and is refused by the
        // merge against the grammar, so nothing is installed.
        let retyped = serde_json::json!({ "categories": { "io": { "usb": { "ports": "str" } } } });
        let base = serde_json::json!({ "categories": { "io": { "usb": { "ports": "int" } } } });
        assert_eq!(
            accumulated(&base, &retyped)["categories"]["io"]["usb"]["ports"],
            "str"
        );
        assert!(merged(&grammar(), &accumulated(&base, &retyped)).is_err());
    }
}
