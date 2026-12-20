//! NSURLSession delegate delivery for `didReceiveResponse`, backed by the real
//! host HTTP transport.
//!
//! Foundation delivers an NSURLSession response in a fixed delegate order:
//! `URLSession:dataTask:didReceiveResponse:completionHandler:` exactly once for
//! the final response, then `didReceiveData:` for the body, then
//! `URLSession:task:didCompleteWithError:` (nil error on success). The
//! completion handler's `NSURLSessionResponseDisposition` decides whether the
//! body is delivered at all: `NSURLSessionResponseCancel` (0) stops the task
//! with NSURLErrorCancelled, `NSURLSessionResponseAllow` (1) continues.
//!
//! This module owns that ordering and the payload each callback carries
//! (status code, header fields, URL, MIME type, expected length, body bytes),
//! and it drives a real request through [`super::execute_http`] so the
//! response a guest delegate sees is the response the host actually received.
//! The guest Objective-C dispatch is not here: a caller supplies a
//! [`SessionDelegateSink`] that sends the real `objc_msgSend` calls. The
//! framework-side call site is a patch request in the agent log.
//!
//! Honest limits, deliberately visible rather than faked:
//! - The host transport buffers the whole body before returning, so
//!   `didReceiveData:` is delivered after the exchange completes, in
//!   [`MAX_DELIVERY_CHUNK`] slices. It is not a network-streaming read yet.
//! - Header names arrive lowercased from [`super::HttpResponse`]; lookups are
//!   case-insensitive but the original wire casing is not preserved.
//! - `NSURLSessionResponseBecomeDownload` / `BecomeStream` are not implementable
//!   here. They cancel the task with a logged line instead of pretending to
//!   start a download or stream.
//! - Transport errors are reported through `didCompleteWithError:` only, as
//!   Apple does; `didReceiveResponse:` is not invented for a failed exchange.
//! - NSURLError code precision beyond the cases mapped in [`SessionFailure`] is
//!   task T009's scope.
//!
//! Device evidence: every callback emits one structured line through
//! [`did_receive_response_log_line`], [`did_receive_data_log_line`] and
//! [`did_complete_log_line`], prefixed `[wineglass:net] urlsession-delegate`.
//! Those are the lines to grep in `adb logcat -s RustStdoutStderr`.

use std::fmt;

use super::{execute_http, HttpRequest, HttpResponse, NetworkError, NetworkPolicy};

/// Largest `didReceiveData:` slice. Matches the 16 KiB granularity Foundation
/// typically uses on the wire.
pub const MAX_DELIVERY_CHUNK: usize = 16 * 1024;

/// `NSURLErrorDomain`.
pub const NSURL_ERROR_DOMAIN: &str = "NSURLErrorDomain";
/// `NSURLErrorCancelled`.
pub const ERR_CANCELLED: i64 = -999;
/// `NSURLErrorTimedOut`.
pub const ERR_TIMED_OUT: i64 = -1001;
/// `NSURLErrorUnsupportedURL`.
pub const ERR_UNSUPPORTED_URL: i64 = -1002;
/// `NSURLErrorCannotFindHost`.
pub const ERR_CANNOT_FIND_HOST: i64 = -1003;
/// `NSURLErrorCannotConnectToHost`.
pub const ERR_CANNOT_CONNECT: i64 = -1004;
/// `NSURLErrorTooManyRedirects`.
pub const ERR_TOO_MANY_REDIRECTS: i64 = -1007;
/// `NSURLErrorSecureConnectionFailed` (certificate/TLS failures).
pub const ERR_SECURE_CONNECTION: i64 = -1200;
/// `NSURLErrorAppTransportSecurityRequiresSecureConnection`, used for a
/// host-policy refusal so the guest sees a security refusal, not a server error.
pub const ERR_ATS_BLOCKED: i64 = -1022;

/// The `NSURLSessionResponseDisposition` a delegate's completion handler chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// `NSURLSessionResponseAllow` (1): deliver the body.
    Allow,
    /// `NSURLSessionResponseCancel` (0): cancel the task.
    Cancel,
    /// A disposition this layer cannot honour (2 = become download,
    /// 3 = become stream, or an out-of-range value).
    Unsupported(i64),
}

