use std::{
   fmt::{
      Display,
      Formatter,
      Result as FmtResult,
      Write as _,
   },
   future::Future as _,
   io::{
      Error as IoError,
      ErrorKind,
      Read as _,
   },
   num::ParseIntError,
   pin::Pin,
   result::Result as StdResult,
   str::{
      self,
      FromStr,
   },
   string::FromUtf8Error,
   sync::Arc,
   task::{
      Context,
      Poll,
   },
   time::Duration,
};

use axum::http::{
   Error as BuildError,
   HeaderMap,
   Method,
   Uri,
   header,
   uri::{
      InvalidUri,
      PathAndQuery,
   },
};
use bytes::Bytes;
use flate2::read::GzDecoder;
use http_body_util::{
   BodyExt as _,
   Empty,
};
use hyper::{
   StatusCode,
   body::{
      Frame,
      {
         self as hyper_body,
      },
   },
   client::conn::http1,
};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
   client::legacy::{
      Client,
      Error as ClientError,
      connect::HttpConnector,
   },
   rt::{
      TokioExecutor,
      TokioIo,
   },
};
use rustls::pki_types::InvalidDnsNameError;
use serde::de::DeserializeOwned;
use tokio::{
   io::{
      AsyncReadExt as _,
      AsyncWriteExt as _,
   },
   net::TcpStream,
   time::{
      Instant,
      Sleep,
      sleep,
      timeout,
   },
};

use crate::error::Result;

type Connector = hyper_rustls::HttpsConnector<HttpConnector>;

const DEFAULT_BODY_LIMIT: usize = 32 * 1024 * 1024; // 32 MiB
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Every way the transport can fail before X answers, so the operator log
/// names the layer and the reader page stays a plain 500.
#[expect(
   clippy::module_name_repetitions,
   reason = "HttpError is clearer than Error beside the crate Error"
)]
#[derive(Debug, flub::Error)]
pub enum HttpError {
   #[error("request timed out")]
   Timeout,
   #[error("invalid URI: {0}")]
   InvalidUri(InvalidUri),
   #[error("URI has no host")]
   NoHost,
   #[error("build request: {0}")]
   BuildRequest(BuildError),
   #[error("request failed: {0}")]
   Request(ClientError),
   #[error("proxy connect: {0}")]
   ProxyConnect(IoError),
   #[error("proxy CONNECT write: {0}")]
   ProxyWrite(IoError),
   #[error("proxy CONNECT read: {0}")]
   ProxyRead(IoError),
   #[error("proxy closed during CONNECT")]
   ProxyClosed,
   #[error("proxy CONNECT response too large")]
   ProxyResponseTooLarge,
   #[error("proxy CONNECT response is not UTF-8")]
   ProxyResponseNotUtf8,
   #[error("proxy CONNECT rejected: {0}")]
   ProxyRejected(String),
   #[error("invalid server name: {0}")]
   InvalidServerName(InvalidDnsNameError),
   #[error("TLS handshake: {0}")]
   TlsHandshake(IoError),
   #[error("HTTP/1 handshake: {0}")]
   Handshake(hyper::Error),
   #[error("proxied request failed: {0}")]
   ProxiedRequest(hyper::Error),
   #[error("read body: {0}")]
   ReadBody(IoError),
   #[error("response body exceeded {0} bytes")]
   BodyTooLarge(usize),
   #[error("gzip decode: {0}")]
   GzipDecode(IoError),
   #[error("response is not UTF-8: {0}")]
   InvalidUtf8(FromUtf8Error),
}

/// An HTTP CONNECT proxy, parsed from `host:port` or Webshare's
/// `host:port:user:pass` list format.
#[derive(Clone)]
pub struct Proxy {
   host: String,
   port: u16,
   auth: Option<String>,
}

#[derive(Debug, flub::Error)]
pub enum ProxyParseError {
   #[error("expected host:port or host:port:user:pass, got {0} fields")]
   Fields(usize),
   #[error("invalid port: {0}")]
   Port(ParseIntError),
}

impl FromStr for Proxy {
   type Err = ProxyParseError;

   fn from_str(line: &str) -> StdResult<Self, Self::Err> {
      let fields = line.trim().split(':').collect::<Vec<_>>();
      let (host, port, auth) = match *fields {
         [host, port] => (host, port, None),
         [host, port, user, pass] => (host, port, Some(format!("{user}:{pass}"))),
         _ => return Err(ProxyParseError::Fields(fields.len())),
      };
      Ok(Self {
         host: host.to_owned(),
         port: port.parse().map_err(ProxyParseError::Port)?,
         auth: auth.map(|auth| data_encoding::BASE64.encode(auth.as_bytes())),
      })
   }
}

impl Display for Proxy {
   fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
      write!(f, "{}:{}", self.host, self.port)
   }
}

