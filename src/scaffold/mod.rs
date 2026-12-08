// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! # `scaffold` — the target-rendering seam
//!
//! The shared [`ApplicationSpec`] model (`crate::app_model::application`) knows
//! *what an application is* and nothing about *how a target materializes it*.
//! This module is the seam between the two: [`ScaffoldBackend`] turns a model
//! into a [`ScaffoldPlan`] (`render`), materializes that plan on disk
//! (`scaffold`), and enforces the plan's lock/fill contract on the files the
//! fill phase (the LLM) proposes to write (`fill`).
//!
//! ## Why a sibling module and not `app_model`
//!
//! `app_model` is deliberately pure — it depends only on `serde`/`serde_yaml`
//! and std, so it can be extracted to its own crate (see
//! `docs/adr/0001-app-model-home.md`). The backend trait carries target facts
//! ([`ProjectStructure`], build-system labels) and touches the filesystem, so it
//! lives here, next to the model but not inside it.
//!
//! ## Phase 2 of the roadmap
//!
//! [`NativeBackend`] is a deliberately minimal host/native backend: it proves
//! the model↔backend seam is executable and testable, and stands as the second
//! implementation the trait needs to be a real abstraction. The full ESP-IDF
//! backend (`spire-esp32`'s `idf_projects` + `board_compat` + the target half of
//! `application_spec`) will move behind this same trait in
//! `spire-core::backends::idf`. See `docs/app-model-roadmap.md`.

use std::fs;
use std::io;
use std::path::Path;

use crate::app_model::application::ApplicationSpec;
use crate::build_types::ProjectStructure;

/// One file a backend wants written under the project root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldFile {
    /// Path relative to the project root, forward-slashed (`src/main.rs`).
    pub path: String,
    /// The file's full contents.
    pub contents: String,
    /// `true` = structural/locked: the fill phase may **not** write it.
    /// `false` = a fillable stub the fill phase may replace.
    pub structural: bool,
}

/// The static facts a backend declares about the projects it produces.
///
/// These are the answers the wizard and the fill guard need before a single
/// file is written: which build system, which structural shape, whether the
/// project is cross-compiled, and which registry targets it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendTarget {
    /// Registry ids this backend targets (e.g. `["esp-idf", "esp32s3"]`).
    pub platform_targets: Vec<String>,
    /// The build-system label (e.g. `"Cargo"`, `"CMake/IDF"`).
    pub build_system: String,
    /// The structural shape the emitted project has.
    pub structure: ProjectStructure,
    /// `true` when the project is embedded (cross-compiled), never a host build.
    pub embedded: bool,
}

impl Default for BackendTarget {
    fn default() -> Self {
        Self {
            platform_targets: Vec::new(),
            build_system: String::new(),
            structure: ProjectStructure::Native,
            embedded: false,
        }
    }
}

/// The in-memory result of rendering an [`ApplicationSpec`] for one target:
/// the files to write plus the structural contract the fill phase respects.
///
/// This mirrors the app-level `ScaffoldSpec` contract (structural files, fill
/// roots, dependency sections) but is target-neutral and produced *before* any
/// disk write — so a caller can show it, diff it, or discard it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScaffoldPlan {
    /// Every file to write: structural build/config files and fillable stubs.
    pub files: Vec<ScaffoldFile>,
    /// Paths (relative to the root) that are structural/locked.
    pub structural_files: Vec<String>,
    /// Source roots the fill phase may write files + subdirectories under.
    pub fill_roots: Vec<String>,
    /// Build-config dependency sections editable only via `declare_dependencies`.
    pub dependency_sections: Vec<String>,
    /// The target facts this plan was rendered for.
    pub target: BackendTarget,
}

impl ScaffoldPlan {
    /// Whether `path` is a structural/locked file.
    pub fn is_locked(&self, path: &str) -> bool {
        self.structural_files.iter().any(|p| p == path)
    }

    /// Whether the fill phase may write `path`: it must fall under a fill root
    /// and must not be a locked structural file.
    pub fn may_fill(&self, path: &str) -> bool {
        if self.is_locked(path) {
            return false;
        }
        self.fill_roots.iter().any(|root| {
            let root = root.trim_end_matches('/');
            path == root || path.starts_with(&format!("{root}/"))
        })
    }
}

/// The seam between the shared model and a concrete target's rendering.
///
/// A backend turns an [`ApplicationSpec`] into a [`ScaffoldPlan`] (`render`),
/// materializes that plan under a project root (`scaffold`), and enforces the
/// plan's lock/fill contract on writes the fill phase proposes (`fill`). The
/// model stays target-agnostic; everything target-specific lives on the far
/// side of this trait.
pub trait ScaffoldBackend: Send + Sync {
    /// The target facts this backend produces (build system, structure,
    /// embeddedness, platform targets).
    fn target(&self) -> BackendTarget;

    /// Render the model into an in-memory plan. **Pure**: no disk writes.
    ///
    /// `project_name` is the directory/manifest name the caller chose; a backend
    /// that needs no name may ignore it.
    fn render(&self, spec: &ApplicationSpec, project_name: &str) -> ScaffoldPlan;

    /// Materialize a plan under `root`: write every file, creating parent dirs.
    ///
    /// The default writes each [`ScaffoldFile`] verbatim; a backend overrides it
    /// only when materialization is more than a plain write.
    fn scaffold(&self, root: &Path, plan: &ScaffoldPlan) -> io::Result<()> {
        for file in &plan.files {
            write_file(root, &file.path, &file.contents)?;
        }
        Ok(())
    }