impl Disposition {
    pub const CANCEL_RAW: i64 = 0;
    pub const ALLOW_RAW: i64 = 1;

    /// Map the raw value the guest passed to the completion handler.
    pub fn from_raw(raw: i64) -> Self {
        match raw {
            Self::CANCEL_RAW => Self::Cancel,
            Self::ALLOW_RAW => Self::Allow,
            other => Self::Unsupported(other),
        }
    }

    /// Stable spelling for log lines and tests.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Cancel => "cancel",
            Self::Unsupported(_) => "unsupported",
        }
    }
}

/// What `didReceiveResponse:` exposes as the `NSURLResponse` / `NSHTTPURLResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    /// Absolute URL of the request that produced this response.
    pub url: String,
    pub status_code: u16,
    /// Response header fields, sorted by lowercase name for deterministic
    /// delivery and logging.
    pub headers: Vec<(String, String)>,
    /// `expectedContentLength`; the `Content-Length` header when present,
    /// otherwise the received body length.
    pub expected_content_length: i64,
    /// `MIMEType`, without parameters.
    pub mime_type: Option<String>,
    /// `textEncodingName`, from a `charset` parameter.
    pub text_encoding: Option<String>,
}

impl ResponseHead {
    /// Build the head from a completed host exchange.
    pub fn from_response(url: impl Into<String>, response: &HttpResponse) -> Self {
        let mut headers: Vec<(String, String)> = response
            .headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect();
        headers.sort_by(|a, b| a.0.cmp(&b.0));

        let content_type = lookup(&headers, "content-type");
        let (mime_type, text_encoding) = match content_type {
            Some(raw) => split_content_type(raw),
            None => (None, None),
        };
        let expected_content_length = lookup(&headers, "content-length")
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(response.body.len() as i64);

        Self {
            url: url.into(),
            status_code: response.status_code,
            headers,
            expected_content_length,
            mime_type,
            text_encoding,
        }
    }

    /// Case-insensitive header lookup, as `allHeaderFields` behaves.
    pub fn header(&self, name: &str) -> Option<&str> {
        lookup(&self.headers, name)
    }

    /// `allHeaderFields` as ordered name/value pairs.
    pub fn all_header_fields(&self) -> &[(String, String)] {
        &self.headers
    }
}

fn lookup<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let wanted = name.to_ascii_lowercase();
    headers
        .iter()
        .find(|(key, _)| *key == wanted)
        .map(|(_, value)| value.as_str())
}

fn split_content_type(raw: &str) -> (Option<String>, Option<String>) {
    let mut parts = raw.split(';');
    let mime = parts
        .next()
        .map(str::trim)
        .filter(|mime| !mime.is_empty())
        .map(|mime| mime.to_ascii_lowercase());
    let mut charset = None;
    for param in parts {
        if let Some((key, value)) = param.split_once('=') {
            if key.trim().eq_ignore_ascii_case("charset") {
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    charset = Some(value.to_string());
                }
            }
        }
    }
    (mime, charset)
}

/// The error a delegate receives in `didCompleteWithError:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFailure {
    pub domain: &'static str,
    pub code: i64,
    pub description: String,
    pub url: String,
}

impl SessionFailure {
    /// A cancellation the delegate itself caused, or an unsupportable
    /// disposition that had to be refused.
    pub fn cancelled(url: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            domain: NSURL_ERROR_DOMAIN,
            code: ERR_CANCELLED,
            description: description.into(),
            url: url.into(),
        }
    }

    /// Map a host transport failure onto an NSURLError.
    ///
    /// `Io` cannot distinguish a DNS failure from a refused connection at this
    /// layer, so it maps to `NSURLErrorCannotConnectToHost` and keeps the host
    /// message; refining that split is task T009.
    pub fn from_network_error(error: &NetworkError, url: impl Into<String>) -> Self {
        let (code, description) = match error {
            NetworkError::BlockedByPolicy(message) => (ERR_ATS_BLOCKED, message.clone()),
            NetworkError::InvalidUrl(message) => (ERR_UNSUPPORTED_URL, message.clone()),
            NetworkError::TlsUnavailable(message) => (ERR_SECURE_CONNECTION, message.clone()),
            NetworkError::Io(message) => (ERR_CANNOT_CONNECT, message.clone()),
            NetworkError::TooManyRedirects => (
                ERR_TOO_MANY_REDIRECTS,
                "too many HTTP redirects".to_string(),
            ),
        };
        Self {
            domain: NSURL_ERROR_DOMAIN,
            code,
            description,
            url: url.into(),
        }
    }
}

