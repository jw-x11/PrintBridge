//! The web upload page, for devices that cannot find the printer.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, FromRef, Multipart, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;

use crate::jobs::{self, CancelError, Jobs, ReleaseError, Scale, Ticket};
use crate::server::MAX_REQUEST_BYTES;

const PAGE: &str = include_str!("upload.html");

/// Longest file name kept, in characters.
const MAX_NAME: usize = 120;

#[derive(Clone)]
struct Web {
    jobs: Arc<Jobs>,
    /// Whether the printer can print on both sides.
    duplex: bool,
}

impl FromRef<Web> for Arc<Jobs> {
    fn from_ref(web: &Web) -> Self {
        web.jobs.clone()
    }
}

pub fn router(jobs: Arc<Jobs>, duplex: bool) -> Router {
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/jobs", get(list_jobs))
        .route("/jobs/{id}/release", post(release))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/mode/{mode}", post(set_mode))
        .route("/upload", post(upload))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn(refuse_other_sites))
        .with_state(Web { jobs, duplex })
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

#[derive(Serialize)]
struct Overview {
    manual_release: bool,
    /// Whether to offer two-sided printing.
    duplex: bool,
    jobs: Vec<JobSummary>,
}

/// The release setting, and the newest jobs first.
async fn list_jobs(State(Web { jobs, duplex }): State<Web>) -> Json<Overview> {
    let manual_release = jobs.manual_release();
    let summaries = jobs.list().into_iter().rev().map(|job| JobSummary {
        id: job.id,
        name: job.name,
        state: match job.state {
            jobs::State::Held => "receiving",
            jobs::State::AwaitingRelease => "pending",
            jobs::State::Pending => "waiting",
            jobs::State::Processing => "printing",
            jobs::State::Canceled => "canceled",
            jobs::State::Aborted => "failed",
            jobs::State::Completed => "done",
        },
    });
    Json(Overview {
        manual_release,
        duplex,
        jobs: summaries.collect(),
    })
}

