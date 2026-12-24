//! Single outbound gate (ADR-0004). Only expose feature operations, never a
//! general request client or a destination supplied by note/model content.
use std::collections::VecDeque;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use reqwest::{Certificate, Proxy, Url, blocking::Client, header, redirect};
use serde::{Deserialize, Serialize};

use crate::ai::{self, Feature, Provider, Settings};

const MAX_LIST: u64 = 2 * 1024 * 1024;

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
fn resolve(target: &Url) -> Result<Vec<SocketAddr>, &'static str> {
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
    receive.recv_timeout(Duration::from_secs(6)).map_err(|_| "Address lookup timed out.")?.map_err(|_| failed)
}

fn client(policy: &Policy, provider: &Provider, url: &Url) -> Result<Client, &'static str> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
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
            let addresses = resolve(target)?;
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
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.push_front(record);
        log.truncate(30);
        result
    }
}

fn discover(
    settings: &Settings,
    provider: &Provider,
    url: Url,
    key: &str,
    received: &mut u64,
) -> Result<Vec<String>, &'static str> {
    let mut request = client(&settings.network, provider, &url)?.get(url).header(header::ACCEPT, "application/json");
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
}
