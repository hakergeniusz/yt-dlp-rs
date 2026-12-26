//! HTTP client construction and cookie handling shared by the extractor
//! and the downloader. Cookies are handled manually (Netscape file or
//! browser profile) so behaviour matches upstream's `--cookies` semantics
//! closely enough for YouTube auth/bot-check flows.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Cookie {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub expires: i64, // 0 = session
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Default)]
pub struct CookieJar {
    pub cookies: Vec<Cookie>,
}

impl CookieJar {
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }
    pub fn len(&self) -> usize {
        self.cookies.len()
    }
    pub fn parse_netscape(text: &str) -> Result<Self> {
        let mut jar = CookieJar::default();
        for (lineno, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // `#HttpOnly_` prefix is used by curl/yt-dlp exports.
            let http_only = line.starts_with("#HttpOnly_");
            if line.starts_with('#') && !http_only {
                continue;
            }
            let line = if http_only {
                &line["#HttpOnly_".len()..]
            } else {
                line
            };
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 7 {
                anyhow::bail!(
                    "cookies file line {} has {} fields, expected 7",
                    lineno + 1,
                    fields.len()
                );
            }
            jar.cookies.push(Cookie {
                domain: fields[0].to_string(),
                include_subdomains: fields[1] == "TRUE",
                path: fields[2].to_string(),
                secure: fields[3] == "TRUE",
                expires: fields[4].parse().unwrap_or(0),
                name: fields[5].to_string(),
                value: fields[6].to_string(),
            });
        }
        Ok(jar)
    }

    pub fn header_for(&self, url: &url::Url) -> Option<String> {
        let host = url.host_str().unwrap_or("");
        let path = url.path();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut pairs: Vec<String> = Vec::new();
        for c in &self.cookies {
            if c.expires > 0 && c.expires < now {
                continue;
            }
            if c.secure && url.scheme() != "https" {
                continue;
            }
            let domain = c.domain.trim_start_matches('.');
            let domain_ok = if c.include_subdomains {
                host == domain || host.ends_with(&format!(".{domain}"))
            } else {
                host == domain
            };
            if !domain_ok {
                continue;
            }
            if !path.starts_with(&c.path) {
                continue;
            }
            pairs.push(format!("{}={}", c.name, c.value));
        }
        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }

    pub fn extend_from(&mut self, other: CookieJar) {
        self.cookies.extend(other.cookies);
    }

    pub fn to_netscape(&self) -> String {
        let mut out = String::new();
        for c in &self.cookies {
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                c.domain,
                if c.include_subdomains {
                    "TRUE"
                } else {
                    "FALSE"
                },
                c.path,
                if c.secure { "TRUE" } else { "FALSE" },
                c.expires,
                c.name,
                c.value
            ));
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    pub proxy: Option<String>,
    pub user_agent: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub no_check_certificate: bool,
    pub timeout_secs: u64,
    pub source_address: Option<String>,
    /// Bind outgoing sockets to an IPv4 / IPv6 local address so DNS results
    /// of the other family cannot be used (--force-ipv4 / --force-ipv6).
    pub force_ipv4: bool,
    pub force_ipv6: bool,
}

pub fn build_client(opts: &HttpOptions) -> Result<reqwest::Client> {
    let ua = opts
        .user_agent
        .clone()
        .unwrap_or_else(|| "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string());
    let mut b = reqwest::Client::builder()
        .user_agent(ua)
        .timeout(Duration::from_secs(if opts.timeout_secs == 0 {
            30
        } else {
            opts.timeout_secs
        }))
        .danger_accept_invalid_certs(opts.no_check_certificate)
        .redirect(reqwest::redirect::Policy::limited(10))
        .cookie_store(true);
    if let Some(proxy) = &opts.proxy {
        let p = reqwest::Proxy::all(proxy).with_context(|| format!("invalid proxy {proxy}"))?;
        b = b.proxy(p);
    }
    if !opts.extra_headers.is_empty() {
        let mut map = reqwest::header::HeaderMap::new();
        for (k, v) in &opts.extra_headers {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                map.insert(name, val);
            }
        }
        b = b.default_headers(map);
    }
    if let Some(addr) = &opts.source_address {
        let ip: std::net::IpAddr = addr
            .parse()
            .with_context(|| format!("invalid source address {addr}"))?;
        b = b.local_address(ip);
    } else if opts.force_ipv4 {
        b = b.local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    } else if opts.force_ipv6 {
        b = b.local_address(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED));
    }
    b.build().context("building HTTP client")
}

/// GET with simple retries (upstream retries transient network errors).
pub async fn get_with_retries(
    client: &reqwest::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie_header: Option<&str>,
    retries: usize,
) -> Result<(u32, reqwest::header::HeaderMap, Vec<u8>)> {
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..=retries {
        let mut req = client.get(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(c) = cookie_header {
            req = req.header("Cookie", c);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let hdrs = resp.headers().clone();
                match resp.bytes().await {
                    Ok(bytes) => return Ok((status as u32, hdrs, bytes.to_vec())),
                    Err(e) => last_err = Some(anyhow::Error::from(e)),
                }
            }
            Err(e) => last_err = Some(anyhow::Error::from(e)),
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("request failed")))
}

/// Fallback fetch via the system curl binary. Some CDNs (Dailymotion,
/// Kick) reject rustls TLS fingerprints with 403 while accepting
/// curl/OpenSSL from the same host. Returns None when curl is missing
/// or the request fails.
pub async fn curl_fetch(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    body: Option<&str>,
) -> Option<String> {
    let mut cmd = tokio::process::Command::new("curl");
    cmd.arg("-fsSL").arg("--max-time").arg("30");
    if body.is_some() {
        cmd.arg("-X").arg("POST");
    }
    for (k, v) in headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    if let Some(b) = body {
        cmd.arg("--data-binary").arg(b);
    }
    cmd.arg(url);
    let out = cmd.output().await.ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

pub async fn get_text_with_retries(
    client: &reqwest::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie_header: Option<&str>,
    retries: usize,
) -> Result<String> {
    let (status, _, bytes) = get_with_retries(client, url, headers, cookie_header, retries).await?;
    if status >= 400 {
        anyhow::bail!(
            "HTTP Error {status}: {}",
            String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
        );
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
