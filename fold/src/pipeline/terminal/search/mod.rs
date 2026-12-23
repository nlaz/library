//! Ranked search sinks: full-text relevance ([`Bm25`]) and vector
//! nearest-neighbor ([`Hnsw`]).

use std::{
    cell::RefCell,
    collections::hash_map::Entry,
    marker::PhantomData,
    sync::{Arc, RwLock},
};

use fjall::Readable;
use fxhash::{FxHashMap, FxHashSet};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    pipeline::{Keyed, Push, Scored},
    stream::{PipelineInitCtx, WriteTx},
};

mod hnsw;
pub use hnsw::*;

/// Default tokenizer: split on whitespace, strip non-ASCII-alphanumerics,
/// lowercase. Appends each nonempty token to `tokens` terminated by `\0`
/// (see [`Bm25::with_tokenizer`] for the buffer contract).
pub fn tokenize(text: &str, tokens: &mut Vec<u8>) {
    tokens.clear();
    for tok in text.split_whitespace() {
        let start = tokens.len();
        tokens.extend(
            tok.bytes()
                .filter(u8::is_ascii_alphanumeric)
                .map(|b| b.to_ascii_lowercase()),
        );
        if tokens.len() > start {
            tokens.push(0);
        }
    }
}

// Keyspace layout, discriminated by a leading tag byte:
//   [STATS]                              -> n_docs i64 ++ total_len i64
//   [DOCLEN] postcard(K)                 -> token count i64
//   [POSTING] postcard(term) postcard(K) -> term frequency i64
// No separator is needed after the term: postcard string encodings are
// prefix-free (varint length, then exactly that many bytes), so a prefix
// scan of `[POSTING] postcard(term)` matches only that term's postings.
const STATS: u8 = 0;
const DOCLEN: u8 = 1;
const POSTING: u8 = 2;

/// Persistent BM25 index over [`Keyed`]`<K, V>` documents: rank keys `K` by
/// Okapi BM25 relevance to a free-text query.
///
/// Accepts `Keyed { key: document_key, val: text }` and tokenizes the text
/// on ingest (see [`tokenize`] for the default; swap it via
/// [`with_tokenizer`](Bm25::with_tokenizer)), maintaining postings with term
/// frequencies, per-document lengths, and corpus statistics. Queries are
/// tokenized the same way by [`Bm25Reader::search`], which scores with the
/// Lucene-style non-negative IDF `ln(1 + (N - df + 0.5) / (df + 0.5))`.
///
/// Like [`InvertedIndex`](super::InvertedIndex), documents are set-semantic:
/// within a transaction deltas accumulate, and the net sign decides — a
/// positive delta (re)writes the document's postings, a non-positive one
/// deletes them, without reading prior state. Corpus statistics do
/// accumulate deltas, so insert each document once with delta `+1` and
/// retract it once with `-1`. Like [`Map`](crate::pipeline::Map), this
/// relies on determinism: a retraction must present the same `(key, text)`
/// that was inserted, and the tokenizer must be a pure function, or index
/// state will not cancel.
///
/// ```no_run
/// use fold::pipeline::{Keyed, terminal::search::Bm25};
/// use fold::stream::Stream;
///
/// let mut st = Stream::new("docs.db", Bm25::new("idx"));
/// st.wtx(|tx| tx.insert(&Keyed::new(1u32, "a quick brown fox".to_string())));
/// st.rtx(|idx| {
///     for hit in idx.search("quick fox", 10) {
///         println!("{}: {}", hit.val, hit.score);
///     }
/// });
/// ```
pub struct Bm25<K, V, T = fn(&str, &mut Vec<u8>)> {
    name: String,
    ks: Option<fjall::SingleWriterTxKeyspace>,
    tok: T,
    tokens: Vec<u8>,
    k1: f64,
    b: f64,
    // pending accumulated deltas this tx, by encoded store key
    postings: FxHashMap<Vec<u8>, i64>,
    doc_lens: FxHashMap<Vec<u8>, i64>,
    docs: i64,
    len: i64,
    // in-memory mirror of the DOCLEN keyspace (encoded key -> length),
    // shared with every reader. Scoring touches one entry per matched
    // document, and a random point-read per doc was the dominant query cost
    // for common terms (hundreds of postings = hundreds of synchronous
    // reads); kept in sync by `commit`, warmed lazily by the first read via
    // one sequential scan instead of N random gets.
    doc_len_cache: Arc<RwLock<Option<FxHashMap<Vec<u8>, i64>>>>,
    _p: PhantomData<(K, V)>,
}

