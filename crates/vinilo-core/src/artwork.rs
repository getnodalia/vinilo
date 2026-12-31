// SPDX-License-Identifier: GPL-3.0-or-later
//! Disk-cached artwork downloader with YouTube thumbnail fallback and atomic writes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::music::types::Artwork;
use crate::paths;

/// Default square dimension in pixels for fetched artwork.
pub const ART_SIZE: u32 = 512;

const CHROME_LINUX_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

/// Deterministic cache file path for `art` at `size` pixels.
pub fn cache_path(art: &Artwork, size: u32) -> Option<PathBuf> {
    Some(paths::artwork_dir()?.join(format!("{}-{size}.jpg", art.cache_key())))
}

fn candidate_urls(primary: String) -> Vec<String> {
    let mut urls = vec![primary.clone()];
    if primary.contains("i.ytimg.com/vi/") && primary.contains("hqdefault") {
        urls.push(primary.replace("hqdefault.jpg", "mqdefault.jpg"));
        urls.push(primary.replace("hqdefault.jpg", "0.jpg"));
    }
    urls
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(CHROME_LINUX_UA)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Ensure `art` at `size` pixels is cached on disk and return its path.
pub async fn fetch(art: Artwork, size: u32) -> Result<PathBuf> {
    let path = cache_path(&art, size).context("no cache directory available")?;
    if path.is_file() {
        return Ok(path);
    }

    let client = build_http_client();
    let candidates = candidate_urls(art.url(size));
    let mut last_err: Option<anyhow::Error> = None;

    for url in candidates {
        let attempt = async {
            let resp = client.get(&url).send().await?.error_for_status()?;
            let data = resp.bytes().await?;
            if data.is_empty() {
                bail!("empty artwork {url}");
            }
            Ok::<_, anyhow::Error>(data)
        }
        .await;

        match attempt {
            Ok(bytes) => {
                write_atomically(&path, &bytes)?;
                return Ok(path);
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("artwork request failed")))
}

/// Write `bytes` to a sibling PID-suffixed temp file and rename it onto `path`.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("artwork path has no parent")?;
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create directory {}", dir.display()))?;

    let tmp_path = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp_path, bytes)
        .with_context(|| format!("failed to write temporary file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} to {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_hqdefault_gets_fallback_candidates() {
        let urls = candidate_urls("https://i.ytimg.com/vi/abc123/hqdefault.jpg".to_owned());
        assert_eq!(
            urls,
            vec![
                "https://i.ytimg.com/vi/abc123/hqdefault.jpg",
                "https://i.ytimg.com/vi/abc123/mqdefault.jpg",
                "https://i.ytimg.com/vi/abc123/0.jpg",
            ]
        );
    }

    #[test]
    fn write_atomically_creates_parents_and_replaces_target() {
        let base = std::env::temp_dir().join(format!("vinilo-art-test-{}", std::process::id()));
        let target = base.join("nested").join("cover.jpg");
        write_atomically(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_atomically(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        let _ = fs::remove_dir_all(&base);
    }
}