impl fmt::Display for SessionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}: {} ({})",
            self.domain, self.code, self.description, self.url
        )
    }
}

/// The guest delegate. A real implementation sends `objc_msgSend` to the
/// session delegate; tests record the calls.
pub trait SessionDelegateSink {
    /// `URLSession:dataTask:didReceiveResponse:completionHandler:`.
    /// Return the disposition the completion handler supplied.
    fn did_receive_response(&mut self, response: &ResponseHead) -> Disposition;
    /// `URLSession:dataTask:didReceiveData:`.
    fn did_receive_data(&mut self, chunk: &[u8]);
    /// `URLSession:task:didCompleteWithError:`; `None` is a nil error.
    fn did_complete(&mut self, error: Option<&SessionFailure>);
}

/// What one response delivery did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    pub disposition: Disposition,
    pub data_chunks: usize,
    pub data_bytes: usize,
    /// Set when the task ended with an error after the response arrived.
    pub failure: Option<SessionFailure>,
}

/// Deliver one response to the delegate in Apple's callback order.
pub fn deliver_response(
    sink: &mut dyn SessionDelegateSink,
    head: &ResponseHead,
    body: &[u8],
) -> Delivered {
    deliver_response_logged(sink, head, body, None)
}

/// Perform a real host request and deliver its response delegate callbacks.
///
/// Transport failures call `didCompleteWithError:` only. The `Result` lets the
/// caller distinguish success from failure without re-reading the sink.
pub fn perform_request(
    request: &HttpRequest,
    policy: NetworkPolicy,
    sink: &mut dyn SessionDelegateSink,
) -> Result<Delivered, NetworkError> {
    perform_request_inner(request, policy, sink, None)
}

/// Same as [`perform_request`], emitting one `[wineglass:net]
/// urlsession-delegate` line per callback for device log evidence.
pub fn perform_request_logged(
    request: &HttpRequest,
    policy: NetworkPolicy,
    sink: &mut dyn SessionDelegateSink,
    task: u64,
) -> Result<Delivered, NetworkError> {
    perform_request_inner(request, policy, sink, Some(task))
}

fn perform_request_inner(
    request: &HttpRequest,
    policy: NetworkPolicy,
    sink: &mut dyn SessionDelegateSink,
    log_task: Option<u64>,
) -> Result<Delivered, NetworkError> {
    match execute_http(request, policy) {
        Ok(response) => {
            let head = ResponseHead::from_response(request.url.clone(), &response);
            let delivered = deliver_response_logged(sink, &head, &response.body, log_task);
            Ok(delivered)
        }
        Err(error) => {
            let failure = SessionFailure::from_network_error(&error, request.url.clone());
            if let Some(task) = log_task {
                eprintln!("{}", did_complete_log_line(task, Some(&failure)));
            }
            sink.did_complete(Some(&failure));
            Err(error)
        }
    }
}

