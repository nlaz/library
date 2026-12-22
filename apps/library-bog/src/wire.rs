//! What crosses the wire between `library-share` and the bog. Not the
//! stored rows (those are in [`crate::schema`] and cannot change shape
//! freely); these can.

use serde::{Deserialize, Serialize};

use crate::DIM;

/// The most passages one upload may carry: an 800-page scan chunks into a
/// few thousand, so this only stops a runaway client.
pub const MAX_PASSAGES: usize = 50_000;

/// `GET /model`: what the bog embeds queries with. A client whose vectors
/// carry another stamp must not upload them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub model: String,
    pub dim: usize,
}

/// One passage of a shared document, as the reader's library holds it:
/// its place, its text, and the vector the reader's machine computed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passage {
    pub page: u32,
    pub idx: u32,
    pub text: String,
    /// [`crate::quantize`]d, [`DIM`] bytes.
    pub vec: Vec<i8>,
}

/// `PUT /docs/{id}`: the whole of a document as it should now stand.
/// Passages the bog holds for it and this upload leaves out are removed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DocUpload {
    pub title: String,
    /// [`library_core::embed::model_stamp`] of the library the vectors
    /// came from.
    pub model: String,
    pub passages: Vec<Passage>,
}

impl DocUpload {
    /// Why the bog should refuse this upload, if it should. `model` is the
    /// bog's own stamp.
    pub fn problem(&self, model: &str) -> Option<String> {
        if self.model != model {
            return Some(format!(
                "these vectors come from {:?}, this bog searches with {model:?}: \
                 update the library (or the bog) so both use one model",
                self.model
            ));
        }
        if self.passages.is_empty() {
            return Some("no passages: to stop sharing a document, DELETE it".into());
        }
        if self.passages.len() > MAX_PASSAGES {
            return Some(format!(
                "{} passages, more than the {MAX_PASSAGES} one upload may carry",
                self.passages.len()
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.passages {
            if p.vec.len() != DIM {
                return Some(format!(
                    "passage {}/{} has a {}-wide vector, not {DIM}",
                    p.page,
                    p.idx,
                    p.vec.len()
                ));
            }
            if p.text.trim().is_empty() {
                return Some(format!("passage {}/{} has no text", p.page, p.idx));
            }
            if !seen.insert((p.page, p.idx)) {
                return Some(format!("passage {}/{} appears twice", p.page, p.idx));
            }
        }
        None
    }
}

/// A fingerprint of a document's shared content: the model and every
/// passage, in order of (page, idx). Both sides compute it the same way,
/// so a client knows a document is in sync without downloading it.
pub fn version(model: &str, passages: &[Passage]) -> String {
    let mut sorted: Vec<&Passage> = passages.iter().collect();
    sorted.sort_by_key(|p| (p.page, p.idx));
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(model.as_bytes());
    for p in sorted {
        h.update(&p.page.to_le_bytes());
        h.update(&p.idx.to_le_bytes());
        h.update(&(p.text.len() as u64).to_le_bytes());
        h.update(p.text.as_bytes());
        h.update(&p.vec.iter().map(|b| *b as u8).collect::<Vec<u8>>());
    }
    format!("{:016x}", h.digest())
}

/// What the bog says after storing an upload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    pub id: String,
    pub version: String,
    pub passages: usize,
    /// Passages the bog held for the document that the upload left out.
    pub removed: usize,
}

/// One shared document, as `GET /docs` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocSummary {
    pub id: String,
    pub title: String,
    pub model: String,
    pub version: String,
    pub passages: usize,
    /// Unix seconds of the last upload.
    pub shared_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DocList {
    pub docs: Vec<DocSummary>,
}

/// One search result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    pub doc: String,
    pub title: String,
    pub page: u32,
    pub idx: u32,
    pub text: String,
    /// Reciprocal-rank-fused score; only its order means anything.
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Results {
    pub query: String,
    pub hits: Vec<Hit>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passage(page: u32, idx: u32, text: &str) -> Passage {
        Passage {
            page,
            idx,
            text: text.into(),
            vec: vec![1; DIM],
        }
    }

    fn upload(passages: Vec<Passage>) -> DocUpload {
        DocUpload {
            title: "A Book".into(),
            model: "m".into(),
            passages,
        }
    }

    #[test]
    fn version_ignores_order_but_not_content() {
        let a = [passage(0, 0, "one"), passage(0, 1, "two")];
        let b = [passage(0, 1, "two"), passage(0, 0, "one")];
        assert_eq!(version("m", &a), version("m", &b));
        assert_ne!(version("m", &a), version("other", &a));
        let mut c = a.clone();
        c[1].text = "too".into();
        assert_ne!(version("m", &a), version("m", &c));
        let mut d = a.clone();
        d[0].vec[0] = 2;
        assert_ne!(version("m", &a), version("m", &d));
    }

    #[test]
    fn uploads_are_refused_for_the_right_reasons() {
        assert_eq!(upload(vec![passage(0, 0, "ok")]).problem("m"), None);
        let other = DocUpload {
            model: "old".into(),
            ..upload(vec![passage(0, 0, "ok")])
        };
        assert!(other.problem("m").expect("refused").contains("old"));
        assert!(
            upload(vec![])
                .problem("m")
                .expect("refused")
                .contains("DELETE")
        );
        let mut narrow = passage(0, 0, "ok");
        narrow.vec.pop();
        assert!(
            upload(vec![narrow])
                .problem("m")
                .expect("refused")
                .contains("wide")
        );
        assert!(
            upload(vec![passage(0, 0, "  ")])
                .problem("m")
                .expect("refused")
                .contains("no text")
        );
        assert!(
            upload(vec![passage(1, 2, "a"), passage(1, 2, "b")])
                .problem("m")
                .expect("refused")
                .contains("twice")
        );
    }
}
