//! The HTTP side of IPP: requests are POSTed to `/ipp/print` (RFC 8010).

use std::net::{Ipv4Addr, SocketAddr};

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use tokio::net::TcpListener;

use crate::ipp;
use crate::operations::{self, status};

const CONTENT_TYPE: &str = "application/ipp";

/// Serves IPP on every IPv4 interface until the process is stopped.
pub async fn serve(port: u16) -> Result<()> {
    let address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on port {port}"))?;
    println!("IPP server listening on port {port}");
    axum::serve(listener, router()).await?;
    Ok(())
}

fn router() -> Router {
    Router::new().route("/ipp/print", post(ipp_request))
}

async fn ipp_request(headers: HeaderMap, body: Bytes) -> Response {
    let is_ipp = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(CONTENT_TYPE));
    if !is_ipp {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }

    // IPP reports its own errors inside a successful HTTP response.
    let response = match ipp::parse(&body) {
        Ok((request, _document)) => {
            println!(
                "IPP operation {:#06x}, request {}",
                request.code, request.request_id
            );
            operations::handle(&request)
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
