use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use claude_local::desktop::WindowsDesktopPin;
use reqwest::{Client, StatusCode, Url, redirect::Policy};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::desktop_packages::{self, DESKTOP_VERSION};
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
const REPARSE_POINT: u32 = 0x400;

#[derive(Clone, Copy)]
pub(crate) struct Release {
    pub pin: WindowsDesktopPin<'static>,
    bytes: u64,
    sha256: &'static str,
}

pub(crate) fn pinned_release() -> Option<Release> {
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    let release = desktop_packages::package_for(DESKTOP_VERSION, "win32-x64")?;
    Some(Release {
        pin: WindowsDesktopPin {
            version: DESKTOP_VERSION,
            exe_sha256: release.get("installedExeSha256")?.as_str()?,
            asar_sha256: release.get("appAsarSha256")?.as_str()?,
        },
        bytes: release.get("bytes")?.as_u64()?,
        sha256: release.get("sha256")?.as_str()?,
    })
}

fn version_parts(version: &str) -> Option<[u32; 4]> {
    let mut components = version.trim().split('.');
    let mut parts = [0; 4];
    for part in &mut parts[..3] {
        *part = components.next()?.parse().ok()?;
    }
    if let Some(revision) = components.next() {
        parts[3] = revision.parse().ok()?;
    }
    components.next().is_none().then_some(parts)
}

fn needs_update(installed: &str, target: &str) -> bool {
    matches!((version_parts(installed), version_parts(target)), (Some(old), Some(new)) if old < new)
}

pub(crate) async fn prepare_launch() -> Result<()> {
    static UPDATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Some(release) = pinned_release() else { return Ok(()) };
    let _update = UPDATE_LOCK.lock().await;
    let Some((source, installed)) = tauri::async_runtime::spawn_blocking(
        claude_local::windows_desktop_installation_for_update,
    )
    .await??
    else {
        return Ok(());
    };
    if !needs_update(&installed, release.pin.version) {
        return Ok(());
    }

    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("无法定位 Windows 当前用户的安装目录")?;
    let Some(dest) = standalone_install_dir(&local, &source)? else { return Ok(()) };
    install_target(local, source, installed, dest, release).await.with_context(|| {
        format!("无法安装固定版 Claude Desktop {}", release.pin.version)
    })
}

fn standalone_install_dir(local: &Path, source: &Path) -> Result<Option<PathBuf>> {
    let programs = local.join("Programs");
    let dest = programs.join("Claude");
    if source != dest.join("Claude.exe") {
        return Ok(None);
    }
    for path in [&programs, &dest] {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(metadata.is_dir() && metadata.file_attributes() & REPARSE_POINT == 0,
            "Claude 安装路径不是普通目录");
    }
    let metadata = fs::symlink_metadata(source)?;
    ensure!(metadata.is_file() && metadata.file_attributes() & REPARSE_POINT == 0,
        "Claude.exe 不是普通文件");
    ensure!(fs::canonicalize(&dest)? == fs::canonicalize(local)?.join("Programs").join("Claude"),
        "Claude 安装目录不在当前用户的独立安装路径内");
    Ok(Some(dest))
}

async fn install_target(local: PathBuf, source: PathBuf, installed: String, dest: PathBuf, release: Release) -> Result<()> {
    let parent = dest.parent().context("无法定位 Claude 安装目录")?;

    let staging = tempfile::Builder::new().prefix("desktop-update-").tempdir_in(parent)?;
    let package = staging.path().join("desktop.msix");
    let client = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(900))
        .build()?;
    download_package(
        &client,
        desktop_packages::download_url("win32-x64")?,
        release.bytes,
        release.sha256,
        &package,
    )
    .await?;
    tauri::async_runtime::spawn_blocking(move || {
        let unpacked = staging.path().join("app");
        fs::create_dir(&unpacked)?;
        extract_installation(File::open(package)?, &unpacked)?;
        ensure!(release.pin.matches(&unpacked.join("Claude.exe")), "解包后的 Desktop 文件未通过校验");
        let current = claude_local::windows_desktop_installation_for_update()?;
        ensure!(current.as_ref().is_some_and(|(path, version)| path == &source && version == &installed),
            "Claude 安装或版本已变化，请重试");
        ensure!(standalone_install_dir(&local, &source)?.as_ref() == Some(&dest), "Claude 安装路径已变化");

        let previous = staging.path().join("previous");
        let result = swap_installation(&unpacked, &dest, &previous);
        if result.is_err() && previous.exists() {
            // Keep the old installation only when Windows prevented rollback.
            let recovery = staging.keep().join("previous");
            return result.with_context(|| format!("原安装目录暂存于 {}", recovery.display()));
        }
        if result.is_ok() {
            let _ = start_staging_cleanup(staging);
        }
        result
    })
    .await??;
    Ok(())
}