/// Lightweight HTTP client wrapping hyper-util's connection-pooling client.
///
/// When a proxy is configured, HTTPS requests are tunneled via HTTP CONNECT.
#[derive(Clone)]
#[expect(
   clippy::module_name_repetitions,
   reason = "HttpClient is clearer than Client"
)]
pub struct HttpClient {
   inner:           Client<Connector, Empty<Bytes>>,
   default_headers: HeaderMap,
   proxy:           Option<Proxy>,
   tls:             Arc<rustls::ClientConfig>,
}

/// Response wrapper providing convenience methods.
pub struct Response {
   status:  StatusCode,
   headers: HeaderMap,
   body:    hyper_body::Incoming,
}

/// Response body with both an overall deadline and an idle-chunk deadline.
pub struct TimedBody {
   inner:    hyper_body::Incoming,
   deadline: Pin<Box<Sleep>>,
   idle:     Pin<Box<Sleep>>,
   done:     bool,
}

impl TimedBody {
   fn new(inner: hyper_body::Incoming) -> Self {
      Self {
         inner,
         deadline: Box::pin(sleep(BODY_TIMEOUT)),
         idle: Box::pin(sleep(BODY_IDLE_TIMEOUT)),
         done: false,
      }
   }
}

impl hyper_body::Body for TimedBody {
   type Data = Bytes;
   type Error = IoError;

   fn poll_frame(
      mut self: Pin<&mut Self>,
      cx: &mut Context<'_>,
   ) -> Poll<Option<StdResult<Frame<Self::Data>, Self::Error>>> {
      if self.done {
         return Poll::Ready(None);
      }
      if self.deadline.as_mut().poll(cx).is_ready() {
         self.done = true;
         return Poll::Ready(Some(Err(IoError::new(
            ErrorKind::TimedOut,
            "response body deadline exceeded",
         ))));
      }
      if self.idle.as_mut().poll(cx).is_ready() {
         self.done = true;
         return Poll::Ready(Some(Err(IoError::new(
            ErrorKind::TimedOut,
            "response body stalled",
         ))));
      }

      match Pin::new(&mut self.inner).poll_frame(cx) {
         Poll::Ready(Some(Ok(frame))) => {
            self.idle.as_mut().reset(Instant::now() + BODY_IDLE_TIMEOUT);
            Poll::Ready(Some(Ok(frame)))
         },
         Poll::Ready(Some(Err(err))) => {
            self.done = true;
            Poll::Ready(Some(Err(IoError::other(err))))
         },
         Poll::Ready(None) => {
            self.done = true;
            Poll::Ready(None)
         },
         Poll::Pending => Poll::Pending,
      }
   }

   fn is_end_stream(&self) -> bool {
      self.done || self.inner.is_end_stream()
   }

   fn size_hint(&self) -> hyper_body::SizeHint {
      self.inner.size_hint()
   }
}

impl HttpClient {
   pub fn new(proxy_url: &str, proxy_auth: &str) -> Self {
      let roots = rustls_native_certs::load_native_certs()
         .certs
         .into_iter()
         .fold(rustls::RootCertStore::empty(), |mut store, cert| {
            let _ = store.add(cert);
            store
         });

      let tls = Arc::new(
         rustls::ClientConfig::builder()
            .with_root_certificates(roots.clone())
            .with_no_client_auth(),
      );

      let connector = HttpsConnectorBuilder::new()
         .with_tls_config(
            rustls::ClientConfig::builder()
               .with_root_certificates(roots)
               .with_no_client_auth(),
         )
         .https_or_http()
         .enable_http1()
         .build();

      let inner = Client::builder(TokioExecutor::new())
         .pool_idle_timeout(Duration::from_secs(90))
         .build(connector);

      let proxy = if proxy_url.is_empty() {
         None
      } else {
         Some(parse_proxy(proxy_url, proxy_auth))
      };

      Self {
         inner,
         default_headers: HeaderMap::new(),
         proxy,
         tls,
      }
   }

   /// Create a client with default headers applied to every request.
   pub fn with_default_headers(mut self, headers: HeaderMap) -> Self {
      self.default_headers = headers;
      self
   }

   /// Send a request with a given method and optional extra headers, through
   /// `proxy` when given and the client's own proxy otherwise.
   async fn send(
      &self,
      proxy: Option<&Proxy>,
      method: Method,
      uri: &str,
      extra_headers: &HeaderMap,
   ) -> Result<Response> {
      timeout(REQUEST_TIMEOUT, async {
         if let Some(proxy) = proxy.or(self.proxy.as_ref()) {
            self.send_via_proxy(proxy, method, uri, extra_headers).await
         } else {
            self.send_direct(method, uri, extra_headers).await
         }
      })
      .await
      .map_err(|_| HttpError::Timeout)?
   }

