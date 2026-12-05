//! The write port: `PUT /upload`, `PUT /mirror` and `PUT /media`, reached only through the connector.

use crate::error::{ApiError, read_body};
use crate::hash::BlobHash;
use crate::paid_write::{Mismatch, Opened};
use crate::state::SharedState;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::header;
use axum::response::Response;
use axum::routing::put;

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/upload", put(upload))
        .route("/mirror", put(crate::mirror::mirror))
        .route("/media", put(crate::media::media))
        .with_state(state)
}

async fn upload(State(state): State<SharedState>, request: Request) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let opened = Opened::open(&state, &parts.headers, "upload")?.with_claim(&parts.headers)?;

    let read_limit = usize::try_from(state.config.max_blob_bytes).unwrap_or(usize::MAX);
    let bytes = read_body(body, read_limit).await?;
    opened.match_hash(&BlobHash::of(&bytes), Mismatch::BadRequest)?;
    let content_type = crate::headers::declared_type(&parts.headers, header::CONTENT_TYPE.as_str());
    opened.accept(&state, bytes, content_type).await
}
