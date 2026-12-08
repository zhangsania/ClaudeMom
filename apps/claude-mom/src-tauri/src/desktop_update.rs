use std::collections::HashSet;
use std::fs;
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
#[path = "desktop_code.rs"]
mod desktop_code;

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
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("无法定位 Windows 当前用户的安装目录")?;
    let Some(dest) = standalone_install_dir(&local, &source)? else { return Ok(()) };
    if needs_update(&installed, release.pin.version) {
        install_target(local.clone(), source.clone(), installed, dest, release)
            .await
            .with_context(|| format!("无法安装固定版 Claude Desktop {}", release.pin.version))?;
    } else if !same_release(&installed, release.pin.version) {
        return Ok(());
    }

    let verify_desktop = move || -> Result<()> {
        let current = claude_local::windows_desktop_installation_for_update()?;
        ensure!(current.as_ref().is_some_and(|(path, version)| {
            path == &source && same_release(version, release.pin.version)
        }), "Claude Desktop 安装路径或版本已变化，请重试");
        ensure!(standalone_install_dir(&local, &source)?.is_some() && release.pin.matches(&source),
            "当前 Claude Desktop 文件与固定安装包不一致");
        Ok(())
    };
    desktop_code::prepare(verify_desktop)
        .await
        .context("无法安装固定版 Claude Code 2.1.334")
}

fn same_release(installed: &str, target: &str) -> bool {
    version_parts(installed).zip(version_parts(target))
        .is_some_and(|(installed, target)| installed == target)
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
    let mut package = tokio::fs::File::from_std(tempfile::tempfile()?);
    let client = download_client()?;
    download_package(
        &client,
        desktop_packages::download_url("win32-x64")?,
        release.bytes,
        release.sha256,
        &mut package,
    )
    .await?;
    let package = package.into_std().await;
    tauri::async_runtime::spawn_blocking(move || {
        let current = claude_local::windows_desktop_installation_for_update()?;
        ensure!(current.as_ref().is_some_and(|(path, version)| path == &source && version == &installed),
            "Claude 安装或版本已变化，请重试");
        ensure!(standalone_install_dir(&local, &source)?.as_ref() == Some(&dest), "Claude 安装路径已变化");

        overwrite_installation(package, &dest, release.pin)
    })
    .await??;
    Ok(())
}

fn download_client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(900))
        .build()?)
}

async fn download_package(
    client: &Client,
    url: Url,
    expected_bytes: u64,
    sha256: &str,
    file: &mut tokio::fs::File,
) -> Result<()> {
    #[cfg(test)]
    ensure!(url.host_str() == Some("127.0.0.1"), "网络测试只能访问本地夹具");
    let mut response = client.get(url).send().await.context("下载官方安装包失败")?;
    ensure!(response.status() == StatusCode::OK, "下载官方安装包返回 HTTP {}", response.status());
    ensure!(
        response.content_length().is_none_or(|length| length == expected_bytes),
        "官方安装包长度与版本清单不符"
    );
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

fn overwrite_installation(reader: impl io::Read + io::Seek, destination: &Path, pin: WindowsDesktopPin<'_>) -> Result<()> {
    let mut zip = zip::ZipArchive::new(reader)?;
    let mut total = 0_u64;
    let mut paths = HashSet::new();
    let mut files = Vec::new();
    let mut executable = None;
    let mut app_asar = false;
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
                && relative.components().all(|part| matches!(part, Component::Normal(name)
                    if !name.to_string_lossy().contains(':'))),
            "官方安装包含有无效路径"
        );
        let name = relative.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        ensure!(paths.insert(name.clone()), "官方安装包包含重复路径");
        let size = entry.size();
        ensure!(size <= MAX_UNPACKED_BYTES - total, "官方安装包解压后超过大小限制");
        total += size;

        let expected_hash = match name.as_str() {
            "claude.exe" => Some(pin.exe_sha256),
            "resources/app.asar" => Some(pin.asar_sha256),
            _ => None,
        };
        if let Some(expected) = expected_hash {
            let mut hash = Sha256::new();
            let copied = io::copy(&mut (&mut entry).take(size + 1), &mut hash)?;
            ensure!(copied == size && format!("{:x}", hash.finalize()) == expected,
                "官方安装包中的 Desktop 文件未通过校验");
        }
        let file = (index, relative.to_path_buf());
        if name == "claude.exe" {
            executable = Some(file);
        } else {
            app_asar |= name == "resources/app.asar";
            files.push(file);
        }
    }
    ensure!(app_asar, "官方安装包缺少 app.asar");
    // Leave the old executable and its version intact until every other file is written.
    files.push(executable.context("官方安装包缺少 Claude.exe")?);

    for (index, relative) in files {
        let target = installation_file(destination, &relative)?;
        let parent = target.parent().context("官方安装包含有无效路径")?;
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        let mut entry = zip.by_index(index)?;
        let size = entry.size();
        let copied = io::copy(&mut (&mut entry).take(size + 1), &mut output)?;
        ensure!(copied == size, "官方安装包文件的解压大小不符");
        output.persist(&target).with_context(|| format!("无法覆盖 Desktop 文件 {}", relative.display()))?;
    }
    Ok(())
}

