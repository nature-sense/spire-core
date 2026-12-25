// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! MemoryGraphActor — backed by SeleneDB's `GraphDb` with GQL persistence.
//!
//! This actor is the sole data store for the system, owning graph nodes, edges,
//! and vector embeddings. All storage is delegated to `GraphDb` (SeleneDB),
//! which provides lock-free reads, serialized writes, and optional WAL persistence.
//!
//! All data access is through GQL statements via `execute_gql_write` and
//! `execute_gql_query`. No low-level SharedGraph API is used.
//!
//! # ID Mapping
//!
//! The external API uses UUID-based `String` IDs (for compatibility with the
//! TypeScript extension), while SeleneDB uses compact `u64` IDs (`NodeId`/`EdgeId`).
//! This actor maintains a bidirectional mapping between the two, stored as
//! properties on the nodes/edges themselves.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use geo::BoundingRect;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};
use uuid::Uuid;

use selene_db_core::value::Value;
use selene_db_core::vector::VectorMetric;
use selene_db_graph::VectorIndexKind;

use spire_actor::Actor;

use crate::graph::GraphDb;
use crate::models::embedding::Embedder;

/// Canonical cross-compilation platform definitions cross the crate boundary
/// as generic JSON (`{ "id", "name", "properties": {flat map} }`); the typed
/// `Platform` YAML schema + view live on the caller side of that boundary.
use crate::models::memory_graph::{
    AttrNode, ContextSearchResult, DistanceScoredNode, GraphEdge, McpConfigFile,
    McpServerConfigEntry, MemoryEntry, MemoryMetadata, NodeUpdate, ProjectSnapshot, ProjectStats,
    RelationshipInput, RelationshipType, RetrievalSource, ScoredNode, SearchOptions, SpatialQuery,
    SpatialQueryResult, StreamOp, StreamOpResult, TransactionRequest, TraversalDirection,
    TraversalOptions, TraversalPath, TraversalResult,
};

// ============================================================================
// GQL Schema Constants
// ============================================================================

/// Label used for all Spire graph nodes in SeleneDB.
const LABEL_SPIRE_NODE: &str = "SpireNode";
/// Label used for config key-value storage nodes.
const LABEL_CONFIG: &str = "SpireConfig";
/// Property key for the UUID string.
const PROP_UUID: &str = "uuid";
/// Property key for the node type.
const PROP_NODE_TYPE: &str = "node_type";
/// Property key for the node subtype.
const PROP_SUBTYPE: &str = "subtype";
/// Property key for the node name.
const PROP_NAME: &str = "name";
/// Property key for the node description.
const PROP_DESCRIPTION: &str = "description";
/// Property key for the embedding ID.
const PROP_EMBEDDING_ID: &str = "embedding_id";
/// Property key for the created_at timestamp.
const PROP_CREATED_AT: &str = "created_at";
/// Property key for the updated_at timestamp.
const PROP_UPDATED_AT: &str = "updated_at";
/// Property key for the version number.
const PROP_VERSION: &str = "version";
/// Property key for the edge type.
const PROP_EDGE_TYPE: &str = "edge_type";
/// Property key for the edge weight.
const PROP_WEIGHT: &str = "weight";
/// Property key for the config value.
const PROP_CONFIG_VALUE: &str = "config_value";

/// Property a `Platform` node carries the catalogue schema it was written under — see
/// [`PLATFORM_CATALOGUE_SCHEMA`].
const PLATFORM_SCHEMA_PROP: &str = "catalogue_schema";
/// The catalogue schema [`MemoryGraphActor::store_platform_entry`] stamps on every entry it writes.
///
/// A `Platform` node **without** this marker was written by the file-derived seeder that came
/// before: a projection of a YAML file, holding a flat property map and no capability blocks. That
/// is what lets a seed tell an entry it may rewrite from the record it must leave alone. v2 is the
/// graph as the record — the node carries the entry's `blocks`, its `provenance`, its display name.
const PLATFORM_CATALOGUE_SCHEMA: i64 = 2;

/// Convert a `RelationshipType` to a valid GQL edge label string.
///
/// Unit variants (e.g. `HasDecision`) are serialized via serde and trimmed of
/// quotes, producing a valid label like `has_decision`. The `Custom(String)`
/// variant returns the inner string directly, avoiding serde's JSON object
/// serialization (`{"Custom":"HAS_BUILD_SYSTEM"}`) which would produce an
/// invalid GQL label atom.
fn relationship_type_to_gql_label(rel_type: &RelationshipType) -> String {
    match rel_type {
        RelationshipType::Custom(s) => s.clone(),
        _ => serde_json::to_string(rel_type)
            .unwrap_or_else(|_| format!("{:?}", rel_type))
            .trim_matches('"')
            .to_string(),
    }
}

/// The inverse of [`relationship_type_to_gql_label`]: the predicate a stored edge label names.
///
/// The pair has to be an involution, because the label is the *only* place an unnamed predicate is
/// kept — [`relationship_type_to_gql_label`] writes `Custom(s)` as `s` precisely so the edge can be
/// stored at all. Asking serde alone cannot answer this: the enum's `#[serde(other)] Unknown` reports
/// `Unknown` for **any** label it does not recognise, so a caller-defined predicate and a label
/// nobody ever wrote are indistinguishable, and every edge whose predicate was not given a variant
/// is lost to a reader that matches on predicates — the edge survives as a structure while losing the
/// only thing it means.
///
/// The `Unknown` arm needs no special case even though its own label would be spelled `Unknown`: a
/// label is written unquoted into the GQL, and SeleneDB's grammar rejects that word there
/// (`parse failed: expected label_atom`), so no stored edge ever carries it.
fn relationship_type_from_gql_label(label: &str) -> RelationshipType {
    match serde_json::from_value::<RelationshipType>(serde_json::Value::String(label.to_string())) {
        Ok(known) if !matches!(known, RelationshipType::Unknown) => known,
        _ => RelationshipType::Custom(label.to_string()),
    }
}

// ============================================================================

// MemoryGraphMessage Enum — 14 variants matching IMemoryGraph API
// ============================================================================

