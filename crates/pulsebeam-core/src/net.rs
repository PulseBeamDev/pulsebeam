/// Effective response URI, carried in HTTP response extensions rather than headers.
#[derive(Clone)]
pub struct EffectiveUri(pub String);

pub type HttpRequest = http::Request<Vec<u8>>;
pub type HttpResponse = Result<http::Response<Vec<u8>>, HttpError>;
pub type HttpError = Box<dyn std::error::Error + Send + Sync>;
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type HttpResult<'a> = BoxFuture<'a, HttpResponse>;

pub trait AsyncHttpClient: Send + Sync {
    fn execute(&self, req: HttpRequest) -> HttpResult<'_>;
}

#[cfg(feature = "reqwest")]
impl AsyncHttpClient for reqwest::Client {
    fn execute(&self, req: HttpRequest) -> HttpResult<'_> {
        let client = self.clone();
        Box::pin(async move {
            let reqwest_req = req.try_into().map_err(|e| Box::new(e) as HttpError)?;

            let res = client
                .execute(reqwest_req)
                .await
                .map_err(|e| Box::new(e) as HttpError)?;

            let status = res.status();
            let effective_uri = EffectiveUri(res.url().to_string());
            let headers = res.headers().clone();
            let body_bytes = res.bytes().await.map_err(|e| Box::new(e) as HttpError)?;

            let mut builder = http::Response::builder()
                .status(status)
                .extension(effective_uri);

            if let Some(h) = builder.headers_mut() {
                *h = headers;
            }

            builder
                .body(body_bytes.to_vec())
                .map_err(|e| Box::new(e) as HttpError)
        })
    }
}
