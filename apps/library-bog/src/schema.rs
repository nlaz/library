//! What the bog stores, what bogkit keeps derived from it, and the writes.
//!
//! Stored rows are positional on disk (bogkit has no migrations yet):
//! adding, removing or retyping a field of [`SharedDoc`] or [`Passage`]
//! breaks reading what is already stored. Change a row's shape by adding a
//! new table beside the old one. Views can change freely; bogkit rebuilds
//! them from the tables on the next start.

use bogkit::search::{Docs, TextIndex};
use bogkit::{Codec, Db, Declare, Schema, Table};

use crate::wire::{DocList, DocSummary, DocUpload, Stored, version};

/// A shared document. `keys` lists its passages, so replacing or removing
/// the document is one transaction with no scan.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Codec)]
pub struct SharedDoc {
    pub title: String,
    pub model: String,
    pub version: String,
    pub keys: Vec<(u32, u32)>,
    pub shared_at: u64,
}

/// A passage's text. Its vector is in a table of its own, so a semantic
/// scan never decodes text it does not show.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Codec)]
pub struct Passage {
    pub text: String,
}

/// (document id, page, index on the page): the library's own chunk key.
pub type PassageKey = (String, u32, u32);

/// The doc space of passages: only a name.
pub struct Passages;

type Row = (PassageKey, Passage);

#[derive(Schema)]
pub struct Shelf {
    pub docs: Table<String, SharedDoc>,
    pub passages: Table<PassageKey, Passage>,
    pub vectors: Table<PassageKey, Vec<i8>>,
    /// A number per passage, for the text index.
    #[view]
    pub space: Docs<Passages, PassageKey, Passage>,
    /// BM25 over passage text.
    #[view]
    pub text: TextIndex<Passages>,
}

impl Declare for Shelf {
    fn declare(b: &mut ShelfBuilder) {
        b.space.define(&b.passages);
        b.text.define(&*b.space, |(_, p): &Row| p.text.clone());
    }
}

/// Reads a row of every table. `/healthz` answers with it, so a build
/// whose rows no longer decode fails its deploy instead of serving errors.
pub fn check(r: &ShelfRead<'_>) -> bogkit::Result<()> {
    r.docs.iter().next().transpose()?;
    r.passages.iter().next().transpose()?;
    r.vectors.iter().next().transpose()?;
    Ok(())
}

/// Replace document `id` with `up`, in one transaction: upsert every
/// passage and vector, remove those the document had and `up` leaves
/// out, and record the new version. `up` must already have passed
/// [`DocUpload::problem`].
pub fn put_doc(db: &Db<Shelf>, id: &str, up: &DocUpload, now: u64) -> bogkit::Result<Stored> {
    let keys: Vec<(u32, u32)> = up.passages.iter().map(|p| (p.page, p.idx)).collect();
    let version = version(&up.model, &up.passages);
    db.write(|tx| {
        let id = id.to_string();
        let mut removed = 0;
        if let Some(old) = tx.docs.get(&id)? {
            let keep: std::collections::HashSet<&(u32, u32)> = keys.iter().collect();
            for k in old.keys.iter().filter(|k| !keep.contains(k)) {
                let key = (id.clone(), k.0, k.1);
                tx.passages.remove(&key)?;
                tx.vectors.remove(&key)?;
                removed += 1;
            }
        }
        for p in &up.passages {
            let key = (id.clone(), p.page, p.idx);
            tx.passages.upsert(
                key.clone(),
                Passage {
                    text: p.text.clone(),
                },
            )?;
            tx.vectors.upsert(key, p.vec.clone())?;
        }
        tx.docs.upsert(
            id.clone(),
            SharedDoc {
                title: up.title.clone(),
                model: up.model.clone(),
                version: version.clone(),
                keys: keys.clone(),
                shared_at: now,
            },
        )?;
        Ok(Stored {
            id,
            version: version.clone(),
            passages: keys.len(),
            removed,
        })
    })
}

/// Stop sharing document `id`: remove it and every passage of it. Returns
/// how many passages went, or `None` if the bog never had it.
pub fn remove_doc(db: &Db<Shelf>, id: &str) -> bogkit::Result<Option<usize>> {
    db.write(|tx| {
        let id = id.to_string();
        let Some(old) = tx.docs.get(&id)? else {
            return Ok(None);
        };
        for k in &old.keys {
            let key = (id.clone(), k.0, k.1);
            tx.passages.remove(&key)?;
            tx.vectors.remove(&key)?;
        }
        tx.docs.remove(&id)?;
        Ok(Some(old.keys.len()))
    })
}