    /// Apply writes the fill phase proposes, enforcing the plan's contract.
    ///
    /// A proposed write is refused if it targets a locked structural path or
    /// falls outside every fill root; accepted writes are materialized. Returns
    /// the rejected paths, in the order proposed (empty = all allowed).
    fn fill(
        &self,
        root: &Path,
        plan: &ScaffoldPlan,
        writes: &[ScaffoldFile],
    ) -> io::Result<Vec<String>> {
        let mut refused = Vec::new();
        for write in writes {
            if plan.may_fill(&write.path) {
                write_file(root, &write.path, &write.contents)?;
            } else {
                refused.push(write.path.clone());
            }
        }
        Ok(refused)
    }
}

/// Write `contents` to `root/path`, creating parent directories as needed.
fn write_file(root: &Path, path: &str, contents: &str) -> io::Result<()> {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&full, contents)
}

/// A minimal **host/native** backend, used to prove the model↔backend seam
/// before the ESP-IDF backend is lifted out of `spire-esp32`.
///
/// It writes the composition itself (`composition.spire`, structural) as the
/// project's source of truth, a one-line `README.md`, and a fillable
/// `src/main.rs` stub. It is deliberately not a real code generator: its job is
/// to make the seam executable and testable, not to emit a runnable program.
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeBackend;

impl ScaffoldBackend for NativeBackend {
    fn target(&self) -> BackendTarget {
        BackendTarget {
            platform_targets: vec!["host".to_string()],
            build_system: "Cargo".to_string(),
            structure: ProjectStructure::Native,
            embedded: false,
        }
    }

    fn render(&self, spec: &ApplicationSpec, project_name: &str) -> ScaffoldPlan {
        let composition = serde_yaml::to_string(spec).unwrap_or_default();
        let composition_path = "composition.spire".to_string();
        let readme_path = "README.md".to_string();
        let main_path = "src/main.rs".to_string();

        let readme = format!(
            "# {project_name}\n\nA {framework} application: {units} unit(s), {messages} message declaration(s).\n",
            framework = spec.framework.as_str(),
            units = spec.units.len(),
            messages = spec.messages.len(),
        );
        let main = format!(
            "fn main() {{\n    // Fill: wire {units} unit(s) for {project_name}.\n}}\n",
            units = spec.units.len(),
        );

        ScaffoldPlan {
            files: vec![
                ScaffoldFile {
                    path: composition_path.clone(),
                    contents: composition,
                    structural: true,
                },
                ScaffoldFile {
                    path: readme_path.clone(),
                    contents: readme,
                    structural: true,
                },
                ScaffoldFile {
                    path: main_path,
                    contents: main,
                    structural: false,
                },
            ],
            structural_files: vec![composition_path, readme_path],
            fill_roots: vec!["src".to_string()],
            dependency_sections: vec!["[dependencies]".to_string()],
            target: self.target(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal valid spec, built through serde so the test never enumerates
    /// every [`Unit`](crate::app_model::application::Unit) field.
    fn sample_spec() -> ApplicationSpec {
        serde_json::from_str(
            r#"{
                "framework": "actors",
                "board": { "chip": "esp32" },
                "units": [ { "id": "greeter", "kind": "actor" } ]
            }"#,
        )
        .expect("minimal spec parses")
    }

    #[test]
    fn native_target_metadata() {
        let t = NativeBackend.target();
        assert_eq!(t.build_system, "Cargo");
        assert_eq!(t.structure, ProjectStructure::Native);
        assert!(!t.embedded);
    }

    #[test]
    fn render_produces_locked_and_fillable_files() {
        let plan = NativeBackend.render(&sample_spec(), "demo");
        // Structural files are locked; the stub is fillable.
        let composition = plan
            .files
            .iter()
            .find(|f| f.path == "composition.spire")
            .expect("composition rendered");
        assert!(composition.structural);
        assert!(plan.is_locked("composition.spire"));
        let main = plan
            .files
            .iter()
            .find(|f| f.path == "src/main.rs")
            .expect("main rendered");
        assert!(!main.structural);
        // Fill contract.
        assert_eq!(plan.fill_roots, vec!["src".to_string()]);
        assert_eq!(plan.target.build_system, "Cargo");
    }

    #[test]
    fn render_is_object_safe() {
        // The whole point of the seam: the model can be rendered through a trait
        // object, so a caller can pick a backend at runtime.
        let backend: &dyn ScaffoldBackend = &NativeBackend;
        let plan = backend.render(&sample_spec(), "demo");
        assert!(!plan.files.is_empty());
    }

    #[test]
    fn scaffold_writes_every_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plan = NativeBackend.render(&sample_spec(), "demo");
        NativeBackend.scaffold(dir.path(), &plan).expect("scaffold");

        for file in &plan.files {
            let written = std::fs::read_to_string(dir.path().join(&file.path))
                .unwrap_or_else(|_| panic!("{} written", file.path));
            assert_eq!(written, file.contents, "{} contents match", file.path);
        }
    }

    #[test]
    fn fill_enforces_lock_and_fill_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plan = NativeBackend.render(&sample_spec(), "demo");

        let writes = vec![
            ScaffoldFile {
                path: "composition.spire".to_string(),
                contents: "tampered".to_string(),
                structural: false,
            },
            ScaffoldFile {
                path: "lib/other.rs".to_string(),
                contents: "outside".to_string(),
                structural: false,
            },
            ScaffoldFile {
                path: "src/greeter.rs".to_string(),
                contents: "filled".to_string(),
                structural: false,
            },
        ];

        let refused = NativeBackend
            .fill(dir.path(), &plan, &writes)
            .expect("fill runs");

        // Locked structural file + out-of-root file are refused; the src/ write lands.
        assert_eq!(
            refused,
            vec!["composition.spire".to_string(), "lib/other.rs".to_string()]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/greeter.rs")).unwrap(),
            "filled"
        );
        assert!(!dir.path().join("composition.spire").exists());
    }
}