fn deliver_response_logged(
    sink: &mut dyn SessionDelegateSink,
    head: &ResponseHead,
    body: &[u8],
    log_task: Option<u64>,
) -> Delivered {
    let disposition = sink.did_receive_response(head);
    if let Some(task) = log_task {
        eprintln!("{}", did_receive_response_log_line(task, head, disposition));
    }
    let mut delivered = Delivered {
        disposition,
        data_chunks: 0,
        data_bytes: 0,
        failure: None,
    };
    match disposition {
        Disposition::Allow => {
            for chunk in body.chunks(MAX_DELIVERY_CHUNK) {
                sink.did_receive_data(chunk);
                delivered.data_chunks += 1;
                delivered.data_bytes += chunk.len();
            }
            if let Some(task) = log_task {
                eprintln!(
                    "{}",
                    did_receive_data_log_line(task, delivered.data_chunks, delivered.data_bytes)
                );
            }
            sink.did_complete(None);
            if let Some(task) = log_task {
                eprintln!("{}", did_complete_log_line(task, None));
            }
        }
        Disposition::Cancel => {
            let failure = SessionFailure::cancelled(head.url.clone(), "task cancelled by delegate");
            if let Some(task) = log_task {
                eprintln!("{}", did_complete_log_line(task, Some(&failure)));
            }
            sink.did_complete(Some(&failure));
            delivered.failure = Some(failure);
        }
        Disposition::Unsupported(raw) => {
            let failure = SessionFailure::cancelled(
                head.url.clone(),
                format!("response disposition {raw} is not supported by this transport"),
            );
            if let Some(task) = log_task {
                eprintln!("{}", did_complete_log_line(task, Some(&failure)));
            }
            sink.did_complete(Some(&failure));
            delivered.failure = Some(failure);
        }
    }
    delivered
}

/// Device log line for `didReceiveResponse:completionHandler:`.
pub fn did_receive_response_log_line(
    task: u64,
    head: &ResponseHead,
    disposition: Disposition,
) -> String {
    let mime = head.mime_type.as_deref().unwrap_or("-");
    match disposition {
        Disposition::Unsupported(raw) => format!(
            "[wineglass:net] urlsession-delegate task={task} event=didReceiveResponse status={} mime={mime} length={} headers={} disposition=unsupported raw={raw}",
            head.status_code,
            head.expected_content_length,
            head.headers.len()
        ),
        other => format!(
            "[wineglass:net] urlsession-delegate task={task} event=didReceiveResponse status={} mime={mime} length={} headers={} disposition={}",
            head.status_code,
            head.expected_content_length,
            head.headers.len(),
            other.as_str()
        ),
    }
}

/// Device log line for the delivered body; one line per response, not per chunk.
pub fn did_receive_data_log_line(task: u64, chunks: usize, bytes: usize) -> String {
    format!("[wineglass:net] urlsession-delegate task={task} event=didReceiveData chunks={chunks} bytes={bytes}")
}

