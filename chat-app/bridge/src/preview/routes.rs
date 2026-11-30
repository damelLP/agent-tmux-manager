use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, Query, Request},
    http::{HeaderValue, Method, StatusCode as Status},
    response::{IntoResponse, Response},
    routing::get,
    Extension, Router,
};
use serde::{Deserialize, Serialize};
use tokio::time::{timeout_at, Instant};

use crate::http::{json_response, single_match};

use super::{
    service::{Failure, Previews, REQUEST},
    store::{Card, PostId, MAX_LINKS},
};

pub(crate) const PATH: &str = "/preview";
pub(crate) const IMAGE: &str = "/preview/image";
const MAX_BODY: usize = 8192;
const MAX_IDS: usize = 50;

type Feature = Option<Extension<Option<Arc<Previews>>>>;

pub(crate) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(PATH, get(handle).post(handle).delete(handle))
        .route(IMAGE, get(image))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Set {
    post: PostId,
    urls: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    posts: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    post: PostId,
    u: String,
}

#[derive(Serialize)]
struct Cards {
    cards: Vec<Card>,
}

#[derive(Serialize)]
struct Posts {
    posts: BTreeMap<PostId, Vec<Card>>,
}

fn error(status: Status, code: &str) -> Response {
    json_response(status, format!(r#"{{"error":"{code}"}}"#))
}

fn json(data: impl Serialize) -> Response {
    match serde_json::to_string(&data) {
        Ok(data) => json_response(Status::OK, data),
        Err(_) => error(Status::SERVICE_UNAVAILABLE, "store"),
    }
}

async fn image(feature: Feature) -> Response {
    error(
        Status::NOT_FOUND,
        if feature.is_none() {
            "disabled"
        } else {
            "unavailable"
        },
    )
}

async fn handle(feature: Feature, req: Request) -> Response {
    let previews = match feature {
        None => return error(Status::NOT_FOUND, "disabled"),
        Some(Extension(None)) => return error(Status::SERVICE_UNAVAILABLE, "store"),
        Some(Extension(Some(previews))) => previews,
    };
    let deadline = Instant::now() + REQUEST;
    match *req.method() {
        Method::POST => set(previews, req, deadline).await,
        Method::DELETE => {
            let Ok(Query(Remove { post, u })) = Query::try_from_uri(req.uri()) else {
                return error(Status::BAD_REQUEST, "input");
            };
            if !post.valid() || !previews.acceptable(&u) {
                return error(Status::BAD_REQUEST, "input");
            }
            match previews.remove(post, u, deadline).await {
                Ok(()) => Status::NO_CONTENT.into_response(),
                Err(_) => error(Status::SERVICE_UNAVAILABLE, "store"),
            }
        }
        _ => {
            let Ok(Query(Lookup { posts })) = Query::try_from_uri(req.uri()) else {
                return error(Status::BAD_REQUEST, "input");
            };
            let snapshot = previews.store.snapshot();
            let mut found = BTreeMap::new();
            for (n, id) in posts.split(',').filter(|_| !posts.is_empty()).enumerate() {
                let post = PostId(id.into());
                if n >= MAX_IDS || !post.valid() {
                    return error(Status::BAD_REQUEST, "input");
                }
                let cards = snapshot.cards(&post);
                if !cards.is_empty() {
                    found.insert(post, cards);
                }
            }
            json(Posts { posts: found })
        }
    }
}

async fn set(previews: Arc<Previews>, req: Request, deadline: Instant) -> Response {
    if !single_match(
        req.headers(),
        "content-type",
        &HeaderValue::from_static("application/json"),
    ) {
        return error(Status::UNSUPPORTED_MEDIA_TYPE, "type");
    }
    let bytes = match timeout_at(deadline, Bytes::from_request(req, &())).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) if e.status() == Status::PAYLOAD_TOO_LARGE => return error(e.status(), "size"),
        Ok(Err(_)) => return error(Status::BAD_REQUEST, "input"),
        Err(_) => return error(Status::REQUEST_TIMEOUT, "timeout"),
    };
    let Ok(Set { post, urls }) = serde_json::from_slice(&bytes) else {
        return error(Status::BAD_REQUEST, "input");
    };
    if !post.valid() || urls.len() > MAX_LINKS {
        return error(Status::BAD_REQUEST, "input");
    }
    match previews.set(post, urls, deadline).await {
        Ok(cards) => json(Cards { cards }),
        Err(Failure::Rate) => error(Status::TOO_MANY_REQUESTS, "rate"),
        Err(Failure::Store) => error(Status::SERVICE_UNAVAILABLE, "store"),
    }
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
