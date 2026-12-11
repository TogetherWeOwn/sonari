use worker::{AbortSignal, Request, Response, Result};

#[cfg(feature = "load-fixtures")]
pub(crate) mod fixtures;

#[cfg(not(feature = "load-fixtures"))]
pub(super) async fn send(request: Request, signal: &AbortSignal) -> Result<Response> {
    worker::Fetch::Request(request)
        .send_with_signal(signal)
        .await
}

#[cfg(feature = "load-fixtures")]
pub(super) async fn send(request: Request, _signal: &AbortSignal) -> Result<Response> {
    fixtures::respond(&request)
}
