//! The HTTP side of IPP: requests are POSTed to `/ipp/print` (RFC 8010).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use tokio::net::TcpListener;

use crate::ipp;
use crate::jobs::Jobs;
use crate::operations::{self, Service, status};
use crate::printer::Printer;

const CONTENT_TYPE: &str = "application/ipp";

/// The largest request accepted, document included. It is held in memory.
const MAX_REQUEST_BYTES: usize = 100 * 1024 * 1024;

/// Serves IPP on every IPv4 interface until `stop` completes.
pub async fn serve(
    port: u16,
    printer: Printer,
    jobs: Arc<Jobs>,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on port {port}"))?;
    println!("IPP server listening on port {port}");
    let server = Server {
        printer,
        jobs,
        port,
    };
    axum::serve(listener, router(server))
        .with_graceful_shutdown(stop)
        .await?;
    Ok(())
}

struct Server {
    printer: Printer,
    jobs: Arc<Jobs>,
    port: u16,
}

fn router(server: Server) -> Router {
    Router::new()
        .route("/ipp/print", post(ipp_request))
        // A job's own address.
        .route("/ipp/print/{job}", post(ipp_request))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Arc::new(server))
}

async fn ipp_request(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let is_ipp = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(CONTENT_TYPE));
    if !is_ipp {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }

    // IPP reports its own errors inside a successful HTTP response.
    let response = match ipp::parse(&body) {
        Ok((request, document)) => {
            println!(
                "IPP operation {:#06x}, request {}",
                request.code, request.request_id
            );
            // Answer with the address the client used to reach us.
            let host = headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .map_or_else(|| format!("localhost:{}", server.port), str::to_string);
            let uri = format!("ipp://{host}/ipp/print");
            // Saving a document blocks on the disk.
            tokio::task::block_in_place(|| {
                let service = Service {
                    printer: &server.printer,
                    jobs: &server.jobs,
                    uri: &uri,
                };
                operations::handle(&request, document, service)
            })
        }
        Err(problem) => {
            eprintln!("bad IPP request: {problem:#}");
            // The request id is in bytes 4 to 7, if the request got that far.
            let request_id = body
                .get(4..8)
                .and_then(|bytes| bytes.try_into().ok())
                .map_or(0, i32::from_be_bytes);
            operations::error((2, 0), request_id, status::BAD_REQUEST, "malformed request")
        }
    };

    match ipp::encode(&response) {
        Ok(bytes) => ([(header::CONTENT_TYPE, CONTENT_TYPE)], bytes).into_response(),
        Err(problem) => {
            eprintln!("cannot encode IPP response: {problem:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
