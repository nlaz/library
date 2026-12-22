//! The whole loop on one machine: a temp-dir library with real
//! embeddings, a bog served over HTTP on a loopback port, and
//! `client::sync` between them. What leaves the library is exactly what it
//! already computed; what comes back is search over it.

use std::sync::Arc;

use library_bog::api::{App, router};
use library_bog::client::{Outcome, Remote, local_upload, sync};
use library_bog::schema::Shelf;
use library_bog::wire::Results;
use library_core::embed::{STAMP_KEY, embed, model_stamp};
use library_core::meta::Ctx;
use library_core::{ChunkKey, ChunkRec, Library, Word, commit_chunks, open};

fn chunk(doc: &str, idx: u32, text: &str) -> ChunkRec {
    ChunkRec {
        key: ChunkKey {
            doc: doc.to_string(),
            page: idx / 2,
            idx,
        },
        words: text
            .split_whitespace()
            .map(|t| Word {
                t: t.to_string(),
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            })
            .collect(),
        emb: embed(text),
    }
}

fn library(name: &str) -> (Library, Ctx) {
    let dir = std::env::temp_dir().join(format!("library-bog-sync-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let ctx = Ctx::in_memory(&dir).expect("meta");
    // as the app leaves it after its launch-time re-embed
    ctx.set_setting(STAMP_KEY, &model_stamp()).expect("stamp");
    let mut lib = open(dir.join("library.db"));
    commit_chunks(
        &mut lib,
        "tides",
        &[
            chunk("tides", 0, "spring tides follow the new and full moon"),
            chunk(
                "tides",
                1,
                "neap tides come at the quarter moons when the range is small",
            ),
        ],
    );
    commit_chunks(
        &mut lib,
        "~cards/1",
        &[chunk("~cards/1", 0, "a private note about the moon")],
    );
    (lib, ctx)
}

/// A bog on a loopback port, served from its own runtime thread.
fn serve() -> String {
    let app = Arc::new(App {
        db: Shelf::memory().build().expect("db"),
        model: model_stamp(),
        // no Flower router in front of it to vouch for a key
        dev_writes: true,
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            tx.send(listener.local_addr().expect("addr")).expect("send");
            axum::serve(listener, router(app)).await.expect("serve");
        });
    });
    format!("http://{}", rx.recv().expect("server address"))
}

fn search(base: &str, q: &str) -> Results {
    let url = format!("{base}/search?q={}", q.replace(' ', "%20"));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .build()
        .new_agent();
    agent
        .get(&url)
        .call()
        .expect("search")
        .body_mut()
        .read_json()
        .expect("results")
}

#[test]
fn a_document_is_shared_kept_in_sync_and_unshared() {
    let (mut lib, ctx) = library("loop");
    let base = serve();
    let remote = Remote::new(&base, None);
    let docs = vec!["tides".to_string(), "atlas".to_string()];

    let out = sync(&remote, &lib, &ctx, &docs, false).expect("sync");
    match &out["tides"] {
        Outcome::Shared(s) => assert_eq!((s.passages, s.removed), (2, 0)),
        o => panic!("expected a share, got {o:?}"),
    }
    assert_eq!(out["atlas"], Outcome::NotInLibrary);

    // the bog finds it by meaning, with its own query embedding
    let found = search(&base, "why are some tides higher than others");
    assert_eq!(found.hits[0].doc, "tides");

    // unchanged: nothing moves
    let out = sync(&remote, &lib, &ctx, &docs, false).expect("sync");
    assert_eq!(out["tides"], Outcome::InSync);

    // a passage changes locally: a dry run sees it, a push carries it
    commit_chunks(
        &mut lib,
        "tides",
        &[chunk(
            "tides",
            0,
            "spring tides follow the new and full moon",
        )],
    );
    let out = sync(&remote, &lib, &ctx, &docs, true).expect("dry run");
    assert_eq!(out["tides"], Outcome::WouldShare { passages: 1 });
    let out = sync(&remote, &lib, &ctx, &docs, false).expect("sync");
    match &out["tides"] {
        Outcome::Shared(s) => assert_eq!((s.passages, s.removed), (1, 1)),
        o => panic!("expected an update, got {o:?}"),
    }
    assert!(
        search(&base, "neap tides quarter moons")
            .hits
            .iter()
            .all(|h| h.idx != 1),
        "the dropped passage is gone from the bog"
    );

    assert!(remote.remove("tides").expect("unshare"));
    assert!(!remote.remove("tides").expect("unshare again"));
    assert!(search(&base, "spring tides").hits.is_empty());
}

#[test]
fn notes_and_stale_vectors_never_leave() {
    let (lib, ctx) = library("guards");
    // a note card is refused before anything is sent
    let err = local_upload(&lib, &ctx, "~cards/1").expect_err("notes stay home");
    assert!(err.to_string().contains("never shared"));

    // a library not yet re-embedded with this build's model cannot share
    let base = serve();
    let remote = Remote::new(&base, None);
    ctx.set_setting(STAMP_KEY, "an-older-model").expect("stamp");
    let err = sync(&remote, &lib, &ctx, &["tides".to_string()], false).expect_err("refused");
    assert!(err.to_string().contains("re-embed"), "{err}");
    assert!(remote.docs().expect("list").docs.is_empty());
}
