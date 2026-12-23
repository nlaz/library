//! The reader's side: take documents from the local library, exactly as
//! it already indexed them, and bring a bog up to date with them.
//!
//! Local-first means the library is the truth and the bog a copy of part
//! of it. Nothing here re-reads a scan or re-embeds a passage: the text and
//! vectors come out of the local store, where ingest put them. A document
//! is uploaded only when its version — a hash of the model and every
//! passage — differs from the bog's, so a sync of an unchanged shelf moves
//! no passages at all. And nothing is ever unshared because it went missing
//! locally: a disappearance is not a deletion, here as in the library.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use library_core::embed::{STAMP_KEY, model_stamp};
use library_core::meta::Ctx;
use library_core::records::is_reserved;
use library_core::{ChunkKey, Library};

use crate::quantize;
use crate::wire::{DocList, DocUpload, ModelInfo, Passage, Stored, version};

/// A bog, reached over HTTP.
pub struct Remote {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl Remote {
    /// `base` is the bog's URL (`https://name-xxxx.bog.run`). `key` is a bog
    /// key from `flop bog keys create`: needed for writes, and for reads
    /// from a private bog.
    pub fn new(base: &str, key: Option<String>) -> Remote {
        let base = base.trim_end_matches('/').to_string();
        let mut config = ureq::Agent::config_builder().http_status_as_error(false);
        if is_loopback(&base) {
            // a bog run on this machine: never route it through a proxy
            config = config.proxy(None);
        }
        Remote {
            base,
            key,
            agent: config.build().new_agent(),
        }
    }

    fn auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.key {
            Some(k) => req.header("Authorization", &format!("Bearer {k}")),
            None => req,
        }
    }

    fn read<T: serde::de::DeserializeOwned>(
        &self,
        what: &str,
        resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<T> {
        let mut resp = resp.with_context(|| format!("{what}: could not reach {}", self.base))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let msg = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or(body);
            bail!("{what}: the bog answered {status}: {msg}");
        }
        resp.body_mut()
            .read_json()
            .with_context(|| format!("{what}: unreadable answer"))
    }

    pub fn model(&self) -> Result<ModelInfo> {
        let req = self.auth(self.agent.get(format!("{}/model", self.base)));
        self.read("model", req.call())
    }

    pub fn docs(&self) -> Result<DocList> {
        let req = self.auth(self.agent.get(format!("{}/docs", self.base)));
        self.read("list", req.call())
    }

    pub fn put(&self, id: &str, up: &DocUpload) -> Result<Stored> {
        let url = format!("{}/docs/{}", self.base, encode_segment(id));
        let req = self.auth(self.agent.put(url));
        self.read(&format!("share {id}"), req.send_json(up))
    }

    /// Stop sharing `id`. `false` if the bog never had it.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let url = format!("{}/docs/{}", self.base, encode_segment(id));
        let req = self.auth(self.agent.delete(url));
        let mut resp = req
            .call()
            .with_context(|| format!("unshare {id}: could not reach {}", self.base))?;
        match resp.status().as_u16() {
            200..=299 => Ok(true),
            404 => Ok(false),
            s => bail!(
                "unshare {id}: the bog answered {s}: {}",
                resp.body_mut().read_to_string().unwrap_or_default()
            ),
        }
    }
}

fn is_loopback(base: &str) -> bool {
    let rest = base.split_once("://").map_or(base, |(_, r)| r);
    let host = rest.split(['/', ':']).next().unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1")
        || rest.starts_with("[::1]")
        || host.ends_with(".localhost")
}

/// Percent-encode a document id for one URL path segment.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Document `doc` as the local library holds it, ready to upload: every
/// chunk's text and its stored vector, quantized. `None` if the library
/// has no chunks for it.
pub fn local_upload(lib: &Library, ctx: &Ctx, doc: &str) -> Result<Option<DocUpload>> {
    if is_reserved(doc) {
        bail!("{doc:?} is a private note, not a document: notes are never shared");
    }
    let keys: Vec<ChunkKey> = lib.rtx(|(_, (manifest, _))| manifest.search(&doc.to_string()));
    if keys.is_empty() {
        return Ok(None);
    }
    let mut passages: Vec<Passage> = keys
        .iter()
        .filter_map(|k| lib.get(k))
        .map(|rec| Passage {
            page: rec.key.page,
            idx: rec.key.idx,
            text: rec.text(),
            vec: quantize(&rec.emb),
        })
        .filter(|p| !p.text.trim().is_empty())
        .collect();
    passages.sort_by_key(|p| (p.page, p.idx));
    let title = ctx
        .titles()
        .get(doc)
        .cloned()
        .unwrap_or_else(|| doc.to_string());
    Ok(Some(DocUpload {
        title,
        model: model_stamp(),
        passages,
    }))
}

/// What a sync did, or would do, to each document asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Uploaded: new to the bog, or changed since it was last shared.
    Shared(Stored),
    /// The bog already holds exactly this version.
    InSync,
    /// Would be uploaded (a dry run).
    WouldShare { passages: usize },
    /// The local library has no such document.
    NotInLibrary,
}

/// Refuse to sync unless the local store and the bog both use this
/// build's model: vectors from another model would land in the bog's
/// index as noise.
pub fn check_models(remote: &Remote, ctx: &Ctx) -> Result<()> {
    let ours = model_stamp();
    match ctx.setting(STAMP_KEY) {
        Some(s) if s == ours => {}
        _ => bail!(
            "the local library has not been re-embedded with {ours} yet: \
             open The Library once (it re-embeds on launch), then share"
        ),
    }
    let theirs = remote.model()?.model;
    if theirs != ours {
        bail!(
            "the bog searches with {theirs}, this library embeds with {ours}: deploy a bog built from the same version"
        );
    }
    Ok(())
}

/// Bring the bog up to date with `docs` from the local library.
pub fn sync(
    remote: &Remote,
    lib: &Library,
    ctx: &Ctx,
    docs: &[String],
    dry_run: bool,
) -> Result<BTreeMap<String, Outcome>> {
    check_models(remote, ctx)?;
    let shared: BTreeMap<String, String> = remote
        .docs()?
        .docs
        .into_iter()
        .map(|d| (d.id, d.version))
        .collect();
    let mut out = BTreeMap::new();
    for doc in docs {
        let outcome = match local_upload(lib, ctx, doc)? {
            None => Outcome::NotInLibrary,
            Some(up) => {
                let v = version(&up.model, &up.passages);
                if shared.get(doc) == Some(&v) {
                    Outcome::InSync
                } else if dry_run {
                    Outcome::WouldShare {
                        passages: up.passages.len(),
                    }
                } else {
                    Outcome::Shared(remote.put(doc, &up)?)
                }
            }
        };
        out.insert(doc.clone(), outcome);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_recognised() {
        assert!(is_loopback("http://127.0.0.1:7877"));
        assert!(is_loopback("http://localhost:7877/"));
        assert!(is_loopback("http://[::1]:7877"));
        assert!(!is_loopback("https://shelf-abcd.bog.run"));
        assert!(!is_loopback("https://localhost.evil.example"));
        assert!(!is_loopback("http://[2001:db8::1]:7877"));
    }

    #[test]
    fn ids_are_encoded_for_one_path_segment() {
        assert_eq!(encode_segment("field-guide_1.v2"), "field-guide_1.v2");
        assert_eq!(encode_segment("a b/c?"), "a%20b%2Fc%3F");
        assert_eq!(encode_segment("café"), "caf%C3%A9");
    }
}
