//! HTTP access: downloading files and talking to the Modrinth API.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

pub trait Fetcher: Sync {
    fn get(&self, url: &str) -> Result<Vec<u8>>;
    fn post_json(&self, url: &str, body: &Value) -> Result<Value>;
    /// Fetch bytes `start..=end` of `url` with an HTTP `Range` request.
    /// The server must answer `206 Partial Content` with exactly that slice.
    fn get_range(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        let _ = (url, start, end);
        bail!("ranged requests are not supported by this fetcher")
    }
}

pub struct Http {
    client: reqwest::blocking::Client,
}

impl Http {
    pub fn new() -> Result<Self> {
        let ua = std::env::var("PAKUMATIC_USER_AGENT")
            .unwrap_or_else(|_| format!("pakumatic/{}", env!("CARGO_PKG_VERSION")));
        let client = reqwest::blocking::Client::builder()
            .user_agent(ua)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self { client })
    }
}

impl Fetcher for Http {
    fn get(&self, url: &str) -> Result<Vec<u8>> {
        if let Some(path) = url.strip_prefix("file://") {
            return std::fs::read(path).with_context(|| format!("reading {path}"));
        }
        let resp = self
            .client
            .get(url)
            .send()
            .with_context(|| format!("GET {url}"))?;
        if !resp.status().is_success() {
            bail!("GET {url}: HTTP {}", resp.status());
        }
        Ok(resp.bytes()?.to_vec())
    }

    fn post_json(&self, url: &str, body: &Value) -> Result<Value> {
        let resp = self
            .client
            .post(url)
            .json(body)
            .send()
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            bail!("POST {url}: HTTP {}", resp.status());
        }
        Ok(resp.json()?)
    }

    fn get_range(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        if let Some(path) = url.strip_prefix("file://") {
            let data = std::fs::read(path).with_context(|| format!("reading {path}"))?;
            let end = (end as usize + 1).min(data.len());
            let start = (start as usize).min(end);
            return Ok(data[start..end].to_vec());
        }
        let resp = self
            .client
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .send()
            .with_context(|| format!("GET {url} (range {start}-{end})"))?;
        // A server that ignores Range answers 200 with the whole file, which
        // would blow up decompression; require 206.
        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            bail!(
                "GET {url}: expected 206 Partial Content, got HTTP {}",
                resp.status()
            );
        }
        Ok(resp.bytes()?.to_vec())
    }
}

pub fn api_base() -> String {
    std::env::var("PAKUMATIC_MODRINTH_API").unwrap_or_else(|_| "https://api.modrinth.com/v2".into())
}

#[derive(Debug, Clone, Deserialize)]
pub struct Version {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub version_number: String,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub date_published: String,
    #[serde(default)]
    pub version_type: String,
    pub files: Vec<VersionFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VersionFile {
    pub url: String,
    pub filename: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub hashes: BTreeMap<String, String>,
}

impl Version {
    pub fn pack_file(&self) -> Option<&VersionFile> {
        let is_pack = |f: &&VersionFile| f.filename.ends_with(".mrpack");
        self.files
            .iter()
            .filter(is_pack)
            .find(|f| f.primary)
            .or_else(|| self.files.iter().find(is_pack))
    }
}

/// All versions of a modpack project, newest first.
pub fn project_versions(f: &dyn Fetcher, project: &str) -> Result<Vec<Version>> {
    let url = format!("{}/project/{}/version", api_base(), project);
    let data = f.get(&url)?;
    let mut v: Vec<Version> =
        serde_json::from_slice(&data).context("unexpected Modrinth response")?;
    v.retain(|v| v.pack_file().is_some());
    v.sort_by(|a, b| b.date_published.cmp(&a.date_published));
    Ok(v)
}

/// Map sha1 -> Modrinth project id for the given files (unknown ones omitted).
pub fn projects_by_sha1(f: &dyn Fetcher, sha1s: &[String]) -> Result<BTreeMap<String, String>> {
    if sha1s.is_empty() {
        return Ok(BTreeMap::new());
    }
    let url = format!("{}/version_files", api_base());
    let resp = f.post_json(
        &url,
        &serde_json::json!({ "hashes": sha1s, "algorithm": "sha1" }),
    )?;
    let mut out = BTreeMap::new();
    if let Value::Object(map) = resp {
        for (hash, v) in map {
            if let Some(p) = v.get("project_id").and_then(Value::as_str) {
                out.insert(hash, p.to_string());
            }
        }
    }
    Ok(out)
}