impl<K, V> Bm25<K, V> {
    /// Index with the default [`tokenize`]r. `name` identifies this sink's
    /// keyspace and must be unique among all named nodes in the pipeline.
    pub fn new(name: impl Into<String>) -> Self {
        Self::with_tokenizer(name, tokenize)
    }
}

impl<K, V, T> Bm25<K, V, T> {
    /// Index with a custom tokenizer, applied to documents on ingest and to
    /// queries in [`Bm25Reader::search`]. The tokenizer clears the buffer,
    /// then appends each token's bytes terminated by `\0`; tokens must be
    /// nonempty and must not contain `\0`. Must be a pure function — see
    /// the type-level determinism note.
    pub fn with_tokenizer(name: impl Into<String>, tok: T) -> Self {
        Bm25 {
            name: name.into(),
            ks: None,
            tok,
            tokens: Vec::default(),
            k1: 1.2,
            b: 0.75,
            postings: FxHashMap::default(),
            doc_lens: FxHashMap::default(),
            docs: 0,
            len: 0,
            doc_len_cache: Arc::new(RwLock::new(None)),
            _p: PhantomData,
        }
    }

    /// Set the BM25 free parameters: `k1` bounds term-frequency saturation,
    /// `b` scales document-length normalization. Defaults `1.2` / `0.75`.
    pub fn params(mut self, k1: f64, b: f64) -> Self {
        self.k1 = k1;
        self.b = b;
        self
    }
}

// flush a pending delta map set-semantically, like `InvertedIndex`: the net
// sign decides between writing the magnitude and deleting the key, with no
// read of prior state — a read-modify-write here turns mass retraction into
// a random point read per key
fn fold(
    tx: &mut WriteTx<'_>,
    ks: &fjall::SingleWriterTxKeyspace,
    pending: &mut FxHashMap<Vec<u8>, i64>,
) {
    for (key, delta) in pending.drain() {
        match delta {
            1.. => tx.insert(ks, &key, delta.to_be_bytes()),
            0 => {}
            _ => tx.remove(ks, &key),
        }
    }
}