   /// Direct request through hyper's connection pool.
   async fn send_direct(
      &self,
      method: Method,
      uri: &str,
      extra_headers: &HeaderMap,
   ) -> Result<Response> {
      let parsed = uri.parse::<Uri>().map_err(HttpError::InvalidUri)?;

      let mut builder = hyper::Request::builder().method(method).uri(parsed);
      for (key, value) in &self.default_headers {
         builder = builder.header(key, value);
      }
      for (key, value) in extra_headers {
         builder = builder.header(key, value);
      }

      let request = builder
         .body(Empty::<Bytes>::new())
         .map_err(HttpError::BuildRequest)?;

      let resp = self
         .inner
         .request(request)
         .await
         .map_err(HttpError::Request)?;

      let (parts, body) = resp.into_parts();
      Ok(Response {
         status: parts.status,
         headers: parts.headers,
         body,
      })
   }

   /// Send request through HTTP CONNECT proxy tunnel.
   async fn send_via_proxy(
      &self,
      proxy: &Proxy,
      method: Method,
      uri: &str,
      extra_headers: &HeaderMap,
   ) -> Result<Response> {
      let parsed = uri.parse::<Uri>().map_err(HttpError::InvalidUri)?;

      let target_host = parsed.host().ok_or(HttpError::NoHost)?;
      let target_port = parsed.port_u16().unwrap_or_else(|| {
         if parsed.scheme_str() == Some("https") {
            443
         } else {
            80
         }
      });
      let is_https = parsed.scheme_str() == Some("https");

      let mut stream = TcpStream::connect((&*proxy.host, proxy.port))
         .await
         .map_err(HttpError::ProxyConnect)?;

      if is_https {
         let mut connect_req = format!(
            "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
         );
         if let Some(ref auth) = proxy.auth {
            let _ = write!(connect_req, "Proxy-Authorization: Basic {auth}\r\n");
         }
         connect_req.push_str("\r\n");

         stream
            .write_all(connect_req.as_bytes())
            .await
            .map_err(HttpError::ProxyWrite)?;

         let mut buf = vec![0_u8; 4096];
         let mut filled = 0;
         loop {
            let n = stream
               .read(&mut buf[filled..])
               .await
               .map_err(HttpError::ProxyRead)?;
            if n == 0 {
               return Err(HttpError::ProxyClosed.into());
            }
            filled += n;
            if filled >= 4 && buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
               break;
            }
            if filled >= buf.len() {
               return Err(HttpError::ProxyResponseTooLarge.into());
            }
         }

         let response_line =
            str::from_utf8(&buf[..filled]).map_err(|_| HttpError::ProxyResponseNotUtf8)?;
         if !response_line.starts_with("HTTP/1.1 200") && !response_line.starts_with("HTTP/1.0 200")
         {
            let first_line = response_line.lines().next().unwrap_or("(empty)");
            return Err(HttpError::ProxyRejected(first_line.to_owned()).into());
         }

         // TLS handshake over the tunnel
         let server_name = rustls::pki_types::ServerName::try_from(target_host.to_owned())
            .map_err(HttpError::InvalidServerName)?;

         let tls_connector = tokio_rustls::TlsConnector::from(Arc::clone(&self.tls));
         let tls_stream = tls_connector
            .connect(server_name, stream)
            .await
            .map_err(HttpError::TlsHandshake)?;

         // HTTP/1.1 over the TLS tunnel
         let (mut sender, conn) = http1::handshake(TokioIo::new(tls_stream))
            .await
            .map_err(HttpError::Handshake)?;

         tokio::spawn(async move {
            if let Err(err) = conn.await {
               tracing::debug!("proxy connection closed: {err}");
            }
         });

         let path_and_query = parsed.path_and_query().map_or("/", PathAndQuery::as_str);
         let mut builder = hyper::Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(header::HOST, target_host);

         for (key, value) in &self.default_headers {
            builder = builder.header(key, value);
         }
         for (key, value) in extra_headers {
            builder = builder.header(key, value);
         }

         let request = builder
            .body(Empty::<Bytes>::new())
            .map_err(HttpError::BuildRequest)?;

         let resp = sender
            .send_request(request)
            .await
            .map_err(HttpError::ProxiedRequest)?;

         let (parts, body) = resp.into_parts();
         Ok(Response {
            status: parts.status,
            headers: parts.headers,
            body,
         })
      } else {
         let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(HttpError::Handshake)?;

         tokio::spawn(async move {
            if let Err(err) = conn.await {
               tracing::debug!("proxy connection closed: {err}");
            }
         });

         let mut builder = hyper::Request::builder()
            .method(method)
            .uri(uri) // absolute URI for HTTP proxy
            .header(header::HOST, target_host);

         if let Some(ref auth) = proxy.auth {
            builder = builder.header("Proxy-Authorization", format!("Basic {auth}"));
         }
         for (key, value) in &self.default_headers {
            builder = builder.header(key, value);
         }
         for (key, value) in extra_headers {
            builder = builder.header(key, value);
         }

         let request = builder
            .body(Empty::<Bytes>::new())
            .map_err(HttpError::BuildRequest)?;

         let resp = sender
            .send_request(request)
            .await
            .map_err(HttpError::ProxiedRequest)?;

         let (parts, body) = resp.into_parts();
         Ok(Response {
            status: parts.status,
            headers: parts.headers,
            body,
         })
      }
   }

   /// Send a GET request.
   pub async fn get(&self, uri: &str) -> Result<Response> {
      self.send(None, Method::GET, uri, &HeaderMap::new()).await
   }

   /// Send a GET request with additional headers.
   pub async fn get_with_headers(&self, uri: &str, extra_headers: &HeaderMap) -> Result<Response> {
      self.send(None, Method::GET, uri, extra_headers).await
   }

   /// Send a GET request with additional headers through a chosen proxy.
   pub async fn get_via(
      &self,
      proxy: Option<&Proxy>,
      uri: &str,
      extra_headers: &HeaderMap,
   ) -> Result<Response> {
      self.send(proxy, Method::GET, uri, extra_headers).await
   }

   /// Send a bodyless POST request through a chosen proxy.
   pub async fn post_via(
      &self,
      proxy: Option<&Proxy>,
      uri: &str,
      extra_headers: &HeaderMap,
   ) -> Result<Response> {
      self.send(proxy, Method::POST, uri, extra_headers).await
   }

   /// Send a HEAD request.
   pub async fn head(&self, uri: &str) -> Result<Response> {
      self.send(None, Method::HEAD, uri, &HeaderMap::new()).await
   }
}

