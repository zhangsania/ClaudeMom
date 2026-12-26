use std::sync::OnceLock;

use anyhow::{Context, Result};
use reqwest::Url;
use serde_json::Value;
use crate::download::{Package, Report};

pub(crate) const DESKTOP_VERSION: &str = "19.39161.7";
pub(crate) const DOWNLOAD_ORIGIN: &str = "https://download.yueziyue.uk:8443/yclaude";

pub(crate) fn package_for(version: &str, platform: &str) -> Option<&'static Value> {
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
    let name = match platform {
        "win32-x64" => "windows-x64.msix",
        "darwin-arm64" => "macos-universal.zip",
        _ => anyhow::bail!("不支持该平台"),
    };
    Ok(Url::parse(&format!("{DOWNLOAD_ORIGIN}/desktop/{DESKTOP_VERSION}/{name}"))?)
}

pub(crate) fn desktop_package(platform: &str) -> Result<Package> {
    let url = download_url(platform)?;
    let entry = package_for(DESKTOP_VERSION, platform).context("缺少 Desktop 版本清单")?;
    Ok(Package {
        component: "Desktop",
        version: DESKTOP_VERSION,
        url,
        bytes: entry["bytes"].as_u64().filter(|n| *n > 0).context("缺少安装包大小")?,
        sha256: entry["sha256"].as_str().context("缺少安装包校验值")?,
    })
}

pub(crate) async fn save_installer(platform: &str, report: Report<'_>) -> Result<String> {
    let package = desktop_package(platform)?;
    let dirs = directories::UserDirs::new().context("无法定位用户目录")?;
    let dir = dirs.download_dir().context("无法定位下载目录")?;
    let ext = if platform == "win32-x64" { "msix" } else { "zip" };
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    drop(package.download(temp.reopen()?, report).await?);
    let mut temp = temp;
    for index in 0..100 {
        let suffix = if index == 0 { String::new() } else { format!(" ({index})") };
        let path = dir.join(format!("Claude-{DESKTOP_VERSION}-{platform}{suffix}.{ext}"));
        match temp.persist_noclobber(&path) {
            Ok(_) => return Ok(path.display().to_string()),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => temp = error.file,
            Err(error) => return Err(error.error.into()),
        }
    }
    anyhow::bail!("下载目录中同名安装包过多")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_links_are_fixed_to_the_supported_official_packages() {
        assert_eq!(
            download_url("win32-x64").unwrap().as_str(),
            "https://download.yueziyue.uk:8443/yclaude/desktop/19.39161.7/windows-x64.msix"
        );
        assert_eq!(
            download_url("darwin-arm64").unwrap().as_str(),
            "https://download.yueziyue.uk:8443/yclaude/desktop/19.39161.7/macos-universal.zip"
        );
        for platform in ["", "darwin-x64", "win32-arm64", "https://fixture.invalid/"] {
            assert!(download_url(platform).is_err());
        }
    }
}