/// Every shared document, by id.
pub fn list_docs(r: &ShelfRead<'_>) -> bogkit::Result<DocList> {
    let mut docs = Vec::new();
    for row in r.docs.iter() {
        let (id, d) = row?;
        docs.push(DocSummary {
            id,
            title: d.title,
            model: d.model,
            version: d.version,
            passages: d.keys.len(),
            shared_at: d.shared_at,
        });
    }
    Ok(DocList { docs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DIM;
    use crate::wire::Passage as WirePassage;

    fn upload(texts: &[(u32, u32, &str)]) -> DocUpload {
        DocUpload {
            title: "A Book".into(),
            model: "m".into(),
            passages: texts
                .iter()
                .map(|(page, idx, t)| WirePassage {
                    page: *page,
                    idx: *idx,
                    text: t.to_string(),
                    vec: vec![1; DIM],
                })
                .collect(),
        }
    }

    #[test]
    fn a_doc_is_replaced_whole_and_removed_whole() {
        let db = Shelf::memory().build().expect("db");
        let first = upload(&[
            (0, 0, "aluminum extrusion"),
            (0, 1, "steel die"),
            (1, 0, "billet"),
        ]);
        let s = put_doc(&db, "book", &first, 10).expect("put");
        assert_eq!((s.passages, s.removed), (3, 0));

        // the second upload drops (0, 1): its text and vector go with it
        let second = upload(&[(0, 0, "aluminum extrusion"), (1, 0, "billet press")]);
        let s = put_doc(&db, "book", &second, 20).expect("put");
        assert_eq!((s.passages, s.removed), (2, 1));
        db.read(|r| {
            let gone = ("book".to_string(), 0, 1);
            assert_eq!(r.passages.get(&gone).expect("read"), None);
            assert_eq!(r.vectors.get(&gone).expect("read"), None);
            assert_eq!(r.text.search("steel", 5).expect("search").len(), 0);
            let hits = r.text.search("press", 5).expect("search");
            assert_eq!(hits.len(), 1);
            assert_eq!(
                r.space.key(hits[0].0).expect("key"),
                Some(("book".to_string(), 1, 0))
            );
            let list = list_docs(r).expect("list");
            assert_eq!(list.docs.len(), 1);
            assert_eq!(list.docs[0].version, version("m", &second.passages));
            assert_eq!(list.docs[0].shared_at, 20);
            check(r).expect("rows decode");
        });

        assert_eq!(remove_doc(&db, "book").expect("remove"), Some(2));
        assert_eq!(remove_doc(&db, "book").expect("remove"), None);
        db.read(|r| {
            assert_eq!(r.passages.iter().count(), 0);
            assert_eq!(r.vectors.iter().count(), 0);
            assert!(list_docs(r).expect("list").docs.is_empty());
            assert_eq!(r.text.search("billet", 5).expect("search").len(), 0);
        });
    }

    #[test]
    fn documents_do_not_touch_each_other() {
        let db = Shelf::memory().build().expect("db");
        put_doc(&db, "a", &upload(&[(0, 0, "tea clipper")]), 1).expect("put");
        put_doc(&db, "b", &upload(&[(0, 0, "sourdough")]), 1).expect("put");
        remove_doc(&db, "a").expect("remove");
        db.read(|r| {
            assert_eq!(r.text.search("sourdough", 5).expect("search").len(), 1);
            assert_eq!(r.text.search("clipper", 5).expect("search").len(), 0);
        });
    }

    #[test]
    fn stored_rows_survive_a_reopen() {
        let dir = std::env::temp_dir().join("library-bog-schema-reopen");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Shelf::open(&dir).build().expect("db");
            put_doc(&db, "book", &upload(&[(0, 0, "aluminum")]), 5).expect("put");
            db.checkpoint().expect("checkpoint");
        }
        let db = Shelf::open(&dir).build().expect("reopen");
        db.read(|r| {
            check(r).expect("rows decode");
            assert_eq!(r.text.search("aluminum", 5).expect("search").len(), 1);
        });
    }
}
