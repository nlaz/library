//! End-to-end tests for the blended `answer` pipeline against hermetic
//! temp-dir stores: the perf span tree, phase reporting, and the image track
//! (which runs on its own thread inside `answer`). No real embedding model is
//! ever loaded — instant/text-only and images-only queries are exactly the
//! modes that never touch the text model, and CLIP is a caller-supplied closure fed
//! synthetic embeddings.

use library_core::meta::Ctx;
use library_core::{
    CLIP_DIM, ChunkKey, ChunkRec, ClipEmb, EMB_DIM, ImageKey, ImageRec, Images, Library, Query,
    Word, answer, open, open_images, perf,
};

fn chunk(doc: &str, idx: u32, text: &str, hot: usize) -> ChunkRec {
    let mut emb = [0.0f32; EMB_DIM];
    emb[hot] = 1.0;
    ChunkRec {
        key: ChunkKey {
            doc: doc.to_string(),
            page: 1,
            idx,
        },
        words: text
            .split(' ')
            .map(|t| Word {
                t: t.to_string(),
                x: 0.1,
                y: 0.1,
                w: 0.05,
                h: 0.01,
            })
            .collect(),
        emb,
    }
}

fn synthetic_library(name: &str) -> Library {
    let dir = std::env::temp_dir().join(format!("library-core-answer-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    let mut lib = open(dir);
    let chunks = [
        chunk("watchmaking", 0, "the escapement regulates the wheel", 0),
        chunk("cooking", 0, "stock reduction demands patience", 7),
    ];
    lib.wtx(|tx| {
        for c in &chunks {
            tx.upsert(&c.key, c);
        }
    });
    lib
}

fn fig(doc: &str, page: u32, hot: usize) -> ImageRec {
    let mut emb = [0.0f32; CLIP_DIM];
    emb[hot] = 1.0;
    ImageRec {
        key: ImageKey {
            doc: doc.to_string(),
            page,
            idx: 0,
        },
        bbox: [0.1, 0.1, 0.5, 0.5],
        emb,
    }
}

fn synthetic_images(name: &str) -> Images {
    let dir = std::env::temp_dir().join(format!("library-core-answer-e2e-img-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    let mut images = open_images(dir);
    let figs = [fig("figdoc", 1, 0), fig("figdoc", 2, 3)];
    images.wtx(|tx| {
        for f in &figs {
            tx.upsert(&f.key, f);
        }
    });
    images
}

/// answer() needs a Ctx for the collection filter; these tests never set
/// one, so an empty in-memory db over the temp dir is the whole fixture.
fn ctx() -> Ctx {
    Ctx::in_memory(std::env::temp_dir()).expect("meta")
}

fn query(q: &str, mode: &str, kind: &str) -> Query {
    Query {
        seq: 1,
        q: q.to_string(),
        mode: mode.to_string(),
        col: String::new(),
        kind: kind.to_string(),
        doc: String::new(),
        offset: 0,
    }
}

/// The perf ring is process-global and tests run concurrently, so each test
/// uses a unique query string and fishes its own record back out.
fn record_for(q: &str) -> perf::SearchRecord {
    perf::search_log()
        .into_iter()
        .find(|r| r.q == q)
        .expect("answer() should have pushed a perf record")
}

/// The span tree as (track, depth, name) — what the flame chart lays out.
fn shape(rec: &perf::SearchRecord) -> Vec<(u8, u8, &str)> {
    rec.spans
        .iter()
        .map(|s| (s.track, s.depth, s.name.as_str()))
        .collect()
}

/// Every span must fall inside the timeline the record claims, or the chart
/// draws blocks past its own root. `at_us` is measured from `answer`'s start
/// and `total_us` at its end, so containment is an invariant, not a bound.
fn assert_within_total(rec: &perf::SearchRecord) {
    for s in &rec.spans {
        assert!(
            s.at_us + s.us <= rec.total_us,
            "span {} runs to {}us past total {}us",
            s.name,
            s.at_us + s.us,
            rec.total_us
        );
    }
}

#[test]
fn instant_text_query_reports_lexical_stage_breakdown() {
    let lib = synthetic_library("instant");
    let images = synthetic_images("instant");
    let q = query("escapement instant-stage-probe", "instant", "");
    let resp = answer(&lib, &images, &ctx(), &q, |_| None);

    // instant mode: lexical only — no image track, no query embedding
    assert_eq!(resp.phase, "lex");
    assert!(!resp.hits.is_empty());
    let rec = record_for(&q.q);
    // vec_search is absent (no embedding), mmr too (instant doesn't
    // diversify), and the image lane never opens. The ranker's four fusion
    // children sit a level below the fuse+resolve that encloses them.
    assert_eq!(
        shape(&rec),
        [
            (perf::TRACK_TEXT, 1, "ese_embed"),
            (perf::TRACK_TEXT, 1, "term_expand"),
            (perf::TRACK_TEXT, 1, "lex_search"),
            (perf::TRACK_TEXT, 2, "fuse"),
            (perf::TRACK_TEXT, 2, "maxsim"),
            (perf::TRACK_TEXT, 2, "resolve"),
            (perf::TRACK_TEXT, 1, "fuse+resolve"),
            (perf::TRACK_TEXT, 0, "text_track"),
            (perf::TRACK_TEXT, 0, "blend"),
        ]
    );
    assert_within_total(&rec);
    assert!(rec.lex_n > 0);
    assert_eq!(rec.sem_n, 0);
}

/// The whole point of the offsets: `fuse+resolve` is a parent, not a sibling,
/// and the flame chart nests by containment. If a child ever escaped its
/// parent's window the chart would draw it in the wrong row.
#[test]
fn fusion_children_nest_inside_the_span_that_encloses_them() {
    let lib = synthetic_library("nesting");
    let images = synthetic_images("nesting");
    let q = query("escapement nesting-probe", "instant", "");
    answer(&lib, &images, &ctx(), &q, |_| None);

    let rec = record_for(&q.q);
    let at = |name: &str| {
        let s = rec
            .spans
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} span"));
        (s.at_us, s.at_us + s.us)
    };
    let (p_from, p_to) = at("fuse+resolve");
    for child in ["fuse", "maxsim", "resolve"] {
        let (c_from, c_to) = at(child);
        assert!(
            c_from >= p_from && c_to <= p_to,
            "{child} [{c_from},{c_to}] escapes fuse+resolve [{p_from},{p_to}]"
        );
    }
    // and the track encloses the whole ranker
    let (t_from, t_to) = at("text_track");
    assert!(t_from <= p_from && t_to >= p_to);
}

#[test]
fn images_query_runs_image_track_and_reports_stages() {
    let lib = synthetic_library("images");
    let images = synthetic_images("images");
    let q = query("figure image-stage-probe", "full", "images");
    // synthetic CLIP embedding aligned with the first figure: the second
    // (orthogonal) one lands on the noise floor and the spread cutoff kills it
    let resp = answer(&lib, &images, &ctx(), &q, |_| {
        let mut e: ClipEmb = [0.0f32; CLIP_DIM];
        e[0] = 1.0;
        Some(e)
    });

    assert_eq!(resp.phase, "img");
    assert!(!resp.hits.is_empty());
    let rec = record_for(&q.q);
    // kind=images runs no text track at all, so the image lane is the only
    // one on the timeline
    assert_eq!(
        shape(&rec),
        [
            (perf::TRACK_IMAGE, 1, "clip_embed"),
            (perf::TRACK_IMAGE, 1, "image_search"),
            (perf::TRACK_IMAGE, 0, "img_track"),
            (perf::TRACK_TEXT, 0, "blend"),
        ]
    );
    assert_within_total(&rec);
    assert_eq!(rec.img_fetched, 2);
    assert_eq!(rec.img_killed, 1);
}

#[test]
fn failed_clip_embed_skips_image_search_stage() {
    let lib = synthetic_library("noclip");
    let images = synthetic_images("noclip");
    let q = query("figure noclip-stage-probe", "full", "images");
    // encoder not loaded yet: the track records its attempt and yields nothing
    let resp = answer(&lib, &images, &ctx(), &q, |_| None);

    assert!(resp.hits.is_empty());
    let rec = record_for(&q.q);
    // the track still reports itself, so a failed encode reads as an empty
    // lane rather than a search that never tried
    assert_eq!(
        shape(&rec),
        [
            (perf::TRACK_IMAGE, 1, "clip_embed"),
            (perf::TRACK_IMAGE, 0, "img_track"),
            (perf::TRACK_TEXT, 0, "blend"),
        ]
    );
    assert_eq!(rec.img_fetched, 0);
}
