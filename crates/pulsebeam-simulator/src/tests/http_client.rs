use super::AsyncHttpClient;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::{
    client::legacy::{
        Client,
        connect::{Connected, Connection},
    },
    rt::{TokioExecutor, TokioIo},
};
use pulsebeam_core::net::{HttpRequest, HttpResult};
use pulsebeam_runtime::net::tcp::TcpStream;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub(super) async fn sim_placement(
    request: pulsebeam_agent_core::HttpRequest,
) -> Option<pulsebeam_agent_core::HttpResponse> {
    use pulsebeam_agent_core::{HttpMethod, HttpResponse};
    let method = match request.method {
        HttpMethod::Post => http::Method::POST,
        HttpMethod::Patch => http::Method::PATCH,
        HttpMethod::Delete => http::Method::DELETE,
    };
    let origin = request.uri.strip_prefix("https://")?;
    let mut builder = http::Request::builder()
        .method(method)
        .uri(format!("http://{origin}"));
    for header in request.headers {
        builder = builder.header(header.name, header.value);
    }
    let response = create_http_client()
        .execute(builder.body(request.body).ok()?)
        .await
        .ok()?;
    let (parts, body) = response.into_parts();
    Some(HttpResponse {
        effective_uri: None,
        status: parts.status.as_u16(),
        headers: parts
            .headers
            .iter()
            .filter_map(|(name, value)| {
                Some(pulsebeam_agent_core::HttpHeader {
                    name: name.as_str().into(),
                    value: value.to_str().ok()?.into(),
                })
            })
            .collect(),
        body,
    })
}

pub fn create_http_client() -> Box<dyn AsyncHttpClient> {
    Box::new(HttpClient(
        Client::builder(TokioExecutor::new()).build(Connector),
    ))
}

struct HttpClient(Client<Connector, Full<Bytes>>);

impl AsyncHttpClient for HttpClient {
    fn execute(&self, request: HttpRequest) -> HttpResult<'_> {
        Box::pin(async move {
            let response = self
                .0
                .request(request.map(|body| Full::new(Bytes::from(body))))
                .await?;
            let (parts, body) = response.into_parts();
            Ok(http::Response::from_parts(
                parts,
                body.collect().await?.to_bytes().to_vec(),
            ))
        })
    }
}

#[derive(Clone)]
struct Connector;

impl tower::Service<http::Uri> for Connector {
    type Response = TokioIo<Stream>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn call(&mut self, uri: http::Uri) -> Self::Future {
        Box::pin(async move {
            let addr = uri.authority().ok_or(io::ErrorKind::InvalidInput)?;
            Ok(TokioIo::new(Stream(
                TcpStream::connect(addr.as_str()).await?,
            )))
        })
    }
}

struct Stream(TcpStream);

impl Connection for Stream {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}
impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
