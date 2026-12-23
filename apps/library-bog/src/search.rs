//! Hybrid search over one snapshot of the shelf: BM25 over passage text,
//! cosine over the passage vectors the readers' machines uploaded, fused
//! by reciprocal rank.
//!
//! The semantic half is an exact scan of every stored vector. bogkit has
//! no vector index yet, and a shared shelf is small next to a library:
//! a scan of 50k passages at 512 bytes each is a few milliseconds. Past
//! that, this is the place for an ANN index.

use std::collections::HashMap;

use library_core::Emb;

use crate::cosine;
use crate::schema::{PassageKey, ShelfRead};
use crate::wire::{Hit, Results};

/// The most hits one search returns.
pub const MAX_K: usize = 50;
/// How deep each list goes before fusion.
const FETCH: usize = 50;
/// Reciprocal-rank-fusion constant (60, as in the original RRF paper).
const RRF_K: f64 = 60.0;
/// Cosine below which a passage is not a semantic match at all. Static
/// models put unrelated text near zero (bekko: 0.0-0.1) and related text
/// at 0.3 and up; without a floor every passage would be "related".
const SEM_FLOOR: f32 = 0.15;
/// Two cuts keep words like "the", "are" and "to" from making a hit. BM25
/// gives them little weight but never none, so without a cut any passage
/// with an "are" in it joined the results.
///
/// A lexical hit scoring under this share of the best one matched only
/// such words, when a rarer query word matched elsewhere.
const LEX_REL: f64 = 0.3;
/// And it must share a little of the query's meaning. On a small shelf
/// BM25 cannot tell "are" from "tides" (both are rare in a few dozen
/// passages), but the vectors can: on a sample shelf, passages that shared
/// only such words sat at -0.05 to 0.00, and passages sharing a real word
/// at 0.1 and up.
const LEX_GATE: f32 = 0.05;
/// Characters of passage text a hit carries.
const SNIPPET: usize = 400;