impl<K, V, T> Push<Keyed<K, V>> for Bm25<K, V, T>
where
    K: Clone + Serialize + DeserializeOwned,
    V: Clone + AsRef<str>,
    T: Fn(&str, &mut Vec<u8>) + Clone,
{
    type Reader<'tx, R: Readable + 'tx> = Bm25Reader<'tx, R, K, T>;

    fn init(&mut self, init: &mut PipelineInitCtx<'_>) {
        self.ks = Some(init.keyspace(&self.name));
    }

    fn push(&mut self, tx: &mut WriteTx<'_>, data: &Keyed<K, V>, delta: isize) {
        let Keyed { key, val } = data;
        let delta = delta as i64;
        (self.tok)(val.as_ref(), &mut self.tokens);

        let mut dl = 0i64;
        let mut tf: FxHashMap<&[u8], i64> = FxHashMap::default();
        for t in self.tokens.split(|&b| b == 0) {
            if t.is_empty() {
                continue;
            }
            *tf.entry(t).or_insert(0) += 1;
            dl += 1;
        }

        for (term, n) in tf {
            tx.buf.clear();
            tx.buf.push(POSTING);
            postcard::to_io(term, &mut tx.buf).expect("postcard encode of bm25 term failed");
            postcard::to_io(key, &mut tx.buf).expect("postcard encode of bm25 doc key failed");
            *self.postings.entry(tx.buf.clone()).or_insert(0) += n * delta;
        }

        tx.buf.clear();
        tx.buf.push(DOCLEN);
        postcard::to_io(key, &mut tx.buf).expect("postcard encode of bm25 doc key failed");
        *self.doc_lens.entry(tx.buf.clone()).or_insert(0) += dl * delta;

        self.docs += delta;
        self.len += dl * delta;
    }

    fn commit(&mut self, tx: &mut WriteTx<'_>) {
        if self.postings.is_empty() && self.doc_lens.is_empty() {
            return;
        }
        let ks = self.ks.clone().expect("sink used before init()");
        fold(tx, &ks, &mut self.postings);

        // fold doc_lens into fjall AND mirror the same net-delta semantics
        // into doc_len_cache, so search never needs a point-read to learn a
        // document's length
        {
            let mut cache = self.doc_len_cache.write().expect(
                "bm25 doc-length cache lock poisoned by an earlier panic; reopen the store",
            );
            let cache = cache.get_or_insert_with(FxHashMap::default);
            for (key, delta) in self.doc_lens.drain() {
                match delta {
                    1.. => {
                        tx.insert(&ks, &key, delta.to_be_bytes());
                        cache.insert(key, delta);
                    }
                    0 => {}
                    _ => {
                        tx.remove(&ks, &key);
                        cache.remove(&key);
                    }
                }
            }
        }

        let (mut n, mut l) = tx
            .get(&ks, [STATS])
            .map(|v| {
                let v = v.as_ref();
                (
                    i64::from_be_bytes(v[..8].try_into().expect("corrupt bm25 stats row")),
                    i64::from_be_bytes(v[8..].try_into().expect("corrupt bm25 stats row")),
                )
            })
            .unwrap_or((0, 0));
        n += self.docs;
        l += self.len;
        if n != 0 || l != 0 {
            let mut v = [0u8; 16];
            v[..8].copy_from_slice(&n.to_be_bytes());
            v[8..].copy_from_slice(&l.to_be_bytes());
            tx.insert(&ks, [STATS], v);
        } else {
            tx.remove(&ks, [STATS]);
        }
        self.docs = 0;
        self.len = 0;
    }

    fn abort(&mut self) {
        self.postings.clear();
        self.doc_lens.clear();
        self.docs = 0;
        self.len = 0;
    }

    fn reader<'tx, R: Readable>(&self, tx: &'tx R) -> Self::Reader<'tx, R> {
        Bm25Reader {
            tx,
            ks: self.ks.clone().expect("sink used before init()"),
            tok: self.tok.clone(),
            k1: self.k1,
            b: self.b,
            doc_len_cache: self.doc_len_cache.clone(),
            _p: PhantomData,
        }
    }
}

/// State of a [`Bm25`] sink's shared doc-length cache — the one resident,
/// full-corpus structure BM25 keeps (postings stay on disk). `bytes` is an
/// estimate (key heap + hash-table overhead); zero until the first search
/// warms the cache.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Bm25CacheStats {
    pub warmed: bool,
    pub entries: usize,
    pub bytes: usize,
}

/// Read handle for [`Bm25`], pinned to one snapshot.
pub struct Bm25Reader<'tx, R: Readable, K, T> {
    tx: &'tx R,
    ks: fjall::SingleWriterTxKeyspace,
    tok: T,
    k1: f64,
    b: f64,
    doc_len_cache: Arc<RwLock<Option<FxHashMap<Vec<u8>, i64>>>>,
    _p: PhantomData<K>,
}

