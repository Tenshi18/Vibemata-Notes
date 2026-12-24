//! Single outbound gate (ADR-0004). Only expose feature operations, never a
//! general request client or a destination supplied by note/model content.
use std::collections::VecDeque;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use reqwest::{Certificate, Proxy, Url, blocking::Client, header, redirect};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::ai::{self, Feature, OcrImage, OcrResult, Provider, Settings};

const MAX_LIST: u64 = 2 * 1024 * 1024;
const MAX_OCR_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_ERROR_BODY: u64 = 16 * 1024;
const MODELS_TIMEOUT: Duration = Duration::from_secs(15);
const OCR_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub enabled: bool,
    pub private_only: bool,
    pub link_local: bool,
    pub proxy: String,
}

impl Default for Policy {
    fn default() -> Self {
        Self { enabled: false, private_only: true, link_local: false, proxy: String::new() }
    }
}

impl Policy {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if !self.proxy.is_empty() && !parse_url(&self.proxy).is_ok_and(|url| url.path() == "/") {
            return Err("Use an HTTP or HTTPS proxy origin without a path, credentials or query.");
        }
        Ok(())
    }
}

fn parse_url(input: &str) -> Result<Url, &'static str> {
    let invalid = "Enter an HTTP or HTTPS base URL without credentials, query or fragment.";
    if !input.contains("://") || input.contains('\\') || input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid);
    }
    let url = Url::parse(input).map_err(|_| invalid)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(invalid);
    }
    Ok(url)
}

fn pinned_ca(provider: &Provider) -> Result<Option<Certificate>, &'static str> {
    if provider.trusted_ca.is_empty() {
        return Ok(None);
    }
    let error = "Enter the base64 body of one CA certificate.";
    let der = data_encoding::BASE64.decode(provider.trusted_ca.as_bytes()).map_err(|_| error)?;
    Certificate::from_der(&der).map(Some).map_err(|_| error)
}

pub(crate) fn validate_provider(provider: &Provider) -> Result<Url, &'static str> {
    let url = parse_url(&provider.endpoint)?;
    if url.scheme() == "http" {
        if provider.approved_http.as_ref() != Some(&provider.endpoint) {
            return Err("Approve plain HTTP for this endpoint or use HTTPS.");
        }
        if !provider.trusted_ca.is_empty() {
            return Err("A trusted CA requires HTTPS.");
        }
    }
    pinned_ca(provider)?;
    Ok(url)
}

fn private(ip: IpAddr, link_local: bool) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || matches!(v4.octets(), [100, 64..=127, _, _])
                || (link_local && v4.is_link_local())
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || (link_local && v6.is_unicast_link_local()),
    }
}

// Private mode resolves before reqwest's own request timeout starts. Bound
// the wait even if the system resolver stalls on an unavailable tailnet.
fn resolve(target: &Url, active: Option<&AtomicBool>) -> Result<Vec<SocketAddr>, &'static str> {
    let failed = "Could not resolve the server address.";
    if target.domain().is_none() {
        return target.socket_addrs(|| None).map_err(|_| failed);
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let target = target.clone();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = send.send(target.socket_addrs(|| None));
        })
        .map_err(|_| failed)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if active.is_some_and(|flag| !flag.load(Ordering::Acquire)) {
            return Err("Recognition cancelled.");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Address lookup timed out.");
        }
        let wait = if active.is_some() { remaining.min(Duration::from_millis(50)) } else { remaining };
        match receive.recv_timeout(wait) {
            Ok(result) => return result.map_err(|_| failed),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(failed),
        }
    }
}