fn installation_file(root: &Path, relative: &Path) -> Result<PathBuf> {
    let parent = relative.parent().context("官方安装包含有无效路径")?;
    let mut dir = root.to_path_buf();
    for component in parent.components() {
        dir.push(component);
        match fs::symlink_metadata(&dir) {
            Ok(meta) => ensure!(meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
                "Desktop 资源路径不是普通目录"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&dir)?,
            Err(error) => return Err(error.into()),
        }
    }
    let name = relative.file_name().context("官方安装包含有无效路径")?;
    let target = dir.join(name);
    match fs::symlink_metadata(&target) {
        Ok(meta) => ensure!(meta.is_file() && meta.file_attributes() & REPARSE_POINT == 0,
            "Desktop 目标不是普通文件"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::{Cursor, Seek, Write};
    use std::net::TcpListener;
    use std::os::windows::fs::OpenOptionsExt;

    const EXE: &[u8] = b"fixture exe";
    const ASAR: &[u8] = b"fixture asar";

    fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn fixture_pin<'a>(exe: &'a str, asar: &'a str) -> WindowsDesktopPin<'a> {
        WindowsDesktopPin { version: DESKTOP_VERSION, exe_sha256: exe, asar_sha256: asar }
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
        assert!(same_release("18.19841.1.0", DESKTOP_VERSION));
        assert!(!same_release("18.19841.1.1", DESKTOP_VERSION));
        assert!(!same_release("18.19841.2", DESKTOP_VERSION));
    }

    #[test]
    fn overwrites_msix_files_in_place_without_a_staging_directory() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("Programs").join("Claude");
        let source = target.join("Claude.exe");
        fs::create_dir_all(target.join("resources")).unwrap();
        fs::write(&source, b"previous exe").unwrap();
        fs::write(target.join("resources/app.asar"), b"previous asar").unwrap();
        let profile = temp.path().join("profile.json");
        fs::write(&profile, b"fixture profile").unwrap();
        assert_eq!(standalone_install_dir(temp.path(), &source).unwrap(), Some(target.clone()));
        assert_eq!(standalone_install_dir(temp.path(), &temp.path().join("Claude.exe")).unwrap(), None);
        let (exe_hash, asar_hash) = (sha256(EXE), sha256(ASAR));
        let pin = fixture_pin(&exe_hash, &asar_hash);
        overwrite_installation(Cursor::new(fixture_package()), &target, pin).unwrap();
        assert!(pin.matches(&source));
        assert!(!target.join("AppxManifest.xml").exists());
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&target).unwrap().count(), 2);
        assert_eq!(fs::read(profile).unwrap(), b"fixture profile");
    }

    #[test]
    fn rejects_a_mismatched_package_before_writing_to_the_installation() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path();
        fs::write(target.join("Claude.exe"), b"previous exe").unwrap();
        let exe_hash = sha256(EXE);
        let pin = fixture_pin(&exe_hash, "different hash");
        assert!(overwrite_installation(Cursor::new(fixture_package()), target, pin).is_err());
        assert_eq!(fs::read(target.join("Claude.exe")).unwrap(), b"previous exe");
        assert_eq!(fs::read_dir(target).unwrap().count(), 1);
    }

    #[test]
    fn leaves_the_old_executable_intact_when_a_dependency_cannot_be_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path();
        fs::create_dir(target.join("resources")).unwrap();
        fs::write(target.join("Claude.exe"), b"previous exe").unwrap();
        let asar = target.join("resources/app.asar");
        fs::write(&asar, b"previous asar").unwrap();
        let lock = OpenOptions::new().read(true).share_mode(0).open(&asar).unwrap();
        let (exe_hash, asar_hash) = (sha256(EXE), sha256(ASAR));
        let pin = fixture_pin(&exe_hash, &asar_hash);
        assert!(overwrite_installation(Cursor::new(fixture_package()), target, pin).is_err());
        drop(lock);
        assert_eq!(fs::read(target.join("Claude.exe")).unwrap(), b"previous exe");
        assert_eq!(fs::read(&asar).unwrap(), b"previous asar");
        assert_eq!(fs::read_dir(asar.parent().unwrap()).unwrap().count(), 1);
        overwrite_installation(Cursor::new(fixture_package()), target, pin).unwrap();
        assert!(pin.matches(&target.join("Claude.exe")));
    }

    #[tokio::test]
    async fn package_download_rejects_altered_bytes_and_redirects() {
        let url = desktop_packages::download_url("win32-x64").unwrap();
        assert_eq!(url.host_str(), Some("downloads.claude.ai"));
        assert!(url.path().starts_with("/releases/win32/x64/18.19841.1/"));
        assert!(url.path().ends_with(".msix"));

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
            let mut downloaded = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
            let result = download_package(&client, url, package.len() as u64, &checksum, &mut downloaded).await;
            worker.join().unwrap();
            assert_eq!(result.is_ok(), case == "matching", "{case}: {result:?}");
            if case == "matching" {
                let mut file = downloaded.into_std().await;
                file.rewind().unwrap();
                let mut actual = Vec::new();
                file.read_to_end(&mut actual).unwrap();
                assert_eq!(actual, package);
            }
        }
    }

    #[test]
    #[ignore = "requires an existing offline copy of the official pinned package"]
    fn overwrites_with_the_actual_official_package() {
        let release = pinned_release().unwrap();
        let mut archive = File::open(std::env::var_os("CLAUDEMOM_OFFLINE_PACKAGE").unwrap()).unwrap();
        assert_eq!(archive.metadata().unwrap().len(), release.bytes);
        let mut hash = Sha256::new();
        io::copy(&mut archive, &mut hash).unwrap();
        assert_eq!(format!("{:x}", hash.finalize()), release.sha256);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("Claude.exe"), b"previous exe").unwrap();
        archive.rewind().unwrap();
        overwrite_installation(archive, root, release.pin).unwrap();
        assert!(release.pin.matches(&root.join("Claude.exe")));
    }
}