impl<'tx, R: Readable, K: DeserializeOwned, T: Fn(&str, &mut Vec<u8>)> Bm25Reader<'tx, R, K, T> {
    fn stats(&self) -> (i64, i64) {
        self.tx
            .get(&self.ks, [STATS])
            .expect("bm25 stats read failed")
            .map(|v| {
                let v = v.as_ref();
                (
                    i64::from_be_bytes(v[..8].try_into().expect("corrupt bm25 stats row")),
                    i64::from_be_bytes(v[8..].try_into().expect("corrupt bm25 stats row")),
                )
            })
            .unwrap_or((0, 0))
    }

    /// The number of live documents.
    pub fn doc_count(&self) -> i64 {
        self.stats().0
    }

    /// The number of tokens across every live document: the sum of their
    /// lengths, as BM25's average-length normalization sees them.
    pub fn total_len(&self) -> i64 {
        self.stats().1
    }

    /// Snapshot of the doc-length cache; see [`Bm25CacheStats`].
    ///
    /// Read-only by contract: a cold cache is reported cold, never warmed
    /// here — paying the full DOCLEN scan is the first search's job, not a
    /// memory poll's.
    pub fn cache_stats(&self) -> Bm25CacheStats {
        let guard = self
            .doc_len_cache
            .read()
            .expect("bm25 doc-length cache lock poisoned by an earlier panic; reopen the store");
        match guard.as_ref() {
            Some(map) => Bm25CacheStats {
                warmed: true,
                entries: map.len(),
                bytes: map.keys().map(|k| k.len()).sum::<usize>()
                    + map.capacity() * (size_of::<(Vec<u8>, i64)>() + 1),
            },
            None => Bm25CacheStats {
                warmed: false,
                entries: 0,
                bytes: 0,
            },
        }
    }

    /// Length (in tokens) of the document under encoded `doclen_key`
    /// (tag byte + postcard(K)). Reads through the shared in-memory cache;
    /// a miss means it's never been warmed (first search since the store
    /// opened), so it's filled with one sequential scan of the whole
    /// DOCLEN keyspace rather than a random point-read per call — the cache
    /// is then correct for every later search, updated incrementally by
    /// `Bm25::commit`.
    fn doc_len(&self, doclen_key: &[u8]) -> f64 {
        if let Some(map) = self
            .doc_len_cache
            .read()
            .expect("bm25 doc-length cache lock poisoned by an earlier panic; reopen the store")
            .as_ref()
        {
            return map.get(doclen_key).copied().unwrap_or(0) as f64;
        }
        let mut map = FxHashMap::default();
        for kv in self.tx.prefix(&self.ks, [DOCLEN]) {
            let (key, val) = kv.into_inner().expect("bm25 doc-length scan failed");
            map.insert(
                key.to_vec(),
                i64::from_be_bytes(
                    *val.as_array::<8>()
                        .expect("corrupt bm25 doc length: not 8 bytes"),
                ),
            );
        }
        let dl = map.get(doclen_key).copied().unwrap_or(0) as f64;
        *self
            .doc_len_cache
            .write()
            .expect("bm25 doc-length cache lock poisoned by an earlier panic; reopen the store") =
            Some(map);
        dl
    }

