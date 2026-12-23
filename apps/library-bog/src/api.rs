//! The HTTP API, and the page in front of it.
//!
//! | route                | who        | does                                      |
//! | -------------------- | ---------- | ----------------------------------------- |
//! | `GET /`              | anyone in  | a search page for the shared shelf        |
//! | `GET /search?q=&k=`  | anyone in  | hybrid search ([`crate::search`])         |
//! | `GET /docs`          | anyone in  | every shared document and its version     |
//! | `GET /docs/{id}`     | anyone in  | one document's passages (text, no vectors)|
//! | `GET /model`         | anyone in  | the model the bog searches with           |
//! | `PUT /docs/{id}`     | key holder | share or update a document                |
//! | `DELETE /docs/{id}`  | key holder | stop sharing a document                   |
//! | `GET /healthz`       | the router | every table still decodes                 |
//!
//! "Anyone in" is whoever the bog lets in: on a private bog (flop's
//! default) every request needs a bog key; on a public one, anyone with
//! the URL may read. Writes always need a key. Flower's router checks the
//! key, strips it, and tells the bog with `X-Bog-Auth: key`; the bog only
//! ever sees requests through the router, so that header can be trusted.
//! Run locally with `LIBRARY_BOG_DEV_WRITES=1` to accept writes without
//! it.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bogkit::Db;
use serde::{Deserialize, Serialize};

use crate::schema::{self, Shelf};
use crate::wire::{DocList, DocUpload, ModelInfo, Results, Stored};

/// What every handler shares.
pub struct App {
    pub db: Db<Shelf>,
    /// [`library_core::embed::model_stamp`] of this build.
    pub model: String,
    /// Accept writes without the router's key header (local runs only).
    pub dev_writes: bool,
}

pub type Shared = Arc<App>;

/// An upload is a whole document, vectors included: an 800-page scan is a
/// few thousand passages and well under this.
const MAX_BODY: usize = 64 << 20;

pub fn router(app: Shared) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/healthz", get(healthz))
        .route("/model", get(model))
        .route("/search", get(search))
        .route("/docs", get(list))
        .route("/docs/{id}", get(get_doc).put(put_doc).delete(delete_doc))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(app)
}

/// An error as the API answers it: a status and `{"error": "..."}`.
#[derive(Debug)]
pub struct Problem(pub StatusCode, pub String);

impl From<bogkit::Error> for Problem {
    fn from(e: bogkit::Error) -> Self {
        Problem(StatusCode::SERVICE_UNAVAILABLE, e.to_string())
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

/// bogkit blocks on disk, so its calls run off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Problem> + Send + 'static,
) -> Result<T, Problem> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Problem(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

fn may_write(app: &App, headers: &HeaderMap) -> Result<(), Problem> {
    let keyed = headers
        .get("x-bog-auth")
        .is_some_and(|v| v.as_bytes() == b"key");
    if keyed || app.dev_writes {
        Ok(())
    } else {
        Err(Problem(
            StatusCode::FORBIDDEN,
            "sharing needs a bog key: send `Authorization: Bearer <key>` \
             (make one with `flop bog keys create`)"
                .into(),
        ))
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

async fn page() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Html(include_str!("../static/index.html")),
    )
}

async fn healthz(State(app): State<Shared>) -> Result<&'static str, Problem> {
    blocking(move || Ok(app.db.read(schema::check)?)).await?;
    Ok("ok")
}

async fn model(State(app): State<Shared>) -> Json<ModelInfo> {
    Json(ModelInfo {
        model: app.model.clone(),
        dim: crate::DIM,
    })
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
    k: Option<usize>,
}

async fn search(
    State(app): State<Shared>,
    Query(p): Query<SearchParams>,
) -> Result<Json<Results>, Problem> {
    // the one embedding the bog makes: a query is a few words, and the
    // compiled model embeds it in about a microsecond
    let qemb = library_core::embed::embed(&p.q);
    let k = p.k.unwrap_or(10);
    let results =
        blocking(move || Ok(app.db.read(|r| crate::search::search(r, &p.q, &qemb, k))?)).await?;
    Ok(Json(results))
}

async fn list(State(app): State<Shared>) -> Result<Json<DocList>, Problem> {
    Ok(Json(
        blocking(move || Ok(app.db.read(schema::list_docs)?)).await?,
    ))
}

/// `GET /docs/{id}`: a shared document's passages, without vectors.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct DocText {
    pub id: String,
    pub title: String,
    pub version: String,
    pub passages: Vec<PassageText>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct PassageText {
    pub page: u32,
    pub idx: u32,
    pub text: String,
}

async fn get_doc(
    State(app): State<Shared>,
    Path(id): Path<String>,
) -> Result<Json<DocText>, Problem> {
    let found = blocking(move || {
        Ok(app.db.read(|r| -> bogkit::Result<Option<DocText>> {
            let Some(d) = r.docs.get(&id)? else {
                return Ok(None);
            };
            let mut passages = Vec::with_capacity(d.keys.len());
            for (page, idx) in &d.keys {
                if let Some(p) = r.passages.get(&(id.clone(), *page, *idx))? {
                    passages.push(PassageText {
                        page: *page,
                        idx: *idx,
                        text: p.text,
                    });
                }
            }
            Ok(Some(DocText {
                id,
                title: d.title,
                version: d.version,
                passages,
            }))
        })?)
    })
    .await?;
    found
        .map(Json)
        .ok_or_else(|| Problem(StatusCode::NOT_FOUND, "no such shared document".into()))
}

async fn put_doc(
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(up): Json<DocUpload>,
) -> Result<Json<Stored>, Problem> {
    may_write(&app, &headers)?;
    if id.trim().is_empty() || id.starts_with('~') {
        // `~` ids are the library's private note cards: never shared
        return Err(Problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{id:?} is not a shareable document id"),
        ));
    }
    if let Some(why) = up.problem(&app.model) {
        let status = if up.model == app.model {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::CONFLICT
        };
        return Err(Problem(status, why));
    }
    let stored = blocking(move || Ok(schema::put_doc(&app.db, &id, &up, unix_now())?)).await?;
    Ok(Json(stored))
}