fn start_staging_cleanup(staging: tempfile::TempDir) -> io::Result<std::thread::JoinHandle<()>> {
    // Stop TempDir from deleting synchronously, even if the thread cannot start.
    let path = staging.keep();
    let cleanup_path = path.clone();
    let worker = std::thread::Builder::new()
        .name("desktop-update-cleanup".into())
        .spawn(move || {
            if let Err(error) = remove_staging_dir(&cleanup_path)
                && error.kind() != io::ErrorKind::NotFound
            {
                log_cleanup_failure(&cleanup_path, &error);
            }
        });
    if let Err(error) = &worker {
        log_cleanup_failure(&path, error);
    }
    worker
}

fn remove_staging_dir(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let resolved = fs::canonicalize(path)?;
    if resolved != fs::canonicalize(parent)?.join(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Update staging directory was redirected"));
    }
    fs::remove_dir_all(resolved)
}

fn log_cleanup_failure(path: &Path, error: &io::Error) {
    crate::log::append(
        "desktop_update.cleanup_failed",
        serde_json::json!({"path": path, "error": error.to_string()}),
    );
}

async fn download_package(
    client: &Client,
    url: Url,
    expected_bytes: u64,
    sha256: &str,
    path: &Path,
) -> Result<()> {
    #[cfg(test)]
    ensure!(url.host_str() == Some("127.0.0.1"), "网络测试只能访问本地夹具");
    let mut response = client.get(url).send().await.context("下载官方安装包失败")?;
    ensure!(response.status() == StatusCode::OK, "下载官方安装包返回 HTTP {}", response.status());
    ensure!(
        response.content_length().is_none_or(|length| length == expected_bytes),
        "官方安装包长度与版本清单不符"
    );
    let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(path).await?;
    let mut bytes = 0_u64;
    let mut digest = Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        bytes += chunk.len() as u64;
        ensure!(bytes <= expected_bytes, "官方安装包超过固定大小");
        digest.update(&chunk);
        file.write_all(&chunk).await?;
    }
    ensure!(
        bytes == expected_bytes && format!("{:x}", digest.finalize()) == sha256,
        "官方安装包大小或 SHA-256 校验失败"
    );
    file.flush().await?;
    Ok(())
}

fn extract_installation(reader: impl io::Read + io::Seek, destination: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(reader)?;
    let mut total = 0_u64;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        if !entry.name()?.starts_with("app/") || entry.is_dir() {
            continue;
        }
        ensure!(!entry.is_symlink(), "官方安装包包含不支持的链接");
        let enclosed = entry.enclosed_name().context("官方安装包含有无效路径")?;
        let relative = enclosed.strip_prefix("app")?;
        ensure!(
            !relative.as_os_str().is_empty()
                && relative.components().all(|part| matches!(part, Component::Normal(_))),
            "官方安装包含有无效路径"
        );
        let size = entry.size();
        ensure!(size <= MAX_UNPACKED_BYTES - total, "官方安装包解压后超过大小限制");
        total += size;
        let target = destination.join(relative);
        fs::create_dir_all(target.parent().context("官方安装包含有无效路径")?)?;
        let mut output = OpenOptions::new().write(true).create_new(true).open(target)?;
        let copied = io::copy(&mut (&mut entry).take(size + 1), &mut output)?;
        ensure!(copied == size, "官方安装包文件的解压大小不符");
    }
    Ok(())
}

