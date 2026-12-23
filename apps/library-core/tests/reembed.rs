//! reembed_if_stale against a real temp-dir store and an in-memory
//! meta.db: a store whose vectors came from another model must come out
//! with every vector recomputed, searchable with this build's queries, and
//! stamped — and a run cut short must finish cleanly on the next call.

use library_core::embed::{STAMP_KEY, embed, model_stamp, reembed_if_stale};
use library_core::meta::Ctx;
use library_core::{ChunkKey, ChunkRec, EMB_DIM, Emb, Library, Word, commit_chunks, open};

fn key(doc: &str, idx: u32) -> ChunkKey {
    ChunkKey {
        doc: doc.to_string(),
        page: 0,
        idx,
    }
}

/// Stand-in for a vector from some other model: unit length, so the
/// vector index takes it, but unrelated to the text.
fn foreign(hot: usize) -> Emb {
    let mut e = [0.0f32; EMB_DIM];
    e[hot % EMB_DIM] = 1.0;
    e
}

fn chunk(doc: &str, idx: u32, text: &str) -> ChunkRec {
    let words = text
        .split_whitespace()
        .map(|t| Word {
            t: t.to_string(),
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        })
        .collect();
    ChunkRec {
        key: key(doc, idx),
        words,
        emb: foreign(idx as usize),
    }
}

fn fresh(name: &str) -> (Library, Ctx) {
    let dir = std::env::temp_dir().join(format!("library-core-reembed-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let ctx = Ctx::in_memory(&dir).expect("in-memory meta.db");
    (open(dir.join("library.db")), ctx)
}

const TEXTS: [&str; 3] = [
    "aluminum billets are heated and pushed through a steel die to form extrusions",
    "a sourdough starter needs flour water and a warm kitchen to stay lively",
    "the clipper ship carried tea from canton to london in under a hundred days",
];

fn seeded(name: &str) -> (Library, Ctx) {
    let (mut lib, ctx) = fresh(name);
    let recs: Vec<ChunkRec> = TEXTS
        .iter()
        .enumerate()
        .map(|(i, t)| chunk("book", i as u32, t))
        .collect();
    commit_chunks(&mut lib, "book", &recs);
    (lib, ctx)
}

fn nearest(lib: &Library, query: &str) -> ChunkKey {
    let q = embed(query);
    lib.rtx(|((_, vec), _)| vec.search(&q))
        .into_iter()
        .next()
        .expect("a hit")
        .val
}

#[test]
fn an_unstamped_store_is_reembedded_and_stamped() {
    let (mut lib, ctx) = seeded("unstamped");
    assert_eq!(ctx.setting(STAMP_KEY), None);

    let mut seen = Vec::new();
    let n =
        reembed_if_stale(&mut lib, &ctx, |done, total| seen.push((done, total))).expect("reembed");
    assert_eq!(n, TEXTS.len());
    assert_eq!(seen, vec![(0, 3), (3, 3)]);
    assert_eq!(ctx.setting(STAMP_KEY), Some(model_stamp()));

    for (i, t) in TEXTS.iter().enumerate() {
        let rec = lib.get(&key("book", i as u32)).expect("chunk kept");
        assert_eq!(rec.emb, embed(t), "chunk {i} carries this model's vector");
        assert_eq!(rec.text(), *t, "text untouched");
    }
    // the vector index answers with this build's query vectors
    assert_eq!(
        nearest(&lib, "how are metal extrusions made"),
        key("book", 0)
    );
    assert_eq!(nearest(&lib, "baking bread at home"), key("book", 1));
    assert_eq!(
        nearest(&lib, "sailing ships and the tea trade"),
        key("book", 2)
    );

    // stamped: the next call does not touch the store
    let mut calls = 0;
    let n = reembed_if_stale(&mut lib, &ctx, |_, _| calls += 1).expect("reembed");
    assert_eq!((n, calls), (0, 0));
}

#[test]
fn another_models_stamp_forces_a_pass() {
    let (mut lib, ctx) = seeded("other-stamp");
    ctx.set_setting(
        STAMP_KEY,
        "sentence-transformers/static-retrieval-mrl-en-v1@x/512d/1B",
    )
    .expect("stamp");
    let n = reembed_if_stale(&mut lib, &ctx, |_, _| {}).expect("reembed");
    assert_eq!(n, TEXTS.len());
    assert_eq!(ctx.setting(STAMP_KEY), Some(model_stamp()));
}

#[test]
fn an_empty_store_is_just_stamped() {
    let (mut lib, ctx) = fresh("empty");
    let n = reembed_if_stale(&mut lib, &ctx, |_, _| {}).expect("reembed");
    assert_eq!(n, 0);
    assert_eq!(ctx.setting(STAMP_KEY), Some(model_stamp()));
}

#[test]
fn an_interrupted_pass_finishes_on_the_next_call() {
    let (mut lib, ctx) = seeded("interrupted");
    // die right after the first batch commits, before the stamp is written
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        reembed_if_stale(&mut lib, &ctx, |done, _| {
            if done > 0 {
                panic!("quit mid-pass");
            }
        })
    }));
    assert!(r.is_err());
    assert_eq!(ctx.setting(STAMP_KEY), None, "no stamp until the pass ends");

    // the committed batch is already current: the rerun rewrites nothing
    // and only records the stamp
    let n = reembed_if_stale(&mut lib, &ctx, |_, _| {}).expect("reembed");
    assert_eq!(n, 0);
    assert_eq!(ctx.setting(STAMP_KEY), Some(model_stamp()));
    for (i, t) in TEXTS.iter().enumerate() {
        assert_eq!(
            lib.get(&key("book", i as u32)).expect("chunk").emb,
            embed(t)
        );
    }
}
