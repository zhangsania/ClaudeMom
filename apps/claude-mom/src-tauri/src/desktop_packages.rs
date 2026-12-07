use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde_json::Value;

pub(crate) const TARGET_VERSION: &str = "5.11492.5";
const DOWNLOAD_VERSION: &str = "18.19841.1";
const DOWNLOAD_ORIGIN: &str = "https://downloads.claude.ai";

pub(crate) fn package(platform: &str) -> Option<&'static Value> {
    package_for(TARGET_VERSION, platform)
}

fn package_for(version: &str, platform: &str) -> Option<&'static Value> {
    if !matches!(platform, "win32-x64" | "darwin-arm64") {
        return None;
    }
    static RELEASES: OnceLock<Option<Value>> = OnceLock::new();
    RELEASES
        .get_or_init(|| {
            serde_json::from_str(include_str!("../../../../scripts/desktop-releases.json")).ok()
        })
        .as_ref()?
        .get(version)?
        .get(platform)
}

pub(crate) fn download_url(platform: &str) -> Result<Url> {
    let prefix = match platform {
        "win32-x64" => format!("/releases/win32/x64/{DOWNLOAD_VERSION}/Claude-"),
        "darwin-arm64" => format!("/releases/darwin/universal/{DOWNLOAD_VERSION}/Claude-"),
        _ => anyhow::bail!("没有找到对应的官方独立安装包"),
    };
    let extension = if platform == "win32-x64" { ".msix" } else { ".zip" };
    let path = package_for(DOWNLOAD_VERSION, platform)
        .and_then(|entry| entry.get("path")?.as_str())
        .context("没有找到对应的官方独立安装包")?;
    let expected = path.strip_prefix(&prefix).and_then(|name| name.strip_suffix(extension))
        .is_some_and(|id| id.len() == 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    checked_url(path, expected)
}

#[cfg(target_os = "windows")]
pub(crate) fn legacy_update_url() -> Result<Url> {
    let path = package("win32-x64")
        .and_then(|entry| entry.get("path")?.as_str())
        .context("没有找到对应的官方独立安装包")?;
    checked_url(path, path == format!("/releases/win32/x64/AnthropicClaude-{TARGET_VERSION}-full.nupkg"))
}

fn checked_url(path: &str, expected: bool) -> Result<Url> {
    let url = Url::parse(&format!("{DOWNLOAD_ORIGIN}{path}"))?;
    ensure!(
        expected && url.origin().ascii_serialization() == DOWNLOAD_ORIGIN && url.path() == path,
        "官方独立安装包地址校验失败"
    );
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_links_are_fixed_to_the_supported_official_packages() {
        assert_eq!(
            download_url("win32-x64").unwrap().as_str(),
            "https://downloads.claude.ai/releases/win32/x64/18.19841.1/Claude-8de9990d09702d40816f7eba4cbf8cdb52d52f5b.msix"
        );
        assert_eq!(
            download_url("darwin-arm64").unwrap().as_str(),
            "https://downloads.claude.ai/releases/darwin/universal/18.19841.1/Claude-8de9990d09702d40816f7eba4cbf8cdb52d52f5b.zip"
        );
        for platform in ["", "darwin-x64", "win32-arm64", "https://fixture.invalid/"] {
            assert!(download_url(platform).is_err());
        }
    }
}
