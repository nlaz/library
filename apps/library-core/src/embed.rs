//! Text embeddings: the one door through which The Library turns text into
//! vectors.
//!
//! The model comes from Flower Computer's `encoders` crate, built with
//! `bekko-static-v1-slim-100k` truncated to 512 dimensions and stored as
//! int8 (the features are pinned in the workspace `Cargo.toml`). It is a
//! static model: each token is one row of a table compiled into the
//! binary, and a text is the mean of its tokens' rows, so embedding is a
//! pure function with nothing to load. bekko is multilingual (25
//! languages), which the English-only model before it was not.
//!
//! Stored vectors only mean something next to vectors from the same model,
//! so nothing else in the workspace calls `encoders` for text: it calls
//! this module. [`model_stamp`] names what this build embeds with, and
//! [`reembed_if_stale`] brings a store made by another model up to date.

use std::io;

use encoders::model;

use crate::meta::Meta;
use crate::{ChunkRec, Emb, Library};

/// Width of every text embedding.
pub const DIMENSIONS: usize = encoders::DIMENSIONS;

/// Bytes the compiled model occupies in the binary: the rows, one 8-byte
/// verifier per slot, and the 2-byte bucket seeds of its perfect hash. All
/// of it is file-backed rodata, so it pages in as tokens are looked up.
pub const MODEL_BYTES: usize =
    model::TABLE_SIZE * model::ROW_STRIDE + model::TABLE_SIZE * 8 + model::NUM_BUCKETS * 2;

/// meta.db setting naming the model that produced the store's vectors.
pub const STAMP_KEY: &str = "embed.model";

/// How many chunks one re-embed transaction rewrites: big enough that the
/// per-commit checkpoint is amortized, small enough that an interrupted
/// run loses little.
const REEMBED_BATCH: usize = 1024;

/// Embed one text, as a unit vector.
///
/// Unit length is this module's promise, not the model's: bekko pools
/// without normalizing (its vectors run to norms in the hundreds), while
/// the vector index ([`crate::store::VecIndex`], `UnitCosine`) and every
/// `dot` in ranking and the atlas read a dot product as a cosine.
#[inline]
pub fn embed(text: &str) -> Emb {
    let mut v = encoders::encode_single(text);
    unit(&mut v);
    v
}

/// Embed a batch of texts as unit vectors, in parallel once the batch is
/// big enough to pay for it (`encoders::PARALLEL_MIN`).
pub fn embed_batch<S: AsRef<str> + Sync>(texts: &[S]) -> Vec<Emb> {
    let mut vs = encoders::encode(texts);
    for v in &mut vs {
        unit(v);
    }
    vs
}

