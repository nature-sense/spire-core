// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! The **installed** overlay: `install()` is a process-global, so its tests live in a test binary of
//! their own rather than beside the module.
//!
//! Not a preference — a measurement. The lib's unit tests run in one process and read the vocabulary
//! from several threads at once (`the_catalogue_carries_each_paths_structure` takes a catalogue and then
//! asks [`is_known_path`] about every path in it), so an install landing between those two reads
//! makes one test observe two grammars. Here the process holds only these two tests, which take a
//! lock in turn, so what one installs cannot be what the other asserts about.
//!
//! The merge rule itself is unit-tested as a pure function (`overlay_tests` in
//! `app_model/capability_vocabulary.rs`); what is here is the half that writes the process-global.

use spire_core::app_model::capability_vocabulary::{
    capability_catalog, categorized_paths, install, is_known_path, malformed_capabilities,
    unknown_device_roles, unknown_names,
};

/// The overlay is installed per process, so the two tests here take turns.
static OVERLAY: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    OVERLAY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Puts the embedded grammar back on drop, so a name installed by one test cannot reach the next
/// one's expectations — the structure `SeedDirGuard` uses for `$SPIRE_PLATFORM_DIR`.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        install("").expect("an empty document always installs");
    }
}

/// The BMP280, through the door a person uses: `sensing.pressure` is **not** in the shipped
/// vocabulary, so a board that declares the part is refused with the path named until the name is
/// installed — and then accepted, with the structure the overlay states.
#[test]
fn a_refused_overlay_installs_nothing_and_the_floor_stands() {
    let _exclusive = exclusive();
    let additions = "\
categories:
  sensing:
    pressure: { unit: \"enum[kpa, hpa]\" }
  io:
    usb: { ports: str }
";
    let refusals = install(additions).expect_err("the second entry retypes a property");
    assert!(
        refusals
            .iter()
            .any(|refusal| refusal.contains("io.usb.ports")),
        "the refusal names the path it refuses: {refusals:?}"
    );
    // The first entry is not installed: nothing of a refused file is.
    assert!(!is_known_path("sensing.pressure"), "nothing was installed");
    // And the floor is exactly as it was — `io.usb` is still known, `ports` still an integer.
    assert!(is_known_path("io.usb"), "the embedded grammar still stands");
    assert_eq!(
        malformed_capabilities(&serde_json::json!({ "io": { "usb": { "ports": 1 } } })),
        Vec::<String>::new()
    );
    assert_eq!(
        malformed_capabilities(&serde_json::json!({ "io": { "usb": { "ports": "1" } } })),
        vec!["io.usb.ports: expected an integer"]
    );
}

/// One tree, so an installed name reaches **every** reader at once: the validator, the picker's
/// grouping, the prompt's catalogue (with its structure rendered) and the device-role check. That is what
/// stops a picker offering what a validator refuses — the failure this phase's two seams would
/// otherwise have to keep in sync by hand.
#[test]
fn an_installed_name_reaches_every_reader_at_once() {
    let _exclusive = exclusive();
    let bmp280 = serde_json::json!({ "sensing": { "pressure": { "unit": "kpa" } } });
    // The floor first, so the test cannot pass on a grammar that already had the name.
    assert_eq!(unknown_names(&bmp280), vec!["sensing.pressure"]);

    install(
        "\
categories:
  sensing:
    pressure: { unit: \"enum[kpa, hpa]\" }
",
    )
    .expect("the overlay is additive");
    let _restore = Restore;

    assert!(is_known_path("sensing.pressure"));
    let sensing = categorized_paths()
        .into_iter()
        .find(|(category, _)| category == "sensing")
        .expect("sensing is a category");
    assert!(
        sensing.1.iter().any(|path| path == "sensing.pressure"),
        "a picker offers the name it validates: {:?}",
        sensing.1
    );

    // The prompt gets the structure it must write, rendered in the same shorthand as the file.
    let catalogue = capability_catalog();
    let structure = catalogue
        .iter()
        .find(|(path, _)| path == "sensing.pressure")
        .map(|(_, structure)| structure.as_str());
    assert_eq!(structure, Some("{ unit: enum[kpa, hpa] }"));

    // Known, well-structured, and refused in the structure's own terms — a name a person added is checked
    // exactly as strictly as one that shipped.
    assert_eq!(unknown_names(&bmp280), Vec::<String>::new());
    assert_eq!(malformed_capabilities(&bmp280), Vec::<String>::new());
    assert!(unknown_device_roles(&serde_json::json!({
        "bmp280": { "role": "sensing.pressure" }
    }))
    .is_empty());
    assert_eq!(
        malformed_capabilities(&serde_json::json!({
            "sensing": { "pressure": { "unit": "psi" } }
        })),
        vec!["sensing.pressure.unit: `psi` is not one of kpa, hpa"]
    );
}
