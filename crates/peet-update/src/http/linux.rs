//! HTTPS GET with the system's certificates and the usual proxy variables.

use std::io::Read as _;
use std::time::Duration;

use anyhow::{bail, Context, Result};

/// Fetches `url`, handing the body to `sink` in chunks as it arrives. Fails on any status but
/// 200. Not for async code: it blocks.
pub fn fetch(url: &str, mut sink: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    // The one the rest of PeetConnect uses. Fails when it is already set, which is fine.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::blocking::Client::builder()
        .user_agent(format!("PeetConnect/{}", crate::VERSION))
        .connect_timeout(Duration::from_secs(30))
        // For each read, not the whole download.
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let secure = attempt.previous().iter().all(|u| u.scheme() == "https");
            if attempt.previous().len() > 10 {
                attempt.error("too many redirects")
            } else if secure && attempt.url().scheme() != "https" {
                attempt.error("redirected away from https")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .context("setting up HTTPS")?;
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("requesting {url}"))?;
    match response.status().as_u16() {
        200 => {}
        404 => bail!("{url}: not found (HTTP 404)"),
        other => bail!("{url}: HTTP {other}"),
    }
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = response
            .read(&mut buffer)
            .with_context(|| format!("downloading {url}"))?;
        if read == 0 {
            return Ok(());
        }
        sink(&buffer[..read])?;
    }
}