/// Messages for the MemoryGraph actor.
///
/// This actor is the sole data store for the system, owning graph nodes, edges,
/// and vector embeddings directly (no separate GraphActor or VectorActor).
pub enum MemoryGraphMessage {
    // ── Lifecycle ────────────────────────────────────────
    /// Initialize the graph database with the given data directory.
    /// Creates the GraphDb instance and rebuilds the UUID cache.
    Initialize {
        data_dir: PathBuf,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Let go of the open store, releasing its WAL writer lock.
    ///
    /// A SeleneDB store is guarded by an exclusive OS-level lock on its WAL file, so two actors
    /// cannot hold the same `data_dir` at once — a second `Initialize` on a store someone else has
    /// open fails rather than sharing it. That is what makes this message necessary: an actor that
    /// opened a store for reading (the app's library graph) has to step aside before another one
    /// claims the same store for writing (`project/open` on the library itself).
    ///
    /// The embedder is kept; the next `Initialize` reopens the store.
    Release {
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Initialize the graph for a bulk-import store: fresh stores (no existing
    /// snapshot) get a WAL-less in-memory graph whose writes avoid per-op WAL
    /// fsync (order-of-magnitude faster for 15k+ feature imports, durable via
    /// explicit `Sync` snapshots); stores that already have a snapshot are
    /// recovered normally so previously imported data loads on restart.
    InitializeInMemory {
        data_dir: PathBuf,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Initialize the embedding model.
    /// If `embedder` is provided, use it directly (avoids creating a second
    /// CandleEmbedder instance, which does blocking I/O).
    /// If `embedder` is None, creates a new one via `crate::embedder::create_embedder()`.
    InitializeEmbedder {
        model_path: Option<PathBuf>,
        embedder: Option<Arc<dyn Embedder>>,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },

    // ── Node Operations ─────────────────────────────────
    /// Store a node from the open `AttrNode` envelope. The arbitrary
    /// `node_type` string is written verbatim (no enum mapping), scalar
    /// properties inline, complex (array/object) properties SET individually.
    StoreAttrNode {
        node: AttrNode,
        reply_to: tokio::sync::oneshot::Sender<Result<AttrNode>>,
    },
    /// Upsert an `AttrNode`: reuse the existing UUID when a node with the same
    /// (node_type, subtype, name) already exists so relationships stay valid.
    MergeAttrNode {
        node: AttrNode,
        reply_to: tokio::sync::oneshot::Sender<Result<AttrNode>>,
    },
    /// Read a node back as the open `AttrNode` envelope, preserving the
    /// arbitrary `node_type` discriminator.
    GetAttrNode {
        id: String,
        reply_to: tokio::sync::oneshot::Sender<Result<Option<AttrNode>>>,
    },
    /// Query nodes as the open `AttrNode` envelope. Filters on the arbitrary
    /// `node_type` string, subtype and/or name; `limit` caps the result set.
    QueryAttrNodes {
        node_type: Option<String>,
        subtype: Option<String>,
        name: Option<String>,
        limit: Option<u32>,
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<AttrNode>>>,
    },
    /// Query nodes by subtype **and arbitrary scalar property equalities**, e.g.
    /// `[("domain", "esp-rs-book")]`.
    ///
    /// `QueryAttrNodes` can only filter on node_type / subtype / name, so a caller that needs "this
    /// domain's chunks" had to read a store-wide slice and drop the other domains in-process. That
    /// works for one corpus and fails quietly for several: a 37-chunk corpus in a 19,799-chunk store
    /// never appeared in the slice, so every query scoped to it returned nothing while `ListDomains`
    /// counted its chunks. Filtering in the graph costs one `WHERE` clause and returns only the rows
    /// the caller can use.
    QueryAttrNodesWhere {
        subtype: Option<String>,
        /// `(property, value)` equality pairs, ANDed. Values are compared as
        /// stored strings, so pass the same text the node was written with.
        props: Vec<(String, String)>,
        limit: Option<u32>,
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<AttrNode>>>,
    },
    UpdateNode {
        id: String,
        updates: NodeUpdate,
        reply_to: tokio::sync::oneshot::Sender<Result<AttrNode>>,
    },
    DeleteNode {
        id: String,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },

    // ── Relationship Operations ──────────────────────────
    CreateRelationship {
        rel: RelationshipInput,
        reply_to: tokio::sync::oneshot::Sender<Result<GraphEdge>>,
    },
    GetRelationships {
        node_id: String,
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<GraphEdge>>>,
    },
    DeleteRelationship {
        id: String,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },

    // ── Traversal ────────────────────────────────────────
    Traverse {
        start_node_id: String,
        options: TraversalOptions,
        reply_to: tokio::sync::oneshot::Sender<Result<TraversalResult>>,
    },

    // ── Context & Memory ─────────────────────────────────
    GetProjectContext {
        reply_to: tokio::sync::oneshot::Sender<Result<ProjectSnapshot>>,
    },
    SearchContext {
        query: String,
        options: Option<SearchOptions>,
        reply_to: tokio::sync::oneshot::Sender<Result<ContextSearchResult>>,
    },
    AddMemory {
        text: String,
        metadata: Option<MemoryMetadata>,
        reply_to: tokio::sync::oneshot::Sender<Result<MemoryEntry>>,
    },
    Recall {
        query: String,
        limit: Option<usize>,
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<MemoryEntry>>>,
    },
    /// Batch-embed texts with the initialized embedder (used by importers to
    /// attach embeddings to the nodes they store).
    EmbedTexts {
        texts: Vec<String>,
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<Vec<f32>>>>,
    },
    /// Attach an embedding vector to an already-stored node (backfill for data
    /// imported before embeddings were enabled).
    SetNodeEmbedding {
        id: String,
        vector: Vec<f32>,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Batched form of [`SetNodeEmbedding`] — one message updates many nodes,
    /// which is far cheaper than one actor round-trip per node during backfill.
    SetNodeEmbeddings {
        items: Vec<(String, Vec<f32>)>,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Rebuild the vector search indexes (required after bulk `SET` of the
    /// `embedding` property so `exact_vector_search` can see the values).
    RebuildVectorIndexes {
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Ensure a durable (label, property) vector index exists for node
    /// embeddings (SpireNode.embedding @ 384-d). Registering the index makes
    /// Selene store numeric-list `SET`s as typed vectors.
    EnsureEmbeddingVectorIndex {
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },

    // ── Spatial Queries ─────────────────────────────────
    /// Run a spatial predicate over nodes that carry spatial properties
    /// (`latitude`/`longitude` points, or `min_lng`/`min_lat`/`max_lng`/
    /// `max_lat` bounding boxes with optional `geometry`). See
    /// `crate::spatial` for the coordinate convention.
    SpatialQuery {
        query: SpatialQuery,
        node_type: Option<String>,
        subtype: Option<String>,
        limit: Option<usize>,
        reply_to: tokio::sync::oneshot::Sender<Result<SpatialQueryResult>>,
    },

    // ── Config Storage ───────────────────────────────────
    SetConfig {
        key: String,
        value: serde_json::Value,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    GetConfig {
        key: String,
        reply_to: tokio::sync::oneshot::Sender<Result<Option<serde_json::Value>>>,
    },

    // ── MCP Config Storage ───────────────────────────────
    /// Bootstrap MCP server config from a JSON file into the graph.
    /// Reads the file, parses it, deletes any existing SpireMcpConfig nodes,
    /// and stores each server as a new SpireMcpConfig node (sync semantics).
    BootstrapMcpConfig {
        config_path: PathBuf,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Get all MCP server config entries from the graph.
    GetMcpConfig {
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<McpServerConfigEntry>>>,
    },

    // ── Platform Config Storage ─────────────────────────
    /// Import platform definitions from the catalogue files the caller read. Each entry is
    /// `{ "id", "name", "properties": {flat map} }`, and an entry may also carry a
    /// `"capability_blocks"` key: the entry's declared capabilities, **already flattened** into
    /// `capabilities` (node names), `realizes` (boards) and `provides` (chips) and `carries` (edges,
    /// each with its values), and `pins` (a board's wiring: one entry per declared function, for a
    /// `Pin` node and a `pins` edge each). Flattened on the other side because it has to be — the
    /// caller depends on this crate, so this handler cannot walk their tree and is a **writer**
    /// by construction.
    ///
    /// **Create-if-missing, and nothing is deleted.** The graph is the catalogue; a seed is an
    /// import of files that used to be the master, so an entry the graph already holds under the
    /// current schema is the record and is left exactly as it is. The one entry a seed may rewrite
    /// is a legacy one — a node written before the graph was the record, which carries no schema
    /// marker and no capability blocks of its own ([`PLATFORM_CATALOGUE_SCHEMA`]). That is also why
    /// no capability, pin or device node is thrown away up front: a capability is shared by every
    /// entry that declares it, so deleting one would take a *live* entry's edges with it.
    ///
    /// For a single entry's edit there is [`MemoryGraphMessage::UpsertPlatform`], which replaces
    /// exactly one entry through the same writer.
    BootstrapPlatforms {
        platforms: Vec<serde_json::Value>,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Write **one** catalogue entry — its node, the capability nodes it names and the edges that
    /// carry what it declares — replacing whatever the graph held for that id.
    ///
    /// The payload is one element of [`BootstrapPlatforms`]'s list (`{ "id", "name", "properties":
    /// {flat map}, "capability_blocks": <flattened> }`). This is the catalogue's single-entry write:
    /// a capture (`platform/write`), a board's picture (`platform/set_image`) — as
    /// `BootstrapPlatforms` is its import from files. The entry's own nodes are removed first
    /// (`remove_platform_entry`), so a rewrite cannot leave a pin, a part or an edge the entry no
    /// longer declares; capability nodes, being shared, are ensured rather than rewritten.
    ///
    /// The one thing this handler does **not** clean is a `via` edge (capability → chip) the entry
    /// declared before and no longer does: an edge does not record which entry declared it, so the
    /// caller that knows the declarations reconciles it
    /// (`spire_esp32::platform_write::publish`).
    UpsertPlatform {
        platform: serde_json::Value,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Get all platform definitions from the graph as generic JSON nodes
    /// (`{ "id", "name", "properties": {flat map} }`); the caller rebuilds its
    /// typed `Platform` view from the properties.
    GetPlatforms {
        reply_to: tokio::sync::oneshot::Sender<Result<Vec<serde_json::Value>>>,
    },

    // ── Batch / Atomic Operations ─────────────────────────
    /// Seed the graph with intent definitions from a JSON file.
    /// Reads the file, parses it, and stores each intent as a SpireNode.
    SeedIntents {
        config_path: PathBuf,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Atomically update a node (delete + insert as one unit).
    /// Safer than the current two-step approach — if the INSERT fails,
    /// the DELETE is rolled back and the node is unchanged.
    AtomicUpdateNode {
        id: String,
        updates: NodeUpdate,
        reply_to: tokio::sync::oneshot::Sender<Result<AttrNode>>,
    },
    /// Execute an atomic batch of arbitrary GQL statements.
    BatchGql {
        statements: Vec<String>,
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Open a transaction stream for atomic multi-operation batches.
    ///
    /// Returns an `mpsc::Sender<TransactionRequest>` that the caller can use
    /// to push individual operations. Each operation gets a per-op response
    /// via its embedded `oneshot::Sender`. The stream is closed by sending
    /// `StreamOp::Commit` or `StreamOp::Rollback`, or by dropping the sender.
    /// On sender drop without explicit Commit/Rollback, the transaction is
    /// committed automatically (RAII-style, matching `GraphDbTransaction`).
    OpenTransactionStream {
        reply_to: tokio::sync::oneshot::Sender<mpsc::Sender<TransactionRequest>>,
    },

    // ── Maintenance ──────────────────────────────────────
    Sync {
        reply_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
}

// ============================================================================
// MemoryGraphActor
// ============================================================================

/// The sole data store actor, backed by SeleneDB's `GraphDb`.
///
/// Owns graph nodes, edges, and vector embeddings via `GraphDb`.
/// All metadata is persisted directly in SeleneDB using GQL statements.
/// No separate GraphActor or VectorActor — all operations are handled inline.
///
/// Enforces schema constraints:
/// - Unique `(type, name)` per node
/// - Referential integrity for relationships (from_id / to_id must exist)
/// - Acyclic `depends_on` relationships
pub struct MemoryGraphActor {
    /// The SeleneDB-backed graph database.
    graph_db: Option<Arc<GraphDb>>,

    /// Embedder for text → vector generation.
    embedder: Option<Arc<dyn Embedder>>,

    /// Data directory for snapshot persistence.
    /// Set during `Initialize` and used by `Sync` to write snapshots.
    data_dir: Option<PathBuf>,

    /// Channel sender for debounced snapshot scheduling.
    /// Each write mutation sends a unit value through this channel;
    /// a background task receives it, debounces for 2 seconds, then
    /// writes a snapshot to disk.
    snapshot_tx: Option<mpsc::UnboundedSender<()>>,

    /// Handle to the background snapshot task, so it can be aborted
    /// on drop if needed.
    snapshot_task_handle: Option<tokio::task::JoinHandle<()>>,
}

impl Default for MemoryGraphActor {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryGraphActor {
    pub fn new() -> Self {
        let (snapshot_tx, _snapshot_rx) = mpsc::unbounded_channel::<()>();
        Self {
            graph_db: None,
            embedder: None,
            data_dir: None,
            snapshot_tx: Some(snapshot_tx),
            snapshot_task_handle: None,
        }
    }

    /// Initialize the graph database from a data directory.
    ///
    /// Uses `GraphDb::recover()` to restore from the latest snapshot + WAL,
    /// providing cross-session persistence. If no snapshot exists, this falls
    /// back to an empty WAL-backed graph (equivalent to `new_with_wal`).
    ///
    /// If recovery fails (e.g., WAL/snapshot sequence mismatch after a crash),
    /// this method cleans up stale persistence files and starts fresh with a
    /// new WAL-backed graph. This ensures the system can always start even
    /// after a corrupted or inconsistent persistence state.
    fn init_graph(&mut self, data_dir: &PathBuf) -> Result<()> {
        let graph_id = selene_db_core::identity::GraphId::new(1);

        // Attempt recovery from existing snapshot + WAL
        let graph_db = match GraphDb::recover(data_dir, graph_id) {
            Ok(db) => {
                info!(
                    "MemoryGraph: graph database recovered from: {}",
                    data_dir.display()
                );
                Arc::new(db)
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(
                    "MemoryGraph: recovery failed ({}), attempting clean start",
                    msg
                );

                let mismatch = msg.contains("wal snapshot sequence")
                    && msg.contains("does not match applied snapshot");

                if mismatch {
                    warn!("MemoryGraph: WAL/snapshot sequence mismatch detected — removing stale WAL, re-baselining");
                    let wal_path = data_dir.join("wal.log");
                    if wal_path.exists() {
                        std::fs::remove_file(&wal_path).map_err(|e| {
                            anyhow::anyhow!("Failed to remove stale WAL file: {}", e)
                        })?;
                        info!("MemoryGraph: removed stale WAL file: {:?}", wal_path);
                    }
                    let spire_wal_path = data_dir.join("spire.wal");
                    if spire_wal_path.exists() {
                        std::fs::remove_file(&spire_wal_path).map_err(|e| {
                            anyhow::anyhow!("Failed to remove stale spire.wal: {}", e)
                        })?;
                        info!("MemoryGraph: removed stale spire.wal: {:?}", spire_wal_path);
                    }
                }

                info!("MemoryGraph: recovering graph from: {} (stale WAL removed, snapshots preserved)", data_dir.display());
                let fresh_db = GraphDb::recover(data_dir, graph_id)
                    .map_err(|e| anyhow::anyhow!("Failed to recover fresh graph: {}", e))?;
                let fresh_db = Arc::new(fresh_db);

                if mismatch {
                    // Heal the divergent state: unify the snapshot sequence with
                    // the freshly reset WAL and publish a MANIFEST so recovery
                    // never hard-fails on the epoch cross-check again.
                    if let Err(e) = fresh_db.rebaseline_after_recovery(data_dir) {
                        warn!("MemoryGraph: re-baseline after mismatch failed: {}", e);
                    }
                }

                fresh_db
            }
        };

        self.graph_db = Some(graph_db.clone());
        self.data_dir = Some(data_dir.clone());

        let (new_tx, snapshot_rx) = mpsc::unbounded_channel::<()>();
        self.snapshot_tx = Some(new_tx);
        let handle = Self::spawn_snapshot_task(data_dir.clone(), graph_db, snapshot_rx);
        self.snapshot_task_handle = Some(handle);

        Ok(())
    }

    /// Drop this actor's handle to the open store, releasing its WAL writer lock.
    ///
    /// The snapshot task holds its own `Arc<GraphDb>`, so stopping it is part of releasing the
    /// store: aborting and **awaiting** it guarantees the task's future — and with it that `Arc` —
    /// is gone before `graph_db` is dropped. Without the await, the lock would outlive the handle
    /// for however long the task happened to live, and the next `Initialize` on the same directory
    /// would fail against a lock nobody is using.
    async fn release_graph(&mut self) {
        self.snapshot_tx = None;
        if let Some(handle) = self.snapshot_task_handle.take() {
            handle.abort();
            // `JoinError::Cancelled` is the expected outcome; nothing is left to log.
            let _ = handle.await;
        }
        self.graph_db = None;
        self.data_dir = None;
    }

    /// Initialize a WAL-less in-memory graph bound to `data_dir` for snapshot
    /// persistence. Writes are pure in-memory (no per-op WAL fsync) — an order
    /// of magnitude faster for bulk imports; durability comes from explicit
    /// `Sync` snapshots.
    fn init_graph_in_memory(&mut self, data_dir: &PathBuf) -> Result<()> {
        let graph_db = Arc::new(
            GraphDb::new_in_memory()
                .map_err(|e| anyhow::anyhow!("Failed to create in-memory graph: {e}"))?,
        );

        self.graph_db = Some(graph_db.clone());
        self.data_dir = Some(data_dir.clone());

        let (new_tx, snapshot_rx) = mpsc::unbounded_channel::<()>();
        self.snapshot_tx = Some(new_tx);
        let handle = Self::spawn_snapshot_task(data_dir.clone(), graph_db, snapshot_rx);
        self.snapshot_task_handle = Some(handle);

        info!(
            "MemoryGraph: in-memory graph initialized (snapshots at: {})",
            data_dir.display()
        );
        Ok(())
    }

    /// Initialize the embedding model.
    fn init_embedder(
        &mut self,
        _model_path: Option<PathBuf>,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Result<()> {
        if let Some(emb) = embedder {
            info!("MemoryGraph: using provided embedder");
            self.embedder = Some(emb);
        } else {
            let emb = crate::embedder::create_embedder()
                .map_err(|e| anyhow::anyhow!("Failed to create embedding model: {}", e))?;
            info!("MemoryGraph: embedding model loaded");
            self.embedder = Some(emb);
        }
        Ok(())
    }

    // ─── GQL Helpers ──────────────────────────────────────────────────────

    /// Escape a string value for use in a GQL literal (single-quoted).
    fn gql_escape(s: &str) -> String {
        s.replace('\\', "\\\\").replace('\'', "\\'")
    }

    /// Parse the bare numeric row id out of a vector-search hit id, which
    /// Selene stringifies as `NodeId(<n>)`.
    fn vector_hit_row_id(hit_id: &str) -> Option<u64> {
        hit_id
            .strip_prefix("NodeId(")
            .and_then(|s| s.strip_suffix(')'))
            .and_then(|s| s.parse().ok())
    }

    /// Build a GQL property map string from a list of (key, value) pairs.
    fn gql_props(props: &[(&str, &str)]) -> String {
        let parts: Vec<String> = props
            .iter()
            .map(|(k, v)| format!("{}: '{}'", k, Self::gql_escape(v)))
            .collect();
        format!("{{{}}}", parts.join(", "))
    }

    /// Build the GQL property parts for an edge written from a `RelationshipInput`: the metadata
    /// **every** reader requires, plus the caller's own `properties` and `weight`.
    ///
    /// The metadata is not optional detail: `parse_edge_from_row` treats `uuid` and `edge_type` as
    /// mandatory (`?` on each), so an edge stored without them is written to the graph and then
    /// silently dropped by every read.
    ///
    /// The caller's `properties` are rendered one literal each, exactly as
    /// [`Self::store_capability_edge_via_gql`] renders a capability edge's, so a scalar keeps its
    /// type and an array/object takes the one encoding the parser accepts (see
    /// [`Self::format_value_as_gql`]). The three writers that take a `RelationshipInput` used to
    /// ignore `properties` outright — a caller that named its own keys handed them to a writer that
    /// never read them. Nothing catches that from the read side: the read path reconstructs the
    /// non-metadata keys it *finds*, so a key that was never stored is indistinguishable from one
    /// that was, and only a store that has to hand the value back can tell the difference.
    ///
    /// `weight`, meanwhile, is still interpolated as **text** (`weight: '0.8'`) although the read
    /// path accepts only a numeric literal for it, so a stored weight reads back as `None` and every
    /// caller that passes one has been passing it to the void. Kept as-is here on purpose: making it
    /// a number changes the type of an existing on-disk column, which is a migration decision and
    /// not one to take inside a read-back fix (see ISSUES.md, "the weight written as text").
    ///
    /// Property **keys** are inlined unquoted, as they are everywhere else in this file, so a key
    /// must spell an identifier for the same reason a predicate must (`kind` and `name` do):
    /// the parser sees `my-key: 'v'` as a syntax error, which is the open defect recorded against
    /// predicates written as bare labels. The four metadata names above belong to the writer, so a
    /// caller property spelled `uuid`, `edge_type`, `weight` or `created_at` is shadowed here and
    /// filtered out on the way back.
    fn edge_props_parts(rel: &RelationshipInput, uuid: &str, created_at: &str) -> Vec<String> {
        let mut parts: Vec<String> = vec![
            format!("{}: '{}'", PROP_UUID, Self::gql_escape(uuid)),
            format!(
                "{}: '{}'",
                PROP_EDGE_TYPE,
                Self::gql_escape(&relationship_type_to_gql_label(&rel.edge_type))
            ),
            format!("{}: '{}'", PROP_CREATED_AT, Self::gql_escape(created_at)),
        ];

        if let Some(weight) = rel.weight {
            parts.push(format!("{}: '{}'", PROP_WEIGHT, weight));
        }

        for (key, value) in rel.properties.iter().flatten() {
            parts.push(format!("{}: {}", key, Self::format_value_as_gql(value)));
        }

        parts
    }

    /// Format a `serde_json::Value` as a native GQL literal.
    ///
    /// SeleneDB's GQL parser only accepts SCALAR literals in `SET`/`INSERT`
    /// property maps — list (`[...]`) and object (`{...}`) literals fail with
    /// `expected prop_ident`. Arrays/objects are therefore serialized to a
    /// JSON-encoded single-quoted string (preserving the data as a scalar
    /// text property), so graph writes with structured properties (e.g.
    /// StepDefinition `arg_template`, `depends_on`) never break the parser.
    fn format_value_as_gql(val: &serde_json::Value) -> String {
        match val {
            serde_json::Value::String(s) => format!("'{}'", Self::gql_escape(s)),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Null => "null".to_string(),
            // Complex values: emit as a JSON-encoded scalar string literal.
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                let json = serde_json::to_string(val).unwrap_or_else(|_| "null".to_string());
                format!("'{}'", Self::gql_escape(&json))
            }
        }
    }

    /// Envelope variant of `parse_node_from_ref_row` — resolves a `NodeRef`
    /// binding into an open `AttrNode` via its resolved properties.
    fn attr_node_from_ref_row(
        row: &selene_db_gql::runtime::Binding,
        table: &selene_db_gql::runtime::BindingTable,
        graph_db: &GraphDb,
    ) -> Option<AttrNode> {
        Self::attr_node_from_ref_col("n", row, table, graph_db)
    }

    /// Envelope variant of `parse_node_from_ref_col` — reads the node ref from
    /// an arbitrary column (used by traversal, where endpoints land in the `m`
    /// column) and hydrates an `AttrNode` from its resolved properties.
    fn attr_node_from_ref_col(
        col: &str,
        row: &selene_db_gql::runtime::Binding,
        table: &selene_db_gql::runtime::BindingTable,
        graph_db: &GraphDb,
    ) -> Option<AttrNode> {
        use selene_db_core::value::Value;
        let n_idx = table.column_index(crate::graph::to_db_string(col))?;
        let node_ref = row.get(n_idx)?;
        let node_id = match node_ref {
            Value::NodeRef(nid) => *nid,
            _ => return None,
        };
        let props = graph_db.resolve_node_properties(node_id).ok()?;
        Self::attr_node_from_resolved(&props)
    }

    fn parse_edge_from_row(
        row: &selene_db_gql::runtime::Binding,
        table: &selene_db_gql::runtime::BindingTable,
        graph_db: &GraphDb,
    ) -> Option<GraphEdge> {
        use selene_db_core::value::Value;

        let e_idx = table.column_index(crate::graph::to_db_string("e"))?;
        let from_idx = table.column_index(crate::graph::to_db_string("from_uuid"))?;
        let to_idx = table.column_index(crate::graph::to_db_string("to_uuid"))?;

        let edge_record = row.get(e_idx)?;
        let props: Vec<(selene_db_core::db_string::DbString, Value)> = match edge_record {
            Value::Record(rec) => match rec.as_ref() {
                selene_db_core::value::Record::Open(fields) => fields.iter().cloned().collect(),
                _ => return None,
            },
            Value::EdgeRef(edge_id) => {
                let pm = graph_db.edge_properties(edge_id.clone())?;
                pm.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
            _ => return None,
        };

        let from_uuid = row
            .get(from_idx)
            .and_then(|v| {
                if let Value::String(s) = v {
                    Some(s.to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let to_uuid = row
            .get(to_idx)
            .and_then(|v| {
                if let Value::String(s) = v {
                    Some(s.to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();

        Self::graph_edge_from_props(&props, from_uuid, to_uuid)
    }

    /// Build a `GraphEdge` from an edge's resolved property list + endpoint
    /// UUIDs. Used by `parse_edge_from_row` and `edge_from_id` (traversal).
    fn graph_edge_from_props(
        props: &[(
            selene_db_core::db_string::DbString,
            selene_db_core::value::Value,
        )],
        from_uuid: String,
        to_uuid: String,
    ) -> Option<GraphEdge> {
        use selene_db_core::value::Value;

        let get_str = |key: &str| -> Option<String> {
            let db_key = selene_db_core::db_string::DbString::try_from(key).ok()?;
            props.iter().find(|(k, _)| k == &db_key).and_then(|(_, v)| {
                if let Value::String(s) = v {
                    let s = s.to_string();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                } else {
                    None
                }
            })
        };

        let uuid = get_str(PROP_UUID)?;
        let edge_type_str = get_str(PROP_EDGE_TYPE)?;
        let edge_type = relationship_type_from_gql_label(&edge_type_str);

        let weight = {
            let db_key = selene_db_core::db_string::DbString::try_from(PROP_WEIGHT).ok()?;
            props.iter().find(|(k, _)| k == &db_key).and_then(|(_, v)| {
                if let Value::Float(f) = v {
                    Some(*f)
                } else if let Value::Int(i) = v {
                    Some(*i as f64)
                } else {
                    None
                }
            })
        };

        let created_at = get_str(PROP_CREATED_AT)
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            .unwrap_or_else(Utc::now);

        let known_keys: [&str; 4] = [PROP_UUID, PROP_EDGE_TYPE, PROP_WEIGHT, PROP_CREATED_AT];
        let mut properties = HashMap::new();
        for (key, val) in props.iter() {
            let key_str = key.to_string();
            if !known_keys.contains(&key_str.as_str()) {
                if let Some(json_val) = selene_value_to_json(val) {
                    properties.insert(key_str, json_val);
                }
            }
        }

        Some(GraphEdge {
            id: uuid,
            edge_type,
            from_id: from_uuid,
            to_id: to_uuid,
            properties,
            created_at,
            weight,
        })
    }

    /// Resolve a GQL `EdgeRef(EdgeId)` into a `GraphEdge` (used by traversal,
    /// where the edge list contains EdgeRefs without embedded endpoint UUIDs).
    fn edge_from_id(
        edge_id: selene_db_core::identity::EdgeId,
        graph_db: &GraphDb,
    ) -> Option<GraphEdge> {
        use selene_db_core::value::Value;

        let pm = graph_db.edge_properties(edge_id.clone())?;
        let (from_node_id, to_node_id) = graph_db.edge_endpoints(edge_id.clone())?;

        // Resolve endpoint node UUIDs via their property maps.
        let uuid_of = |node_id| -> Option<String> {
            let props = graph_db.resolve_node_properties(node_id).ok()?;
            let key = selene_db_core::db_string::DbString::try_from(PROP_UUID).ok()?;
            match props.get(key.as_str()) {
                Some(Value::String(s)) if !s.to_string().is_empty() => Some(s.to_string()),
                _ => None,
            }
        };
        let from_uuid = uuid_of(from_node_id)?;
        let to_uuid = uuid_of(to_node_id)?;

        let props: Vec<(selene_db_core::db_string::DbString, Value)> =
            pm.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        Self::graph_edge_from_props(&props, from_uuid, to_uuid)
    }

    /// Query all SpireNode-labeled nodes and return them as envelopes.
    fn query_all_spire_nodes(&self) -> Vec<AttrNode> {
        let graph_db = match self.graph_db.as_ref() {
            Some(db) => db,
            None => return Vec::new(),
        };

        let gql = format!("MATCH (n:{}) RETURN n", LABEL_SPIRE_NODE);
        let table = match graph_db.execute_gql_query(&gql) {
            Ok(t) => t,
            _ => return Vec::new(),
        };

        table
            .rows()
            .iter()
            .filter_map(|row| Self::attr_node_from_ref_row(row, &table, graph_db))
            .collect()
    }

    /// Query a single SpireNode by UUID into the open `AttrNode` envelope.
    fn query_attr_node_by_uuid(&self, uuid: &str) -> Option<AttrNode> {
        let graph_db = self.graph_db.as_ref()?;
        let gql = format!(
            "MATCH (n:{}) WHERE n.uuid = '{}' RETURN n",
            LABEL_SPIRE_NODE,
            Self::gql_escape(uuid),
        );
        let table = graph_db.execute_gql_query(&gql).ok()?;
        let row = table.rows().first()?;
        let n_idx = table.column_index(crate::graph::to_db_string("n"))?;
        let selene_db_core::value::Value::NodeRef(nid) = row.get(n_idx)? else {
            return None;
        };
        let props = graph_db.resolve_node_properties(*nid).ok()?;
        Self::attr_node_from_resolved(&props)
    }

    /// Query edges for a node (both outgoing and incoming) via GQL.
    fn query_edges_for_node(&self, node_uuid: &str) -> Vec<GraphEdge> {
        let graph_db = match self.graph_db.as_ref() {
            Some(db) => db,
            None => return Vec::new(),
        };

        let mut edges = Vec::new();

        let outgoing_gql = format!(
            "MATCH (n:{})-[e]->(m) WHERE n.uuid = '{}' RETURN e, n.uuid AS from_uuid, m.uuid AS to_uuid",
            LABEL_SPIRE_NODE,
            Self::gql_escape(node_uuid)
        );
        if let Ok(table) = graph_db.execute_gql_query(&outgoing_gql) {
            for row in table.rows() {
                if let Some(edge) = Self::parse_edge_from_row(row, &table, graph_db) {
                    edges.push(edge);
                }
            }
        }

        let incoming_gql = format!(
            "MATCH (m)-[e]->(n:{}) WHERE n.uuid = '{}' RETURN e, m.uuid AS from_uuid, n.uuid AS to_uuid",
            LABEL_SPIRE_NODE,
            Self::gql_escape(node_uuid)
        );
        if let Ok(table) = graph_db.execute_gql_query(&incoming_gql) {
            for row in table.rows() {
                if let Some(edge) = Self::parse_edge_from_row(row, &table, graph_db) {
                    edges.push(edge);
                }
            }
        }

        edges
    }

    /// Create a GraphNode from raw parsed data. Dispatches to the correct variant
    /// based on the NodeType, populating typed fields from the properties HashMap.
    /// Apply partial updates to an existing envelope node. Preserves the
    /// existing id / timestamps, merges property maps, and bumps the version.
    fn apply_attr_updates(node: &AttrNode, updates: NodeUpdate) -> AttrNode {
        let now = Utc::now();
        let mut merged_props = node.properties.clone();
        if let Some(updates_props) = updates.properties {
            merged_props.extend(updates_props);
        }
        AttrNode {
            id: node.id.clone(),
            node_type: updates
                .node_type
                .clone()
                .unwrap_or_else(|| node.node_type.clone()),
            subtype: updates.subtype.unwrap_or_else(|| node.subtype.clone()),
            name: updates.name.clone().unwrap_or_else(|| node.name.clone()),
            description: updates
                .description
                .clone()
                .unwrap_or_else(|| node.description.clone()),
            properties: merged_props,
            embedding_id: updates
                .embedding_id
                .clone()
                .unwrap_or_else(|| node.embedding_id.clone()),
            created_at: node.created_at,
            updated_at: now,
            version: node.version + 1,
        }
    }

    /// Store a node from the open `AttrNode` envelope. The arbitrary
    /// `node_type` string is written verbatim (no enum mapping), scalar
    /// properties inline, complex (array/object) properties SET individually.
    /// `embedding` is stored as the node's vector.
    fn store_attr_node_via_gql(&self, attr: &AttrNode, embedding: Option<&[f32]>) -> Result<()> {
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let subtype_val = attr
            .subtype
            .clone()
            .or_else(|| {
                attr.properties
                    .get("subtype")
                    .and_then(|v| v.as_str().map(String::from))
            })
            .unwrap_or_default();

        let mut parts: Vec<String> = vec![
            format!("{}: '{}'", PROP_UUID, Self::gql_escape(&attr.id)),
            format!(
                "{}: '{}'",
                PROP_NODE_TYPE,
                Self::gql_escape(&attr.node_type)
            ),
            format!("{}: '{}'", PROP_NAME, Self::gql_escape(&attr.name)),
            format!(
                "{}: '{}'",
                PROP_DESCRIPTION,
                Self::gql_escape(attr.description.as_deref().unwrap_or(""))
            ),
            format!("{}: '{}'", PROP_SUBTYPE, Self::gql_escape(&subtype_val)),
            format!(
                "{}: '{}'",
                PROP_EMBEDDING_ID,
                Self::gql_escape(attr.embedding_id.as_deref().unwrap_or(""))
            ),
            format!(
                "{}: '{}'",
                PROP_CREATED_AT,
                Self::gql_escape(&attr.created_at.to_rfc3339())
            ),
            format!(
                "{}: '{}'",
                PROP_UPDATED_AT,
                Self::gql_escape(&attr.updated_at.to_rfc3339())
            ),
            format!("{}: {}", PROP_VERSION, attr.version),
        ];

        // Inline scalar properties; complex ones are SET after the INSERT.
        const BASE_KEYS: [&str; 9] = [
            PROP_UUID,
            PROP_NODE_TYPE,
            PROP_NAME,
            PROP_DESCRIPTION,
            PROP_SUBTYPE,
            PROP_EMBEDDING_ID,
            PROP_CREATED_AT,
            PROP_UPDATED_AT,
            PROP_VERSION,
        ];
        let mut complex: Vec<(&String, &serde_json::Value)> = Vec::new();
        for (key, val) in &attr.properties {
            if BASE_KEYS.contains(&key.as_str()) {
                continue;
            }
            match val {
                serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                    complex.push((key, val))
                }
                _ => parts.push(format!("{}: {}", key, Self::format_value_as_gql(val))),
            }
        }

        let props_str = format!("{{{}}}", parts.join(", "));
        let create_gql = format!("INSERT (n:{} {})", LABEL_SPIRE_NODE, props_str);
        graph_db.execute_gql_write(&create_gql)?;

        for (key, val) in complex {
            let set_gql = format!(
                "MATCH (n:{}) WHERE n.{} = '{}' SET n.{} = {}",
                LABEL_SPIRE_NODE,
                PROP_UUID,
                Self::gql_escape(&attr.id),
                key,
                Self::format_value_as_gql(val),
            );
            graph_db.execute_gql_write(&set_gql)?;
        }

        if let Some(embedding) = embedding {
            let vec_str: Vec<String> = embedding.iter().map(|v| v.to_string()).collect();
            let set_gql = format!(
                "MATCH (n) WHERE n.{} = '{}' SET n.embedding = [{}]",
                PROP_UUID,
                Self::gql_escape(&attr.id),
                vec_str.join(", "),
            );
            graph_db.execute_gql_write(&set_gql)?;
        }

        Ok(())
    }

    /// Build the open `AttrNode` envelope from a node's resolved property map,
    /// preserving the arbitrary `node_type` discriminator string.
    fn attr_node_from_resolved(props: &HashMap<String, Value>) -> Option<AttrNode> {
        let get_str = |key: &str| -> Option<String> {
            props.get(key).and_then(|v| {
                if let Value::String(s) = v {
                    let s = s.to_string();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                } else {
                    None
                }
            })
        };
        let get_str_or_empty = |key: &str| -> String { get_str(key).unwrap_or_default() };

        let id = get_str(PROP_UUID)?;
        let node_type = get_str(PROP_NODE_TYPE)?;
        let name = get_str_or_empty(PROP_NAME);
        let subtype = get_str(PROP_SUBTYPE).filter(|s| !s.is_empty());
        let description = get_str(PROP_DESCRIPTION);
        let embedding_id = get_str(PROP_EMBEDDING_ID);

        let created_at = get_str(PROP_CREATED_AT)
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            .unwrap_or_else(Utc::now);
        let updated_at = get_str(PROP_UPDATED_AT)
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            .unwrap_or_else(Utc::now);
        let version = props
            .get(PROP_VERSION)
            .and_then(|v| {
                if let Value::Int(i) = v {
                    Some(*i as u32)
                } else {
                    None
                }
            })
            .unwrap_or(1);

        // Everything except the base keys is a domain property.
        const BASE_KEYS: [&str; 9] = [
            PROP_UUID,
            PROP_NODE_TYPE,
            PROP_NAME,
            PROP_DESCRIPTION,
            PROP_SUBTYPE,
            PROP_EMBEDDING_ID,
            PROP_CREATED_AT,
            PROP_UPDATED_AT,
            PROP_VERSION,
        ];
        let mut properties = HashMap::new();
        for (key, val) in props.iter() {
            let key_str = key.to_string();
            if !BASE_KEYS.contains(&key_str.as_str()) {
                if let Some(json_val) = selene_value_to_json(val) {
                    properties.insert(key_str, json_val);
                }
            }
        }

        Some(AttrNode {
            id,
            node_type,
            subtype,
            name,
            description,
            properties,
            embedding_id,
            created_at,
            updated_at,
            version,
        })
    }

    /// Store an edge in SeleneDB via GQL, given the property parts [`Self::edge_props_parts`] renders.
    fn store_edge_via_gql(
        &self,
        from_uuid: &str,
        predicate: &str,
        to_uuid: &str,
        props: &[String],
    ) -> Result<()> {
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        // An **empty** props list must be omitted, not written as `{}`: SeleneDB's parser rejects a
        // relationship props clause with no identifier in it (`parse failed: expected prop_ident`)
        // - the same family of limitation documented on `format_value_as_gql`. This went unnoticed
        // because the only long-standing caller always passes properties, while every capability
        // edge passes `&[]` - so `realizes`, `via` and `carries` failed to write *every* time,
        // aborting the whole bootstrap on the first edge and leaving nodes with no edges.
        let props_str = if props.is_empty() {
            String::new()
        } else {
            format!(" {{{}}}", props.join(", "))
        };

        let gql = format!(
            "MATCH (a), (b) WHERE a.uuid = '{}' AND b.uuid = '{}' INSERT (a)-[e:{}{}]->(b)",
            Self::gql_escape(from_uuid),
            Self::gql_escape(to_uuid),
            predicate,
            props_str,
        );
        graph_db.execute_gql_write(&gql)?;
        Ok(())
    }

    /// Store a capability edge: `realizes`, `via`, `carries` or `provides`.
    ///
    /// These carry the metadata **every** reader requires, which is not optional detail:
    /// `parse_edge_from_row` treats `uuid` and `edge_type` as mandatory (`?` on each), so an edge
    /// stored without them is written to the graph and then silently dropped by every read - no
    /// error, no edge, which is how the seeder's first three edge writes managed to fail while
    /// looking correct. The predicate is stored as the `edge_type` *property* and as the
    /// relationship label, because the label is what the graph itself can traverse.
    ///
    /// The capability's own `properties` ride along with that metadata, each as a native GQL literal
    /// via [`Self::format_value_as_gql`]: scalars stay typed, and an array/object becomes a
    /// JSON-encoded string (the only scalar type the parser accepts), so a nested value like `tops`
    /// or `link` survives. `parse_edge_from_row` reads every non-metadata key back into
    /// `GraphEdge.properties`, so these are exactly the values a caller queries the edge for.
    /// Whether the graph holds a `Platform` node for `id`, and whether it was written under the
    /// current catalogue schema.
    ///
    /// `None` — the graph holds no such entry. `Some(true)` — this writer stamped it
    /// ([`PLATFORM_SCHEMA_PROP`]), so it is the record and a seed leaves it alone. `Some(false)` — it
    /// was written by the file-derived seeder that came before, which stamped nothing: that node is
    /// a projection of a file, and the seed may rewrite it.
    fn platform_entry_holds(&self, id: &str) -> Option<bool> {
        let node = self
            .query_attr_nodes(Some("Platform"), None, None, None)
            .into_iter()
            .find(|n| n.id == id)?;
        let schema = node
            .properties
            .get(PLATFORM_SCHEMA_PROP)
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(0);
        Some(schema >= PLATFORM_CATALOGUE_SCHEMA)
    }

    /// Remove a catalogue entry's **own** nodes so it can be written again with nothing left over:
    /// the platform node (its `realizes`, `provides`, `carries`, `pins` and `devices` edges go with
    /// it — `DETACH DELETE`) and the board-scoped `Pin`/`Device` nodes, whose ids carry the entry's
    /// id as a prefix, together with the `pins`, `devices` and `role` edges out of them.
    ///
    /// The `Capability` nodes are deliberately **not** removed: a capability is identity only and
    /// shared by every entry that declares it, so deleting one would take another entry's edges with
    /// it. The one edge of a declaration that does not hang off the entry's own node is `via`
    /// (capability → chip); a stale one is reconciled by the caller that knows which entry declared
    /// what — `spire_esp32::platform_write::publish`.
    fn remove_platform_entry(&self, id: &str) -> Result<()> {
        self.delete_node_via_gql(id)?;
        for (node_type, prefix) in [
            ("Pin", format!("{id}/pins/")),
            ("Device", format!("{id}/devices/")),
        ] {
            for node in self.query_attr_nodes(Some(node_type), None, None, None) {
                if node.id.starts_with(&prefix) {
                    self.delete_node_via_gql(&node.id)?;
                }
            }
        }
        Ok(())
    }

    /// Write one catalogue entry: its `Platform` node and then the declarations that hang off it —
    /// a `Capability` node per path it names, and the edges `realizes`, `via`, `provides`, `carries`,
    /// `pins` and `devices`, with a node of its own for each pin function and each part.
    ///
    /// The entry is the `BootstrapPlatforms` shape — `{ "id", "name", "properties": {flat map} }`
    /// plus the flattened `capability_blocks` — so the whole-catalogue import and the single-entry
    /// write store an entry through the same pair of functions.
    fn store_platform_entry(&self, p: &serde_json::Value) -> Result<()> {
        self.store_platform_node(p)?;
        self.store_platform_declarations(p)
    }

    /// Write a catalogue entry's **node** — the entry itself, with the catalogue schema stamped on
    /// it (a node without the marker was written by the file-derived seeder, which is what lets a
    /// seed tell an entry it may rewrite from the record it must leave alone).
    ///
    /// Split from [`Self::store_platform_declarations`] because an edge can only be written between
    /// two nodes that exist: the import writes every entry's node first, then every entry's edges,
    /// so a board's `via` edge finds its chip whatever order the catalogue listed them in. A
    /// single-entry write has both halves at once, its chip being an entry the graph already holds.
    fn store_platform_node(&self, p: &serde_json::Value) -> Result<()> {
        let id = p
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            return Ok(());
        }
        let name = p
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut props: HashMap<String, serde_json::Value> = p
            .get("properties")
            .and_then(|v| v.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        props.insert(
            PLATFORM_SCHEMA_PROP.to_string(),
            serde_json::json!(PLATFORM_CATALOGUE_SCHEMA),
        );
        let now = Utc::now();
        let attr = AttrNode {
            // Stable id = platform id (rpi5, rock3c, …): a rewrite keeps the UUID a relationship
            // points at, so an edge can never be left naming a node that no longer exists.
            id: id.clone(),
            node_type: "Platform".to_string(),
            subtype: None,
            name: id.clone(),
            description: Some(name),
            properties: props,
            embedding_id: None,
            created_at: now,
            updated_at: now,
            version: 1,
        };
        self.store_attr_node_via_gql(&attr, None)?;
        Ok(())
    }

    /// Write what a catalogue entry **declares**: a `Capability` node per path it names, and the
    /// edges that carry it — `realizes`, `via`, `provides`, `carries`, `pins` and `devices`, with a
    /// node of its own for each pin function and each part.
    ///
    /// Every node an edge points at has to exist before the edge is written: the entry's own node
    /// (written by [`Self::store_platform_node`] just before), the chips it names, and the
    /// capabilities it realizes or provides — those are **ensured here**, before any edge, so a
    /// capability shared with an entry written earlier is reused rather than duplicated.
    fn store_platform_declarations(&self, p: &serde_json::Value) -> Result<()> {
        let id = p
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            return Ok(());
        }
        let Some(blocks) = p.get("capability_blocks").filter(|b| b.is_object()) else {
            return Ok(());
        };
        let board_id = id.as_str();

        // One node per capability path, **ensured and never re-inserted**. A capability is identity
        // only and shared by every entry that declares it (`media.display` on the P4 *and* on the
        // P4-Nano), and the store does not dedup for us: storing the same id twice yields two
        // nodes, which leaves one capability in the graph twice and makes every edge to it
        // ambiguous (which of the two does `realizes` point at?). Reading which paths the graph
        // already holds makes "one node per path" true by construction rather than true by luck of
        // which entry was written last.
        let held: std::collections::HashSet<String> = self
            .query_attr_nodes(Some("Capability"), None, None, None)
            .into_iter()
            .map(|n| n.id)
            .collect();
        let now = Utc::now();
        for path in blocks
            .get("capabilities")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            if held.contains(path) {
                continue;
            }
            let attr = AttrNode {
                // Keyed by the path: a capability is named by its place in the vocabulary, and the
                // registry's paths are already the graph's ids.
                id: path.to_string(),
                node_type: "Capability".to_string(),
                subtype: None,
                name: path.to_string(),
                description: None,
                properties: HashMap::new(),
                embedding_id: None,
                created_at: now,
                updated_at: now,
                version: 1,
            };
            self.store_attr_node_via_gql(&attr, None)?;
        }

        // A board **realizes** a capability, and carries the board's own values for
        // it (`interface`, …) on the edge. `via` is excluded: it names the *chip*,
        // which is the separate `via` edge below, not a fact about the realization.
        for edge in blocks
            .get("realizes")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(path) = edge.get("capability").and_then(|v| v.as_str()) else {
                continue;
            };
            let mut props = edge
                .get("properties")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            props.remove("via");
            self.store_capability_edge_via_gql(board_id, "realizes", path, &props)?;
        }
        // The chip that realizes each capability, when the block names one: an edge to
        // a *platform* node that already exists (every entry's node is written before any
        // edge, so the chip is there whatever order the catalogue listed it in), not to a
        // string. A capability the host realizes itself - `via: esp32p4` on an esp32p4
        // board - would be an edge from a thing to itself, which says nothing, so it is
        // skipped rather than written. The edge is topology: the chip's own values are
        // its `provides` edges below, not a property of this one.
        for edge in blocks
            .get("realizes")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(path) = edge.get("capability").and_then(|v| v.as_str()) else {
                continue;
            };
            let via = edge
                .get("properties")
                .and_then(|p| p.get("via"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if !via.is_empty() && via != board_id {
                self.store_capability_edge_via_gql(path, "via", via, &serde_json::Map::new())?;
            }
        }
        // The silicon a board carries *beside* its host. A companion is a platform
        // node like any other, which is the whole reason an ESP32-C6 can be a chip on
        // a board rather than a second board - and everything written beside it
        // (`role`, `link`, `firmware`) is stored on the edge, minus the `chip` id,
        // which is the edge's endpoint.
        for companion in blocks
            .get("carries")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(chip) = companion.get("chip").and_then(|v| v.as_str()) else {
                continue;
            };
            // `seeder_input` hands the companion as `{chip, properties}`, so its
            // values live under `properties` — reading the whole entry would store a
            // nested `properties` blob on the edge instead of `role`/`link`/…, and
            // the read side would hand that blob straight back.
            let props = companion
                .get("properties")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            self.store_capability_edge_via_gql(board_id, "carries", chip, &props)?;
        }
        // And what a *chip* provides: its `capabilities:` values, on a `provides`
        // edge the other way (chip -> capability). This is the chip-side half of the
        // resolved profile, and the reason a capability node is identity only: the
        // same `media.camera` is `mipi-csi` here and `parallel` on a board, so the
        // values live on the edge that says who is claiming it.
        for provided in blocks
            .get("provides")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(path) = provided.get("capability").and_then(|v| v.as_str()) else {
                continue;
            };
            let props = provided
                .get("properties")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            self.store_capability_edge_via_gql(board_id, "provides", path, &props)?;
        }
        // And the board's **wiring**: one `Pin` node per declared function — the node
        // is the *function* (`led`, `grove.a`) and the edge carries the assignment —
        // so a pin is a graph fact like a capability, not a blob on the board. The id
        // is board-scoped: `led` on two boards is two functions, never one.
        for pin in blocks
            .get("pins")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(function) = pin.get("function").and_then(|v| v.as_str()) else {
                continue;
            };
            let pin_id = format!("{board_id}/pins/{function}");
            let now = Utc::now();
            let attr = AttrNode {
                id: pin_id.clone(),
                node_type: "Pin".to_string(),
                subtype: None,
                name: function.to_string(),
                description: None,
                properties: HashMap::new(),
                embedding_id: None,
                created_at: now,
                updated_at: now,
                version: 1,
            };
            self.store_attr_node_via_gql(&attr, None)?;

            let props = pin
                .get("properties")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            self.store_capability_edge_via_gql(board_id, "pins", &pin_id, &props)?;
        }
        // And the board's **parts**: one `Device` node per declared `devices:` name —
        // the name an application's `resources:` refers to — with a `devices` edge from
        // the board carrying the part's own values (`part`, `bus`, `address`), and a
        // `role` edge from the device to each capability it *is* (`media.display`, or
        // both `sensing.temperature` and `sensing.humidity` for an SHT20). The role
        // nodes already exist: `seeder_input` names every device role as a capability,
        // so a `role` edge never points at nothing. The id is board-scoped, like a
        // pin's: `display` on two boards is two parts, never one.
        for device in blocks
            .get("devices")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(name) = device.get("device").and_then(|v| v.as_str()) else {
                continue;
            };
            let device_id = format!("{board_id}/devices/{name}");
            let now = Utc::now();
            let attr = AttrNode {
                id: device_id.clone(),
                node_type: "Device".to_string(),
                subtype: None,
                name: name.to_string(),
                description: None,
                properties: HashMap::new(),
                embedding_id: None,
                created_at: now,
                updated_at: now,
                version: 1,
            };
            self.store_attr_node_via_gql(&attr, None)?;

            let props = device
                .get("properties")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            self.store_capability_edge_via_gql(board_id, "devices", &device_id, &props)?;

            // The capabilities the part *is*: one `role` edge per name, so a multi-role
            // part (the SHT20 is temperature *and* humidity) is one node with an edge to
            // each capability. A role edge carries no values of its own — the part's
            // values ride the `devices` edge, and a capability node is identity only, so
            // the same `media.display` is one node shared by every board that declares
            // it. The legacy scalar `role:` is accepted too, so a payload written before
            // the multi-role structure still seeds.
            let roles: Vec<String> = device
                .get("roles")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str())
                        .map(str::to_string)
                        .collect()
                })
                .or_else(|| {
                    device
                        .get("role")
                        .and_then(|v| v.as_str())
                        .map(|role| vec![role.to_string()])
                })
                .unwrap_or_default();
            for role in roles {
                self.store_capability_edge_via_gql(
                    &device_id,
                    "role",
                    &role,
                    &serde_json::Map::new(),
                )?;
            }
        }
        Ok(())
    }

    fn store_capability_edge_via_gql(
        &self,
        from_uuid: &str,
        predicate: &str,
        to_uuid: &str,
        properties: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<()> {
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let mut parts: Vec<String> = vec![
            format!(
                "{}: '{}'",
                PROP_UUID,
                Self::gql_escape(&Uuid::new_v4().to_string())
            ),
            format!("{}: '{}'", PROP_EDGE_TYPE, Self::gql_escape(predicate)),
            format!(
                "{}: '{}'",
                PROP_CREATED_AT,
                Self::gql_escape(&Utc::now().to_rfc3339())
            ),
        ];
        for (key, value) in properties {
            parts.push(format!("{}: {}", key, Self::format_value_as_gql(value)));
        }

        let gql = format!(
            "MATCH (a), (b) WHERE a.uuid = '{}' AND b.uuid = '{}' INSERT (a)-[e:{} {{{}}}]->(b)",
            Self::gql_escape(from_uuid),
            Self::gql_escape(to_uuid),
            predicate,
            parts.join(", ")
        );
        graph_db.execute_gql_write(&gql)?;
        Ok(())
    }

    /// Delete a node and all its edges via GQL.
    fn delete_node_via_gql(&self, uuid: &str) -> Result<()> {
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let gql = format!(
            "MATCH (n) WHERE n.uuid = '{}' DETACH DELETE n",
            Self::gql_escape(uuid),
        );
        graph_db.execute_gql_write(&gql)?;
        Ok(())
    }

    /// Delete an edge by UUID via GQL.
    fn delete_edge_via_gql(&self, uuid: &str) -> Result<()> {
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let gql = format!(
            "MATCH ()-[e]->() WHERE e.uuid = '{}' DELETE e",
            Self::gql_escape(uuid),
        );
        graph_db.execute_gql_write(&gql)?;
        Ok(())
    }

    /// Query nodes by discriminator / subtype / name via GQL into the open
    /// `AttrNode` envelope.
    fn query_attr_nodes(
        &self,
        node_type: Option<&str>,
        subtype: Option<&str>,
        name: Option<&str>,
        limit: Option<u32>,
    ) -> Vec<AttrNode> {
        let graph_db = match self.graph_db.as_ref() {
            Some(db) => db,
            None => return Vec::new(),
        };

        let mut conditions: Vec<String> = Vec::new();
        if let Some(nt) = node_type {
            conditions.push(format!("n.{} = '{}'", PROP_NODE_TYPE, Self::gql_escape(nt)));
        }
        if let Some(st) = subtype {
            conditions.push(format!("n.{} = '{}'", PROP_SUBTYPE, Self::gql_escape(st)));
        }
        if let Some(nm) = name {
            conditions.push(format!("n.{} = '{}'", PROP_NAME, Self::gql_escape(nm)));
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };

        let limit_clause = limit.map(|l| format!(" LIMIT {}", l)).unwrap_or_default();

        let gql = format!(
            "MATCH (n:{}){} RETURN n{}",
            LABEL_SPIRE_NODE, where_clause, limit_clause,
        );

        match graph_db.execute_gql_query(&gql) {
            Ok(table) => table
                .rows()
                .iter()
                .filter_map(|row| Self::attr_node_from_ref_row(row, &table, graph_db))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Check whether adding a `depends_on` edge would create a cycle.
    fn would_create_cycle(&self, from_id: &str, to_id: &str) -> bool {
        if from_id == to_id {
            return true;
        }

        let graph_db = match self.graph_db.as_ref() {
            Some(db) => db,
            None => return false,
        };

        let gql = format!(
            "MATCH (a)-[e:DependsOn*]->(b) WHERE a.uuid = '{}' AND b.uuid = '{}' RETURN a, b LIMIT 1",
            Self::gql_escape(to_id),
            Self::gql_escape(from_id),
        );

        match graph_db.execute_gql_query(&gql) {
            Ok(table) => !table.rows().is_empty(),
            _ => false,
        }
    }

    /// BFS traversal from a start node using GQL.
    fn traverse(&self, start_node_id: &str, options: &TraversalOptions) -> Result<TraversalResult> {
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let arrow = match &options.direction {
            Some(TraversalDirection::Out) => "->",
            Some(TraversalDirection::In) => "<-",
            Some(TraversalDirection::Both) => "-",
            None => "-",
        };

        let max_depth = options.max_depth;
        // SeleneDB GQL 1.4 rejects `[e*1..1]` (equal lower/upper bounds) — for
        // depth 1 emit a plain single-edge pattern instead. Note the leading
        // `-` connecting `(n)` to `[e]` (the trailing arrow sets direction).
        let edge_pattern = if max_depth == 1 {
            format!("-[e]{}", arrow)
        } else if options
            .relationship_types
            .as_ref()
            .is_none_or(|v| v.is_empty())
        {
            format!("-[e*1..{}]{}", max_depth, arrow)
        } else {
            let types: Vec<String> = options
                .relationship_types
                .as_ref()
                .unwrap()
                .iter()
                .map(relationship_type_to_gql_label)
                .collect();
            format!("-[e*1..{}{}]{}", max_depth, types.join("|"), arrow)
        };

        // Variable-length match WITHOUT a `path =` binding (the path-selector
        // syntax is unsupported by SeleneDB GQL 1.4). Each row is (n, m, e):
        // n = the start node, m = a reachable endpoint, e = the List of
        // EdgeRefs along that path (flattened + deduped below).
        let gql = format!(
            "MATCH (n:{}){}(m) WHERE n.uuid = '{}' RETURN n, m, e",
            LABEL_SPIRE_NODE,
            edge_pattern,
            Self::gql_escape(start_node_id),
        );

        let table = match graph_db.execute_gql_query(&gql) {
            Ok(t) => t,
            _ => {
                return Ok(TraversalResult {
                    nodes: Vec::new(),
                    edges: Vec::new(),
                    paths: Vec::new(),
                })
            }
        };

        let mut nodes: HashMap<String, AttrNode> = HashMap::new();
        let mut edges: Vec<GraphEdge> = Vec::new();
        let mut seen_edge_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let paths: Vec<TraversalPath> = Vec::new();

        for row in table.rows() {
            // Start node (n) and each reachable endpoint (m) are NodeRefs.
            if let Some(node) = Self::attr_node_from_ref_row(row, &table, graph_db) {
                nodes.entry(node.id().to_string()).or_insert(node);
            }
            if let Some(node) = Self::attr_node_from_ref_col("m", row, &table, graph_db) {
                nodes.entry(node.id().to_string()).or_insert(node);
            }

            // The path's edges: a single `EdgeRef` for `[e]` (depth 1) or a
            // `List` of `EdgeRef`s for variable-length `[e*1..N]`.
            if let Some(e_idx) = table.column_index(crate::graph::to_db_string("e")) {
                match row.get(e_idx) {
                    Some(selene_db_core::value::Value::EdgeRef(edge_id)) => {
                        if let Some(edge) = Self::edge_from_id(edge_id.clone(), graph_db) {
                            if seen_edge_ids.insert(edge.id.clone()) {
                                edges.push(edge);
                            }
                        }
                    }
                    Some(selene_db_core::value::Value::List(edge_refs)) => {
                        for edge_ref in edge_refs {
                            if let selene_db_core::value::Value::EdgeRef(edge_id) = edge_ref {
                                if let Some(edge) = Self::edge_from_id(edge_id.clone(), graph_db) {
                                    if seen_edge_ids.insert(edge.id.clone()) {
                                        edges.push(edge);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(TraversalResult {
            nodes: nodes.into_values().collect(),
            edges,
            paths,
        })
    }

    /// Find a node by (node_type, name) within an existing transaction.
    /// Schedule a debounced snapshot write.
    fn schedule_snapshot(&self) {
        if let Some(tx) = &self.snapshot_tx {
            let _ = tx.send(());
        }
    }

    /// Spawn the background debounced snapshot task.
    fn spawn_snapshot_task(
        data_dir: PathBuf,
        graph_db: Arc<GraphDb>,
        mut snapshot_rx: mpsc::UnboundedReceiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let debounce_duration = Duration::from_secs(2);

            loop {
                match snapshot_rx.recv().await {
                    Some(_) => {
                        loop {
                            tokio::select! {
                                Some(_) = snapshot_rx.recv() => {
                                    continue;
                                }
                                _ = tokio::time::sleep(debounce_duration) => {
                                    break;
                                }
                            }
                        }

                        match graph_db.checkpoint(&data_dir, true) {
                            Ok(Some(outcome)) => {
                                info!("MemoryGraph snapshot task: snapshot written (seq={}, sections={})", outcome.snapshot_seq, outcome.section_count);
                            }
                            Ok(None) => {
                                info!("MemoryGraph snapshot task: checkpoint skipped (no new commits)");
                            }
                            Err(e) => {
                                warn!("MemoryGraph snapshot task: checkpoint failed: {}", e);
                            }
                        }
                    }
                    None => {
                        info!("MemoryGraph snapshot task: shutting down");
                        break;
                    }
                }
            }
        })
    }

    /// Serialize a typed `GraphNode::Platform` into the generic JSON structure
    /// `{ "id", "name", "properties": {flat map} }` that crosses the crate
    /// boundary (the caller rebuilds its typed `Platform` view from this).
    fn platform_node_to_json(node: &AttrNode) -> Option<serde_json::Value> {
        if node.node_type_str() != "Platform" {
            return None;
        }
        // Every stored fact travels — **not a whitelist**. The graph *is* the registry, and the
        // properties a platform node carries are exactly the ones its codec wrote
        // (`platform_to_registry_json`), so the only keys to drop are the envelope's own. A
        // whitelist here silently dropped whatever it did not name — `chip` (which entry is a
        // board), `family`, the Rust toolchain, `library_hints`, the device endpoint — so a platform
        // read back from the graph lost facts a build (`rust_target`) and the fill prompt
        // (`library_hints`) both depend on.
        const BASE_KEYS: [&str; 9] = [
            PROP_UUID,
            PROP_NODE_TYPE,
            PROP_NAME,
            PROP_DESCRIPTION,
            PROP_SUBTYPE,
            PROP_EMBEDDING_ID,
            PROP_CREATED_AT,
            PROP_UPDATED_AT,
            PROP_VERSION,
        ];
        let props: serde_json::Map<String, serde_json::Value> = node
            .properties
            .iter()
            .filter(|(key, _)| !BASE_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let name = node.name().to_string();
        Some(serde_json::json!({
            "id": node.name(),
            "name": name,
            "properties": props,
        }))
    }

    // ─── Async Handlers ─────────────────────────────────

    async fn handle_search_context(
        &self,
        query: String,
        options: Option<SearchOptions>,
    ) -> Result<ContextSearchResult> {
        let embedder = self
            .embedder
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Embedder not initialized"))?;
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let embedding = embedder.embed(&query).await?;
        let k = options.as_ref().and_then(|o| o.top_k).unwrap_or(10);
        let hits = graph_db.exact_vector_search_nodes(
            LABEL_SPIRE_NODE,
            "embedding",
            &embedding.vector,
            VectorMetric::Cosine,
            k,
        )?;

        let mut scored_nodes = Vec::new();
        for hit in &hits {
            // `exact_vector_search_nodes` stringifies the hit id as
            // `NodeId(<n>)`; resolve that row id to the node's `uuid` via the
            // graph directly (GQL `id(n)` comparisons were unreliable here).
            let Some(row_id) = Self::vector_hit_row_id(&hit.0) else {
                continue;
            };
            let Some(uuid) = graph_db.node_uuid_by_row_id(row_id) else {
                continue;
            };
            if let Some(node) = self.query_attr_node_by_uuid(&uuid) {
                scored_nodes.push(ScoredNode {
                    node,
                    similarity: hit.1,
                    source: RetrievalSource::Semantic,
                    score: hit.1,
                });
            }
        }

        let total = scored_nodes.len();
        Ok(ContextSearchResult {
            nodes: scored_nodes,
            relationships: Vec::new(),
            total_results: total,
            search_time_ms: 0,
            truncated: false,
        })
    }

    async fn handle_add_memory(
        &self,
        text: String,
        metadata: Option<MemoryMetadata>,
    ) -> Result<MemoryEntry> {
        let embedder = self
            .embedder
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Embedder not initialized"))?;
        let now = Utc::now();
        let memory_id = Uuid::new_v4().to_string();

        let embedding = embedder.embed(&text).await?;

        let _mem_type_str = metadata.as_ref().and_then(|m| m.mem_type.as_ref());
        let attr = AttrNode {
            id: memory_id.clone(),
            node_type: "Memory".to_string(),
            subtype: None,
            name: text.chars().take(100).collect(),
            description: Some(text.clone()),
            properties: HashMap::new(),
            embedding_id: Some(memory_id.clone()),
            created_at: now,
            updated_at: now,
            version: 1,
        };

        self.store_attr_node_via_gql(&attr, Some(&embedding.vector))?;
        self.schedule_snapshot();

        let default_metadata = MemoryMetadata {
            mem_type: None,
            tags: None,
            source: None,
            confidence: None,
        };
        let mem_id = memory_id.clone();
        Ok(MemoryEntry {
            id: mem_id,
            text,
            metadata: metadata.unwrap_or(default_metadata),
            embedding_id: memory_id.clone(),
            node_id: Some(memory_id),
            created_at: now,
            updated_at: now,
        })
    }

    async fn handle_recall(&self, query: String, limit: Option<usize>) -> Result<Vec<MemoryEntry>> {
        let embedder = self
            .embedder
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Embedder not initialized"))?;
        let graph_db = self
            .graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        let embedding = embedder.embed(&query).await?;
        let k = limit.unwrap_or(10);

        let hits = graph_db.exact_vector_search_nodes(
            LABEL_SPIRE_NODE,
            "embedding",
            &embedding.vector,
            VectorMetric::Cosine,
            k,
        )?;

        let mut entries = Vec::new();
        for hit in &hits {
            // See `handle_search_context`: hit ids come back as `NodeId(<n>)`.
            let Some(row_id) = Self::vector_hit_row_id(&hit.0) else {
                continue;
            };
            let Some(uuid) = graph_db.node_uuid_by_row_id(row_id) else {
                continue;
            };
            if let Some(node) = self.query_attr_node_by_uuid(&uuid) {
                let default_metadata = MemoryMetadata {
                    mem_type: None,
                    tags: None,
                    source: None,
                    confidence: None,
                };
                let node_id = node.id().to_string();
                entries.push(MemoryEntry {
                    id: node_id,
                    text: node
                        .description()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| node.name().to_string()),
                    metadata: default_metadata,
                    embedding_id: node.embedding_id().unwrap_or("").to_string(),
                    node_id: Some(node.id().to_string()),
                    created_at: node.created_at(),
                    updated_at: node.updated_at(),
                });
            }
        }

        Ok(entries)
    }

    // ─── Spatial Queries ─────────────────────────────────────────────────

    /// Run a single spatial query and return the matching nodes.
    ///
    /// All variants pre-filter with a GQL bounding-box range scan over the
    /// scalar spatial columns, then refine with the exact predicates in
    /// `crate::spatial`. See [`SpatialQuery`] for the semantics of each
    /// variant and the `AttrNode` spatial helpers for how nodes carry
    /// location data.
    fn run_spatial_query(
        &self,
        query: &SpatialQuery,
        node_type: Option<&str>,
        subtype: Option<&str>,
        limit: Option<usize>,
    ) -> Result<SpatialQueryResult> {
        self.graph_db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

        match query {
            SpatialQuery::BoundingBox { rect } => {
                self.spatial_bounding_box(rect, node_type, subtype, limit)
            }
            SpatialQuery::Radius {
                center,
                radius_meters,
            } => self.spatial_radius(center, *radius_meters, node_type, subtype, limit),
            SpatialQuery::Nearest { center, k } => {
                self.spatial_nearest(center, *k, node_type, subtype)
            }
            SpatialQuery::Contains { geometry } => {
                self.spatial_contains(geometry, node_type, subtype, limit)
            }
            SpatialQuery::Intersects { geometry } => {
                self.spatial_intersects(geometry, node_type, subtype, limit)
            }
            SpatialQuery::WithinDistanceOf {
                reference,
                target,
                radius_meters,
            } => self.spatial_within_distance_of(reference, target, *radius_meters, limit),
        }
    }

    /// Extra `WHERE` clauses restricting candidates by node type / subtype.
    fn spatial_type_filter(node_type: Option<&str>, subtype: Option<&str>) -> String {
        let mut filter = String::new();
        if let Some(nt) = node_type {
            filter.push_str(&format!(
                " AND n.{} = '{}'",
                PROP_NODE_TYPE,
                Self::gql_escape(nt)
            ));
        }
        if let Some(st) = subtype {
            filter.push_str(&format!(
                " AND n.{} = '{}'",
                PROP_SUBTYPE,
                Self::gql_escape(st)
            ));
        }
        filter
    }

    /// Fetch every node whose stored spatial footprint (the bounding-box
    /// columns, or plain `latitude`/`longitude` columns) intersects `window`.
    ///
    /// This is deliberately a *superset* pre-filter; the callers apply the
    /// exact spatial predicate afterwards. Two GQL range queries are used (one
    /// per storage layout) and merged/deduped by UUID.
    fn spatial_candidates_in_window(
        &self,
        window: &geo::Rect<f64>,
        node_type: Option<&str>,
        subtype: Option<&str>,
    ) -> Vec<AttrNode> {
        let graph_db = match self.graph_db.as_ref() {
            Some(db) => db,
            None => return Vec::new(),
        };
        let (min_lng, min_lat) = (window.min().x, window.min().y);
        let (max_lng, max_lat) = (window.max().x, window.max().y);
        let filter = Self::spatial_type_filter(node_type, subtype);

        // Nodes carrying the pre-computed bounding-box columns.
        let bbox_cond = format!(
            "n.{p_min_lng} <= {max_lng} AND n.{p_max_lng} >= {min_lng} \
             AND n.{p_min_lat} <= {max_lat} AND n.{p_max_lat} >= {min_lat}{filter}",
            p_min_lng = crate::spatial::PROP_MIN_LNG,
            p_max_lng = crate::spatial::PROP_MAX_LNG,
            p_min_lat = crate::spatial::PROP_MIN_LAT,
            p_max_lat = crate::spatial::PROP_MAX_LAT,
        );
        // Nodes carrying plain point columns (legacy layout).
        let point_cond = format!(
            "n.{p_lng} >= {min_lng} AND n.{p_lng} <= {max_lng} \
             AND n.{p_lat} >= {min_lat} AND n.{p_lat} <= {max_lat}{filter}",
            p_lng = crate::spatial::PROP_LONGITUDE,
            p_lat = crate::spatial::PROP_LATITUDE,
        );

        let mut out: Vec<AttrNode> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for cond in [bbox_cond, point_cond] {
            let gql = format!("MATCH (n:{}) WHERE {} RETURN n", LABEL_SPIRE_NODE, cond);
            if let Ok(table) = graph_db.execute_gql_query(&gql) {
                for row in table.rows() {
                    if let Some(attr) = Self::attr_node_from_ref_row(row, &table, graph_db) {
                        if seen.insert(attr.id.clone()) {
                            out.push(attr);
                        }
                    }
                }
            }
        }
        out
    }

    /// The best available geometry for a node: its stored `geometry`, else the
    /// `latitude`/`longitude` point as a degenerate `Point` geometry.
    fn node_geometry(attr: &AttrNode) -> Option<geo::Geometry<f64>> {
        if let Some(g) = attr.spatial_geometry() {
            return Some(g);
        }
        attr.geo_point().map(geo::Geometry::Point)
    }

    /// Fetch the `Feature` nodes selected by a [`FeatureSpec`] (union of the
    /// layer `subtype` matches and the `FOLDERPATH` class matches).
    fn fetch_feature_nodes_by_spec(
        &self,
        spec: &crate::models::memory_graph::FeatureSpec,
    ) -> Vec<AttrNode> {
        let graph_db = match self.graph_db.as_ref() {
            Some(db) => db,
            None => return Vec::new(),
        };
        let mut conds: Vec<String> = Vec::new();
        for l in &spec.layers {
            conds.push(format!(
                "n.{pnt} = 'Feature' AND n.{ps} = '{lv}'",
                pnt = PROP_NODE_TYPE,
                ps = PROP_SUBTYPE,
                lv = Self::gql_escape(l)
            ));
        }
        for c in &spec.classes {
            conds.push(format!(
                "n.{pnt} = 'Feature' AND n.FOLDERPATH = '{cv}'",
                pnt = PROP_NODE_TYPE,
                cv = Self::gql_escape(c)
            ));
        }

        let mut out: Vec<AttrNode> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for cond in conds {
            let gql = format!("MATCH (n:{}) WHERE {} RETURN n", LABEL_SPIRE_NODE, cond);
            if let Ok(table) = graph_db.execute_gql_query(&gql) {
                for row in table.rows() {
                    if let Some(attr) = Self::attr_node_from_ref_row(row, &table, graph_db) {
                        if seen.insert(attr.id.clone()) {
                            out.push(attr);
                        }
                    }
                }
            }
        }
        out
    }

    /// Spatial join: every **target** feature whose geometry lies within
    /// `radius_meters` of any **reference** feature, sorted by distance.
    ///
    /// Candidates are cheaply pruned with an inflated union bbox of the
    /// reference geometries before the exact per-pair geometry distances run.
    fn spatial_within_distance_of(
        &self,
        reference: &crate::models::memory_graph::FeatureSpec,
        target: &crate::models::memory_graph::FeatureSpec,
        radius_meters: f64,
        limit: Option<usize>,
    ) -> Result<SpatialQueryResult> {
        let empty = SpatialQueryResult {
            nodes: Vec::new(),
            total_results: 0,
            truncated: false,
        };
        if reference.is_empty() || target.is_empty() {
            return Ok(empty);
        }

        let refs = self.fetch_feature_nodes_by_spec(reference);
        let targets = self.fetch_feature_nodes_by_spec(target);
        if refs.is_empty() || targets.is_empty() {
            return Ok(empty);
        }

        let ref_geoms: Vec<geo::Geometry<f64>> =
            refs.iter().filter_map(Self::node_geometry).collect();
        if ref_geoms.is_empty() {
            return Ok(empty);
        }

        // Union bbox of the reference geometries, inflated by `radius`.
        let mut union_rect: Option<geo::Rect<f64>> = None;
        for g in &ref_geoms {
            if let Some(r) = g.bounding_rect() {
                union_rect = Some(match union_rect {
                    None => r,
                    Some(u) => geo::Rect::new(
                        geo::Coord {
                            x: u.min().x.min(r.min().x),
                            y: u.min().y.min(r.min().y),
                        },
                        geo::Coord {
                            x: u.max().x.max(r.max().x),
                            y: u.max().y.max(r.max().y),
                        },
                    ),
                });
            }
        }
        let Some(u) = union_rect else {
            return Ok(empty);
        };

        // ~meters-per-degree latitude; slightly conservative on longitude.
        let inflate = radius_meters / 111_132.0;
        let window = geo::Rect::new(
            geo::Coord {
                x: u.min().x - inflate,
                y: u.min().y - inflate,
            },
            geo::Coord {
                x: u.max().x + inflate,
                y: u.max().y + inflate,
            },
        );

        let mut scored: Vec<DistanceScoredNode> = Vec::new();
        for t in &targets {
            let Some(tg) = Self::node_geometry(t) else {
                continue;
            };
            if let Some(tr) = tg.bounding_rect() {
                if !crate::spatial::rects_intersect(&tr, &window) {
                    continue;
                }
            }
            let mut best = f64::INFINITY;
            for rg in &ref_geoms {
                let d = crate::spatial::distance_between_geometries(&tg, rg);
                if d < best {
                    best = d;
                }
            }
            if best <= radius_meters {
                scored.push(DistanceScoredNode {
                    node: t.clone(),
                    distance_meters: Some(best),
                });
            }
        }

        Ok(self.spatial_result(scored, limit, true))
    }

    /// Great-circle distance from `center` to a node's geometry — `0` when the
    /// geometry contains the center (e.g. a point inside a polygon zone).
    fn spatial_distance_to(center: &geo::Point<f64>, attr: &AttrNode) -> f64 {
        match Self::node_geometry(attr) {
            Some(g) => crate::spatial::distance_point_to_geometry(center, &g),
            None => f64::INFINITY,
        }
    }

    /// Optionally sort by ascending distance, cap at `limit`, and report
    /// whether the result was truncated.
    fn spatial_result(
        &self,
        mut scored: Vec<DistanceScoredNode>,
        limit: Option<usize>,
        sort_by_distance: bool,
    ) -> SpatialQueryResult {
        if sort_by_distance {
            scored.sort_by(|a, b| {
                a.distance_meters
                    .unwrap_or(f64::INFINITY)
                    .partial_cmp(&b.distance_meters.unwrap_or(f64::INFINITY))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.node.id.cmp(&b.node.id))
            });
        }
        let total_results = scored.len();
        let truncated = limit.map(|l| l < scored.len()).unwrap_or(false);
        if let Some(l) = limit {
            scored.truncate(l);
        }
        SpatialQueryResult {
            nodes: scored,
            total_results,
            truncated,
        }
    }

    /// `BoundingBox`: nodes whose stored bounding box (a point's degenerate
    /// box included) lies entirely inside `rect`.
    fn spatial_bounding_box(
        &self,
        rect: &geo::Rect<f64>,
        node_type: Option<&str>,
        subtype: Option<&str>,
        limit: Option<usize>,
    ) -> Result<SpatialQueryResult> {
        let candidates = self.spatial_candidates_in_window(rect, node_type, subtype);
        let mut scored = Vec::new();
        for attr in candidates {
            let inside = match attr.geo_bounds() {
                Some(bounds) => {
                    rect.min().x <= bounds.min().x
                        && bounds.max().x <= rect.max().x
                        && rect.min().y <= bounds.min().y
                        && bounds.max().y <= rect.max().y
                }
                None => attr
                    .geo_point()
                    .map(|p| crate::spatial::point_in_rect(&p, rect))
                    .unwrap_or(false),
            };
            if inside {
                scored.push(DistanceScoredNode {
                    node: attr,
                    distance_meters: None,
                });
            }
        }
        Ok(self.spatial_result(scored, limit, false))
    }

    /// `Radius`: nodes whose geometry is within `radius_meters` of `center`
    /// (nodes whose geometry contains the center are at distance 0).
    fn spatial_radius(
        &self,
        center: &geo::Point<f64>,
        radius_meters: f64,
        node_type: Option<&str>,
        subtype: Option<&str>,
        limit: Option<usize>,
    ) -> Result<SpatialQueryResult> {
        let window = crate::spatial::bounding_box_for_radius(center, radius_meters);
        let candidates = self.spatial_candidates_in_window(&window, node_type, subtype);
        let mut scored = Vec::new();
        for attr in candidates {
            let distance = Self::spatial_distance_to(center, &attr);
            if distance <= radius_meters {
                scored.push(DistanceScoredNode {
                    node: attr,
                    distance_meters: Some(distance),
                });
            }
        }
        Ok(self.spatial_result(scored, limit, true))
    }

    /// `Nearest`: the `k` nodes closest to `center`. The candidate window
    /// doubles until it holds at least `k` candidates or spans the globe.
    fn spatial_nearest(
        &self,
        center: &geo::Point<f64>,
        k: usize,
        node_type: Option<&str>,
        subtype: Option<&str>,
    ) -> Result<SpatialQueryResult> {
        let k = k.max(1);
        let mut radius_meters = 25_000.0;
        let mut candidates: Vec<AttrNode> = Vec::new();
        while radius_meters <= 20_000_000.0 {
            let window = crate::spatial::bounding_box_for_radius(center, radius_meters);
            candidates = self.spatial_candidates_in_window(&window, node_type, subtype);
            if candidates.len() >= k {
                break;
            }
            radius_meters *= 2.0;
        }

        let scored: Vec<DistanceScoredNode> = candidates
            .into_iter()
            .map(|attr| {
                let distance = Self::spatial_distance_to(center, &attr);
                DistanceScoredNode {
                    node: attr,
                    distance_meters: Some(distance),
                }
            })
            .collect();
        Ok(self.spatial_result(scored, Some(k), true))
    }

    /// `Contains`: nodes whose geometry fully contains the query geometry.
    fn spatial_contains(
        &self,
        geometry: &geo::Geometry<f64>,
        node_type: Option<&str>,
        subtype: Option<&str>,
        limit: Option<usize>,
    ) -> Result<SpatialQueryResult> {
        let window = crate::spatial::geometry_bounds(geometry)
            .ok_or_else(|| anyhow::anyhow!("spatial query: query geometry has no bounds"))?;
        let candidates = self.spatial_candidates_in_window(&window, node_type, subtype);
        let mut scored = Vec::new();
        for attr in candidates {
            let node_geom = match Self::node_geometry(&attr) {
                Some(g) => g,
                None => continue,
            };
            if crate::spatial::geometry_contains(&node_geom, geometry) {
                scored.push(DistanceScoredNode {
                    node: attr,
                    distance_meters: None,
                });
            }
        }
        Ok(self.spatial_result(scored, limit, false))
    }

    /// `Intersects`: nodes whose geometry shares any point with the query
    /// geometry (overlap, touch, or containment either way).
    fn spatial_intersects(
        &self,
        geometry: &geo::Geometry<f64>,
        node_type: Option<&str>,
        subtype: Option<&str>,
        limit: Option<usize>,
    ) -> Result<SpatialQueryResult> {
        let window = crate::spatial::geometry_bounds(geometry)
            .ok_or_else(|| anyhow::anyhow!("spatial query: query geometry has no bounds"))?;
        let candidates = self.spatial_candidates_in_window(&window, node_type, subtype);
        let mut scored = Vec::new();
        for attr in candidates {
            let node_geom = match Self::node_geometry(&attr) {
                Some(g) => g,
                None => continue,
            };
            if crate::spatial::geometries_intersect(&node_geom, geometry) {
                scored.push(DistanceScoredNode {
                    node: attr,
                    distance_meters: None,
                });
            }
        }
        Ok(self.spatial_result(scored, limit, false))
    }

    fn store_node_in_txn(
        graph_db: &crate::graph::GraphDb,
        attr: &AttrNode,
        embedding_vector: Option<&[f32]>,
    ) -> anyhow::Result<()> {
        let node_type_stored = attr.node_type.clone();
        let description_val = attr.description().unwrap_or("");
        let subtype_val = attr.subtype().unwrap_or("");
        let embedding_id_val = attr.embedding_id().unwrap_or("");

        let created_at_str = attr.created_at().to_rfc3339();
        let updated_at_str = attr.updated_at().to_rfc3339();
        let version_str = attr.version().to_string();

        // Step 1: INSERT with standard properties only
        let parts: Vec<String> = vec![
            format!("{}: '{}'", PROP_UUID, Self::gql_escape(attr.id())),
            format!(
                "{}: '{}'",
                PROP_NODE_TYPE,
                Self::gql_escape(&node_type_stored)
            ),
            format!("{}: '{}'", PROP_NAME, Self::gql_escape(attr.name())),
            format!(
                "{}: '{}'",
                PROP_DESCRIPTION,
                Self::gql_escape(description_val)
            ),
            format!("{}: '{}'", PROP_SUBTYPE, Self::gql_escape(&subtype_val)),
            format!(
                "{}: '{}'",
                PROP_EMBEDDING_ID,
                Self::gql_escape(embedding_id_val)
            ),
            format!(
                "{}: '{}'",
                PROP_CREATED_AT,
                Self::gql_escape(&created_at_str)
            ),
            format!(
                "{}: '{}'",
                PROP_UPDATED_AT,
                Self::gql_escape(&updated_at_str)
            ),
            format!("{}: {}", PROP_VERSION, version_str),
        ];

        let props_str = format!("{{{}}}", parts.join(", "));
        let gql = format!("INSERT (n:{} {})", LABEL_SPIRE_NODE, props_str);
        graph_db.execute_gql_write(&gql)?;

        // Step 2: SET all envelope properties in ONE statement. GQL accepts
        // comma-separated assignments after `SET`; running one write per
        // property meant ~10-11 GQL sessions per node, which made bulk imports
        // of 15k+ nodes take ~10 minutes of CPU (each node carried ~10 dynamic
        // properties such as geometry/layer_id/OBJECTID).
        if !attr.properties.is_empty() {
            let set_parts: Vec<String> = attr
                .properties
                .iter()
                .map(|(key, val)| format!("n.{} = {}", key, Self::format_value_as_gql(val)))
                .collect();
            let set_gql = format!(
                "MATCH (n:{}) WHERE n.{} = '{}' SET {}",
                LABEL_SPIRE_NODE,
                PROP_UUID,
                Self::gql_escape(attr.id()),
                set_parts.join(", ")
            );
            graph_db.execute_gql_write(&set_gql)?;
        }

        // Step 3: SET the embedding vector property if provided
        if let Some(embedding) = embedding_vector {
            let vec_str: Vec<String> = embedding.iter().map(|v| v.to_string()).collect();
            let vec_list = format!("[{}]", vec_str.join(", "));
            let set_gql = format!(
                "MATCH (n) WHERE n.{} = '{}' SET n.embedding = {}",
                PROP_UUID,
                Self::gql_escape(attr.id()),
                vec_list,
            );
            graph_db.execute_gql_write(&set_gql)?;
        }

        Ok(())
    }

    fn execute_stream_op_in_txn(
        graph_db: &crate::graph::GraphDb,
        op: &StreamOp,
    ) -> anyhow::Result<StreamOpResult> {
        match op {
            StreamOp::StoreNode(attr) => {
                Self::store_node_in_txn(graph_db, attr, None)?;
                Ok(StreamOpResult::NodeStored(attr.clone()))
            }
            StreamOp::StoreNodeWithEmbedding {
                node,
                embedding_vector,
            } => {
                Self::store_node_in_txn(graph_db, node, Some(embedding_vector))?;
                Ok(StreamOpResult::NodeStored(node.clone()))
            }
            StreamOp::UpdateNode { id, updates } => {
                let delete_gql = format!(
                    "MATCH (n) WHERE n.uuid = '{}' DETACH DELETE n",
                    Self::gql_escape(id),
                );
                graph_db.execute_gql_write(&delete_gql)?;

                let now = Utc::now();
                let updated_node = AttrNode {
                    id: id.clone(),
                    node_type: updates
                        .node_type
                        .clone()
                        .unwrap_or_else(|| "Unknown".to_string()),
                    subtype: updates.subtype.clone().unwrap_or(None),
                    name: updates.name.clone().unwrap_or_default(),
                    description: updates.description.clone().unwrap_or(None),
                    properties: updates.properties.clone().unwrap_or_default(),
                    embedding_id: updates.embedding_id.clone().unwrap_or(None),
                    created_at: now,
                    updated_at: now,
                    version: 1,
                };

                Self::store_node_in_txn(graph_db, &updated_node, None)?;
                Ok(StreamOpResult::NodeUpdated(updated_node))
            }
            StreamOp::DeleteNode(id) => {
                let gql = format!(
                    "MATCH (n) WHERE n.uuid = '{}' DETACH DELETE n",
                    Self::gql_escape(id),
                );
                graph_db.execute_gql_write(&gql)?;
                Ok(StreamOpResult::NodeDeleted)
            }
            StreamOp::CreateRelationship(rel) => {
                let edge_uuid = Uuid::new_v4().to_string();
                let now = Utc::now();
                let edge_type_stored = relationship_type_to_gql_label(&rel.edge_type);
                let created_at_str = now.to_rfc3339();
                let props_str = format!(
                    "{{{}}}",
                    Self::edge_props_parts(rel, &edge_uuid, &created_at_str).join(", ")
                );
                let gql = format!(
                    "MATCH (a), (b) WHERE a.uuid = '{}' AND b.uuid = '{}' INSERT (a)-[e:{} {}]->(b)",
                    Self::gql_escape(&rel.from_id),
                    Self::gql_escape(&rel.to_id),
                    edge_type_stored,
                    props_str,
                );
                graph_db.execute_gql_write(&gql)?;

                Ok(StreamOpResult::RelationshipCreated(GraphEdge {
                    id: edge_uuid,
                    edge_type: rel.edge_type.clone(),
                    from_id: rel.from_id.clone(),
                    to_id: rel.to_id.clone(),
                    properties: rel.properties.clone().unwrap_or_default(),
                    created_at: now,
                    weight: rel.weight,
                }))
            }
            StreamOp::DeleteRelationship(id) => {
                let gql = format!(
                    "MATCH ()-[e]->() WHERE e.uuid = '{}' DELETE e",
                    Self::gql_escape(id),
                );
                graph_db.execute_gql_write(&gql)?;
                Ok(StreamOpResult::RelationshipDeleted)
            }
            StreamOp::SetConfig { key, value } => {
                let value_str = serde_json::to_string(value)?;
                let delete_gql = format!(
                    "MATCH (n:{}) WHERE n.{} = '{}' DELETE n",
                    LABEL_CONFIG,
                    PROP_UUID,
                    Self::gql_escape(key),
                );
                let _ = graph_db.execute_gql_write(&delete_gql);

                let props = Self::gql_props(&[(PROP_UUID, key), (PROP_CONFIG_VALUE, &value_str)]);
                let create_gql = format!("INSERT (n:{} {})", LABEL_CONFIG, props);
                graph_db.execute_gql_write(&create_gql)?;
                Ok(StreamOpResult::ConfigSet)
            }
            StreamOp::RawGql(stmt) => {
                let _output = graph_db.execute_gql_query(stmt)?;
                let json_result: Option<serde_json::Value> = None;
                Ok(StreamOpResult::RawGql(json_result))
            }
            StreamOp::MergeNode(attr) => {
                // Reuse the existing node's ID when present so relationships
                // pointing at the old node stay valid (UPSERT semantics).
                let subtype_cond = match &attr.subtype {
                    Some(st) => format!("AND n.{} = '{}'", PROP_SUBTYPE, Self::gql_escape(st)),
                    None => String::new(),
                };
                let find_gql = format!(
                    "MATCH (n:{}) WHERE n.{} = '{}' AND n.{} = '{}' {} RETURN n LIMIT 1",
                    LABEL_SPIRE_NODE,
                    PROP_NODE_TYPE,
                    Self::gql_escape(&attr.node_type),
                    PROP_NAME,
                    Self::gql_escape(&attr.name),
                    subtype_cond,
                );
                let existing_uuid = match graph_db.execute_gql_query(&find_gql) {
                    Ok(table) => table.rows().first().and_then(|row| {
                        if let Some(n_idx) = table.column_index(crate::graph::to_db_string("n")) {
                            if let Some(selene_db_core::value::Value::NodeRef(nid)) = row.get(n_idx)
                            {
                                if let Ok(props) = graph_db.resolve_node_properties(*nid) {
                                    return Self::attr_node_from_resolved(&props)
                                        .map(|a| a.id.clone());
                                }
                            }
                        }
                        None
                    }),
                    Err(_) => None,
                };
                if let Some(existing_id) = existing_uuid {
                    // Delete old edges only (keep node id stable), then re-add
                    // the node under the same UUID.
                    let delete_gql = format!(
                        "MATCH (n) WHERE n.uuid = '{}' DETACH DELETE n",
                        Self::gql_escape(&existing_id),
                    );
                    graph_db.execute_gql_write(&delete_gql)?;

                    let mut merged = attr.clone();
                    merged.id = existing_id;
                    Self::store_node_in_txn(graph_db, &merged, None)?;
                    Ok(StreamOpResult::NodeUpdated(merged))
                } else {
                    Self::store_node_in_txn(graph_db, attr, None)?;
                    Ok(StreamOpResult::NodeStored(attr.clone()))
                }
            }
            StreamOp::MergeRelationship(rel) => {
                let edge_uuid = Uuid::new_v4().to_string();
                let now = Utc::now();
                let edge_type_stored = relationship_type_to_gql_label(&rel.edge_type);

                let delete_gql = format!(
                    "MATCH (a)-[e:{}]->(b) WHERE a.uuid = '{}' AND b.uuid = '{}' DELETE e",
                    edge_type_stored,
                    Self::gql_escape(&rel.from_id),
                    Self::gql_escape(&rel.to_id),
                );
                let _ = graph_db.execute_gql_write(&delete_gql);

                let created_at_str = now.to_rfc3339();
                let props_str = format!(
                    "{{{}}}",
                    Self::edge_props_parts(rel, &edge_uuid, &created_at_str).join(", ")
                );
                let gql = format!(
                    "MATCH (a), (b) WHERE a.uuid = '{}' AND b.uuid = '{}' INSERT (a)-[e:{} {}]->(b)",
                    Self::gql_escape(&rel.from_id),
                    Self::gql_escape(&rel.to_id),
                    edge_type_stored,
                    props_str,
                );
                graph_db.execute_gql_write(&gql)?;

                Ok(StreamOpResult::RelationshipCreated(GraphEdge {
                    id: edge_uuid,
                    edge_type: rel.edge_type.clone(),
                    from_id: rel.from_id.clone(),
                    to_id: rel.to_id.clone(),
                    properties: rel.properties.clone().unwrap_or_default(),
                    created_at: now,
                    weight: rel.weight,
                }))
            }
            StreamOp::Commit | StreamOp::Rollback => Ok(StreamOpResult::RawGql(None)),
        }
    }
}

// ============================================================================
// Actor trait implementation
// ============================================================================

#[async_trait]
impl Actor for MemoryGraphActor {
    type Message = MemoryGraphMessage;

    async fn handle(&mut self, msg: Self::Message) {
        match msg {
            MemoryGraphMessage::Initialize { data_dir, reply_to } => {
                // Re-initialising the store this actor already holds is a no-op. Recovering the
                // same directory again would fail against this actor's own WAL writer lock, so a
                // caller that asks twice (a read that re-initialises lazily on every pass, or
                // `project/open` run twice on one directory) gets the open graph instead of an
                // error about a lock it holds itself.
                let result = if self.graph_db.is_some() && self.data_dir.as_ref() == Some(&data_dir)
                {
                    Ok(())
                } else {
                    self.init_graph(&data_dir)
                };
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::Release { reply_to } => {
                self.release_graph().await;
                let _ = reply_to.send(Ok(()));
            }
            MemoryGraphMessage::InitializeInMemory { data_dir, reply_to } => {
                // Fresh store → WAL-less in-memory graph (fast bulk imports,
                // persisted by `Sync`). Store with an existing snapshot →
                // recover it so restarts reload previously imported data.
                let has_snapshot = GraphDb::latest_snapshot_sequence(&data_dir)
                    .map(|s| s.is_some())
                    .unwrap_or(false);
                let result = if has_snapshot {
                    info!("MemoryGraph: snapshot found, recovering store");
                    self.init_graph(&data_dir)
                } else {
                    self.init_graph_in_memory(&data_dir)
                };
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::InitializeEmbedder {
                model_path,
                embedder,
                reply_to,
            } => {
                let result = self.init_embedder(model_path, embedder);
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::StoreAttrNode { node, reply_to } => {
                let result = (|| -> Result<AttrNode> {
                    self.store_attr_node_via_gql(&node, None)?;
                    self.schedule_snapshot();
                    Ok(node)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::GetAttrNode { id, reply_to } => {
                let result = (|| -> Result<Option<AttrNode>> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    let gql = format!(
                        "MATCH (n:{}) WHERE n.uuid = '{}' RETURN n",
                        LABEL_SPIRE_NODE,
                        Self::gql_escape(&id),
                    );
                    let table = graph_db.execute_gql_query(&gql)?;
                    let mut attr = None;
                    for row in table.rows() {
                        if let Some(n_idx) = table.column_index(crate::graph::to_db_string("n")) {
                            if let Some(selene_db_core::value::Value::NodeRef(nid)) = row.get(n_idx)
                            {
                                if let Ok(props) = graph_db.resolve_node_properties(*nid) {
                                    attr = Self::attr_node_from_resolved(&props);
                                    break;
                                }
                            }
                        }
                    }
                    Ok(attr)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::QueryAttrNodes {
                node_type,
                subtype,
                name,
                limit,
                reply_to,
            } => {
                let result = (|| -> Result<Vec<AttrNode>> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    let mut conditions: Vec<String> = Vec::new();
                    if let Some(nt) = &node_type {
                        conditions.push(format!(
                            "n.{} = '{}'",
                            PROP_NODE_TYPE,
                            Self::gql_escape(nt)
                        ));
                    }
                    if let Some(st) = &subtype {
                        conditions.push(format!("n.{} = '{}'", PROP_SUBTYPE, Self::gql_escape(st)));
                    }
                    if let Some(nm) = &name {
                        conditions.push(format!("n.{} = '{}'", PROP_NAME, Self::gql_escape(nm)));
                    }
                    let where_clause = if conditions.is_empty() {
                        String::new()
                    } else {
                        format!(" WHERE {}", conditions.join(" AND "))
                    };
                    let limit_clause = limit.map(|l| format!(" LIMIT {}", l)).unwrap_or_default();
                    let gql = format!(
                        "MATCH (n:{}){} RETURN n{}",
                        LABEL_SPIRE_NODE, where_clause, limit_clause,
                    );
                    let table = graph_db.execute_gql_query(&gql)?;
                    let mut out = Vec::new();
                    for row in table.rows() {
                        if let Some(n_idx) = table.column_index(crate::graph::to_db_string("n")) {
                            if let Some(selene_db_core::value::Value::NodeRef(nid)) = row.get(n_idx)
                            {
                                if let Ok(props) = graph_db.resolve_node_properties(*nid) {
                                    if let Some(attr) = Self::attr_node_from_resolved(&props) {
                                        out.push(attr);
                                    }
                                }
                            }
                        }
                    }
                    Ok(out)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::QueryAttrNodesWhere {
                subtype,
                props,
                limit,
                reply_to,
            } => {
                let result = (|| -> Result<Vec<AttrNode>> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    let mut conditions: Vec<String> = Vec::new();
                    if let Some(st) = &subtype {
                        conditions.push(format!("n.{} = '{}'", PROP_SUBTYPE, Self::gql_escape(st)));
                    }
                    for (key, value) in &props {
                        conditions.push(format!("n.{} = '{}'", key, Self::gql_escape(value)));
                    }
                    let where_clause = if conditions.is_empty() {
                        String::new()
                    } else {
                        format!(" WHERE {}", conditions.join(" AND "))
                    };
                    let limit_clause = limit.map(|l| format!(" LIMIT {}", l)).unwrap_or_default();
                    let gql = format!(
                        "MATCH (n:{}){} RETURN n{}",
                        LABEL_SPIRE_NODE, where_clause, limit_clause,
                    );
                    let table = graph_db.execute_gql_query(&gql)?;
                    let mut out = Vec::new();
                    for row in table.rows() {
                        if let Some(n_idx) = table.column_index(crate::graph::to_db_string("n")) {
                            if let Some(selene_db_core::value::Value::NodeRef(nid)) = row.get(n_idx)
                            {
                                if let Ok(props) = graph_db.resolve_node_properties(*nid) {
                                    if let Some(attr) = Self::attr_node_from_resolved(&props) {
                                        out.push(attr);
                                    }
                                }
                            }
                        }
                    }
                    Ok(out)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::MergeAttrNode { node, reply_to } => {
                let result = (|| -> Result<AttrNode> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    // Reuse an existing UUID for the same (node_type, subtype,
                    // name) so upserts keep relationships pointing at the old node.
                    let subtype_cond = match &node.subtype {
                        Some(st) => format!("AND n.{} = '{}'", PROP_SUBTYPE, Self::gql_escape(st)),
                        None => String::new(),
                    };
                    let gql = format!(
                        "MATCH (n:{}) WHERE n.{} = '{}' AND n.{} = '{}' {} RETURN n LIMIT 1",
                        LABEL_SPIRE_NODE,
                        PROP_NODE_TYPE,
                        Self::gql_escape(&node.node_type),
                        PROP_NAME,
                        Self::gql_escape(&node.name),
                        subtype_cond,
                    );
                    let existing_uuid = match graph_db.execute_gql_query(&gql) {
                        Ok(table) => table.rows().first().and_then(|row| {
                            if let Some(n_idx) = table.column_index(crate::graph::to_db_string("n"))
                            {
                                if let Some(selene_db_core::value::Value::NodeRef(nid)) =
                                    row.get(n_idx)
                                {
                                    if let Ok(props) = graph_db.resolve_node_properties(*nid) {
                                        return Self::attr_node_from_resolved(&props)
                                            .map(|a| a.id.clone());
                                    }
                                }
                            }
                            None
                        }),
                        Err(_) => None,
                    };
                    let stored = if let Some(id) = existing_uuid {
                        self.delete_node_via_gql(&id)?;
                        let mut merged = node;
                        merged.id = id;
                        self.store_attr_node_via_gql(&merged, None)?;
                        merged
                    } else {
                        self.store_attr_node_via_gql(&node, None)?;
                        node
                    };
                    self.schedule_snapshot();
                    Ok(stored)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::UpdateNode {
                id,
                updates,
                reply_to,
            } => {
                let result = (|| -> Result<AttrNode> {
                    let existing = self
                        .query_attr_node_by_uuid(&id)
                        .ok_or_else(|| anyhow::anyhow!("Node not found: {}", id))?;
                    let updated = Self::apply_attr_updates(&existing, updates);

                    self.delete_node_via_gql(&id)?;
                    self.store_attr_node_via_gql(&updated, None)?;
                    self.schedule_snapshot();
                    Ok(updated)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::DeleteNode { id, reply_to } => {
                let result: Result<()> = (|| {
                    if self.query_attr_node_by_uuid(&id).is_none() {
                        return Err(anyhow::anyhow!("Node not found: {}", id));
                    }
                    self.delete_node_via_gql(&id)
                })();
                if result.is_ok() {
                    self.schedule_snapshot();
                }
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::CreateRelationship { rel, reply_to } => {
                let result = (|| -> Result<GraphEdge> {
                    self.query_attr_node_by_uuid(&rel.from_id)
                        .ok_or_else(|| anyhow::anyhow!("Source node not found: {}", rel.from_id))?;
                    self.query_attr_node_by_uuid(&rel.to_id)
                        .ok_or_else(|| anyhow::anyhow!("Target node not found: {}", rel.to_id))?;

                    if rel.edge_type == RelationshipType::DependsOn
                        && self.would_create_cycle(&rel.from_id, &rel.to_id)
                    {
                        return Err(anyhow::anyhow!(
                            "Adding this DependsOn edge would create a cycle"
                        ));
                    }

                    let edge_uuid = Uuid::new_v4().to_string();
                    let now = Utc::now();
                    let edge_type_stored = relationship_type_to_gql_label(&rel.edge_type);
                    let created_at_str = now.to_rfc3339();
                    let edge_props = Self::edge_props_parts(&rel, &edge_uuid, &created_at_str);

                    self.store_edge_via_gql(
                        &rel.from_id,
                        &edge_type_stored,
                        &rel.to_id,
                        &edge_props,
                    )?;
                    self.schedule_snapshot();

                    Ok(GraphEdge {
                        id: edge_uuid,
                        edge_type: rel.edge_type,
                        from_id: rel.from_id,
                        to_id: rel.to_id,
                        properties: rel.properties.unwrap_or_default(),
                        created_at: now,
                        weight: rel.weight,
                    })
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::GetRelationships { node_id, reply_to } => {
                let edges = self.query_edges_for_node(&node_id);
                let _ = reply_to.send(Ok(edges));
            }
            MemoryGraphMessage::DeleteRelationship { id, reply_to } => {
                let result = self.delete_edge_via_gql(&id);
                if result.is_ok() {
                    self.schedule_snapshot();
                }
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::Traverse {
                start_node_id,
                options,
                reply_to,
            } => {
                let result = self.traverse(&start_node_id, &options);
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::GetProjectContext { reply_to } => {
                let result = {
                    let nodes = self.query_all_spire_nodes();
                    let stats = ProjectStats {
                        total_nodes: nodes.len(),
                        total_relationships: self
                            .graph_db
                            .as_ref()
                            .map(|g| g.edge_count())
                            .unwrap_or(0),
                        last_updated: Utc::now(),
                    };
                    let project = nodes
                        .iter()
                        .find(|n| n.node_type_str() == "Project")
                        .cloned()
                        .unwrap_or_else(|| AttrNode {
                            id: "unknown".to_string(),
                            node_type: "Project".to_string(),
                            subtype: None,
                            name: "Unknown Project".to_string(),
                            description: None,
                            properties: HashMap::new(),
                            embedding_id: None,
                            created_at: Utc::now(),
                            updated_at: Utc::now(),
                            version: 1,
                        });

                    let mut active_context_nodes: Vec<AttrNode> = nodes
                        .iter()
                        .filter(|n| n.node_type_str() == "ActiveContext")
                        .cloned()
                        .collect();
                    active_context_nodes.sort_by(|a, b| b.created_at().cmp(&a.created_at()));
                    let active_context = active_context_nodes.into_iter().next();

                    let mut milestones: Vec<AttrNode> = nodes
                        .iter()
                        .filter(|n| n.node_type_str() == "Milestone")
                        .cloned()
                        .collect();
                    milestones.sort_by(|a, b| b.created_at().cmp(&a.created_at()));

                    let mut blockers: Vec<AttrNode> = nodes
                        .iter()
                        .filter(|n| n.node_type_str() == "Blocker")
                        .cloned()
                        .collect();
                    blockers.sort_by(|a, b| b.created_at().cmp(&a.created_at()));

                    let mut recent_decisions: Vec<AttrNode> = nodes
                        .iter()
                        .filter(|n| n.node_type_str() == "Decision")
                        .cloned()
                        .collect();
                    recent_decisions.sort_by(|a, b| b.created_at().cmp(&a.created_at()));

                    let mut recent_entities: Vec<AttrNode> = nodes
                        .iter()
                        .filter(|n| n.node_type_str() == "Entity")
                        .cloned()
                        .collect();
                    recent_entities.sort_by(|a, b| b.created_at().cmp(&a.created_at()));

                    let mut standards: Vec<AttrNode> = nodes
                        .iter()
                        .filter(|n| n.node_type_str() == "Standard")
                        .cloned()
                        .collect();
                    standards.sort_by(|a, b| b.created_at().cmp(&a.created_at()));

                    Ok(ProjectSnapshot {
                        project,
                        active_context,
                        milestones,
                        blockers,
                        recent_decisions,
                        recent_entities,
                        standards,
                        stats,
                    })
                };
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::SearchContext {
                query,
                options,
                reply_to,
            } => {
                let result = self.handle_search_context(query, options).await;
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::AddMemory {
                text,
                metadata,
                reply_to,
            } => {
                let result = self.handle_add_memory(text, metadata).await;
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::Recall {
                query,
                limit,
                reply_to,
            } => {
                let result = self.handle_recall(query, limit).await;
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::EmbedTexts { texts, reply_to } => {
                let result = (|| async {
                    let embedder = self
                        .embedder
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("Embedder not initialized"))?;
                    let embs = embedder.embed_batch(&texts).await?;
                    Ok(embs
                        .into_iter()
                        .map(|e| e.vector)
                        .collect::<Vec<Vec<f32>>>())
                })()
                .await;
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::EnsureEmbeddingVectorIndex { reply_to } => {
                let result = (|| -> Result<()> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    match graph_db.create_vector_index(
                        LABEL_SPIRE_NODE,
                        "embedding",
                        384,
                        VectorIndexKind::Flat,
                    ) {
                        Ok(()) => Ok(()),
                        Err(e) if e.to_string().contains("already exists") => Ok(()),
                        Err(e) if e.to_string().contains("is not a vector") => Ok(()),
                        Err(e) => Err(e),
                    }
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::RebuildVectorIndexes { reply_to } => {
                let result = (|| -> Result<()> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    graph_db.rebuild_vector_indexes()?;
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::SetNodeEmbeddings { items, reply_to } => {
                let result = (|| -> Result<()> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    for (id, vector) in items {
                        let vec_str: String = vector
                            .iter()
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let gql = format!(
                            "MATCH (n) WHERE n.uuid = '{}' SET n.embedding = CAST([{}] AS VECTOR)",
                            Self::gql_escape(&id),
                            vec_str
                        );
                        graph_db.execute_gql_write(&gql)?;
                    }
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::SetNodeEmbedding {
                id,
                vector,
                reply_to,
            } => {
                let result = (|| -> Result<()> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;
                    let vec_str: String = vector
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let gql = format!(
                        "MATCH (n) WHERE n.uuid = '{}' SET n.embedding = CAST([{}] AS VECTOR)",
                        Self::gql_escape(&id),
                        vec_str
                    );
                    graph_db.execute_gql_write(&gql)?;
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::SpatialQuery {
                query,
                node_type,
                subtype,
                limit,
                reply_to,
            } => {
                let result =
                    self.run_spatial_query(&query, node_type.as_deref(), subtype.as_deref(), limit);
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::SetConfig {
                key,
                value,
                reply_to,
            } => {
                let result = (|| -> Result<()> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    let value_str = serde_json::to_string(&value)?;

                    let delete_gql = format!(
                        "MATCH (n:{}) WHERE n.{} = '{}' DELETE n",
                        LABEL_CONFIG,
                        PROP_UUID,
                        Self::gql_escape(&key),
                    );
                    let _ = graph_db.execute_gql_write(&delete_gql);

                    let props =
                        Self::gql_props(&[(PROP_UUID, &key), (PROP_CONFIG_VALUE, &value_str)]);
                    let create_gql = format!("INSERT (n:{} {})", LABEL_CONFIG, props);
                    graph_db.execute_gql_write(&create_gql)?;
                    self.schedule_snapshot();
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::GetConfig { key, reply_to } => {
                let result = (|| -> Result<Option<serde_json::Value>> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    let gql = format!(
                        "MATCH (n:{}) WHERE n.{} = '{}' RETURN n.{}",
                        LABEL_CONFIG,
                        PROP_UUID,
                        Self::gql_escape(&key),
                        PROP_CONFIG_VALUE,
                    );
                    match graph_db.execute_gql_query(&gql) {
                        Ok(table) => {
                            if let Some(row) = table.rows().first() {
                                if let Some(Value::String(val)) = row.get(0) {
                                    let json: serde_json::Value =
                                        serde_json::from_str(val.as_ref())?;
                                    return Ok(Some(json));
                                }
                            }
                            Ok(None)
                        }
                        _ => Ok(None),
                    }
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::BootstrapMcpConfig {
                config_path,
                reply_to,
            } => {
                let result = (|| -> Result<()> {
                    let content = std::fs::read_to_string(&config_path)?;
                    let config: McpConfigFile = serde_json::from_str(&content)?;
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    let _ = graph_db.execute_gql_write("MATCH (n:SpireMcpConfig) DELETE n");

                    for server in config.servers {
                        let entry = McpServerConfigEntry {
                            name: server.name,
                            command: server.command,
                            args: server.args,
                            env: server.env,
                            url: server.url,
                            headers: server.headers,
                            autostart: server.autostart,
                        };
                        let entry_json = serde_json::to_string(&entry)?;
                        let props = Self::gql_props(&[
                            (PROP_UUID, &entry.name),
                            (PROP_CONFIG_VALUE, &entry_json),
                        ]);
                        let gql = format!("INSERT (n:SpireMcpConfig {})", props);
                        graph_db.execute_gql_write(&gql)?;
                    }
                    self.schedule_snapshot();
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::GetMcpConfig { reply_to } => {
                let result = (|| -> Result<Vec<McpServerConfigEntry>> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    let gql = format!("MATCH (n:SpireMcpConfig) RETURN n.{}", PROP_CONFIG_VALUE);
                    tracing::info!("GetMcpConfig: executing GQL: {}", gql);
                    let mut entries = Vec::new();
                    match graph_db.execute_gql_query(&gql) {
                        Ok(table) => {
                            tracing::info!(
                                "GetMcpConfig: got table with {} rows",
                                table.rows().len()
                            );
                            for (row_idx, row) in table.rows().iter().enumerate() {
                                tracing::info!("GetMcpConfig: processing row {}", row_idx);
                                if let Some(Value::String(json_str)) = row.get(0) {
                                    tracing::info!(
                                        "GetMcpConfig: found config_value: {}",
                                        json_str.to_string()
                                    );
                                    if let Ok(entry) = serde_json::from_str::<McpServerConfigEntry>(
                                        json_str.as_ref(),
                                    ) {
                                        entries.push(entry);
                                    } else {
                                        tracing::warn!("GetMcpConfig: failed to parse McpServerConfigEntry from: {}", json_str.to_string());
                                    }
                                } else {
                                    tracing::warn!("GetMcpConfig: column 0 is not a String in row {} (got {:?})", row_idx, row.get(0));
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!("GetMcpConfig: query error: {}", e);
                        }
                    }

                    tracing::info!("GetMcpConfig: returning {} entries", entries.len());
                    Ok(entries)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::BootstrapPlatforms {
                platforms,
                reply_to,
            } => {
                let result = (|| -> Result<()> {
                    // **Create-if-missing.** An entry the graph already holds under the current
                    // catalogue schema is the record; a seed is an *import*, so it writes only what
                    // the graph does not have yet and never clobbers an entry that was edited. The
                    // delete-everything seed this replaces made the file the master and silently
                    // discarded every graph-side edit on the next start.
                    let mut to_write: Vec<&serde_json::Value> = Vec::new();
                    for p in &platforms {
                        let id = p.get("id").and_then(|v| v.as_str()).unwrap_or_default();
                        if id.is_empty() {
                            continue;
                        }
                        match self.platform_entry_holds(id) {
                            // Held under the current schema: the record, left alone.
                            Some(true) => continue,
                            // Held, but written by the file-derived seeder that stamped no schema:
                            // a projection of a file, rewritten once so its capability blocks,
                            // provenance and display name become facts the graph holds itself.
                            Some(false) => self.remove_platform_entry(id)?,
                            None => {}
                        }
                        to_write.push(p);
                    }
                    // Nodes first, then the declarations: an edge can only be written between two
                    // nodes that exist, and a board's `via` edge names its chip — which the store
                    // may be listing after the board, not before it.
                    for p in &to_write {
                        self.store_platform_node(p)?;
                    }
                    for p in &to_write {
                        self.store_platform_declarations(p)?;
                    }
                    self.schedule_snapshot();
                    info!(
                        "BootstrapPlatforms: wrote {} of {} catalogue entries (the graph already held the rest)",
                        to_write.len(),
                        platforms.len()
                    );
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::UpsertPlatform { platform, reply_to } => {
                let result = (|| -> Result<()> {
                    let id = platform
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if id.is_empty() {
                        anyhow::bail!("UpsertPlatform: the entry carries no `id`");
                    }
                    // **Replace, not accumulate**: the entry's own nodes go first, so a rewrite
                    // cannot leave a pin, a part or an edge the entry no longer declares.
                    self.remove_platform_entry(&id)?;
                    self.store_platform_entry(&platform)?;
                    self.schedule_snapshot();
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::GetPlatforms { reply_to } => {
                let result = (|| -> Result<Vec<serde_json::Value>> {
                    let nodes = self.query_attr_nodes(Some("Platform"), None, None, None);
                    Ok(nodes
                        .iter()
                        .filter_map(Self::platform_node_to_json)
                        .collect())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::SeedIntents {
                config_path,
                reply_to,
            } => {
                let result = async {
                    let content = std::fs::read_to_string(&config_path)
                        .map_err(|e| anyhow::anyhow!("Failed to read intents config: {}", e))?;
                    let intents_config: serde_json::Value = serde_json::from_str(&content)
                        .map_err(|e| anyhow::anyhow!("Failed to parse intents config: {}", e))?;
                    let graph_db = self.graph_db.as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    let intents = intents_config.get("intents")
                        .and_then(|v| v.as_array())
                        .ok_or_else(|| anyhow::anyhow!("Missing or invalid 'intents' array in config"))?;

                    let mut created_nodes: Vec<(String, String, String)> = Vec::new();

                    for intent in intents {
                        let name = intent.get("name")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow::anyhow!("Intent missing 'name' field"))?;
                        let description = intent.get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        let patterns = intent.get("patterns")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter()
                                .filter_map(|p| p.as_str())
                                .collect::<Vec<_>>()
                                .join(" "))
                            .unwrap_or_default();
                        let embed_text = if patterns.is_empty() {
                            format!("{}: {}", name, description)
                        } else {
                            format!("{}: {}. Patterns: {}", name, description, patterns)
                        };

                        let uuid = format!("intent-{}", name);

                        let mut prop_parts: Vec<String> = vec![
                            format!("{}: '{}'", PROP_UUID, Self::gql_escape(&uuid)),
                            format!("{}: '{}'", PROP_NODE_TYPE, "Standard"),
                            format!("{}: '{}'", PROP_SUBTYPE, "intent"),
                            format!("{}: '{}'", PROP_NAME, Self::gql_escape(name)),
                            format!("{}: '{}'", PROP_DESCRIPTION, Self::gql_escape(description)),
                        ];

                        if let Some(patterns) = intent.get("patterns").and_then(|v| v.as_array()) {
                            let pattern_strs: Vec<String> = patterns.iter()
                                .filter_map(|p| p.as_str())
                                .map(|p| format!("'{}'", Self::gql_escape(p)))
                                .collect();
                            prop_parts.push(format!("patterns: [{}]", pattern_strs.join(", ")));
                        }

                        if let Some(priority) = intent.get("priority").and_then(|v| v.as_u64()) {
                            prop_parts.push(format!("priority: {}", priority));
                        }

                        if let Some(handler) = intent.get("handler").and_then(|v| v.as_str()) {
                            prop_parts.push(format!("handler: '{}'", Self::gql_escape(handler)));
                        }

                        if let Some(action) = intent.get("action").and_then(|v| v.as_str()) {
                            prop_parts.push(format!("action: '{}'", Self::gql_escape(action)));
                        }

                        if let Some(requires_approval) = intent.get("requires_approval").and_then(|v| v.as_bool()) {
                            prop_parts.push(format!("requires_approval: {}", requires_approval));
                        }

                        if let Some(state_reqs) = intent.get("state_requirements").and_then(|v| v.as_array()) {
                            let req_strs: Vec<String> = state_reqs.iter()
                                .filter_map(|r| r.as_str())
                                .map(|r| format!("'{}'", Self::gql_escape(r)))
                                .collect();
                            prop_parts.push(format!("state_requirements: [{}]", req_strs.join(", ")));
                        }

                        let props_str = format!("{{{}}}", prop_parts.join(", "));
                        let gql = format!("INSERT (n:SpireNode {})", props_str);
                        graph_db.execute_gql_write(&gql)?;

                        created_nodes.push((uuid, name.to_string(), embed_text));
                    }

                    let embedder_opt = self.embedder.as_ref().cloned();
                    if let Some(embedder) = embedder_opt {
                        for (uuid, name, embed_text) in &created_nodes {
                            match embedder.embed(embed_text).await {
                                Ok(embedding) => {
                                    let vec_str: Vec<String> = embedding.vector.iter()
                                        .map(|v| v.to_string())
                                        .collect();
                                    let vec_list = format!("[{}]", vec_str.join(", "));
                                    let set_gql = format!(
                                        "MATCH (n) WHERE n.{} = '{}' SET n.embedding = {}",
                                        PROP_UUID,
                                        Self::gql_escape(uuid),
                                        vec_list,
                                    );
                                    if let Err(e) = graph_db.execute_gql_write(&set_gql) {
                                        warn!("SeedIntents: failed to set embedding for intent '{}': {}", name, e);
                                    }
                                }
                                Err(e) => {
                                    warn!("SeedIntents: failed to embed intent '{}': {}", name, e);
                                }
                            }
                        }
                    } else {
                        info!("SeedIntents: no embedder available, skipping intent embeddings");
                    }

                    self.schedule_snapshot();
                    Ok::<_, anyhow::Error>(())
                }.await;
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::AtomicUpdateNode {
                id,
                updates,
                reply_to,
            } => {
                let result = (|| -> Result<AttrNode> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    let existing = self
                        .query_attr_node_by_uuid(&id)
                        .ok_or_else(|| anyhow::anyhow!("Node not found: {}", id))?;
                    let updated = Self::apply_attr_updates(&existing, updates);

                    graph_db.execute_gql_write(&format!(
                        "MATCH (n) WHERE n.uuid = '{}' DETACH DELETE n",
                        Self::gql_escape(&id),
                    ))?;
                    self.store_attr_node_via_gql(&updated, None)?;

                    self.schedule_snapshot();
                    Ok(updated)
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::BatchGql {
                statements,
                reply_to,
            } => {
                let result = (|| -> Result<()> {
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    for stmt in &statements {
                        graph_db.execute_gql_query(stmt)?;
                    }
                    self.schedule_snapshot();
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
            MemoryGraphMessage::OpenTransactionStream { reply_to } => {
                let graph_db = match self.graph_db.as_ref() {
                    Some(db) => db.clone(),
                    None => {
                        let _ = reply_to.send(mpsc::channel(64).0);
                        return;
                    }
                };

                let (tx, mut rx): (
                    mpsc::Sender<TransactionRequest>,
                    mpsc::Receiver<TransactionRequest>,
                ) = mpsc::channel(64);
                let snapshot_tx = self.snapshot_tx.clone();

                std::thread::spawn(move || {
                    loop {
                        let request = match rx.blocking_recv() {
                            Some(req) => req,
                            None => break,
                        };

                        match request.operation {
                            StreamOp::Commit | StreamOp::Rollback => {
                                let _ = request.reply_to.send(Ok(StreamOpResult::RawGql(None)));
                                break;
                            }
                            _ => {
                                let op_result =
                                    Self::execute_stream_op_in_txn(&graph_db, &request.operation);
                                let is_err = op_result.is_err();
                                let _ = request.reply_to.send(op_result.map_err(|e| e.to_string()));
                                if is_err {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(ref stx) = snapshot_tx {
                        let _ = stx.send(());
                    }
                });

                let _ = reply_to.send(tx);
            }
            MemoryGraphMessage::Sync { reply_to } => {
                let result = (|| -> Result<()> {
                    let data_dir = self
                        .data_dir
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("data_dir not set"))?;
                    let graph_db = self
                        .graph_db
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("GraphDb not initialized"))?;

                    // The checkpoint is idempotent at the WAL high-water mark, so a
                    // concurrent debounced snapshot write cannot race into a
                    // duplicate sequence.
                    match graph_db.checkpoint(data_dir, true)? {
                        Some(outcome) => info!(
                            "MemoryGraph: snapshot written (seq={}, sections={})",
                            outcome.snapshot_seq, outcome.section_count
                        ),
                        None => info!("MemoryGraph: checkpoint skipped (no new commits)"),
                    }
                    graph_db.compact()?;
                    Ok(())
                })();
                let _ = reply_to.send(result);
            }
        }
    }
}

// ============================================================================
// Value Conversion Helpers
// ============================================================================

/// Convert a `selene_db_core::value::Value` to a `serde_json::Value`.
fn selene_value_to_json(val: &Value) -> Option<serde_json::Value> {
    match val {
        Value::Null => Some(serde_json::Value::Null),
        Value::Bool(b) => Some(serde_json::Value::Bool(*b)),
        Value::Int(i) => Some(serde_json::Value::Number(serde_json::Number::from(*i))),
        Value::Float(f) => serde_json::Number::from_f64(*f).map(serde_json::Value::Number),
        Value::Decimal(d) => d
            .to_string()
            .parse::<serde_json::Number>()
            .ok()
            .map(serde_json::Value::Number),
        Value::String(s) => {
            let text = s.to_string();
            // Complex values (arrays/objects) are persisted as JSON-encoded
            // scalar strings (see `format_value_as_gql`). Round-trip them back
            // to their structured form when the stored text parses as a JSON
            // array or object; otherwise it's a genuine plain string.
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                if parsed.is_array() || parsed.is_object() {
                    return Some(parsed);
                }
            }
            Some(serde_json::Value::String(text))
        }
        Value::List(list) => {
            let items: Vec<serde_json::Value> =
                list.iter().filter_map(selene_value_to_json).collect();
            Some(serde_json::Value::Array(items))
        }
        Value::Record(record) => {
            let mut obj = serde_json::Map::new();
            if let selene_db_core::value::Record::Open(fields) = record.as_ref() {
                for (k, v) in fields.iter() {
                    if let Some(json_val) = selene_value_to_json(v) {
                        obj.insert(k.to_string(), json_val);
                    }
                }
            }
            Some(serde_json::Value::Object(obj))
        }
        _ => None,
    }
}