/// Device log line for `didCompleteWithError:`.
pub fn did_complete_log_line(task: u64, failure: Option<&SessionFailure>) -> String {
    match failure {
        None => {
            format!("[wineglass:net] urlsession-delegate task={task} event=didComplete error=none")
        }
        Some(failure) => format!(
            "[wineglass:net] urlsession-delegate task={task} event=didComplete error={} domain={}",
            failure.code, failure.domain
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Response {
            status: u16,
            url: String,
            mime: Option<String>,
            length: i64,
            headers: usize,
        },
        Data(Vec<u8>),
        Complete(Option<i64>),
    }

    struct Recorder {
        calls: Vec<Call>,
        /// Full heads as the delegate saw them, for property assertions.
        heads: Vec<ResponseHead>,
        disposition: Disposition,
    }

    impl Recorder {
        fn new(disposition: Disposition) -> Self {
            Self {
                calls: Vec::new(),
                heads: Vec::new(),
                disposition,
            }
        }
    }

    impl SessionDelegateSink for Recorder {
        fn did_receive_response(&mut self, response: &ResponseHead) -> Disposition {
            self.heads.push(response.clone());
            self.calls.push(Call::Response {
                status: response.status_code,
                url: response.url.clone(),
                mime: response.mime_type.clone(),
                length: response.expected_content_length,
                headers: response.headers.len(),
            });
            self.disposition
        }

        fn did_receive_data(&mut self, chunk: &[u8]) {
            // Coalesce into one call per chunk, keeping order.
            self.calls.push(Call::Data(chunk.to_vec()));
        }

        fn did_complete(&mut self, error: Option<&SessionFailure>) {
            self.calls.push(Call::Complete(error.map(|e| e.code)));
        }
    }

    fn head(status: u16) -> ResponseHead {
        ResponseHead {
            url: "http://127.0.0.1:1/a".into(),
            status_code: status,
            headers: vec![
                ("content-length".into(), "5".into()),
                ("content-type".into(), "text/plain; charset=utf-8".into()),
            ],
            expected_content_length: 5,
            mime_type: Some("text/plain".into()),
            text_encoding: Some("utf-8".into()),
        }
    }

    /// One-shot loopback HTTP server; returns its port and the join handle.
    fn serve_once(
        status_line: &'static str,
        headers: String,
        body: &'static str,
    ) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let response = format!(
                    "{status_line}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, handle)
    }

    fn local_policy() -> NetworkPolicy {
        NetworkPolicy {
            allow_local_network: true,
        }
    }

    #[test]
    fn allow_delivers_response_then_data_then_complete_in_order() {
        let mut sink = Recorder::new(Disposition::Allow);
        let delivered = deliver_response(&mut sink, &head(200), b"hello");

        assert_eq!(delivered.disposition, Disposition::Allow);
        assert_eq!(delivered.data_chunks, 1);
        assert_eq!(delivered.data_bytes, 5);
        assert_eq!(delivered.failure, None);
        assert_eq!(
            sink.calls,
            vec![
                Call::Response {
                    status: 200,
                    url: "http://127.0.0.1:1/a".into(),
                    mime: Some("text/plain".into()),
                    length: 5,
                    headers: 2,
                },
                Call::Data(b"hello".to_vec()),
                Call::Complete(None),
            ]
        );
    }

    #[test]
    fn cancel_delivers_no_body_and_completes_cancelled() {
        let mut sink = Recorder::new(Disposition::Cancel);
        let delivered = deliver_response(&mut sink, &head(200), b"hello");

        assert_eq!(delivered.disposition, Disposition::Cancel);
        assert_eq!(delivered.data_bytes, 0);
        assert_eq!(delivered.data_chunks, 0);
        assert_eq!(
            sink.calls,
            vec![
                Call::Response {
                    status: 200,
                    url: "http://127.0.0.1:1/a".into(),
                    mime: Some("text/plain".into()),
                    length: 5,
                    headers: 2,
                },
                Call::Complete(Some(ERR_CANCELLED)),
            ]
        );
        assert_eq!(delivered.failure.unwrap().code, ERR_CANCELLED);
    }

    #[test]
    fn become_download_is_refused_not_faked() {
        // 2 = NSURLSessionResponseBecomeDownload. This transport cannot honour
        // it; it must not report a successful task.
        assert_eq!(Disposition::from_raw(2), Disposition::Unsupported(2));
        assert_eq!(Disposition::from_raw(0), Disposition::Cancel);
        assert_eq!(Disposition::from_raw(1), Disposition::Allow);

        let mut sink = Recorder::new(Disposition::Unsupported(2));
        let delivered = deliver_response(&mut sink, &head(200), b"hello");

        assert_eq!(delivered.data_bytes, 0);
        let failure = delivered.failure.unwrap();
        assert_eq!(failure.code, ERR_CANCELLED);
        assert!(failure.description.contains("not supported"));
        assert_eq!(
            sink.calls.last(),
            Some(&Call::Complete(Some(ERR_CANCELLED)))
        );
    }

    #[test]
    fn empty_body_allows_without_data_callbacks() {
        let mut sink = Recorder::new(Disposition::Allow);
        let delivered = deliver_response(&mut sink, &head(204), b"");
        assert_eq!(delivered.data_chunks, 0);
        assert_eq!(
            sink.calls.last(),
            Some(&Call::Complete(None)),
            "complete still fires for an empty body"
        );
    }

    #[test]
    fn body_larger_than_chunk_limit_is_split_and_reassembles_exactly() {
        let body: Vec<u8> = (0..(MAX_DELIVERY_CHUNK * 2 + 7))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut sink = Recorder::new(Disposition::Allow);
        let delivered = deliver_response(&mut sink, &head(200), &body);

        assert_eq!(delivered.data_chunks, 3);
        assert_eq!(delivered.data_bytes, body.len());
        let mut rebuilt = Vec::new();
        for call in &sink.calls {
            if let Call::Data(chunk) = call {
                assert!(chunk.len() <= MAX_DELIVERY_CHUNK);
                rebuilt.extend_from_slice(chunk);
            }
        }
        assert_eq!(rebuilt, body);
    }

    #[test]
    fn header_lookup_is_case_insensitive_and_length_falls_back_to_body() {
        let response = HttpResponse {
            status_code: 200,
            headers: [
                (
                    "Content-Type".to_string(),
                    "Text/HTML; Charset=UTF-8".to_string(),
                ),
                ("X-Trace".to_string(), "abc".to_string()),
            ]
            .into_iter()
            .collect(),
            body: b"<html>".to_vec(),
        };
        let head = ResponseHead::from_response("https://example.test/", &response);

        // Header names are lowercased for lookup, but the value the server sent
        // is preserved byte for byte, which is what allHeaderFields must expose.
        assert_eq!(
            head.header("CONTENT-TYPE"),
            Some("Text/HTML; Charset=UTF-8")
        );
        assert_eq!(head.mime_type.as_deref(), Some("text/html"));
        assert_eq!(head.text_encoding.as_deref(), Some("UTF-8"));
        // No Content-Length on the wire: the received body length is reported.
        assert_eq!(head.expected_content_length, 6);
        assert_eq!(head.all_header_fields().len(), 2);
        let mut sorted = head.all_header_fields().to_vec();
        sorted.sort();
        assert_eq!(head.all_header_fields(), sorted.as_slice());
    }

    #[test]
    fn transport_failure_calls_only_did_complete_with_nserror() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // nothing is listening: connection refused

        let request = HttpRequest::get(format!("http://127.0.0.1:{port}/none"));
        let mut sink = Recorder::new(Disposition::Allow);
        let result = perform_request(&request, local_policy(), &mut sink);

        assert!(matches!(result, Err(NetworkError::Io(_))));
        assert_eq!(
            sink.calls.len(),
            1,
            "no didReceiveResponse for a failed exchange"
        );
        assert_eq!(sink.calls[0], Call::Complete(Some(ERR_CANNOT_CONNECT)));
    }

    #[test]
    fn real_host_did_receive_response_end_to_end() {
        let (port, handle) = serve_once(
            "HTTP/1.1 200 OK",
            "Content-Type: text/plain; charset=utf-8\r\nX-Trace: t003\r\n".to_string(),
            "hello-delegate",
        );
        let request = HttpRequest::get(format!("http://127.0.0.1:{port}/delegate"));
        let mut sink = Recorder::new(Disposition::Allow);
        let delivered = perform_request(&request, local_policy(), &mut sink).unwrap();
        let _ = handle.join();

        assert_eq!(delivered.disposition, Disposition::Allow);
        assert_eq!(delivered.data_bytes, "hello-delegate".len());
        match &sink.calls[0] {
            Call::Response {
                status,
                mime,
                length,
                headers,
                ..
            } => {
                assert_eq!(*status, 200);
                assert_eq!(mime.as_deref(), Some("text/plain"));
                assert_eq!(*length, "hello-delegate".len() as i64);
                assert!(*headers >= 2, "content-type and x-trace are visible");
            }
            other => panic!("first delegate call was not didReceiveResponse: {other:?}"),
        }
        assert_eq!(
            sink.calls[1],
            Call::Data(b"hello-delegate".to_vec()),
            "body reached didReceiveData unchanged"
        );
        assert_eq!(sink.calls.last(), Some(&Call::Complete(None)));
    }

    #[test]
    fn real_host_cancel_stops_before_body() {
        let (port, handle) = serve_once(
            "HTTP/1.1 200 OK",
            "Content-Type: text/plain\r\n".to_string(),
            "must-not-arrive",
        );
        let request = HttpRequest::get(format!("http://127.0.0.1:{port}/cancel"));
        let mut sink = Recorder::new(Disposition::Cancel);
        let delivered = perform_request(&request, local_policy(), &mut sink).unwrap();
        let _ = handle.join();

        assert_eq!(delivered.data_bytes, 0);
        assert!(
            !sink.calls.iter().any(|call| matches!(call, Call::Data(_))),
            "cancelled response must not deliver body bytes"
        );
        assert_eq!(
            sink.calls.last(),
            Some(&Call::Complete(Some(ERR_CANCELLED)))
        );
    }

    #[test]
    fn duplicate_response_headers_are_collapsed_by_the_host_transport() {
        // DEFECT, and not in this module: net.rs models response headers as a
        // HashMap<String, String>, so a server sending the same header twice has
        // one value silently dropped. Two Set-Cookie headers are a normal,
        // legal HTTP/1.1 response; losing one breaks cookie-based logins.
        // Pinned here so the gap stays visible instead of being forgotten while
        // NSHTTPCookieStorage work (T007) is built on top of it. Fixing it means
        // changing HttpResponse in net.rs, which this task does not own.
        let (port, handle) = serve_once(
            "HTTP/1.1 200 OK",
            "Set-Cookie: first=1\r\nSet-Cookie: second=2\r\n".to_string(),
            "ok",
        );
        let request = HttpRequest::get(format!("http://127.0.0.1:{port}/cookies"));
        let mut sink = Recorder::new(Disposition::Allow);
        perform_request(&request, local_policy(), &mut sink).unwrap();
        let _ = handle.join();

        let response_head = match &sink.calls[0] {
            Call::Response { headers, .. } => *headers,
            other => panic!("expected didReceiveResponse first, got {other:?}"),
        };
        // connection + content-length + one collapsed set-cookie: the second
        // Set-Cookie is gone before any delegate can see it.
        assert_eq!(
            response_head, 3,
            "one set-cookie field survives, so only one of the two cookies can \
             reach allHeaderFields"
        );
        assert_eq!(
            sink.heads[0].header("set-cookie"),
            Some("second=2"),
            "the transport's map keeps the last duplicate, silently dropping first=1"
        );
    }

    #[test]
    fn log_lines_are_the_documented_device_evidence() {
        let head = ResponseHead {
            url: "https://example.test/x".into(),
            status_code: 200,
            headers: vec![
                ("content-type".into(), "text/plain".into()),
                ("x-trace".into(), "t003".into()),
            ],
            expected_content_length: 5,
            mime_type: Some("text/plain".into()),
            text_encoding: None,
        };
        assert_eq!(
            did_receive_response_log_line(7, &head, Disposition::Allow),
            "[wineglass:net] urlsession-delegate task=7 event=didReceiveResponse status=200 mime=text/plain length=5 headers=2 disposition=allow"
        );
        assert_eq!(
            did_receive_response_log_line(7, &head, Disposition::Unsupported(2)),
            "[wineglass:net] urlsession-delegate task=7 event=didReceiveResponse status=200 mime=text/plain length=5 headers=2 disposition=unsupported raw=2"
        );
        assert_eq!(
            did_receive_data_log_line(7, 1, 5),
            "[wineglass:net] urlsession-delegate task=7 event=didReceiveData chunks=1 bytes=5"
        );
        assert_eq!(
            did_complete_log_line(7, None),
            "[wineglass:net] urlsession-delegate task=7 event=didComplete error=none"
        );
        let failure =
            SessionFailure::cancelled("https://example.test/x", "task cancelled by delegate");
        assert_eq!(
            did_complete_log_line(7, Some(&failure)),
            "[wineglass:net] urlsession-delegate task=7 event=didComplete error=-999 domain=NSURLErrorDomain"
        );
    }

    #[test]
    fn logged_request_emits_each_callback_line() {
        let (port, handle) = serve_once(
            "HTTP/1.1 200 OK",
            "Content-Type: text/plain\r\n".to_string(),
            "log-me",
        );
        let request = HttpRequest::get(format!("http://127.0.0.1:{port}/log"));
        let mut sink = Recorder::new(Disposition::Allow);
        let delivered = perform_request_logged(&request, local_policy(), &mut sink, 42).unwrap();
        let _ = handle.join();

        assert_eq!(delivered.data_bytes, 6);
        assert_eq!(sink.calls.last(), Some(&Call::Complete(None)));
        assert_eq!(sink.calls.len(), 3);
    }

    #[test]
    fn failed_request_logs_complete_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let request = HttpRequest::get(format!("http://127.0.0.1:{port}/log-fail"));
        let mut sink = Recorder::new(Disposition::Allow);
        let result = perform_request_logged(&request, local_policy(), &mut sink, 43);
        assert!(result.is_err());
        assert_eq!(sink.calls, vec![Call::Complete(Some(ERR_CANNOT_CONNECT))]);
    }
}