/// The `k` best passages for `query`, whose embedding is `qemb`.
pub fn search(r: &ShelfRead<'_>, query: &str, qemb: &Emb, k: usize) -> bogkit::Result<Results> {
    let k = k.clamp(1, MAX_K);
    let mut results = Results {
        query: query.to_string(),
        hits: Vec::new(),
    };
    if query.trim().is_empty() {
        return Ok(results);
    }

    let lex_hits = r.text.search(query, FETCH)?;
    let best = lex_hits.iter().map(|(_, s)| *s).fold(0.0, f64::max);
    let mut lexical = Vec::new();
    for (doc, s) in lex_hits {
        if s < LEX_REL * best {
            continue;
        }
        let Some(key) = r.space.key(doc)? else {
            continue;
        };
        let related = r
            .vectors
            .get(&key)?
            .is_some_and(|v| cosine(qemb, &v) >= LEX_GATE);
        if related {
            lexical.push(key);
        }
    }

    let mut semantic: Vec<(f32, PassageKey)> = Vec::new();
    for row in r.vectors.iter() {
        let (key, v) = row?;
        let s = cosine(qemb, &v);
        if s >= SEM_FLOOR {
            semantic.push((s, key));
        }
    }
    semantic.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    semantic.truncate(FETCH);

    let mut fused: HashMap<PassageKey, f64> = HashMap::new();
    let lists = [lexical, semantic.into_iter().map(|(_, k)| k).collect()];
    for list in lists {
        for (rank, key) in list.into_iter().enumerate() {
            *fused.entry(key).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut ranked: Vec<(PassageKey, f64)> = fused.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(k);

    let mut titles: HashMap<String, String> = HashMap::new();
    for (key, score) in ranked {
        let Some(passage) = r.passages.get(&key)? else {
            continue;
        };
        let title = match titles.get(&key.0) {
            Some(t) => t.clone(),
            None => {
                let t = r
                    .docs
                    .get(&key.0)?
                    .map_or_else(|| key.0.clone(), |d| d.title);
                titles.insert(key.0.clone(), t.clone());
                t
            }
        };
        let (doc, page, idx) = key;
        results.hits.push(Hit {
            doc,
            title,
            page,
            idx,
            text: snippet(&passage.text),
            score,
        });
    }
    Ok(results)
}

fn snippet(text: &str) -> String {
    let mut chars = text.chars();
    let mut s: String = chars.by_ref().take(SNIPPET).collect();
    if chars.next().is_some() {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quantize;
    use crate::schema::{Shelf, put_doc};
    use crate::wire::{DocUpload, Passage};
    use library_core::embed::{embed, model_stamp};

    fn upload(title: &str, texts: &[&str]) -> DocUpload {
        DocUpload {
            title: title.into(),
            model: model_stamp(),
            passages: texts
                .iter()
                .enumerate()
                .map(|(i, t)| Passage {
                    page: 0,
                    idx: i as u32,
                    text: t.to_string(),
                    vec: quantize(&embed(t)),
                })
                .collect(),
        }
    }

    fn shelf() -> bogkit::Db<Shelf> {
        let db = Shelf::memory().build().expect("db");
        put_doc(
            &db,
            "metal",
            &upload(
                "Extrusion Handbook",
                &["aluminum billets are heated and pushed through a steel die to form profiles"],
            ),
            1,
        )
        .expect("put");
        put_doc(
            &db,
            "bread",
            &upload(
                "Home Baking",
                &["a sourdough starter needs flour water and a warm kitchen to stay lively"],
            ),
            1,
        )
        .expect("put");
        put_doc(
            &db,
            "ships",
            &upload(
                "Clippers",
                &["the clipper ship carried tea from canton to london in under a hundred days"],
            ),
            1,
        )
        .expect("put");
        db
    }

    fn top(db: &bogkit::Db<Shelf>, q: &str) -> Vec<String> {
        db.read(|r| search(r, q, &embed(q), 10))
            .expect("search")
            .hits
            .into_iter()
            .map(|h| h.doc)
            .collect()
    }

    #[test]
    fn meaning_finds_passages_that_share_no_word() {
        let db = shelf();
        // no query word appears in the passage: only the vectors can match
        assert_eq!(
            top(&db, "baking bread at home").first().map(String::as_str),
            Some("bread")
        );
        assert_eq!(
            top(&db, "sailing vessels and the tea trade")
                .first()
                .map(String::as_str),
            Some("ships")
        );
    }

    #[test]
    fn words_find_their_passage_and_hits_carry_titles() {
        let db = shelf();
        let r = db
            .read(|r| search(r, "canton", &embed("canton"), 10))
            .expect("search");
        assert_eq!(r.hits[0].doc, "ships");
        assert_eq!(r.hits[0].title, "Clippers");
        assert!(r.hits[0].text.contains("canton"));
        // nothing unrelated rides along on a zero-ish cosine
        assert!(r.hits.iter().all(|h| h.doc != "bread"));
    }

    #[test]
    fn common_words_alone_do_not_make_a_hit() {
        let db = shelf();
        // every passage has a "the" or an "a"; only one is about billets
        let q = "how hot should the billet be";
        assert_eq!(top(&db, q), ["metal"]);
        let q = "the tea and the canton trade";
        assert_eq!(top(&db, q), ["ships"]);
    }

    #[test]
    fn an_empty_query_finds_nothing_and_k_is_bounded() {
        let db = shelf();
        assert!(
            db.read(|r| search(r, "  ", &embed(""), 10))
                .expect("search")
                .hits
                .is_empty()
        );
        let r = db
            .read(|r| search(r, "tea", &embed("tea"), 0))
            .expect("search");
        assert_eq!(r.hits.len(), 1, "k is at least one");
    }

    #[test]
    fn snippets_stop_on_a_character_boundary() {
        let long = "é".repeat(SNIPPET + 5);
        let s = snippet(&long);
        assert_eq!(s.chars().count(), SNIPPET + 1);
        assert!(s.ends_with('…'));
        assert_eq!(snippet("short"), "short");
    }
}