/// Scale `v` to unit length in place; a zero vector (no known tokens)
/// stays zero.
fn unit(v: &mut Emb) {
    if model::NORMALIZE {
        return; // the model already did
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        let inv = 1.0 / n;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

/// What this build's vectors are made with: model, revision, width and
/// bytes per stored weight. Two builds with the same stamp embed text
/// identically; a store stamped with anything else has to be re-embedded.
pub fn model_stamp() -> String {
    format!(
        "{}@{}/{}d/{}B",
        model::MODEL_ID,
        model::MODEL_REVISION,
        DIMENSIONS,
        size_of::<model::Param>() / DIMENSIONS,
    )
}

/// The late-interaction (MaxSim) primitive: calls `f` with each word of
/// `text` and its vector, in order.
///
/// Each vector is the word's wordpiece rows averaged but *not*
/// normalized: its direction carries the word's meaning, and its norm is
/// what the model learned about the word's weight (frequent, uninformative
/// tokens end up with small rows). Words with nothing in the vocabulary,
/// and bare punctuation, produce no vector.
pub fn for_each_word_vector(text: &str, mut f: impl FnMut(&str, &Emb)) {
    let params = unnormalized(&model::PARAMS);
    for_each_word(text, |word| {
        let v: Emb = ese::encode_single(&params, &model::lookup_hash, word);
        if v.iter().any(|x| *x != 0.0) {
            f(word, &v);
        }
    });
}

/// The model's own parameters with pooling left un-normalized, so a
/// word's vector keeps the norm the reranker reads as its weight.
fn unnormalized<E: ese::Elem, const D: usize>(
    p: &ese::ModelParams<E, D>,
) -> ese::ModelParams<E, D> {
    ese::ModelParams {
        tokenizer: p.tokenizer,
        drop_unk: p.drop_unk,
        normalize: false,
        quant_min: p.quant_min,
        quant_scale: p.quant_scale,
        unk: p.unk,
        unk_exp: p.unk_exp,
    }
}

/// Split `text` into words roughly the way a BERT pre-tokenizer does before
/// wordpiece: whitespace and punctuation separate words and are dropped,
/// and each CJK ideograph or kana is a word of its own, since those
/// scripts do not put spaces between words. The model's tokenizer still
/// runs inside each word, so this only decides the granularity of
/// late interaction, not how a word is read.
fn for_each_word(text: &str, mut f: impl FnMut(&str)) {
    let mut start: Option<usize> = None;
    let mut emit = |s: &str| {
        if s.chars().any(char::is_alphanumeric) {
            f(s);
        }
    };
    for (i, c) in text.char_indices() {
        let cjk = is_cjk(c);
        if cjk || is_separator(c) {
            if let Some(s) = start.take() {
                emit(&text[s..i]);
            }
            if cjk {
                emit(&text[i..i + c.len_utf8()]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        emit(&text[s..]);
    }
}

fn is_separator(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        // general punctuation (dashes, curly quotes, ellipsis), CJK
        // punctuation, and the fullwidth ASCII punctuation forms
        || matches!(c, '\u{2010}'..='\u{205E}' | '\u{3000}'..='\u{303F}')
        || matches!(c, '\u{FF01}'..='\u{FF0F}' | '\u{FF1A}'..='\u{FF20}')
        || matches!(c, '\u{FF3B}'..='\u{FF40}' | '\u{FF5B}'..='\u{FF65}')
}

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30FF}'     // hiragana, katakana
        | '\u{3400}'..='\u{4DBF}'   // CJK extension A
        | '\u{4E00}'..='\u{9FFF}'   // CJK unified ideographs
        | '\u{F900}'..='\u{FAFF}'   // CJK compatibility ideographs
        | '\u{20000}'..='\u{2FA1F}' // CJK extensions B and up
    )
}

/// Bring every stored chunk vector up to [`model_stamp`], then record the
/// stamp in meta.db. Returns how many chunks changed.
///
/// A no-op when meta.db already carries this build's stamp. A store with no
/// stamp predates the stamp itself, so its vectors are treated as stale; an
/// empty store just gets stamped.
///
/// Safe to interrupt. Each batch commits atomically, the stamp is written
/// only after the last batch, and re-embedding a chunk that is already
/// current is a byte-equal upsert, which costs one point read and leaves
/// the graph alone. A run cut short by a quit or a crash picks up where it
/// stopped on the next launch.
///
/// Run it before the store serves searches: until it finishes, the vector
/// index holds vectors from two models, and a query from either one finds
/// nonsense in the other half.
pub fn reembed_if_stale(
    lib: &mut Library,
    meta: &Meta,
    mut progress: impl FnMut(usize, usize),
) -> io::Result<usize> {
    let want = model_stamp();
    if meta.setting(STAMP_KEY).as_deref() == Some(want.as_str()) {
        return Ok(0);
    }
    let keys = lib.keys();
    let total = keys.len();
    if total > 0 {
        progress(0, total); // the pass is starting: say so before batch one
    }
    let mut changed = 0;
    let mut done = 0;
    for batch in keys.chunks(REEMBED_BATCH) {
        // a key removed since the scan has nothing to re-embed
        let recs: Vec<ChunkRec> = batch.iter().filter_map(|k| lib.get(k)).collect();
        let texts: Vec<String> = recs.iter().map(ChunkRec::text).collect();
        let embs = embed_batch(&texts);
        changed += lib.wtx(|tx| {
            let mut n = 0;
            for (mut rec, emb) in recs.into_iter().zip(embs) {
                if rec.emb != emb {
                    rec.emb = emb;
                    tx.upsert(&rec.key, &rec);
                    n += 1;
                }
            }
            n
        });
        lib.checkpoint();
        done += batch.len();
        progress(done, total);
    }
    meta.set_setting(STAMP_KEY, &want)?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for_each_word(text, |w| out.push(w.to_string()));
        out
    }

    #[test]
    fn words_split_on_space_and_punctuation() {
        assert_eq!(words("aluminum extrusion"), ["aluminum", "extrusion"]);
        assert_eq!(
            words("  What's the (best) way—really?"),
            ["What", "s", "the", "best", "way", "really"]
        );
        // bare punctuation is not a word; digits are
        assert_eq!(words("... , 1904 !"), ["1904"]);
        assert!(words("").is_empty());
    }

    #[test]
    fn words_keep_combining_marks_and_split_cjk() {
        // Devanagari vowel signs are marks, not letters: they stay in
        // their word instead of cutting it
        assert_eq!(words("हिन्दी भाषा"), ["हिन्दी", "भाषा"]);
        // ideographs and kana stand alone; latin runs between them do not
        assert_eq!(words("東京とParis"), ["東", "京", "と", "Paris"]);
        assert_eq!(words("café, naïve"), ["café", "naïve"]);
    }

    #[test]
    fn word_vectors_carry_weight_in_their_norm() {
        let mut vs = Vec::new();
        let mut ws = Vec::new();
        for_each_word_vector("the aluminum extrusion", |w, v| {
            ws.push(w.to_string());
            vs.push(*v);
        });
        assert_eq!(ws, ["the", "aluminum", "extrusion"]);
        let norm = |v: &Emb| v.iter().map(|x| x * x).sum::<f32>().sqrt();
        // un-normalized: not unit length, and never zero
        assert!(vs.iter().all(|v| norm(v) > 0.0));
        assert!(vs.iter().any(|v| (norm(v) - 1.0).abs() > 1e-3));
        // a stop word weighs less than a content word
        assert!(norm(&vs[0]) < norm(&vs[1]));
        // punctuation alone yields nothing
        let mut n = 0;
        for_each_word_vector(" , . ? ", |_, _| n += 1);
        assert_eq!(n, 0);
    }

    #[test]
    fn embeddings_are_unit_length_and_deterministic() {
        // the vector index and every ranking dot assume unit length, so it
        // must hold whatever the model does
        let a = embed("aluminum extrusion profiles");
        let batch = embed_batch(&["aluminum extrusion profiles", "tea", "x y z 1904"]);
        assert_eq!(a, batch[0]);
        for v in &batch {
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-3, "norm {norm}");
        }
        // nothing in the vocabulary stays a zero vector, not NaN
        let none = embed("");
        assert!(none.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn related_text_is_closer_than_unrelated() {
        let q = embed("how are aluminum profiles extruded");
        let near = embed("extrusion pushes heated aluminum billets through a die");
        let far = embed("a recipe for sourdough bread with a long cold proof");
        assert!(crate::dot(&q, &near) > crate::dot(&q, &far));
    }

    #[test]
    fn stamp_names_model_width_and_precision() {
        let s = model_stamp();
        assert!(s.contains("bekko-static-v1-slim-100k"), "{s}");
        assert!(s.ends_with("/512d/1B"), "{s}");
        assert_eq!(DIMENSIONS, crate::EMB_DIM);
    }
}
