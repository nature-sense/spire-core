# API Reference

<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (c) 2026 NatureSense -->

Complete public API of `spire-core`, organised by module. Each entry lists the
item's **signature**, its **purpose**, and any usage **notes**. Types marked
*re-export* are defined elsewhere and re-exported at the given path.

- [`actors`](#actors) — `messages`, `progress`, `tools`, `web_search`, `rag`,
  `rag_ingest`, `system_prompt`, `tile`, `tool_providers`, `prompt_handler`
- [`subsystems`](#subsystems) — `chat`, `graph`, `llm`, `mcp`, `tools`
- [`modules`](#modules) — filesystem, git, process, search, terminal
- [`models`](#models) — `embedding`, `memory_graph`, `analysis`
- [`embedder`](#embedder)
- [`mcp`](#mcp) — `client`
- [`config`](#config)
- [`analyzer`](#analyzer) — `scanner`, `tree_builder`, `models`
- [`graph`](#graph)
- [`platform`](#platform)
- [`transport`](#transport) — `socket`
- [`build_types`](#build-types)
- [`spatial`](#spatial) — WGS84 geometry functions behind the memory graph's spatial queries
- [`tiles`](#tiles) — MVT encoding of graph features for map UIs

---

## actors

### `actors::messages`

Platform-owned tool metadata (moved here from `spire-actor` to keep the runtime
domain-agnostic). Re-exported at `spire_core::actors::*`.

```rust
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}
```
**Purpose:** describes a tool for LLM tool-calling (OpenAI-compatible `tools`
array) and for the tool registry.
**Notes:** `serde::Serialize`/`Deserialize` are derived; used by `LlmActor`,
`ToolsActor`, `SystemPromptActor`, all modules, and `spire-code` tool providers.

```rust
pub struct ToolMessage {
    pub tool: String,
    pub args: serde_json::Value,
    pub response_tx: Responder<serde_json::Value>,
}
```
**Purpose:** generic tool-invocation message (request/reply).
**Notes:** `Responder<T>` is `oneshot::Sender<Result<T, ActorError>>` from
`spire-actor`. Kept as part of the re-exported API.

### `actors::progress` — `ProgressActor`

```rust
pub struct ProgressActor;                    // Default constructible
pub enum ProgressMessage {
    Publish { update: ProgressUpdate },                          // broadcast
    Subscribe { reply_to: oneshot::Sender<broadcast::Receiver<ProgressUpdate>> },
}
pub enum ProgressStatus { Running, Completed, Failed }
pub struct ProgressUpdate {
    pub task_id: String, pub message: String, pub percent: f64,
    pub status: ProgressStatus, pub metadata: Option<serde_json::Value>,
}
```
**Purpose:** publish/subscribe progress for long-running operations (startup
phases, ingestion, builds). UI subscribers receive a `tokio::sync::broadcast`
stream.

### `actors::tools` — `ToolsActor`

```rust
pub struct RegisteredTool { pub info: ToolInfo, pub server: String }
pub enum ToolsMessage {
    RegisterTool      { server: String, info: ToolInfo, reply_to: Responder<()> },
    UnregisterServer  { server: String, reply_to: Responder<()> },
    ListTools         { reply_to: oneshot::Sender<Vec<ToolInfo>> },
    CallTool          { tool: String, args: Value, reply_to: Responder<Value> },
    RegisterVscodeTools { reply_to: Responder<()> },
}
pub fn ToolsActor::new(tool_router_tx: mpsc::Sender<ToolRouterMessage>) -> Self
```
**Purpose:** registration and dispatch of static tools; pre-registers the VS
Code extension tools at startup. Delegates actual calls to `ToolRouterActor`.

### `actors::web_search` (tool library — not an actor)

```rust
pub fn tool_definitions() -> Vec<ToolInfo>                 // wikipedia_search,
                                                           // wikipedia_extract, web_search
pub async fn call(tool_name: &str, args: Value) -> Result<Value, String>
pub async fn wikipedia_search(query: &str, limit: usize) -> Result<Value, String>
pub async fn wikipedia_extract(title: &str) -> Result<Value, String>
```
**Purpose:** stateless web-search tools (Wikipedia + Tavily-backed), registered by
`spire-code`'s tool builder as static tool handlers.
**Notes:** HTML extraction uses `regex` (no backreferences); Tavily API key is
read from config via `config::get_global_llm_config_key("tavily.api_key")`.

### `actors::rag` — `RagActor`

Per-domain retrieval-augmented generation. Retrieval re-embeds the query and
scores chunks with **cosine similarity**; when the embedder is the no-op
placeholder (zero vectors) it falls back to lexical Jaccard overlap.

```rust
pub enum RagMessage {
    Query { domain: String, query: String, top_k: usize,
            reply_to: oneshot::Sender<Result<Vec<RagChunkResult>>> },
    ListDomains { reply_to: oneshot::Sender<Result<Vec<RagDomainInfo>>> },
    ListManifests { project_root: PathBuf,
                    reply_to: oneshot::Sender<Result<Vec<RagManifestInfo>>> },
    IngestGraphConfig { manifest_path: PathBuf, project_root: Option<PathBuf>,
                        reply_to: oneshot::Sender<Result<IngestReport>> },
    ListSources { domain: String,
                  reply_to: oneshot::Sender<Result<Vec<rag_ingest::SourceStatus>>> },
    FindInterfaces { domain: String, query: String, top_k: usize,
                     reply_to: oneshot::Sender<Result<Vec<RagChunkResult>>> },
}

pub struct RagChunkResult { pub domain: String, pub source_path: String,
                            pub chunk_index: u32, pub text: String, pub score: f32 }
pub struct RagDomainInfo  { pub id: String, pub name: String, pub description: String,
                            pub chunk_count: u64, pub source_count: u64,
                            pub corpus_version: String, pub token_count: u64,
                            pub entity_count: u64, pub relationship_count: u64 }
pub struct RagManifestInfo { pub platform_id: String, pub domain: String,
                            pub path: String, pub corpus_version: String,
                            pub description: String }
pub struct EmbedderService(pub std::sync::Arc<dyn Embedder>); // Sized wrapper
```

Constructors: `RagActor::new(knowledge_tx, memory_graph_tx, Arc<dyn Embedder>)`,
`RagActor::new_shared(memory_graph_tx, Arc<dyn Embedder>)`, and
`RagActor::from_registry(knowledge_tx, memory_graph_tx, Arc<ServiceRegistry>)`
(embedder resolved from the `"embedder"` service; falls back to `NoopEmbedder`).
**Purpose:** query a domain corpus, list domains/manifests/sources, and drive
ingestion. **Notes:** the data plane is the user-level KnowledgeStore
(`knowledge_dir()`), separate from the project graph.

### `actors::rag_ingest` (ingestion library — not an actor)

```rust
pub struct GraphRagConfig { /* pipeline, knowledge domain, sources, chunking,
                               extraction rules, entity/relationship rules,
                               embedding + output config */ }
pub struct IngestContext {
    pub knowledge_tx: mpsc::Sender<MemoryGraphMessage>,
    pub memory_graph_tx: mpsc::Sender<MemoryGraphMessage>,
    pub embedder: std::sync::Arc<dyn Embedder>,
}
pub async fn ingest_graph_config(ctx: &IngestContext, manifest_path: &Path,
                                 project_root: Option<&Path>) -> Result<IngestReport>
pub fn resolve_domain(target_platform: &str) -> String
pub fn corpus_version_for(config: &GraphRagConfig) -> String   // 16-hex fingerprint
pub struct IngestReport { /* domain, chunks, entities, relationships, skipped sources */ }
pub struct SourceStatus { /* id, status, chunks, files, reason */ }
```
**Purpose:** parse the canonical `ingest.yaml` (`GraphRagConfig`) and execute a
full ingest: fetch sources → extract → chunk → batch-embed → store
chunks/entities/relationships → persist per-source status. See
[`rag.md`](rag.md).

### `actors::tile` — `TileActor`

```rust
pub struct TileFilters { pub node_type: Option<String>, pub subtype: Option<String>,
                         pub limit: Option<usize> }

pub enum TileMessage {
    GetTileFeatures { filters: TileFilters, z: u8, x: u32, y: u32,
                      reply_to: oneshot::Sender<Result<Vec<AttrNode>>> },
    GetTile        { filters: TileFilters, z: u8, x: u32, y: u32,
                      reply_to: oneshot::Sender<Result<Vec<u8>>> },   // MVT bytes
    ClearCache     { reply_to: oneshot::Sender<()> },
}
pub fn TileActor::new(memory_graph_tx: mpsc::Sender<MemoryGraphMessage>) -> Self
pub fn TileActor::with_capacity(capacity: usize) -> Self
```
**Purpose:** serve slippy-map tile feature sets (and MVT bytes) for map UIs from
the memory graph. Mirrors `RagActor`: it holds a `memory_graph_tx` sender and
never owns graph state.
**Notes:** `GetTileFeatures`/`GetTile` translate `z/x/y` via `spatial::tile_bounds`
and run a `SpatialQuery::Intersects`; results are LRU-cached per
`(filters, z, x, y)`. MVT encoding runs on a blocking task (see `tiles`).

### `actors::system_prompt` — `SystemPromptActor`

```rust
pub type ProjectToolCaller = std::sync::Arc<dyn Fn(String, serde_json::Value)
    -> futures::future::BoxFuture<'static, serde_json::Value> + Send + Sync>;
pub enum SystemPromptMessage {
    Initialize { project_tool_caller: ProjectToolCaller, reply_to: oneshot::Sender<Result<(), String>> },
    BuildPrefix { tools_hash: u64, tools: Vec<ToolInfo>, reply_to: oneshot::Sender<Vec<ChatMessageData>> },
    Invalidate,   // drop the cached prefix; next BuildPrefix rebuilds
}
```
**Purpose:** build the system-prompt prefix (with project context) and serve it
from cache while the tool set hash is unchanged.

### `actors::tool_providers` — `ToolRouterActor`

```rust
pub enum ToolRouterMessage {
    ListTools { reply_to: oneshot::Sender<Vec<ToolInfo>> },
    CallTool  { tool_name: String, args: Value, reply_to: oneshot::Sender<Result<Value, String>> },
}
pub fn ToolRouterActor::new(tool_registry, mcp_client_tx) -> Self
```
**Purpose:** generic tool dispatcher. Owns no tool definitions — everything is
registered into the shared `ToolRegistry` by the app composer; MCP server tools
are the one dynamic backend, queried per request. See also
`tool_providers::registry` (`ToolRegistry`).

### `actors::prompt_handler` — `PromptHandlerActor`

```rust
pub struct PromptContext { pub intent_name: Option<String>, pub project_context: Option<String>,
                           pub memories: Vec<String>, pub error_types: Vec<String>,
                           pub fix_strategies: Vec<String>, pub relevant_tools: Vec<String>,
                           pub build_state: Option<String> }
pub enum PromptHandlerMessage {
    HandlePrompt { query, intent_name, build_context, reply_to: oneshot::Sender<Result<String, String>> },
    HandlePromptWithTools { query, intent_name, build_context, tools: Vec<ToolInfo>,
                            reply_to: oneshot::Sender<Result<String, String>> },
}
```
**Purpose:** gather context from the memory graph, build a system prompt, and
drive the LLM (with optional tool-call lifecycle).
**Notes:** currently re-exported and kept as forward-looking API — the consumer
has not wired it into the running system yet.

## subsystems

### `subsystems::chat` — `ChatActor`

```rust
pub struct ChatMessageData { pub id: String, pub role: String, pub content: String,
                             pub timestamp: String,
                             pub widget: Option<serde_json::Value> }   // opaque widget JSON
pub struct ChatDialog { pub id: String, pub title: String,
                        pub messages: Vec<ChatMessageData>,
                        pub created_at: String, pub updated_at: String }
pub enum ChatMessage {
    GetActive   { reply_to: oneshot::Sender<Option<ChatDialog>> },
    GetHistory  { reply_to: oneshot::Sender<Vec<ChatDialog>> },
    Append      { chat_id: String, content: String, role: String,
                  widget: Option<serde_json::Value>, reply_to: Responder<ChatMessageData> },
    Clear       { chat_id: String, reply_to: Responder<()> },
    SetTitle    { chat_id: String, title: String, reply_to: Responder<()> },
    UpdateWidget{ widget_id: String, state: serde_json::Value, reply_to: Responder<()> },
}
pub fn ChatActor::new() -> Self
```
**Purpose:** chat dialog/message store for the extension UI; supports embedded
widgets (build-list, radio-group, checkbox-list, progress-bar) stored as opaque
JSON so the frontend drives rendering.

### `subsystems::graph` — `MemoryGraphActor`

The **sole data store** for the system: nodes, edges, vector embeddings, config,
bootstrap data, and transactional streams — all over SeleneDB's `GraphDb` via
GQL. See [`models::memory_graph`](#modelsmemory_graph) for the payload types.

```rust
pub enum MemoryGraphMessage {
    // Lifecycle
    Initialize         { data_dir: PathBuf, reply_to: Responder<()> },
    InitializeEmbedder { model_path: Option<PathBuf>, embedder: Option<Arc<dyn Embedder>>,
                         reply_to: Responder<()> },
    Sync               { /* snapshot + flush */ },
    // Nodes
    StoreAttrNode   { node: AttrNode, reply_to: Responder<AttrNode> },
    MergeAttrNode   { node: AttrNode, reply_to: Responder<AttrNode> },  // upsert by (type,name)
    GetAttrNode     { id: String, reply_to: Responder<AttrNode> },
    QueryAttrNodes  { node_type, subtype, name, limit, reply_to: Responder<Vec<AttrNode>> },
    UpdateNode      { id: String, updates: NodeUpdate, reply_to: Responder<AttrNode> },
    AtomicUpdateNode { id, property, expected_value, new_value, reply_to: Responder<AttrNode> },
    DeleteNode      { id: String, reply_to: Responder<()> },
    // Edges
    CreateRelationship { input: RelationshipInput, reply_to: Responder<GraphEdge> },
    GetRelationships   { node_id: String, reply_to: Responder<Vec<GraphEdge>> },
    DeleteRelationship { edge_id: String, reply_to: Responder<()> },
    Traverse           { start_id, options: TraversalOptions, reply_to: Responder<TraversalResult> },
    // Context / memory
    GetProjectContext  { project_root, reply_to: Responder<Option<...>> },
    SearchContext      { query, options: SearchOptions, reply_to: Responder<Vec<ContextSearchResult>> },
    AddMemory          { entry: MemoryEntry, reply_to: Responder<()> },
    Recall             { reply_to: Responder<Vec<MemoryEntry>> },
    // Spatial
    SpatialQuery { query: SpatialQuery, node_type, subtype, limit,
                   reply_to: Responder<SpatialQueryResult> },
    // Config
    SetConfig { key, value, reply_to: Responder<()> },  GetConfig { key, reply_to: Responder<...> },
    BootstrapMcpConfig { reply_to: Responder<()> },     GetMcpConfig { reply_to: Responder<McpConfigFile> },
    BootstrapPlatforms { reply_to: Responder<()> },     GetPlatforms { reply_to: Responder<Vec<...>> },
    SeedIntents { reply_to: Responder<()> },
    // Transactions / bulk
    BatchGql { statements: Vec<String>, reply_to: Responder<Vec<StreamOpResult>> },
    OpenTransactionStream { reply_to: Responder<mpsc::Sender<TransactionRequest>> },
}
pub fn MemoryGraphActor::new() -> Self   // also impl Default
```
**Purpose:** all graph persistence; UUID↔`u64` ID mapping; GQL-first access;
`OpenTransactionStream` gives callers an atomic stream of `StreamOp`s committed
with `Commit`/`Rollback`.

### `subsystems::llm` — `LlmActor`

```rust
pub enum LlmModelRole { Default, Planning, Coding, Freeform }  // selects the profile
pub struct LlmConfig { pub api_url: String, pub api_key: String, pub model: String,
                       pub max_tokens: u32, pub temperature: f32,
                       pub disable_thinking: bool,
                       pub disable_repetition_penalties: bool,
                       pub strict_mode: bool }        // ONE model connection
pub struct LlmRoleConfigs { pub base: LlmConfig, pub planning: LlmConfig,
                            pub coding: LlmConfig }   // the resolved triple
pub enum LlmMessage {
    Complete { prompt: String, role: LlmModelRole, reply_to: Responder<String> },
    CompleteDefault { prompt: String, reply_to: Responder<String> },
    CompleteWithMessages { messages: Vec<ChatMessageData>, reply_to: Responder<String> },
    CompleteWithTools { messages: Vec<ChatMessageData>, tools: Vec<ToolInfo>,
                        reply_to: Responder<String> },
    Stream { prompt: String, reply_to: oneshot::Sender<Result<mpsc::Receiver<String>, ActorError>> },
    UpdateConfig { configs: LlmRoleConfigs, reply_to: Responder<()> },
}
pub fn LlmActor::new(configs: LlmRoleConfigs) -> Self
pub fn LlmRoleConfigs::all_from(config: LlmConfig) -> Self    // every role on one entry
pub fn LlmRoleConfigs::for_role(&self, role: LlmModelRole) -> &LlmConfig
pub async fn complete_prompt(&self, prompt: &str, role: LlmModelRole) -> Result<String, ActorError>
```
**Purpose:** DeepSeek-compatible chat completions with streaming and
OpenAI-compatible `tools` arrays. `LlmConfig` is **one model connection** — a
model, its endpoint, its key, its output budget and its sampling switches — and a
role names which one a request uses (`Default` → base, `Planning`/`Freeform` →
planning, `Coding` → coding). Two roles may share one entry. What the role still
adds to the body is what the role *means* (Planning asks for the
`json_object` envelope and carries the anti-repetition guard). Guards on a
missing API key for the entry the role resolves to.
**Notes:** `UpdateConfig` carries all three entries at once because they are
resolved together — a half-applied swap would leave two roles on one store state
and one on another.

### `subsystems::mcp` — `McpClientActor`

```rust
pub enum McpClientMessage {
    LoadConfigFromGraph { servers: Vec<McpServerConfig>, reply_to: Responder<()> },
    AddConfig { config: McpServerConfig, reply_to: Responder<()> },
    ConnectAll / Connect { server_name } / DisconnectAll / Disconnect { server_name },
    GetTools { server_name, reply_to: oneshot::Sender<Option<Vec<Tool>>> },
    ConnectedServers { reply_to: oneshot::Sender<Vec<String>> },
    GetConnectedServersWithTools { reply_to: oneshot::Sender<Vec<(String, Vec<Tool>)>> },
    GetServerDetails { reply_to: oneshot::Sender<Vec<McpServerDetail>> },
    CallTool { server_name, tool_name, arguments, reply_to: Responder<CallToolResult> },
    SetInternalTools { tools: Vec<Tool>, reply_to: Responder<()> },
    GetBuildSystemInfo { server_name, reply_to: oneshot::Sender<Option<BuildSystemInfo>> },
    GetBuildServers { reply_to: oneshot::Sender<Vec<(String, BuildSystemInfo)>> },
}
pub struct McpServerDetail { pub name, pub description, pub server_type, pub tool_count,
                             pub properties, pub build_type: Option<String> }
pub fn McpClientActor::new() -> Self
pub fn with_progress(progress_tx: Sender<ProgressMessage>) -> Self
```
**Purpose:** wrap `McpClientManager` behind message-passing; connect/disconnect
stdio or HTTP MCP servers, discover and call their tools, and expose a pseudo
"spire" server containing internal tools.

### `subsystems::tools` — `FileWatcherActor`, `ToolOrchestrator`

```rust
pub enum FileWatcherMessage {
    StartWatching { root: PathBuf, output: mpsc::Sender<FileChangeNotification>,
                    reply_to: oneshot::Sender<Result<(), String>> },
    StopWatching,            // stop watcher + debounce task (actor stays alive)
    Shutdown,                // stop everything, end the task
}
pub enum FileChangeNotification {
    InitialScan { root: PathBuf, files: Vec<FileInfo>, build_configs: Vec<(String, String)> },
    Batch { batch: FileEventBatch },
}
pub struct FileEventBatch { pub events: Vec<FileEventInfo>, pub batch_id: u64, pub timestamp: DateTime<Utc> }
pub struct FileEventInfo { pub path: PathBuf, pub kind: FileChangeKind }
pub enum FileChangeKind { Create, Modify, Remove, Rename, Other(String) }

pub enum ToolOrchestratorMessage {
    ExecuteTool { tool_name: String, parameters: HashMap<String, String>, reply_to: Responder<String> },
    ExecuteToolChain { tools: Vec<String>, parameters: HashMap<String, String>,
                       reply_to: Responder<Vec<String>> },
    ExecuteToolChainWithContext { tools: Vec<String>, error: BuildError, project_root: String,
                                  reply_to: Responder<Vec<String>> },
}
pub struct StepContext { /* build-error context + variable resolution */ }
pub fn ToolOrchestrator::new(memory_graph_tx, transport_tx, mcp_tx, llm_tx, tool_router_tx) -> Self
```
**Purpose:** `FileWatcherActor` produces an initial scan then debounced
(500 ms) change batches for the extension. `ToolOrchestrator` executes
graph-driven multi-step plans (falling back to the generic `ToolRouter` for
unregistered steps), resolving `{{variable}}` expressions against build-error
context.

## modules

Long-lived top-level `Actor`s (they implement `Actor`, not `ChildActorSystem`)
registered under stable keys. Each exposes its own message enum and a `ListTools`
message for uniform capability discovery. All replies use `Responder<T>`
(`oneshot::Sender<Result<T, ActorError>>`).

### `modules::filesystem` — `FilesystemModule`

```rust
pub struct FilesystemModule;                          // static child actor
pub enum FilesystemMessage { /* read, write, list, delete, move, copy,
                                apply_patch, list_tools, … */ }
```
**Purpose:** file operations with parent-dir creation and a strict, context-
verified unified-diff `apply_patch` tool (apply-or-fail — never corrupts a file
with stale edits). Registered as `"filesystem"`.

### `modules::git` — `GitModule`

```rust
pub struct GitModule;
pub enum GitMessage { /* status, diff, log, branch, commit, … */ }
```
**Purpose:** read git state and drive simple commit workflows. Registered as
`"git"`.

### `modules::process` — `ProcessModule`

```rust
pub struct ProcessModule;
pub enum ProcessMessage { /* spawn, kill, list, monitor, … */ }
```
**Purpose:** subprocess lifecycle for long-running or monitored processes.
Registered as `"process"`.

### `modules::search` — `SearchModule`

```rust
pub struct SearchModule;
pub enum SearchMessage { /* file/content search, list_tools, … */ }
```
**Purpose:** filesystem and content search (grep-style). Registered as
`"search"`.

### `modules::terminal` — `TerminalModule`

```rust
pub struct TerminalModule;
pub enum TerminalMessage { /* execute command, capture output, … */ }
```
**Purpose:** execute commands and capture combined output for the terminal tool.
Registered as `"terminal"`.

**Construction note:** consumers spawn these with
`spawn_module(Module::new())` (a `ChildActorSystem` → top-level `Actor` adapter) and
register the resulting sender under the module key.

## models

### `models::embedding` — `Embedder` trait, `Embedding`

```rust
pub struct Embedding {
    pub vector: Vec<f32>,            // L2-normalized, 384-d for all-MiniLM-L6-v2
    pub text: String,
    pub text_hash: String,           // MD5, for caching/dedup
    pub token_count: usize,          // whitespace split
    pub dimensions: usize,
    pub model_name: String,
    pub generated_at: DateTime<Utc>,
}
impl Embedding { pub fn new(vector: Vec<f32>, text: &str, model_name: &str) -> Self }

#[async_trait::async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(&self, text: &str) -> anyhow::Result<Embedding>;
    async fn embed_batch(&self, texts: &[String]) -> anyhow::Result<Vec<Embedding>>;
    fn dimensions(&self) -> usize;
}
```
**Purpose:** the `Embedder` abstraction is the seam between the RAG pipeline and
any embedding backend; `Embedding` carries the vector plus provenance metadata.
**Notes:** mirrors the TypeScript `IEmbedder` contract from the original `spire`
project.

### `models::memory_graph`

The graph data contract used by `MemoryGraphActor` (and the RAG store):

```rust
// Transaction stream (atomic ops, committed via StreamOp::Commit)
pub enum StreamOp {
    StoreNode(AttrNode), StoreNodeWithEmbedding { node, embedding_vector },
    UpdateNode { id, updates: NodeUpdate }, DeleteNode(String),
    CreateRelationship(RelationshipInput), DeleteRelationship(String),
    SetConfig { key, value }, RawGql(String),
    MergeNode(AttrNode), MergeRelationship(RelationshipInput),
    Commit, Rollback,
}
pub enum StreamOpResult { NodeStored(AttrNode), NodeUpdated(AttrNode), NodeDeleted,
                          RelationshipCreated(GraphEdge), RelationshipDeleted,
                          ConfigSet, RawGql(Option<serde_json::Value>) }
pub struct TransactionRequest { pub operation: StreamOp,
                                pub reply_to: oneshot::Sender<Result<StreamOpResult, String>> }

pub enum SchemaError { DuplicateNode { type_name, name }, NodeNotFound { id },
                       AcyclicDependencyViolation { from, to } }

pub struct AttrNode { pub id: String, pub node_type: String, pub subtype: Option<String>,
                      pub name: String, pub description: Option<String>,
                      pub properties: HashMap<String, serde_json::Value>,
                      pub embedding_id: Option<String>,
                      pub created_at: DateTime<Utc>, pub updated_at: DateTime<Utc>,
                      pub version: u32 }
// + typed accessors: get, u32_prop, f64_prop, bool_prop, str_prop,
//                    str_array_prop, is(node_type), diagnostic(), …
// + spatial accessors: geo_point, geo_bounds, spatial_geometry,
//                      set_geo_point(Point), set_spatial_geometry(Geometry)
pub struct NodeUpdate { /* partial update envelope */ }
pub enum RelationshipType { /* typed relation kinds + Custom(String) */ }
pub struct RelationshipInput { /* from, to, rel_type, properties (stored, and echoed back on the reply) */ }
pub struct GraphEdge { /* id, from, to, edge_type, properties */ }
pub struct SearchOptions { /* filters, limit, embedding-based search flags */ }
pub struct ContextSearchResult { /* node + score + provenance */ }
pub struct ScoredNode { pub node: AttrNode, pub score: f32, pub source: RetrievalSource }
pub enum RetrievalSource { Vector, Gql, Spatial, /* … */ }
pub enum SpatialQuery {
    BoundingBox { rect: Rect<f64> },
    Nearest     { center: Point<f64>, k: usize },
    Radius      { center: Point<f64>, radius_meters: f64 },
    Contains    { geometry: Geometry<f64> },
    Intersects  { geometry: Geometry<f64> },
}
pub struct DistanceScoredNode { pub node: AttrNode, pub distance_meters: Option<f64> }
pub struct SpatialQueryResult { /* nodes: Vec<DistanceScoredNode>, total_results, truncated */ }
pub struct TraversalOptions { pub direction: TraversalDirection, pub max_depth: usize, /* … */ }
pub enum TraversalDirection { Outgoing, Incoming, Both }
pub struct TraversalResult { pub paths: Vec<TraversalPath> }
pub struct MemoryMetadata { /* memory provenance */ }
pub struct MemoryEntry { /* a remembered fact with metadata */ }
pub struct McpServerConfigEntry { pub name, pub command, pub args, pub env, pub url,
                                  pub headers, pub autostart }
pub struct McpConfigFile { pub servers: Vec<McpServerConfigEntry> }
```
The module also carries the **build/planning domain model** consumed by
`spire-code`'s build & planning subsystems: `BuildState`, `BuildContext`,
`BuildResult`, `BuildError`, `SystemBuildResult`, `BuildStartResult`, `FixPlan`,
`FixStrategy`, `ScoredFix`, `AnnotatedError`, `Intent`, `ErrorType`,
`PlanStatus`, `PlanStepData`, `PlanStepEntry`, `PlanStatusResult`, `Tool`,
`ToolCategory`.

### `models::analysis`

```rust
pub struct CodeAnalysisRequest { /* source text + options */ }
pub struct CodeAnalysis { /* symbols, complexity, … */ }
pub struct ComplexityScore { /* cyclomatic etc. */ }
pub struct SymbolInfo { /* name, kind, span, … */ }
pub enum SymbolKind { Function, Class, Struct, Enum, Interface, /* … */ }
pub struct GraphSymbol { /* … */ }
impl GraphSymbol { pub fn from_attr_node(attr: &AttrNode) -> Option<Self> }
pub struct SearchResult { /* … */ }
pub struct SearchRequest { /* … */ }
```
**Purpose:** code-analysis result types that round-trip with `AttrNode` nodes in
the knowledge graph (e.g. `AstFunction`/`AstClass` interface nodes used by
`RagActor::FindInterfaces`).

## embedder

```rust
pub struct CandleEmbedder;                       // all-MiniLM-L6-v2 via Candle
impl CandleEmbedder { pub fn new() -> anyhow::Result<Self> }
pub fn create_embedder() -> anyhow::Result<CandleEmbedder>

pub struct NoopEmbedder;                         // fail-loud degraded mode
impl Embedder for NoopEmbedder { /* embed/embed_batch always Err; dimensions() == 0 */ }
```
**Purpose:** `CandleEmbedder` runs the sentence-transformer locally (384-d,
L2-normalized). `NoopEmbedder` **never returns zero vectors** — it fails loudly
so RAG ingest/search surfaces a clear error instead of silently degrading.
**Notes:** the embedder is shared as `Arc<dyn Embedder>`; to put it in the
`ServiceRegistry`, wrap it in `actors::rag::EmbedderService` (sized wrapper, so
`Any`-downcast works) and register under `"embedder"`.

## mcp

### `mcp::client` — `McpClientManager`

```rust
pub struct McpClientManager;
impl McpClientManager {
    pub fn new() -> Self;
    pub fn load_config_from_entries(&mut self, servers: Vec<McpServerConfig>);  // replaces configs
    // + connect/disconnect, list_tools, call_tool, build-system introspection
}
impl Default for McpClientManager { /* new() */ }

#[serde(tag = "type")]
pub enum TransportConfig {
    Stdio { command: String, #[serde(default)] args: Vec<String>,
            #[serde(default)] env: HashMap<String, String> },
    Http  { url: String, #[serde(default)] headers: HashMap<String, String> },
}
pub struct McpServerConfig {
    pub name: String,
    pub transport: TransportConfig,
    #[serde(default = "default_autostart")] pub autostart: bool,
    #[serde(default)] pub build_type: Option<String>,
}
pub struct BuildSystemInfo { pub name: String, pub build_systems: Vec<String>,
                             pub build_type: String, pub capabilities: Vec<String>,
                             pub analyzer_tool: Option<String>,
                             pub config_files: Vec<String> }
```
**Purpose:** connect to external MCP servers (stdio subprocess or HTTP), discover
their tools and capabilities, and call tools. It is **purely a client** — it does
not host an MCP server. `BuildSystemInfo` is the self-description returned by
build MCP servers via their `_build_system` tool.
**Notes:** production code drives the manager through `McpClientActor`
(`subsystems::mcp`), not directly. The public config types are also used by
`spire-code` for wiring.

## config

User-level (global) configuration under `~/.spire` (overridable via
`$SPIRE_CONFIG_DIR`). The LLM settings are **named profiles** in
`llm-profiles.json`, where a profile is one model connection (model + endpoint +
key + output budget + sampling settings), plus an `assignment` naming the profile
each role — `base` (agent loop, chat, tools), `planning` and `coding` — uses. The
pre-profile `llm-config.json` still holds the global web-search key, and its
`deepseek.*` settings are adopted into three profiles (`deepseek`,
`deepseek-planning`, `deepseek-coding`) on first read, so an upgrade keeps the
configuration it had. The shared RAG corpus lives in the knowledge dir.

```rust
pub fn config_dir() -> PathBuf;                       // $SPIRE_CONFIG_DIR | ~/.spire/<app>
pub fn llm_config_path() -> PathBuf;                  // config_dir()/llm-config.json
pub fn llm_profiles_path() -> PathBuf;                // config_dir()/llm-profiles.json
pub fn knowledge_dir() -> PathBuf;                    // $SPIRE_KNOWLEDGE_DIR | ~/.spire/knowledge

pub struct LlmAssignment { pub base: String, pub planning: String, pub coding: String }
pub struct LlmProfiles { pub assignment: LlmAssignment,
                         pub profiles: BTreeMap<String, LlmConfig> }
impl LlmProfiles {
    pub fn profile_for_role(&self, role: &str) -> Option<&LlmConfig>;
    pub fn roles_using(&self, name: &str) -> Vec<String>;
    pub fn resolve(&self) -> LlmRoleConfigs;          // the concrete triple
}
pub fn llm_profiles() -> LlmProfiles;
pub fn llm_profiles_json() -> Value;                  // { assignment, profiles: [{ name, config }] }
pub fn list_llm_profiles() -> Vec<String>;            // name order
pub fn base_llm_profile_name() -> String;             // the base role's profile
pub fn roles_using_llm_profile(name: &str) -> Vec<String>;
pub fn load_llm_profile(name: &str) -> Option<LlmConfig>;
pub fn save_llm_profile(name: &str, config: &LlmConfig) -> Result<(), String>;
pub fn delete_llm_profile(name: &str) -> Result<(), String>;   // refuses an assigned profile
pub fn assign_llm_role(role: &str, name: &str) -> Result<LlmAssignment, String>;
pub fn assign_all_llm_roles(name: &str) -> Result<LlmAssignment, String>;

pub fn resolve_llm_configs() -> LlmRoleConfigs;       // what to push into the LlmActor
pub fn load_global_llm_config() -> LlmConfig;         // the BASE entry
pub fn get_global_llm_config_key(key: &str) -> Option<String>;  // deepseek.* → base entry
pub fn set_global_llm_config_key(key: &str, value: &str) -> Result<LlmConfig, String>; // atomic
pub fn global_config_json() -> Value;                 // flat settings payload for the UI
pub const LLM_ROLES: [&str; 3] = ["base", "planning", "coding"];
pub const LEGACY_PROFILE_NAME: &str = "deepseek";
pub const DEEPSEEK_KEYS: [&str; 11];                  // deepseek.api_key, .model, .api_url,
                                                      // .max_tokens, .temperature,
                                                      // .disable_thinking,
                                                      // .disable_repetition_penalties,
                                                      // .strict_mode, .base_profile,
                                                      // .planning_profile, .coding_profile
pub const WEB_SEARCH_KEYS: [&str; 1];                 // tavily.api_key
```
**Purpose:** one shared settings store for LLM profiles + web-search keys,
readable by any actor without message traffic. Every writer (`save_llm_profile`,
`assign_llm_role`, `set_global_llm_config_key`) writes via temp-file + rename, so
an interrupted write leaves the previous file whole.
**Notes:** `resolve_llm_configs()` is the call startup, the FFI reload path and
every settings RPC make, and what they push through a single
`LlmMessage::UpdateConfig`. `load_global_llm_config()` keeps its old signature and
returns the **base** entry — the profile the agent loop, chat and tools use — so a
caller that only wants "the LLM settings" needs no change. A `deepseek.*` setting
key addresses that same base entry, so the pre-profile per-key writer edits the
live configuration instead of a second copy; `deepseek.base_profile`,
`.planning_profile` and `.coding_profile` are assignments, not settings.
`tavily.api_key` stays in `llm-config.json` because a web-search key is global,
not a property of a model. `delete_llm_profile` refuses a profile any role is
assigned to — point the role elsewhere first, so a delete never strands the LLM on
the compiled-in defaults. A store written by a build that kept a model per role
*inside* one profile is split on read into `<name>`, `<name>-planning` and
`<name>-coding` entries, keeping each role's model, budget and 0.2 temperature —
and the upgraded store is written straight back, so the split happens once.
Tests use the `SPIRE_CONFIG_DIR` / `SPIRE_KNOWLEDGE_DIR` overrides to avoid
touching the user's real `~/.spire`.

## analyzer

Local project analysis (no MCP servers involved):

```rust
// scanner — walk a directory tree, respecting .gitignore
pub fn scan_directory(root: &Path, no_ignore: bool) -> Vec<FileInfo>;
pub fn discover_build_files(root: &Path, no_ignore: bool) -> Vec<(String, String)>; // path, type

// tree_builder — assemble the flat file list into a hierarchical tree
pub fn build_file_tree(root: &Path, no_ignore: bool) -> DirectoryNode;

// models
pub struct FileInfo { pub path: String, pub relative_path: String, pub extension: String,
                      pub size: u64, pub is_dir: bool, pub is_symlink: bool }
pub struct DirectoryNode { pub name: String, pub path: String, pub role: String,
                           pub directories: Vec<DirectoryNode>, pub files: Vec<FileNode>,
                           pub total_file_count: usize, pub total_lines: usize }
pub struct FileNode { pub name: String, pub path: String, pub extension: String,
                      pub language: String, pub size: u64,
                      pub lines_estimated: usize, pub role: String }
```
**Purpose:** filesystem scanning and semantic file-tree building (language
detection, role classification, line estimation) used by `FileWatcherActor` and
`spire-code`'s `ProjectAnalyzerActor`.
**Notes:** build-system-specific parsing is **not** done here — it lives in
external MCP servers (mcp-cargo, mcp-node, …). `analyzer::models` re-exports the
`BuildMetadata` contract from `build_types`.

## graph

`crate::graph::GraphDb` — SeleneDB-backed graph with WAL + snapshot persistence:

```rust
pub struct GraphDb;                                    // Send + Sync (unsafe impls)
impl GraphDb {
    pub fn new_in_memory() -> anyhow::Result<Self>;
    pub fn new_with_wal(wal_path: &Path) -> anyhow::Result<Self>;
    pub fn recover(data_dir: &Path, graph_id: u64) -> anyhow::Result<Self>; // snapshot + WAL
    pub fn latest_snapshot_sequence(data_dir: &Path) -> anyhow::Result<u64>;
    // node/edge CRUD, vector search, GQL query/write, snapshots
    pub fn execute_gql_query(&self, query: &str) -> anyhow::Result<BindingTable>;
    pub fn execute_gql_write(&self, statement: &str) -> anyhow::Result<()>;
    pub fn begin_transaction(&self) -> Result<GraphDbTransaction>;
    // …
}
pub type GraphDbTransaction = WriteTxn<'static>;       // commits on drop (RAII)
pub fn to_db_string(s: &str) -> Value;                 // SeleneDB string wrapper
```
**Purpose:** low-level storage for `MemoryGraphActor`. In production, actors go
through GQL via `MemoryGraphActor` — do not use the low-level `SharedGraph` API
outside `graph.rs`.
**Notes:** contains `unsafe impl Send/Sync` (the wrapper is thread-safe by
construction); its `#[cfg(test)]` suite exercises CRUD, GQL, vector search, and
WAL recovery.

## spatial

Pure WGS84 (EPSG:4326) geometry functions powering
`MemoryGraphMessage::SpatialQuery`. Longitude/latitude order (`x` = lon,
`y` = lat); geodesic distances in meters.

```rust
pub const PROP_LATITUDE: &str = "latitude";      pub const PROP_LONGITUDE: &str = "longitude";
pub const PROP_ALTITUDE: &str = "altitude";
pub const PROP_MIN_LNG/MIN_LAT/MAX_LNG/MAX_LAT: &str;   // pre-computed bbox columns
pub const PROP_GEOMETRY: &str = "geometry";      // full geometry (GeoJSON-serialized)

pub fn haversine_meters(a: &Point<f64>, b: &Point<f64>) -> f64;
pub fn bounding_box_for_radius(center: &Point<f64>, radius_meters: f64) -> Rect<f64>;
pub fn geometry_bounds(g: &Geometry<f64>) -> Option<Rect<f64>>;
pub fn point_in_rect(p: &Point<f64>, rect: &Rect<f64>) -> bool;
pub fn rects_intersect(a: &Rect<f64>, b: &Rect<f64>) -> bool;
pub fn geometry_contains_point(g: &Geometry<f64>, p: &Point<f64>) -> bool; // boundary-inclusive
pub fn geometry_contains(a: &Geometry<f64>, b: &Geometry<f64>) -> bool;    // fully contains
pub fn geometries_intersect(a: &Geometry<f64>, b: &Geometry<f64>) -> bool; // any shared point
pub fn distance_point_to_geometry(p: &Point<f64>, g: &Geometry<f64>) -> f64; // 0 when inside
pub fn tile_bounds(z: u8, x: u32, y: u32) -> Rect<f64>;      // slippy tile -> lon/lat
pub fn point_to_tile(p: &Point<f64>, z: u8) -> (u32, u32);
pub fn lonlat_to_tile_coord(lon, lat, z, x, y, extent) -> (f64, f64); // tile-local px
```

**Purpose:** geometry "functions" layer behind the graph actor — see
[`models::memory_graph`](#modelsmemory_graph) for `SpatialQuery` /
`SpatialQueryResult` and the `AttrNode` spatial accessors, and the graph
section for the `SpatialQuery` message.
**Notes:** built on the `geo` crate (geo-types re-exported as `geo`).

**Example** (tag a node with a point, then ask a bounding-box question):

```rust
use spire_core::actors::MemoryGraphMessage;
use spire_core::models::memory_graph::{AttrNode, SpatialQuery};
use tokio::sync::oneshot;

// Tag the node with WGS84 coordinates, then store it as usual.
let mut sensor = AttrNode { /* … */ };
sensor.set_geo_point(geo::Point::new(-74.006, 40.7128)); // Point::new(lng, lat)

let (t, r) = oneshot::channel();
mg_tx.send(MemoryGraphMessage::StoreAttrNode { node: sensor, reply_to: t }).await.unwrap();
r.await.unwrap().unwrap();

// Nodes whose bounding box lies inside the rectangle.
let (t, r) = oneshot::channel();
mg_tx.send(MemoryGraphMessage::SpatialQuery {
    query: SpatialQuery::BoundingBox {
        rect: geo::Rect::new(geo::Coord { x: -74.5, y: 40.5 }, geo::Coord { x: -73.5, y: 41.0 }),
    },
    node_type: None,
    subtype: None,
    limit: Some(50),
    reply_to: t,
}).await.unwrap();
let hits = r.await.unwrap().unwrap();
for hit in hits.nodes {
    println!("{} — distance: {:?} m", hit.node.name, hit.distance_meters);
}
```

## tiles

MVT (Mapbox Vector Tile) encoding from graph features — the pure, stateless
layer used by `TileActor` (see `subsystems::graph`/`actors`). Feeds map UIs:
features -> WGS84 -> tile-local (Web Mercator, extent 4096) -> clipped MVT bytes.

```rust
pub fn encode_tile(features: &[AttrNode], z: u8, x: u32, y: u32) -> Result<Vec<u8>>;
// groups features into one MVT layer per node_type; tags id + name + scalar properties
```

**Purpose:** turn `SpatialQuery` results into bytes a slippy-map renderer can
draw; `TileActor::GetTile` composes this with the graph query and an LRU cache.
**Notes:** built on the `mvt` crate (`prost` protobuf); geometry is clipped to
the tile extent, so features spanning multiple tiles appear in each correctly.

## platform

Cross-compilation platform definitions and cross-file generation (the typed
`Platform` struct lives in `build_types`; the methods in `platform.rs`):

```rust
impl Platform {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Platform>;
    pub fn load_directory(dir: impl AsRef<Path>) -> anyhow::Result<Vec<Platform>>;
    pub fn sysroot_ok(&self) -> (bool, String);
    pub fn default_platform_dir() -> PathBuf;           // ~/.spire/platforms
    pub fn from_registry(id: &str) -> Option<Platform>;
    pub fn cargo_config(&self) -> Option<String>;
    pub fn meson_cross_file(&self) -> Option<String>;
}
pub struct CrossSpec;                                   // generated cargo/meson specs
impl CrossSpec { pub fn for_platform(id: &str) -> Option<CrossSpec>; }
```
**Purpose:** represent and generate cross-compilation configuration (Cargo
`.cargo/config` snippets, Meson cross files) for targets such as `rpi5` /
`rock3c`, consumed by `spire-code`'s build actors.
**Notes:** honors the `SPIRE_PLATFORM_DIR` env override (used by tests/CI).

## transport

`transport::socket` — JSON-RPC 2.0 over TCP to the VS Code extension:

```rust
pub struct TransportActor;
impl TransportActor { pub fn new() -> Self }           // Default too
pub enum TransportMessage {
    Bind   { reply_to: oneshot::Sender<Result<u16, String>> },   // loopback port
    Accept { reply_to: oneshot::Sender<Result<(), String>> },
    CallExtension { method: String, params: Value, reply_to: oneshot::Sender<Result<Value, String>> },
    SendResponse / SendError / SendNotification { … },
    SetRequestHandler { handler_tx } / SetNotificationHandler { notification_tx } / SetSelfTx { self_tx },
    SocketLine { line: String } / RemovePending { id },
}
pub struct IncomingNotification { pub method: String, pub params: serde_json::Value }
```
**Purpose:** bind a loopback port, accept the extension's connection, forward
extension requests to a registered handler, and call extension methods
(`CallExtension`) with timeout + pending-request cleanup.
**Notes:** the pending-response await runs in a spawned task so the reader loop
never deadlocks.

## build_types

The **shared contract** between spire-core and the MCP build servers — types
serialized across the boundary so the two sides cannot diverge:

`BuildMetadata` (build_system, project_type, domains, targets), `BuildScript`,
`BuildTarget`, `Dependency`, `DomainEditability`, `Feature`,
`McpServerCapability`, `ProjectDomain`, `WorkspaceMember`, plus the platform
models `Platform`, `PlatformArchitecture`, `PlatformToolchain`,
`PlatformSysroot`, and helpers like `all_config_file_names()`. Re-exported at
`spire_core::analyzer::models::*` for consumers.