fn client(
    policy: &Policy,
    provider: &Provider,
    url: &Url,
    timeout: Duration,
    active: Option<&AtomicBool>,
) -> Result<Client, &'static str> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(6));
    let proxy = if !policy.proxy.is_empty() && !provider.bypass_proxy {
        policy.validate()?;
        let proxy = parse_url(&policy.proxy)?;
        if policy.private_only && url.domain().is_some() {
            return Err("Private mode requires an IP address for a proxied server. The proxy controls DNS.");
        }
        builder = builder.proxy(Proxy::all(proxy.as_str()).map_err(|_| "Invalid proxy.")?);
        Some(proxy)
    } else {
        None
    };
    if policy.private_only {
        for target in std::iter::once(url).chain(proxy.as_ref()) {
            let addresses = resolve(target, active)?;
            if addresses.is_empty() || !addresses.iter().all(|addr| private(addr.ip(), policy.link_local)) {
                return Err("Private network mode blocked a non-private address.");
            }
            // Pin the checked set for the lifetime of this request. Keep the
            // original hostname for the TLS identity check and Host header.
            if let Some(domain) = target.domain() {
                builder = builder.resolve_to_addrs(domain, &addresses);
            }
        }
    }
    if let Some(cert) = pinned_ca(provider)? {
        builder = builder.tls_built_in_root_certs(false).add_root_certificate(cert);
    }
    builder.build().map_err(|_| "Could not initialize the network client. Check the proxy and trusted CA.")
}

/// Session-only record. Byte counts cover payloads and exclude headers and TLS.
#[derive(Clone)]
pub struct Connection {
    pub time: SystemTime,
    pub feature: Feature,
    pub host: String,
    pub port: u16,
    pub sent: u64,
    pub received: u64,
    pub outcome: &'static str,
}

#[derive(Default)]
pub struct Gate {
    log: Mutex<VecDeque<Connection>>,
}

impl Gate {
    pub fn history(&self) -> Vec<Connection> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    fn record(&self, record: Connection) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.push_front(record);
        log.truncate(30);
    }

    /// Explicit user action only. The caller runs this on a worker thread.
    pub fn models(&self, settings: &Settings, feature: Feature, key: &str) -> Result<Vec<String>, &'static str> {
        let provider = settings.provider(feature)?;
        let mut url = validate_provider(provider)?;
        url.path_segments_mut().map_err(|_| "Invalid API base.")?.pop_if_empty().push("models");
        let mut record = Connection {
            time: SystemTime::now(),
            feature,
            host: url.host_str().unwrap_or_default().into(),
            port: url.port_or_known_default().unwrap_or_default(),
            sent: 0,
            received: 0,
            outcome: "Connected",
        };
        let result = discover(settings, provider, url, key, &mut record.received);
        if let Err(message) = &result {
            record.outcome = message;
        }
        self.record(record);
        result
    }

    /// Explicit user action only. Sends only `image` and the fixed OCR prompt
    /// to the saved Document OCR provider. The caller runs this on a worker thread.
    pub fn ocr_image(
        &self,
        settings: &Settings,
        image: &OcrImage,
        key: &str,
        active: &Arc<AtomicBool>,
    ) -> Result<OcrResult, &'static str> {
        self.ocr_image_with_timeout(settings, image, key, active, OCR_TIMEOUT)
    }

    fn ocr_image_with_timeout(
        &self,
        settings: &Settings,
        image: &OcrImage,
        key: &str,
        active: &Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<OcrResult, &'static str> {
        if !active.load(Ordering::Acquire) {
            return Err("Recognition cancelled.");
        }
        let provider = settings.ready_provider(Feature::Ocr)?;
        let mut url = validate_provider(provider)?;
        url.path_segments_mut()
            .map_err(|_| "Invalid API base.")?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        let mut record = Connection {
            time: SystemTime::now(),
            feature: Feature::Ocr,
            host: url.host_str().unwrap_or_default().into(),
            port: url.port_or_known_default().unwrap_or_default(),
            sent: 0,
            received: 0,
            outcome: "Recognized",
        };
        let job = OcrJob { settings, provider, url, image, key, active, timeout };
        let result = recognize(job, &mut record.sent, &mut record.received);
        if let Err(message) = &result {
            record.outcome = message;
        }
        self.record(record);
        result
    }
}

struct OcrJob<'a> {
    settings: &'a Settings,
    provider: &'a Provider,
    url: Url,
    image: &'a OcrImage,
    key: &'a str,
    active: &'a Arc<AtomicBool>,
    timeout: Duration,
}

