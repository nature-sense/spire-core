// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 NatureSense

//! **A store has one handle**, and handing it over is what `Release` is for.
//!
//! SeleneDB guards a store with an exclusive lock on its WAL, so two `MemoryGraphActor`s cannot
//! hold the same `data_dir`: the second `Initialize` fails. The app depends on that being
//! recoverable, not fatal — the library graph reads `<libraryRoot>/.spire/data` before any project
//! is open, and `project/open` on the library itself then has to take that same store for the
//! project graph. `Release` is the hand-over between them.
//!
//! Three facts make the hand-over safe, and none of them is observable from the read path that
//! motivated it, so each is stated here:
//!
//! - an actor that asks for the store it already holds gets it, rather than a lock error against
//!   itself (the lazy open sends `Initialize` again on every read, and `project/open` may be run
//!   twice on one directory);
//! - a released store opens for the next handle, with what it held intact — a hand-over that lost
//!   the store's contents would be worse than the lock error it replaced;
//! - without a release, the second handle *does* fail. That is the constraint in one line, and if a
//!   future SeleneDB ever shares a store, this test is where the copy that simplifies the app starts.

use spire_core::actors::{Actor, MemoryGraphActor, MemoryGraphMessage};
use std::path::Path;
use tokio::sync::{mpsc, oneshot};

/// A fresh actor with nothing open — the state `ffi.rs` leaves the library graph in.
async fn spawn_graph() -> mpsc::Sender<MemoryGraphMessage> {
    let (tx, rx) = mpsc::channel(64);
    let _join = MemoryGraphActor::new().spawn(rx);
    tx
}

/// `Initialize`, with the failure kept as a string so a lock error is readable in the assertion.
///
/// The directory is created here because that is the caller's contract — `project/open` and
/// `component_graph_for` both `create_dir_all` before asking — and recovery needs it to exist.
async fn init(graph: &mpsc::Sender<MemoryGraphMessage>, data_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("create {}: {e}", data_dir.display()))?;
    let (reply, ready) = oneshot::channel();
    graph
        .send(MemoryGraphMessage::Initialize {
            data_dir: data_dir.to_path_buf(),
            reply_to: reply,
        })
        .await
        .map_err(|e| format!("send Initialize: {e}"))?;
    ready
        .await
        .map_err(|e| format!("init reply lost: {e}"))?
        .map_err(|e| format!("init: {e}"))
}

/// Let go of the store, as `project/open` on the library makes the library graph do.
async fn release(graph: &mpsc::Sender<MemoryGraphMessage>) {
    let (reply, ready) = oneshot::channel();
    graph
        .send(MemoryGraphMessage::Release { reply_to: reply })
        .await
        .expect("send Release");
    ready
        .await
        .expect("release reply")
        .expect("release succeeds even with nothing open");
}

async fn set_config(graph: &mpsc::Sender<MemoryGraphMessage>, key: &str, value: &str) {
    let (reply, ready) = oneshot::channel();
    graph
        .send(MemoryGraphMessage::SetConfig {
            key: key.to_string(),
            value: serde_json::json!(value),
            reply_to: reply,
        })
        .await
        .expect("send SetConfig");
    ready.await.expect("SetConfig reply").expect("SetConfig ok");
}

async fn get_config(
    graph: &mpsc::Sender<MemoryGraphMessage>,
    key: &str,
) -> Option<serde_json::Value> {
    let (reply, ready) = oneshot::channel();
    graph
        .send(MemoryGraphMessage::GetConfig {
            key: key.to_string(),
            reply_to: reply,
        })
        .await
        .expect("send GetConfig");
    ready.await.expect("GetConfig reply").expect("GetConfig ok")
}

/// **The store an actor already holds is handed back, not refused.** This is the everyday case: a
/// Foundation read initialises the library graph, and every later read asks again.
#[tokio::test]
async fn initialising_the_store_an_actor_already_holds_is_a_noop() {
    let tmp = tempfile::tempdir().expect("a temp dir");
    let data_dir = tmp.path().join("data");

    let graph = spawn_graph().await;
    init(&graph, &data_dir).await.expect("the first open");
    init(&graph, &data_dir)
        .await
        .expect("the same directory again is the open graph, not a lock error against itself");

    // And the store is still usable, which a "no-op" that had actually reopened it would not be.
    set_config(&graph, "freshness", "current").await;
    assert_eq!(
        get_config(&graph, "freshness").await,
        Some(serde_json::json!("current")),
        "the graph the second Initialize answered with is the one the first opened"
    );
}

/// **A released store opens for the next handle, with what it held.** `project/open` on the library
/// can only take the library's store if the store is really let go — the WAL lock is held by the
/// snapshot task's own `Arc<GraphDb>` until that task is stopped, which is why `Release` stops and
/// awaits it.
#[tokio::test]
async fn a_released_store_opens_again_with_what_it_held() {
    let tmp = tempfile::tempdir().expect("a temp dir");
    let data_dir = tmp.path().join("data");

    let library_graph = spawn_graph().await;
    init(&library_graph, &data_dir)
        .await
        .expect("the library graph opens the store");
    set_config(&library_graph, "last_edit", "sps30").await;
    release(&library_graph).await;

    // The project graph now opens the *same* directory: `project/open` on the library root.
    let project_graph = spawn_graph().await;
    init(&project_graph, &data_dir)
        .await
        .expect("a released store opens for the handle that takes it over");
    assert_eq!(
        get_config(&project_graph, "last_edit").await,
        Some(serde_json::json!("sps30")),
        "the hand-over keeps the store's contents — it is a change of handle, not of store"
    );

    // And the released actor stays usable once the store comes back to it.
    release(&project_graph).await;
    init(&library_graph, &data_dir)
        .await
        .expect("the library graph reopens the store once the project graph lets it go");
}

/// **Why `Release` exists.** Two handles on one store are refused, so the app cannot simply leave the
/// library's store open for reading while the library is opened as a project.
#[tokio::test]
async fn a_store_held_by_one_actor_is_refused_to_a_second() {
    let tmp = tempfile::tempdir().expect("a temp dir");
    let data_dir = tmp.path().join("data");

    let first = spawn_graph().await;
    init(&first, &data_dir)
        .await
        .expect("the first handle opens the store");

    let second = spawn_graph().await;
    let refused = init(&second, &data_dir)
        .await
        .expect_err("the second handle must be refused while the first still holds the store");
    assert!(
        refused.to_lowercase().contains("lock"),
        "the refusal is the store's lock, and a caller reads it as one: {refused}"
    );
}