    /// The top `limit` document keys by BM25 relevance to `query`, scored
    /// descending. The query is tokenized with the index's tokenizer;
    /// duplicate query terms count once. Documents matching no term are
    /// omitted, so fewer than `limit` hits may return.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Scored<f64, K>> {
        self.search_filtered(query, limit, |_| true)
    }

    /// Like [`search`](Bm25Reader::search), but only documents passing
    /// `pred` are scored. The filter applies before `limit`-truncation,
    /// unlike filtering the results of `search`, which can starve below
    /// `limit`.
    pub fn search_filtered(
        &self,
        query: &str,
        limit: usize,
        pred: impl Fn(&K) -> bool,
    ) -> Vec<Scored<f64, K>> {
        // per-thread scratch reused across calls: terms are overwritten by
        // the tokenizer, postings drained per term, docs and rejected
        // drained/cleared per call
        #[derive(Default)]
        struct Bufs {
            terms: Vec<u8>,
            key: Vec<u8>,
            postings: Vec<(Vec<u8>, i64)>,
            // encoded doc key -> (accumulated score, cached doc length)
            docs: FxHashMap<Vec<u8>, (f64, f64)>,
            // encoded doc keys that failed `pred`, tested once per call
            rejected: FxHashSet<Vec<u8>>,
        }
        thread_local! {
            static BUFS: RefCell<Bufs> = RefCell::new(Bufs::default());
        }

        let (n, total_len) = self.stats();
        if n <= 0 {
            return Vec::new();
        }
        let avgdl = total_len as f64 / n as f64;

        BUFS.with_borrow_mut(|bufs| {
            (self.tok)(query, &mut bufs.terms);
            bufs.rejected.clear();

            for (i, term) in bufs.terms.split(|&b| b == 0).enumerate() {
                // count duplicate query terms once: queries are short, so a
                // rescan of prior terms beats sorting or hashing
                if term.is_empty() || bufs.terms.split(|&b| b == 0).take(i).any(|p| p == term) {
                    continue;
                }
                bufs.key.clear();
                bufs.key.push(POSTING);
                postcard::to_io(term, &mut bufs.key).expect("postcard encode of bm25 term failed");
                let plen = bufs.key.len();
                let t = if cfg!(debug_assertions) {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
                bufs.postings
                    .extend(self.tx.prefix(&self.ks, &bufs.key[..]).map(|kv| {
                        let (key, val) = kv.into_inner().expect("bm25 postings scan failed");
                        (
                            key[plen..].to_vec(),
                            i64::from_be_bytes(
                                *val.as_array::<8>()
                                    .expect("corrupt bm25 term frequency: not 8 bytes"),
                            ),
                        )
                    }));
                if bufs.postings.is_empty() {
                    continue;
                }
                let df = bufs.postings.len() as f64;
                let idf = ((n as f64 - df + 0.5) / (df + 0.5) + 1.0).ln();
                for (kenc, tf) in bufs.postings.drain(..) {
                    if bufs.rejected.contains(&kenc) {
                        continue;
                    }
                    // the posting key's allocation moves into the map, which
                    // doubles as the doc-length cache across terms
                    let (score, dl) = match bufs.docs.entry(kenc) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => {
                            // filter at first sight of the doc, before
                            // limit-truncation
                            let key = postcard::from_bytes::<K>(e.key())
                                .expect("corrupt bm25 posting key: postcard decode failed");
                            if !pred(&key) {
                                bufs.rejected.insert(e.into_key());
                                continue;
                            }
                            bufs.key.clear();
                            bufs.key.push(DOCLEN);
                            bufs.key.extend_from_slice(e.key());
                            let dl = self.doc_len(&bufs.key);
                            e.insert((0.0, dl))
                        }
                    };
                    let tf = tf as f64;
                    let norm = self.k1 * (1.0 - self.b + self.b * *dl / avgdl);
                    *score += idf * tf * (self.k1 + 1.0) / (tf + norm);
                }
                if let Some(t) = t {
                    eprintln!(
                        "[perf] bm25 term={:?} df={df} elapsed={}us",
                        String::from_utf8_lossy(term),
                        t.elapsed().as_micros(),
                    );
                }
            }

            let mut hits: Vec<Scored<f64, K>> = bufs
                .docs
                .drain()
                .map(|(kenc, (score, _))| {
                    Scored::new(
                        score,
                        postcard::from_bytes(&kenc)
                            .expect("corrupt bm25 posting key: postcard decode failed"),
                    )
                })
                .collect();
            hits.sort_by(|a, b| b.score.total_cmp(&a.score));
            hits.truncate(limit);
            hits
        })
    }
}