fn swap_installation(unpacked: &Path, dest: &Path, previous: &Path) -> Result<()> {
    fs::rename(dest, previous).context("无法暂存现有 Desktop，请确认已完全退出 Claude")?;
    if let Err(error) = fs::rename(unpacked, dest) {
        fs::rename(previous, dest).context("Desktop 替换失败，且无法恢复原安装目录")?;
        return Err(error).context("Desktop 替换失败，已恢复原安装目录");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::net::TcpListener;

    const EXE: &[u8] = b"fixture exe";
    const ASAR: &[u8] = b"fixture asar";

    fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn fixture_package() -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, bytes) in [
            ("app/claude.exe", EXE),
            ("app/resources/app.asar", ASAR),
            ("AppxManifest.xml", b"not installed".as_slice()),
        ] {
            writer.start_file(path, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn only_versions_below_the_target_are_eligible() {
        assert!(needs_update("5.11492.5", DESKTOP_VERSION));
        assert!(needs_update("6.28899.6", DESKTOP_VERSION));
        assert!(needs_update("18.19841.0.99", DESKTOP_VERSION));
        assert!(!needs_update(DESKTOP_VERSION, DESKTOP_VERSION));
        assert!(!needs_update("18.19841.1.0", DESKTOP_VERSION));
        assert!(!needs_update("18.19841.1.1", DESKTOP_VERSION));
        assert!(!needs_update("18.19841", DESKTOP_VERSION));
        assert!(!needs_update("", DESKTOP_VERSION));
    }

    #[test]
    fn stages_msix_application_files_and_replaces_the_existing_installation() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("staging");
        let target = temp.path().join("Programs").join("Claude");
        let previous = temp.path().join("previous");
        let source = target.join("Claude.exe");
        fs::create_dir_all(&target).unwrap();
        fs::write(&source, b"previous exe").unwrap();
        let profile = temp.path().join("profile.json");
        fs::write(&profile, b"fixture profile").unwrap();
        assert_eq!(standalone_install_dir(temp.path(), &source).unwrap(), Some(target.clone()));
        assert_eq!(standalone_install_dir(temp.path(), &stage.join("Claude.exe")).unwrap(), None);
        fs::create_dir(&stage).unwrap();
        extract_installation(Cursor::new(fixture_package()), &stage).unwrap();
        assert!(!stage.join("AppxManifest.xml").exists());
        let exe_hash = sha256(EXE);
        let asar_hash = sha256(ASAR);
        let pin = WindowsDesktopPin {
            version: DESKTOP_VERSION,
            exe_sha256: &exe_hash,
            asar_sha256: &asar_hash,
        };
        assert!(pin.matches(&stage.join("Claude.exe")));
        swap_installation(&stage, &target, &previous).unwrap();
        assert!(pin.matches(&source));
        assert!(!stage.exists());
        assert_eq!(fs::read(previous.join("Claude.exe")).unwrap(), b"previous exe");
        assert_eq!(fs::read(profile).unwrap(), b"fixture profile");
    }

    #[test]
    fn restores_the_existing_installation_when_the_swap_fails() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("Claude");
        let previous = temp.path().join("previous");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("Claude.exe"), b"previous exe").unwrap();
        let missing = temp.path().join("missing");
        assert!(swap_installation(&missing, &target, &previous).is_err());
        assert_eq!(fs::read(target.join("Claude.exe")).unwrap(), b"previous exe");
        assert!(!previous.exists());
    }

    #[test]
    fn cleans_the_update_staging_on_a_separate_thread() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("Claude");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("Claude.exe"), b"previous exe").unwrap();
        let staging = tempfile::Builder::new().prefix("desktop-update-").tempdir_in(temp.path()).unwrap();
        let staging_path = staging.path().to_path_buf();
        let unpacked = staging_path.join("app");
        fs::create_dir(&unpacked).unwrap();
        fs::write(unpacked.join("Claude.exe"), EXE).unwrap();
        fs::write(staging_path.join("desktop.msix"), b"fixture package").unwrap();
        swap_installation(&unpacked, &dest, &staging_path.join("previous")).unwrap();

        let worker = start_staging_cleanup(staging).unwrap();
        assert_ne!(worker.thread().id(), std::thread::current().id());
        assert_eq!(fs::read(dest.join("Claude.exe")).unwrap(), EXE);
        worker.join().unwrap();
        assert!(!staging_path.exists());
    }

    #[tokio::test]
    async fn package_download_rejects_altered_bytes_and_redirects() {
        let url = desktop_packages::download_url("win32-x64").unwrap();
        assert_eq!(url.host_str(), Some("downloads.claude.ai"));
        assert!(url.path().starts_with("/releases/win32/x64/18.19841.1/"));
        assert!(url.path().ends_with(".msix"));

        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package();
        let checksum = sha256(&package);
        let client = Client::builder().no_proxy().redirect(Policy::none())
            .timeout(Duration::from_secs(5)).build().unwrap();
        for case in ["matching", "changed", "redirect"] {
            let mut body = package.clone();
            if case == "changed" {
                body[0] ^= 1;
            }
            let response = if case == "redirect" {
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/other-version\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                let mut headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()
                ).into_bytes();
                headers.extend(body);
                headers
            };
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!("http://{}/fixture", server.local_addr().unwrap())).unwrap();
            let worker = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = [0; 4096];
                assert!((&mut stream).read(&mut request).unwrap() > 0);
                stream.write_all(&response).unwrap();
            });
            let result = download_package(
                &client, url, package.len() as u64, &checksum,
                &temp.path().join(case),
            ).await;
            worker.join().unwrap();
            assert_eq!(result.is_ok(), case == "matching", "{case}: {result:?}");
            if case == "matching" {
                assert_eq!(fs::read(temp.path().join(case)).unwrap(), package);
            }
        }
    }

    #[test]
    #[ignore = "requires an existing offline copy of the official pinned package"]
    fn stages_the_actual_official_package() {
        let release = pinned_release().unwrap();
        let mut archive = File::open(std::env::var_os("CLAUDEMOM_OFFLINE_PACKAGE").unwrap()).unwrap();
        assert_eq!(archive.metadata().unwrap().len(), release.bytes);
        let mut hash = Sha256::new();
        io::copy(&mut archive, &mut hash).unwrap();
        assert_eq!(format!("{:x}", hash.finalize()), release.sha256);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        fs::create_dir(&root).unwrap();
        let archive = File::open(std::env::var_os("CLAUDEMOM_OFFLINE_PACKAGE").unwrap()).unwrap();
        extract_installation(archive, &root).unwrap();
        assert!(release.pin.matches(&root.join("Claude.exe")));
    }
}