async fn delete_doc(
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    may_write(&app, &headers)?;
    match blocking(move || Ok(schema::remove_doc(&app.db, &id)?)).await? {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(Problem(
            StatusCode::NOT_FOUND,
            "no such shared document".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quantize;
    use crate::wire::Passage;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use library_core::embed::{embed, model_stamp};
    use tower::ServiceExt;

    fn app(dev_writes: bool) -> Router {
        router(Arc::new(App {
            db: Shelf::memory().build().expect("db"),
            model: model_stamp(),
            dev_writes,
        }))
    }

    fn upload(model: &str) -> DocUpload {
        let text = "the clipper ship carried tea from canton to london";
        DocUpload {
            title: "Clippers".into(),
            model: model.into(),
            passages: vec![Passage {
                page: 3,
                idx: 0,
                text: text.into(),
                vec: quantize(&embed(text)),
            }],
        }
    }

    async fn call(app: &Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = app.clone().oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = resp.into_body().collect().await.expect("body").to_bytes();
        let json = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, json)
    }

    fn put(id: &str, up: &DocUpload, keyed: bool) -> Request<Body> {
        let mut b = Request::put(format!("/docs/{id}")).header("content-type", "application/json");
        if keyed {
            b = b.header("x-bog-auth", "key");
        }
        b.body(Body::from(serde_json::to_vec(up).expect("json")))
            .expect("request")
    }

    fn get(uri: &str) -> Request<Body> {
        Request::get(uri).body(Body::empty()).expect("request")
    }

    #[tokio::test]
    async fn a_shared_document_can_be_found_read_and_unshared() {
        let app = app(false);
        let (s, model) = call(&app, get("/model")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(model["model"], model_stamp());

        let (s, stored) = call(&app, put("clippers", &upload(&model_stamp()), true)).await;
        assert_eq!(s, StatusCode::OK, "{stored}");
        assert_eq!(stored["passages"], 1);

        let (s, list) = call(&app, get("/docs")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(list["docs"][0]["id"], "clippers");
        assert_eq!(list["docs"][0]["version"], stored["version"]);

        // found by meaning, through the bog's own query embedding
        let (s, found) = call(&app, get("/search?q=sailing%20the%20tea%20trade")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(found["hits"][0]["doc"], "clippers");
        assert_eq!(found["hits"][0]["page"], 3);

        let (s, doc) = call(&app, get("/docs/clippers")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(doc["passages"][0]["text"], upload("").passages[0].text);
        assert!(doc["passages"][0].get("vec").is_none(), "vectors stay put");

        let del = Request::delete("/docs/clippers")
            .header("x-bog-auth", "key")
            .body(Body::empty())
            .expect("request");
        let (s, _) = call(&app, del).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (s, _) = call(&app, get("/docs/clippers")).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (_, found) = call(&app, get("/search?q=tea")).await;
        assert_eq!(found["hits"].as_array().map(Vec::len), Some(0));
        let (s, _) = call(&app, get("/healthz")).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn writes_need_a_key_and_the_same_model() {
        let app = app(false);
        let (s, e) = call(&app, put("clippers", &upload(&model_stamp()), false)).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(e["error"].as_str().unwrap_or("").contains("bog key"));

        let (s, e) = call(&app, put("clippers", &upload("some-other-model"), true)).await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert!(
            e["error"]
                .as_str()
                .unwrap_or("")
                .contains("some-other-model")
        );

        // note cards never leave the library (the id as a client sends it,
        // one encoded path segment)
        let (s, _) = call(&app, put("~cards%2F1", &upload(&model_stamp()), true)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

        let del = Request::delete("/docs/clippers")
            .body(Body::empty())
            .expect("request");
        let (s, _) = call(&app, del).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn local_dev_writes_skip_the_router_header() {
        let app = app(true);
        let (s, _) = call(&app, put("clippers", &upload(&model_stamp()), false)).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_page_is_served() {
        let (s, body) = call(&app(false), get("/")).await;
        assert_eq!(s, StatusCode::OK);
        assert!(body.as_str().unwrap_or("").contains("<form"));
    }
}