type Refusal = (StatusCode, &'static str);

async fn release(State(jobs): State<Arc<Jobs>>, Path(id): Path<i32>) -> Result<(), Refusal> {
    jobs.release(id).map_err(|problem| match problem {
        ReleaseError::NoSuchJob => (StatusCode::NOT_FOUND, "No such job."),
        ReleaseError::NotHeld => (StatusCode::CONFLICT, "The job is not pending."),
    })
}

async fn cancel(State(jobs): State<Arc<Jobs>>, Path(id): Path<i32>) -> Result<(), Refusal> {
    jobs.cancel(id).map_err(|problem| match problem {
        CancelError::NoSuchJob => (StatusCode::NOT_FOUND, "No such job."),
        CancelError::Finished => (StatusCode::CONFLICT, "The job is already finished."),
    })
}

async fn set_mode(State(jobs): State<Arc<Jobs>>, Path(mode): Path<String>) -> Result<(), Refusal> {
    let manual = match mode.as_str() {
        "manual" => true,
        "auto" => false,
        _ => return Err((StatusCode::NOT_FOUND, "No such setting.")),
    };
    jobs.set_manual_release(manual).map_err(|problem| {
        tracing::error!("{problem:#}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the setting.",
        )
    })
}

/// Turns what was typed, such as `1-3, 5`, into the form `1-3,5`. Returns
/// `None` if it is not a list of pages and ascending ranges. Only digits,
/// commas and hyphens get through, as the result goes into a print setting.
fn page_list(typed: &str) -> Option<String> {
    let number = |text: &str| {
        let text = text.trim();
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        text.parse::<u32>().ok().filter(|page| digits && *page > 0)
    };
    let parts: Option<Vec<String>> = typed
        .split(',')
        .map(|part| match part.split_once('-') {
            Some((first, last)) => {
                let (first, last) = (number(first)?, number(last)?);
                (first <= last).then(|| format!("{first}-{last}"))
            }
            None => number(part).map(|page| page.to_string()),
        })
        .collect();
    parts.map(|parts| parts.join(","))
}

async fn upload(
    State(Web { jobs, duplex }): State<Web>,
    mut form: Multipart,
) -> Result<String, Refusal> {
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
            Some("sides") => {
                let sides = field.text().await.map_err(unreadable)?;
                ticket.sides = match sides.as_str() {
                    "one-sided" => None,
                    "two-sided-long-edge" | "two-sided-short-edge" if duplex => Some(sides),
                    _ => {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "That two-sided setting is not available.",
                        ));
                    }
                };
            }
            Some("scale") => {
                ticket.scale = match field.text().await.map_err(unreadable)?.as_str() {
                    "fit" => Scale::Fit,
                    "shrink" => Scale::Shrink,
                    "actual" => Scale::ActualSize,
                    _ => return Err((StatusCode::BAD_REQUEST, "Unknown scaling.")),
                };
            }
            Some("pages") => {
                let typed = field.text().await.map_err(unreadable)?;
                // Left empty, every page is printed.
                if !typed.trim().is_empty() {
                    ticket.pages = Some(
                        page_list(&typed)
                            .ok_or((StatusCode::BAD_REQUEST, "Pages must look like 1-3, 5."))?,
                    );
                }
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

    // A photo is a single page, and a range would leave nothing to print.
    if extension != "pdf" {
        ticket.pages = None;
    }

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
        let held = jobs
            .get(id)
            .is_some_and(|job| job.state == jobs::State::AwaitingRelease);
        Ok(if held {
            "Pending. Release it on the Jobs tab.".to_string()
        } else {
            "Sent to the printer.".to_string()
        })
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
        let response = router(jobs.clone(), false)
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

    async fn post_to(jobs: &Arc<Jobs>, path: &str, origin: &str) -> StatusCode {
        let request = Request::post(path)
            .header(header::HOST, "pc:8080")
            .header(header::ORIGIN, origin);
        let response = router(jobs.clone(), false).oneshot(request.body(Body::empty()).unwrap());
        response.await.unwrap().status()
    }

    #[tokio::test]
    async fn the_page_can_hold_release_and_cancel_jobs() {
        let dir = TempDir::new();
        let (jobs, _queue) = Jobs::new(Spool::open(&dir).unwrap(), Instant::now(), true);
        let here = "http://pc:8080";

        let elsewhere = "http://elsewhere.example";
        let refused = post_to(&jobs, "/mode/manual", elsewhere).await;
        assert_eq!(refused, StatusCode::FORBIDDEN);
        assert!(!jobs.manual_release());
        assert_eq!(post_to(&jobs, "/mode/manual", here).await, StatusCode::OK);
        assert!(jobs.manual_release());

        for _ in 0..2 {
            let id = jobs.create("a".into(), "b".into(), Ticket::default());
            jobs.add_document(id, b"%PDF-", "pdf").unwrap();
            jobs.submit(id);
        }
        for (path, expected) in [
            ("/jobs/1/release", StatusCode::OK),
            ("/jobs/1/release", StatusCode::CONFLICT),
            ("/jobs/2/cancel", StatusCode::OK),
            ("/jobs/2/cancel", StatusCode::CONFLICT),
            ("/jobs/9/release", StatusCode::NOT_FOUND),
            ("/mode/sometimes", StatusCode::NOT_FOUND),
        ] {
            assert_eq!(post_to(&jobs, path, here).await, expected, "{path}");
        }
        assert_eq!(jobs.get(1).unwrap().state, jobs::State::Pending);
        assert_eq!(jobs.get(2).unwrap().state, jobs::State::Canceled);
    }

    #[test]
    fn reads_page_lists() {
        assert_eq!(page_list("2").as_deref(), Some("2"));
        assert_eq!(page_list(" 1 - 3, 5 ").as_deref(), Some("1-3,5"));
        for bad in [
            "0", "3-1", "1-", "-2", "1,,2", "+1", "1-2-3", "all", "1,fit",
        ] {
            assert_eq!(page_list(bad), None, "accepted: {bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn print_options_go_on_the_job() {
        let fields = [
            ("scale", "actual"),
            ("pages", "2-4"),
            ("sides", "one-sided"),
        ];
        let (status, jobs) = upload_with(form(b"%PDF-", &fields), None).await;
        assert_eq!(status, StatusCode::OK);
        let ticket = &jobs.list()[0].ticket;
        assert_eq!(ticket.scale, Scale::ActualSize);
        assert_eq!(ticket.pages.as_deref(), Some("2-4"));
        assert_eq!(ticket.sides, None);

        // A photo has no page range.
        let photo = form(&[0xFF, 0xD8, 0xFF], &[("pages", "2")]);
        let (_, jobs) = upload_with(photo, None).await;
        assert_eq!(jobs.list()[0].ticket.pages, None);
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
            (
                form(b"%PDF-", &[("pages", "5-2")]),
                None,
                StatusCode::BAD_REQUEST,
            ),
            // This printer is set up as one-sided.
            (
                form(b"%PDF-", &[("sides", "two-sided-long-edge")]),
                None,
                StatusCode::BAD_REQUEST,
            ),
            (
                form(b"%PDF-", &[("scale", "200%")]),
                None,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let (status, jobs) = upload_with(body, origin).await;
            assert_eq!(status, expected);
            assert!(jobs.list().is_empty());
        }
    }
}