/// Parse proxy URL (e.g. `http://host:port`) and optional `user:pass` auth.
fn parse_proxy(url: &str, auth: &str) -> Proxy {
   let stripped = url
      .strip_prefix("https://")
      .or_else(|| url.strip_prefix("http://"))
      .unwrap_or(url);
   let (host, port) = if let Some((host_part, port_part)) = stripped.rsplit_once(':') {
      (host_part.to_owned(), port_part.parse().unwrap_or(8080))
   } else {
      (stripped.to_owned(), 8080)
   };
   let auth = if auth.is_empty() {
      None
   } else {
      Some(data_encoding::BASE64.encode(auth.as_bytes()))
   };
   Proxy { host, port, auth }
}

impl Response {
   pub const fn status(&self) -> StatusCode {
      self.status
   }

   pub const fn headers(&self) -> &HeaderMap {
      &self.headers
   }

   pub fn into_body(self) -> TimedBody {
      TimedBody::new(self.body)
   }

   /// Collect the response body as bytes, decompressing gzip if needed.
   pub async fn bytes(self) -> Result<Bytes> {
      self.bytes_limited(DEFAULT_BODY_LIMIT).await
   }

   /// Collect the response body as bytes, rejecting oversized bodies.
   pub async fn bytes_limited(self, max_bytes: usize) -> Result<Bytes> {
      let is_gzip = self
         .headers
         .get(header::CONTENT_ENCODING)
         .and_then(|val| val.to_str().ok())
         .is_some_and(|val| val.contains("gzip"));

      let mut body = TimedBody::new(self.body);
      let mut collected = Vec::new();
      while let Some(frame) = body.frame().await {
         let frame = frame.map_err(HttpError::ReadBody)?;
         let Ok(chunk) = frame.into_data() else {
            continue;
         };
         if collected.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HttpError::BodyTooLarge(max_bytes).into());
         }
         collected.extend_from_slice(&chunk);
      }

      if is_gzip {
         let gz = GzDecoder::new(&*collected);
         let mut decoded = Vec::new();
         let mut limited = gz.take(max_bytes.saturating_add(1) as u64);
         limited
            .read_to_end(&mut decoded)
            .map_err(HttpError::GzipDecode)?;
         if decoded.len() > max_bytes {
            return Err(HttpError::BodyTooLarge(max_bytes).into());
         }
         Ok(Bytes::from(decoded))
      } else {
         Ok(Bytes::from(collected))
      }
   }

   /// Collect the response body as a UTF-8 string.
   pub async fn text(self) -> Result<String> {
      let data = self.bytes().await?;
      Ok(String::from_utf8(data.to_vec()).map_err(HttpError::InvalidUtf8)?)
   }

   /// Deserialize the response body as JSON.
   pub async fn json<T>(self) -> Result<T>
   where
      T: DeserializeOwned,
   {
      let data = self.bytes().await?;
      serde_json::from_slice(&data).map_err(Into::into)
   }
}