fn discover(
    settings: &Settings,
    provider: &Provider,
    url: Url,
    key: &str,
    received: &mut u64,
) -> Result<Vec<String>, &'static str> {
    let mut request =
        client(&settings.network, provider, &url, MODELS_TIMEOUT, None)?.get(url).header(header::ACCEPT, "application/json");
    if !key.is_empty() {
        request = request.bearer_auth(key);
    }
    let response = request.send().map_err(|e| {
        if e.is_timeout() {
            "Connection timed out."
        } else {
            "Connection failed. Check the address, TLS certificate, proxy and API key."
        }
    })?;
    match response.status().as_u16() {
        200 => {}
        301..=399 => return Err("Redirect refused. Configure the final API base URL."),
        401 | 403 => return Err("Access denied. Check the API key."),
        404 => return Err("Model list not found. Check the base path, usually /v1."),
        _ => return Err("The server did not return a successful response."),
    }
    let mut bytes = Vec::new();
    let result = response.take(MAX_LIST + 1).read_to_end(&mut bytes);
    *received = bytes.len() as u64;
    result.map_err(|_| "Could not read the model list.")?;
    if *received > MAX_LIST {
        return Err("Model list exceeds 2 MiB.");
    }
    ai::model_ids(&bytes)
}

fn recognize(job: OcrJob<'_>, sent: &mut u64, received: &mut u64) -> Result<OcrResult, &'static str> {
    if !job.active.load(Ordering::Acquire) {
        return Err("Recognition cancelled.");
    }
    let http = client(&job.settings.network, job.provider, &job.url, job.timeout, Some(job.active.as_ref()))?;
    if !job.active.load(Ordering::Acquire) {
        return Err("Recognition cancelled.");
    }
    let body = ai::ocr_request_body(job.provider.model.trim(), job.image)?;
    let body_len = body.len() as u64;
    if !job.active.load(Ordering::Acquire) {
        return Err("Recognition cancelled.");
    }
    *sent = body_len;

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let worker_active = Arc::clone(job.active);
    let url = job.url;
    let key = Zeroizing::new(job.key.to_owned());
    std::thread::Builder::new()
        .name("vibemata-ocr".into())
        .spawn(move || {
            let mut worker_received = 0u64;
            let outcome = send_ocr(http, url, body, &key, &worker_active, &mut worker_received);
            let _ = tx.send((outcome, worker_received));
        })
        .map_err(|_| "Could not start the OCR request.")?;

    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((outcome, recv)) => {
                *received = recv;
                return outcome;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if !job.active.load(Ordering::Acquire) {
                    return Err("Recognition cancelled.");
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err("Recognition interrupted."),
        }
    }
}

fn send_ocr(
    http: Client,
    url: Url,
    body: Vec<u8>,
    key: &str,
    active: &AtomicBool,
    received: &mut u64,
) -> Result<OcrResult, &'static str> {
    let mut request = http
        .post(url)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json");
    if !key.is_empty() {
        request = request.bearer_auth(key);
    }
    let response = request.body(body).send().map_err(|e| {
        if !active.load(Ordering::Acquire) {
            "Recognition cancelled."
        } else if e.is_timeout() {
            "Recognition timed out."
        } else {
            "Connection failed. Check the address, TLS certificate, proxy and API key."
        }
    })?;
    if !active.load(Ordering::Acquire) {
        return Err("Recognition cancelled.");
    }
    let status = response.status().as_u16();
    if status != 200 {
        let snippet = if matches!(status, 400 | 404 | 422 | 500) {
            read_error_snippet(response, received)
        } else {
            Vec::new()
        };
        return Err(classify_ocr_error(status, &snippet));
    }
    let bytes = read_bounded(response, MAX_OCR_RESPONSE, active, received)?;
    ai::ocr_response(&bytes)
}

fn read_error_snippet(response: reqwest::blocking::Response, received: &mut u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = response.take(MAX_ERROR_BODY).read_to_end(&mut bytes);
    *received = bytes.len() as u64;
    bytes
}

