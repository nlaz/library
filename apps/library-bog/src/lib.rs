//! A shared shelf for The Library: a bog that keeps passages whose
//! vectors were made on the reader's own machine, and searches them.
//!
//! The Library is local-first: documents are read, chunked and embedded on
//! the Mac that holds them, and nothing leaves it. This crate is the opt-in
//! way out. A reader chooses documents to share; `library-share` uploads
//! their passages *with the vectors the local library already computed*,
//! and the bog — a small server built on Flower Computer's `bogkit` and
//! deployed with `flop` — stores them and serves search over them to
//! anyone the bog lets in. The heavy work, reading scans and embedding
//! every passage, never runs in the cloud; the bog only embeds the short
//! queries it is asked, with the same compiled model, so its query vectors
//! and the uploaded passage vectors live in one space.
//!
//! - [`wire`]: what the client sends and the bog answers, shared by both.
//! - [`schema`]: what the bog stores, and the views bogkit keeps from it.
//! - [`search`]: hybrid search over a snapshot (BM25 + cosine, fused).
//! - [`api`]: the HTTP routes.
//! - [`client`]: the sync side, run on the reader's machine.

pub mod api;
#[cfg(feature = "share")]
pub mod client;
pub mod schema;
pub mod search;
pub mod wire;

use library_core::Emb;

/// Width of every vector a bog stores.
pub const DIM: usize = library_core::EMB_DIM;

/// Quantize a unit vector to one signed byte per dimension, scaled so its
/// largest component is ±127.
///
/// The scale is per vector and is not kept: cosine similarity ignores
/// scale, so the bytes alone rank the same as the floats they came from,
/// to within rounding. A quarter of the size of f32 on the wire and on disk.
pub fn quantize(v: &Emb) -> Vec<i8> {
    let max = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    if max == 0.0 {
        return vec![0; DIM];
    }
    let s = 127.0 / max;
    v.iter()
        .map(|x| (x * s).round().clamp(-127.0, 127.0) as i8)
        .collect()
}

/// Cosine similarity of a float query against a quantized passage vector.
/// Zero for an empty or zero vector rather than NaN.
pub fn cosine(q: &Emb, v: &[i8]) -> f32 {
    if v.len() != DIM {
        return 0.0;
    }
    let (mut dot, mut qq, mut vv) = (0.0f32, 0.0f32, 0.0f32);
    for (a, b) in q.iter().zip(v) {
        let b = f32::from(*b);
        dot += a * b;
        qq += a * a;
        vv += b * b;
    }
    if qq == 0.0 || vv == 0.0 {
        return 0.0;
    }
    dot / (qq.sqrt() * vv.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantized_vectors_rank_like_the_floats() {
        let docs = [
            "aluminum billets are pushed through a steel die",
            "a sourdough starter wants flour and water",
            "clipper ships raced tea from canton to london",
        ];
        let q = library_core::embed::embed("how is aluminum extruded");
        let floats: Vec<f32> = docs
            .iter()
            .map(|d| {
                let e = library_core::embed::embed(d);
                q.iter().zip(&e).map(|(a, b)| a * b).sum()
            })
            .collect();
        let bytes: Vec<f32> = docs
            .iter()
            .map(|d| cosine(&q, &quantize(&library_core::embed::embed(d))))
            .collect();
        for (f, b) in floats.iter().zip(&bytes) {
            assert!((f - b).abs() < 0.02, "float {f} vs quantized {b}");
        }
        let best = |xs: &[f32]| {
            xs.iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
        };
        assert_eq!(best(&floats), best(&bytes));
        assert_eq!(best(&bytes), Some(0));
    }

    #[test]
    fn degenerate_vectors_score_zero() {
        let q = library_core::embed::embed("anything");
        assert_eq!(quantize(&[0.0; DIM]), vec![0; DIM]);
        assert_eq!(cosine(&q, &[0; DIM]), 0.0);
        assert_eq!(cosine(&q, &[1, 2, 3]), 0.0, "wrong width");
    }
}
