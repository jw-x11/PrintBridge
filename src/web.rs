//! The web upload page, for devices that cannot find the printer.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Multipart, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;

use crate::jobs::{self, Jobs, Ticket};
use crate::server::MAX_REQUEST_BYTES;

const PAGE: &str = include_str!("upload.html");

/// Longest file name kept, in characters.
const MAX_NAME: usize = 120;

pub fn router(jobs: Arc<Jobs>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/jobs", get(list_jobs))
        .route("/upload", post(upload))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn(refuse_other_sites))
        .with_state(jobs)
}

/// Browsers say which site a request comes from. Without this check, any web
/// page a visitor opened could print on this printer.
async fn refuse_other_sites(request: Request, next: Next) -> Response {
    if from_another_site(request.headers()) {
        return (StatusCode::FORBIDDEN, "Request from another site refused.").into_response();
    }
    next.run(request).await
}

fn from_another_site(headers: &HeaderMap) -> bool {
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let Some(origin) = text(header::ORIGIN) else {
        return false;
    };
    let origin_host = origin.split_once("://").map(|(_, host)| host);
    origin_host.is_none() || origin_host != text(header::HOST)
}

#[derive(Serialize)]
struct JobSummary {
    id: i32,
    name: String,
    state: &'static str,
}

/// The newest jobs first.
async fn list_jobs(State(jobs): State<Arc<Jobs>>) -> Json<Vec<JobSummary>> {
    let summaries = jobs.list().into_iter().rev().map(|job| JobSummary {
        id: job.id,
        name: job.name,
        state: match job.state {
            jobs::State::Held => "receiving",
            jobs::State::Pending => "waiting",
            jobs::State::Processing => "printing",
            jobs::State::Canceled => "canceled",
            jobs::State::Aborted => "failed",
            jobs::State::Completed => "done",
        },
    });
    Json(summaries.collect())
}

type Refusal = (StatusCode, &'static str);

async fn upload(State(jobs): State<Arc<Jobs>>, mut form: Multipart) -> Result<String, Refusal> {
    let unreadable = |_| (StatusCode::BAD_REQUEST, "The upload could not be read.");
    let mut file = None;
    let mut ticket = Ticket::default();
    while let Some(field) = form.next_field().await.map_err(unreadable)? {
        match field.name() {
            Some("file") => {
                let name = field.file_name().unwrap_or("Untitled").to_string();
                file = Some((name, field.bytes().await.map_err(unreadable)?));
            }
            Some("copies") => {
                ticket.copies = field
                    .text()
                    .await
                    .map_err(unreadable)?
                    .parse()
                    .ok()
                    .filter(|copies| (1..=99).contains(copies))
                    .ok_or((StatusCode::BAD_REQUEST, "Copies must be from 1 to 99."))?;
            }
            // A checkbox is only sent when it is ticked.
            Some("monochrome") => ticket.color = Some(false),
            _ => {}
        }
    }

    let (name, data) = file
        .filter(|(_, data)| !data.is_empty())
        .ok_or((StatusCode::BAD_REQUEST, "Choose a file to print."))?;
    let extension = match jobs::sniff(&data) {
        Some((_, extension @ ("pdf" | "jpg" | "png"))) => extension,
        _ => {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Only PDF, JPEG and PNG files can be printed.",
            ));
        }
    };

    let name: String = name.chars().take(MAX_NAME).collect();
    // Saving the file blocks on the disk.
    tokio::task::block_in_place(|| {
        let id = jobs.create(name, "web upload".into(), ticket);
        jobs.add_document(id, &data, extension).map_err(|problem| {
            tracing::error!("cannot save upload: {problem:?}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save the file.",
            )
        })?;
        jobs.submit(id);
        Ok("Sent to the printer.".to_string())
    })
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use axum::body::Body;
    use tower::ServiceExt;

    use super::*;
    use crate::spool::Spool;
    use crate::spool::tests::TempDir;

    /// A multipart body holding one file and the other fields.
    fn form(file: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
        let mut body = b"--B\r\nContent-Disposition: form-data; name=\"file\"; \
                         filename=\"<b>.pdf\"\r\n\r\n"
            .to_vec();
        body.extend(file);
        for (name, value) in fields {
            body.extend(
                format!(
                    "\r\n--B\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}"
                )
                .bytes(),
            );
        }
        body.extend(b"\r\n--B--\r\n");
        body
    }

    async fn upload_with(body: Vec<u8>, origin: Option<&str>) -> (StatusCode, Arc<Jobs>) {
        let dir = TempDir::new();
        let (jobs, _queue) = Jobs::new(Spool::open(&dir).unwrap(), Instant::now(), true);
        let mut request = Request::post("/upload")
            .header(header::HOST, "pc:8080")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=B");
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        let response = router(jobs.clone())
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        (response.status(), jobs)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_upload_becomes_a_job() {
        let body = form(b"%PDF-1.7", &[("copies", "2"), ("monochrome", "on")]);
        let (status, jobs) = upload_with(body, Some("http://pc:8080")).await;
        assert_eq!(status, StatusCode::OK);
        let job = &jobs.list()[0];
        assert_eq!(job.name, "<b>.pdf");
        assert_eq!((job.ticket.copies, job.ticket.color), (2, Some(false)));
        assert_eq!(job.state, jobs::State::Pending);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bad_uploads_make_no_job() {
        for (body, origin, expected) in [
            (
                form(b"hello", &[]),
                None,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (form(b"", &[]), None, StatusCode::BAD_REQUEST),
            (
                form(b"%PDF-", &[("copies", "0")]),
                None,
                StatusCode::BAD_REQUEST,
            ),
            (
                form(b"%PDF-", &[]),
                Some("http://elsewhere.example"),
                StatusCode::FORBIDDEN,
            ),
            (form(b"%PDF-", &[]), Some("null"), StatusCode::FORBIDDEN),
        ] {
            let (status, jobs) = upload_with(body, origin).await;
            assert_eq!(status, expected);
            assert!(jobs.list().is_empty());
        }
    }
}