fn read_bounded(
    mut response: reqwest::blocking::Response,
    limit: u64,
    active: &AtomicBool,
    received: &mut u64,
) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if !active.load(Ordering::Acquire) {
            return Err("Recognition cancelled.");
        }
        let n = match response.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(if !active.load(Ordering::Acquire) {
                    "Recognition cancelled."
                } else if e.kind() == std::io::ErrorKind::TimedOut {
                    "Recognition timed out."
                } else {
                    "Could not read the OCR response."
                });
            }
        };
        if n == 0 {
            break;
        }
        *received = received.saturating_add(n as u64);
        if *received > limit {
            return Err("OCR response exceeds 2 MiB.");
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    Ok(bytes)
}

// Inspect the bounded error body only to pick an audited static message.
// Server error bodies are never displayed or recorded (ADR-0004).
fn classify_ocr_error(status: u16, body: &[u8]) -> &'static str {
    let text = std::str::from_utf8(body).unwrap_or_default().to_ascii_lowercase();
    let vision_rejected = text.contains("image")
        || text.contains("vision")
        || text.contains("multimodal")
        || text.contains("mmproj")
        || text.contains("content_type")
        || text.contains("content type")
        || text.contains("must be a string");
    match status {
        400 | 422 => {
            if vision_rejected {
                "The configured model does not appear to support images. Choose a vision-capable model in AI & Models."
            } else if text.contains("context length")
                || text.contains("maximum context")
                || text.contains("too many tokens")
                || text.contains("context window")
            {
                "The image exceeded the model's context limit. Try a smaller image or another vision model."
            } else {
                "The server rejected the OCR request. Confirm the configured model supports vision images."
            }
        }
        401 | 403 => "Access denied. Check the API key.",
        404 => {
            if text.contains("model") {
                "The configured OCR model was not found on the server. Check the model ID in AI & Models."
            } else {
                "Chat completions endpoint not found. Check the API base URL (usually /v1) in AI & Models."
            }
        }
        413 => "The server rejected the image because the request is too large.",
        429 => "The server is busy or rate-limiting requests. Try again later.",
        301..=399 => "Redirect refused. Configure the final API base URL.",
        500 if vision_rejected => {
            "The configured model does not appear to support images. Choose a vision-capable model in AI & Models."
        }
        504 => "The server timed out while processing the image.",
        500..=599 => "The server failed while processing the image.",
        _ => "The server did not return a successful response.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn configured(endpoint: &str) -> Settings {
        let mut settings = Settings::default();
        settings.network.enabled = true;
        settings.ocr.enabled = true;
        settings.main.endpoint = endpoint.to_owned();
        settings.main.approved_http = Some(endpoint.to_owned());
        settings
    }

    #[test]
    fn private_network_ranges_include_headscale_and_exclude_public_and_metadata() {
        for address in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "fd7a:115c:a1e0::1",
            "::ffff:100.64.0.1",
        ] {
            assert!(private(address.parse().unwrap(), false), "{address}");
        }
        for address in [
            "100.63.255.255",
            "100.128.0.0",
            "192.0.2.1",
            "169.254.169.254",
            "fe80::1",
            "::ffff:192.0.2.1",
            "2001:db8::1",
            "::",
            "0.0.0.0",
        ] {
            assert!(!private(address.parse().unwrap(), false), "{address}");
        }
        assert!(private("fe80::1".parse().unwrap(), true));
    }

    #[test]
    fn rejects_credentials_and_requires_endpoint_specific_http_consent() {
        for invalid in
            ["file:///etc/passwd", "https://user:pass@host", "http://host/?key=value", "https://host/#secret"]
        {
            assert!(parse_url(invalid).is_err());
        }
        let mut settings = configured("http://basalt:8000/v1");
        assert!(settings.validate().is_ok());
        settings.main.endpoint = "http://other:8000/v1".into();
        assert!(settings.validate().is_err());
    }

    #[test]
    fn disabled_policy_blocks_before_network_and_private_mode_fails_closed() {
        let gate = Gate::default();
        let mut settings = configured("https://192.0.2.1/v1");
        settings.network.enabled = false;
        assert!(gate.models(&settings, Feature::Ocr, "").is_err());
        settings.network.enabled = true;
        assert!(gate.models(&settings, Feature::Chat, "").is_err());
        assert!(gate.history().is_empty());
        assert!(gate.models(&settings, Feature::Ocr, "").unwrap_err().contains("non-private"));
        settings.network.proxy = "http://localhost:9000".into();
        settings.main.endpoint = "https://basalt/v1".into();
        assert!(gate.models(&settings, Feature::Ocr, "").unwrap_err().contains("proxy"));
    }

    #[test]
    fn discovery_omits_empty_keys_and_refuses_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = configured(&format!("http://{}/api/v1/", listener.local_addr().unwrap()));
        let server = std::thread::spawn(move || {
            for authenticated in [false, true] {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut request).unwrap() > 0);
                }
                let request = request.to_ascii_lowercase();
                assert!(request.starts_with("get /api/v1/models http/1.1\r\n"));
                assert_eq!(request.contains("authorization:"), authenticated);
                if authenticated {
                    assert!(request.contains("authorization: bearer test-key\r\n"));
                    write!(socket, "HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n").unwrap();
                } else {
                    let body = r#"{"data":[{"id":"basalt"}]}"#;
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                }
            }
        });
        let gate = Gate::default();
        assert_eq!(gate.models(&settings, Feature::Ocr, "").unwrap(), ["basalt"]);
        assert!(gate.models(&settings, Feature::Ocr, "test-key").unwrap_err().contains("Redirect"));
        server.join().unwrap();
        let history = gate.history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].host, "127.0.0.1");
        assert_eq!(history[1].sent, 0);
        assert!(history[1].received > 0);
    }

    fn read_http_request(socket: &std::net::TcpStream) -> (String, Vec<u8>) {
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut headers).unwrap() > 0);
        }
        let len = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut body).unwrap();
        }
        (headers, body)
    }

    fn sample_png() -> OcrImage {
        OcrImage::from_bytes(b"\x89PNG\r\n\x1a\nfake-png-bytes".to_vec()).unwrap()
    }

    #[test]
    fn ocr_sends_multimodal_request_and_handles_inherited_and_separate_profiles() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for (expected_model, expected_auth) in [("main-vl", None), ("separate-vl", Some("ocr-secret"))] {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let (headers, body) = read_http_request(&socket);
                let lower = headers.to_ascii_lowercase();
                assert!(lower.starts_with("post /api/v1/chat/completions http/1.1\r\n"));
                assert!(lower.contains("content-type: application/json\r\n"));
                match expected_auth {
                    None => assert!(!lower.contains("authorization:")),
                    Some(token) => assert!(lower.contains(&format!("authorization: bearer {token}\r\n"))),
                }
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(json["model"], expected_model);
                assert_eq!(json["stream"], false);
                let content = json["messages"][0]["content"].as_array().unwrap();
                assert_eq!(content.len(), 2);
                assert_eq!(content[0]["text"], ai::OCR_PROMPT);
                assert!(content[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));

                let reply = r##"{"choices":[{"message":{"role":"assistant","content":"# Heading\n\n- пункт"},"finish_reason":"stop"}]}"##;
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });

        let endpoint = format!("http://{addr}/api/v1/");
        let mut settings = configured(&endpoint);
        settings.main.model = "main-vl".into();
        let gate = Gate::default();
        let image = sample_png();
        let active = Arc::new(AtomicBool::new(true));

        let first = gate.ocr_image(&settings, &image, "", &active).unwrap();
        assert_eq!(first.markdown, "# Heading\n\n- пункт");
        assert!(!first.truncated);

        settings.ocr.use_main = false;
        assert!(gate.ocr_image(&settings, &image, "", &active).is_err());

        settings.ocr.provider.endpoint = endpoint.clone();
        settings.ocr.provider.approved_http = Some(endpoint);
        settings.ocr.provider.model = "separate-vl".into();
        let second = gate.ocr_image(&settings, &image, "ocr-secret", &active).unwrap();
        assert_eq!(second.markdown, "# Heading\n\n- пункт");

        server.join().unwrap();
        let history = gate.history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].feature, Feature::Ocr);
        assert_eq!(history[0].outcome, "Recognized");
        assert!(history[0].sent > 0);
        assert!(history[0].received > 0);
    }

    #[test]
    fn ocr_classifies_text_only_model_malformed_response_and_never_leaks_server_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let replies = [
                (
                    "400 Bad Request",
                    r#"{"object":"error","message":"SECRET_SENTINEL: This model does not support multimodal inputs"}"#,
                ),
                ("404 Not Found", r#"{"object":"error","message":"SECRET_SENTINEL: The model foo does not exist"}"#),
                ("200 OK", r#"{"unexpected":true}"#),
                ("302 Found", ""),
            ];
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let _ = read_http_request(&socket);
                if status.starts_with("302") {
                    write!(socket, "HTTP/1.1 {status}\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n").unwrap();
                } else {
                    write!(socket, "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                }
            }
        });

        let mut settings = configured(&format!("http://{addr}/v1"));
        settings.main.model = "text-only".into();
        let gate = Gate::default();
        let image = sample_png();
        let active = Arc::new(AtomicBool::new(true));

        let err_vision = gate.ocr_image(&settings, &image, "", &active).unwrap_err();
        assert!(err_vision.contains("vision-capable"));
        assert!(!err_vision.contains("SECRET_SENTINEL"));

        let err_model = gate.ocr_image(&settings, &image, "", &active).unwrap_err();
        assert!(err_model.contains("not found on the server"));
        assert!(!err_model.contains("SECRET_SENTINEL"));

        let err_malformed = gate.ocr_image(&settings, &image, "", &active).unwrap_err();
        assert!(err_malformed.contains("OpenAI-compatible"));

        let err_redirect = gate.ocr_image(&settings, &image, "", &active).unwrap_err();
        assert!(err_redirect.contains("Redirect"));

        server.join().unwrap();
        for event in gate.history() {
            assert!(!event.outcome.contains("SECRET_SENTINEL"));
        }
    }

    #[test]
    fn ocr_enforces_timeout_cancellation_and_response_size_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            // 1. Stall until client times out.
            let (socket1, _) = listener.accept().unwrap();
            socket1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let _ = read_http_request(&socket1);
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
            drop(socket1);

            // 2. Stall until client cancels.
            let (socket2, _) = listener.accept().unwrap();
            socket2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let _ = read_http_request(&socket2);
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
            drop(socket2);

            // 3. Return oversized body (> 2 MiB).
            let (mut socket3, _) = listener.accept().unwrap();
            socket3.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let _ = read_http_request(&socket3);
            let huge_len = MAX_OCR_RESPONSE as usize + 64;
            let _ = write!(socket3, "HTTP/1.1 200 OK\r\nContent-Length: {huge_len}\r\n\r\n");
            let chunk = vec![b'a'; 64 * 1024];
            let mut remaining = huge_len;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                if socket3.write_all(&chunk[..n]).is_err() {
                    break;
                }
                remaining -= n;
            }
        });

        let mut settings = configured(&format!("http://{addr}/v1"));
        settings.main.model = "vision-vl".into();
        let gate = Gate::default();
        let image = sample_png();

        let active = Arc::new(AtomicBool::new(true));
        let err_timeout = gate
            .ocr_image_with_timeout(&settings, &image, "", &active, Duration::from_millis(150))
            .unwrap_err();
        assert!(err_timeout.contains("timed out"));
        let _ = done_tx.send(());

        let cancel = Arc::new(AtomicBool::new(true));
        let flipper = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            flipper.store(false, Ordering::Release);
        });
        let err_cancel = gate
            .ocr_image_with_timeout(&settings, &image, "", &cancel, Duration::from_secs(5))
            .unwrap_err();
        assert!(err_cancel.contains("cancelled"));
        let _ = done_tx.send(());

        let active = Arc::new(AtomicBool::new(true));
        let err_size = gate.ocr_image(&settings, &image, "", &active).unwrap_err();
        assert!(err_size.contains("2 MiB"));

        server.join().unwrap();
    }
}
