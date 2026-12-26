use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use claude_local::desktop::WindowsDesktopPin;
use sha2::{Digest, Sha256};

use crate::download::Report;
use crate::desktop_packages::{self, DESKTOP_VERSION};
#[path = "desktop_code.rs"]
mod desktop_code;
pub(crate) use desktop_code::code_pin;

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

fn same_release(installed: &str, target: &str) -> bool {
    version_parts(installed).zip(version_parts(target))
        .is_some_and(|(installed, target)| installed == target)
}

pub(crate) async fn prepare_installation(report: Report<'_>) -> Result<()> {
    static UPDATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _update = UPDATE_LOCK.try_lock().context("正在准备 Claude Desktop，请稍候")?;
    prepare_packages(
        report,
        desktop_packages::desktop_package("win32-x64")?,
        desktop_code::package()?,
        claude_local::windows_desktop_installation_for_update,
    ).await
}

type Installation = (PathBuf, String);

const NATIVE_BINDING: &str =
    "resources/app.asar.unpacked/node_modules/@ant/claude-native/claude-native-binding.node";

// The two discovery hashes identify the release. A partial extraction can still match both.
// Check every packaged member's size, plus the UI and native binding digests once per preparation.
fn verify_runtime(exe: &Path, verify_contents: bool) -> Result<()> {
    let root = exe.parent().context("无法定位 Desktop 安装目录")?;
    let package = desktop_packages::package_for(DESKTOP_VERSION, "win32-x64").context("缺少 Desktop 版本清单")?;
    let files = package["installedFiles"].as_object().context("缺少 Desktop 文件清单")?;
    ensure!(files.contains_key(NATIVE_BINDING) && files.contains_key("resources/ion-dist.asar"),
        "Desktop 文件清单不完整");
    for (name, size) in files {
        let meta = fs::symlink_metadata(root.join(name))
            .with_context(|| format!("Desktop 文件缺失或不可读：{name}"))?;
        ensure!(meta.is_file() && meta.file_attributes() & REPARSE_POINT == 0,
            "Desktop 文件类型异常：{name}");
        ensure!(Some(meta.len()) == size.as_u64(), "Desktop 文件大小不符：{name}");
    }
    if verify_contents {
        for (name, key) in [("resources/ion-dist.asar", "ionDistSha256"), (NATIVE_BINDING, "nativeBindingSha256")] {
            let mut file = fs::File::open(root.join(name)).with_context(|| format!("无法打开 Desktop 文件：{name}"))?;
            let mut hash = Sha256::new();
            io::copy(&mut file, &mut hash).with_context(|| format!("无法读取 Desktop 文件：{name}"))?;
            ensure!(package[key] == format!("{:x}", hash.finalize()), "Desktop 文件 SHA-256 不符：{name}");
        }
    }
    Ok(())
}

fn verify_installation(current: Option<&Installation>, dest: &Path, pin: WindowsDesktopPin<'_>,
                       verify_contents: bool) -> Result<()> {
    let (path, version) = current.context("安装后未找到 Desktop，请检查 Claude.exe 是否被移除")?;
    ensure!(path == &dest.join("Claude.exe"), "检测到的 Desktop 路径与本次安装目录不一致");
    ensure!(!version.trim().is_empty(), "无法读取 Claude.exe 的产品版本，请检查文件访问权限");
    ensure!(same_release(version, pin.version), "Desktop 版本为 {version}，需要 {}", pin.version);
    verify_runtime(path, verify_contents)?;
    ensure!(pin.matches(path), "Desktop 的 Claude.exe 或 resources/app.asar 未通过 SHA-256 校验");
    Ok(())
}

async fn prepare_packages(
    report: Report<'_>,
    package: crate::download::Package,
    code_package: crate::download::Package,
    detect: impl Fn() -> Result<Option<Installation>> + Copy + Send + 'static,
) -> Result<()> {
    let release = pinned_release().context("缺少适用于本机的 Desktop 和 Code 固定版本")?;
    package.stage(report, "check");
    let local = local_root()?;
    let initial = tauri::async_runtime::spawn_blocking(detect).await??;
    let dest = target_for_installation(&local, initial.as_ref(), release.pin)?;
    let needs_repair = {
        let exe = dest.join("Claude.exe");
        !initial.as_ref().is_some_and(|(source, version)| {
            *source == exe && same_release(version, release.pin.version)
        }) ||
            !tauri::async_runtime::spawn_blocking(move || {
                verify_runtime(&exe, true).is_ok() && release.pin.matches(&exe)
            }).await?
    };
    let archive = if needs_repair {
        Some(package.download(tempfile::tempfile()?, report).await?)
    } else {
        None
    };
    // Validate both packages before replacing any files in the active installation.
    let code = desktop_code::prepare(report, code_package).await?;
    if let Some(archive) = archive {
        package.stage(report, "install");
        let target = dest.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let current = detect()?;
            ensure!(current == initial, "Claude 安装或版本已变化，请重试");
            ensure!(target_for_installation(&local, current.as_ref(), release.pin)? == target,
                "Claude 安装路径已变化");
            overwrite_installation(archive, &target, release.pin)
        }).await??;
    }
    package.stage(report, "check");
    tauri::async_runtime::spawn_blocking(move || {
        verify_installation(detect()?.as_ref(), &dest, release.pin, needs_repair)?;
        if let Some(prepared) = code {
            prepared.install()?;
        }
        Ok::<(), anyhow::Error>(())
    }).await??;
    package.stage(report, "ready");
    Ok(())
}

fn local_root() -> Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        .filter(|path| path.is_absolute()).context("无法定位 Windows 当前用户的安装目录")
}

fn target_for_installation(local: &Path, current: Option<&Installation>, pin: WindowsDesktopPin<'_>) -> Result<PathBuf> {
    match current {
        Some((source, version)) => installation_target(local, source, version, pin),
        None => managed_install_dir(local, pin),
    }
}

fn installation_target(local: &Path, source: &Path, installed: &str, pin: WindowsDesktopPin<'_>) -> Result<PathBuf> {
    if (needs_update(installed, pin.version) || same_release(installed, pin.version))
        && let Some(dest) = standalone_install_dir(local, source)?
    {
        return Ok(dest);
    }
    managed_install_dir(local, pin)
}

// A clean machine, Store installation or newer Desktop uses the same per-user copy.
fn managed_install_dir(local: &Path, pin: WindowsDesktopPin<'_>) -> Result<PathBuf> {
    let managed = claude_local::desktop::windows_pinned_install_dir(local, pin.version);
    let mut dir = local.to_path_buf();
    for part in managed.strip_prefix(local)?.components() {
        dir.push(part);
        if !dir.try_exists()? {
            fs::create_dir(&dir)?;
        }
        let meta = fs::symlink_metadata(&dir)?;
        ensure!(meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0, "固定版安装路径不是普通目录");
    }
    Ok(managed)
}

pub(crate) fn verify_launch(source: &Path) -> Result<()> {
    let pin = pinned_release().context("缺少 Windows 固定版本")?.pin;
    let local = local_root()?;
    let managed = claude_local::desktop::windows_pinned_install_dir(&local, pin.version);
    ensure!(source == managed.join("Claude.exe") || standalone_install_dir(&local, source)?.is_some(),
        "实际启动路径与固定版不符");
    verify_runtime(source, false)?;
    ensure!(pin.matches(source), "Desktop 的 Claude.exe 或 resources/app.asar 未通过 SHA-256 校验");
    desktop_code::verify_installed()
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


fn overwrite_installation(reader: impl io::Read + io::Seek, destination: &Path, pin: WindowsDesktopPin<'_>) -> Result<()> {
    // Keep the extended Windows path prefix for deep package members and atomic renames.
    let destination = fs::canonicalize(destination)?;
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
        // The pinned MSIX uses %40 in ZIP entries for the literal @ in AppxBlockMap.xml.
        // Keep encoded separators and dot segments untouched.
        let member = enclosed.strip_prefix("app")?.to_str().context("无效的安装包文件名")?;
        let decoded = member.replace("%40", "@");
        let relative = Path::new(&decoded);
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
        let target = installation_file(&destination, &relative)?;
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
    use std::sync::Mutex;
    use reqwest::Url;
    use crate::download::Package;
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

    fn read_version(exe: &Path) -> Result<String> {
        use claude_local::desktop::{PROBE_TIMEOUT, app_version};
        app_version(exe, "", std::time::Instant::now() + PROBE_TIMEOUT)
    }

    #[test]
    fn installation_errors_identify_the_failed_check() {
        let dest = Path::new("fixture");
        let exe = dest.join("Claude.exe");
        let pin = fixture_pin("exe", "asar");
        for (current, reason) in [
            (None, "未找到"),
            (Some((PathBuf::from("other/Claude.exe"), DESKTOP_VERSION.into())), "路径"),
            (Some((exe.clone(), String::new())), "无法读取"),
            (Some((exe, "19.39161.8".into())), "19.39161.8"),
        ] {
            let e = verify_installation(current.as_ref(), dest, pin, true).unwrap_err();
            assert!(e.to_string().contains(reason), "{e}");
        }
    }

    #[test]
    #[ignore = "requires an explicitly selected, unpacked standalone Windows installation"]
    fn verify_standalone_files_read_only() {
        let local = PathBuf::from(std::env::var_os("YCLAUDE_STANDALONE_ROOT").unwrap());
        let exe = local.join("Programs/Claude/Claude.exe");
        let dest = standalone_install_dir(&local, &exe).unwrap().unwrap();
        let version = read_version(&exe).unwrap();
        assert_eq!(version, DESKTOP_VERSION);
        let pin = pinned_release().unwrap().pin;
        verify_installation(Some(&(exe, version)), &dest, pin, true).unwrap();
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
    fn first_install_uses_private_directory_and_can_resume() {
        let root = tempfile::tempdir().unwrap();
        let (exe, asar) = (sha256(EXE), sha256(ASAR));
        let pin = fixture_pin(&exe, &asar);
        let target = target_for_installation(root.path(), None, pin).unwrap();
        assert_eq!(target, claude_local::desktop::windows_pinned_install_dir(root.path(), DESKTOP_VERSION));
        assert!(overwrite_installation(Cursor::new(b"partial"), &target, pin).is_err());
        assert!(!target.join("Claude.exe").exists());
        overwrite_installation(Cursor::new(fixture_package()), &target, pin).unwrap();
        let current = (target.join("Claude.exe"), DESKTOP_VERSION.to_string());
        assert!(pin.matches(&current.0));
        assert_eq!(target_for_installation(root.path(), Some(&current), pin).unwrap(), target);
        assert!(!root.path().join("Programs/Claude").exists());
    }

    #[test]
    fn first_install_refuses_a_non_directory_target() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Programs"), b"untouched").unwrap();
        assert!(target_for_installation(root.path(), None, fixture_pin("", "")).is_err());
        assert_eq!(fs::read(root.path().join("Programs")).unwrap(), b"untouched");
    }

    #[test]
    fn only_versions_below_the_target_are_eligible() {
        assert!(needs_update("5.11492.5", DESKTOP_VERSION));
        assert!(needs_update("6.28899.6", DESKTOP_VERSION));
        assert!(needs_update("18.19841.0.99", DESKTOP_VERSION));
        assert!(needs_update("19.39161.4.0", DESKTOP_VERSION));
        assert!(!needs_update(DESKTOP_VERSION, DESKTOP_VERSION));
        assert!(!needs_update("19.39161.7.0", DESKTOP_VERSION));
        assert!(!needs_update("19.39161.7.1", DESKTOP_VERSION));
        assert!(!needs_update("18.19841", DESKTOP_VERSION));
        assert!(!needs_update("", DESKTOP_VERSION));
        assert!(same_release("19.39161.7.0", DESKTOP_VERSION));
        assert!(!same_release("19.39161.7.1", DESKTOP_VERSION));
        assert!(!same_release("18.19841.2", DESKTOP_VERSION));
    }

    #[test]
    fn newer_unknown_and_store_versions_are_not_used_or_downgraded() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path();
        let dest = local.join("Programs/Claude");
        let source = dest.join("Claude.exe");
        fs::create_dir_all(&dest).unwrap();
        fs::write(&source, b"personal installation").unwrap();
        let pin = fixture_pin("exe", "asar");
        let managed = claude_local::desktop::windows_pinned_install_dir(local, DESKTOP_VERSION);
        for version in ["20.0.1", "unknown", "19.39161.7.1"] {
            assert_eq!(installation_target(local, &source, version, pin).unwrap(), managed);
        }
        assert_eq!(installation_target(local, &local.join("WindowsApps/Claude.exe"), DESKTOP_VERSION, pin).unwrap(), managed);
        assert_eq!(installation_target(local, &source, "5.11492.5", pin).unwrap(), dest);
        assert_eq!(installation_target(local, &source, DESKTOP_VERSION, pin).unwrap(), dest);
        assert_eq!(fs::read(&source).unwrap(), b"personal installation");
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
        assert_eq!(url.host_str(), Some("download.yueziyue.uk"));
        assert_eq!(url.port(), Some(8443));
        assert_eq!(url.path(), "/yclaude/desktop/19.39161.7/windows-x64.msix");
        assert!(url.path().ends_with(".msix"));

        let package = fixture_package();
        let checksum = Box::leak(sha256(&package).into_boxed_str());
        for case in ["recover", "changed", "redirect"] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!("http://{}/fixture", server.local_addr().unwrap())).unwrap();
            let body = package.clone();
            let worker = std::thread::spawn(move || {
                for attempt in 1..=3 {
                    let (mut stream, _) = server.accept().unwrap();
                    stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                    assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
                    if case == "redirect" {
                        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    } else {
                        let mut bytes = body.clone();
                        if case == "changed" || attempt == 1 {
                            bytes[0] ^= 1;
                        }
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
                        stream.write_all(&bytes).unwrap();
                        if case == "recover" && attempt == 2 { return; }
                    }
                }
            });
            let events = Mutex::new(Vec::new());
            let descriptor = Package {
                component: "Desktop", version: DESKTOP_VERSION, url,
                bytes: package.len() as u64, sha256: checksum,
            };
            let result = descriptor.download(tempfile::tempfile().unwrap(), &|p| events.lock().unwrap().push(p)).await;
            worker.join().unwrap();
            let events = events.into_inner().unwrap();
            assert_eq!(events[0].bytes, 0);
            assert_eq!(events.iter().filter(|p| p.phase == "retry").count(), if case == "recover" { 1 } else { 2 });
            assert!(events.iter().all(|p| p.bytes <= p.total));
            if case == "recover" {
                let last = events.last().unwrap();
                assert_eq!((last.attempt, last.bytes), (2, last.total));
                let mut actual = Vec::new();
                result.unwrap().read_to_end(&mut actual).unwrap();
                assert_eq!(actual, package);
            } else {
                assert!(result.is_err());
                assert!(!events.iter().any(|p| p.bytes == p.total));
            }
        }
    }

    #[tokio::test]
    async fn download_resets_partial_data_and_rejects_permanent_errors() {
        use std::time::{Duration, Instant};

        let payload = b"12345678";
        let checksum = Box::leak(sha256(payload).into_boxed_str());
        let valid = "200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n1234\r\n4\r\n5678\r\n0\r\n\r\n";
        for (name, responses, success) in [
            ("interrupted", vec!["200 OK\r\nContent-Length: 8\r\n\r\n1234", valid], true),
            ("retry", vec!["503 Unavailable\r\nContent-Length: 0\r\n\r\n", valid], true),
            ("wrong size", vec!["200 OK\r\nContent-Length: 4\r\n\r\n1234"; 3], false),
            ("too large", vec!["200 OK\r\n\r\n123456789"; 3], false),
            ("not found", vec!["404 Not Found\r\nContent-Length: 0\r\n\r\n"], false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!("http://{}/package", listener.local_addr().unwrap())).unwrap();
            let attempts = responses.len();
            let worker = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                for response in responses {
                    let mut socket = loop {
                        match listener.accept() {
                            Ok((socket, _)) => break socket,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(e) => panic!("{name} fixture: {e}"),
                        }
                    };
                    socket.set_nonblocking(false).unwrap();
                    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    assert!(socket.read(&mut [0; 4096]).unwrap() > 0);
                    write!(socket, "HTTP/1.1 {response}").unwrap();
                }
            });
            let events = Mutex::new(Vec::new());
            let descriptor = Package {
                component: "Code", version: "2.1.354", url, bytes: payload.len() as u64, sha256: checksum,
            };
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"stale partial content").unwrap();
            let result = descriptor.download(file, &|p| events.lock().unwrap().push(p)).await;
            worker.join().unwrap();
            let events = events.into_inner().unwrap();
            assert_eq!(result.is_ok(), success, "{name}");
            assert_eq!(events.iter().filter(|p| p.phase == "retry").count(), attempts - 1, "{name}");
            assert_eq!(events.iter().filter(|p| p.bytes == p.total).count(), usize::from(success), "{name}");
            for n in 1..=attempts {
                let bytes: Vec<_> = events.iter().filter(|p| p.phase == "download" && p.attempt as usize == n)
                    .map(|p| p.bytes).collect();
                assert_eq!(bytes.first(), Some(&0), "{name}");
                assert!(bytes.windows(2).all(|w| w[0] < w[1]), "{name}");
            }
            if let Ok(mut file) = result {
                let mut actual = Vec::new();
                file.read_to_end(&mut actual).unwrap();
                assert_eq!(actual, payload, "{name}");
            }
        }
    }

    #[test]
    fn incomplete_desktop_cannot_pass_launch_verification() {
        let temp = tempfile::tempdir().unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in [
            ("app/Claude.exe", EXE),
            ("app/resources/app.asar", ASAR),
            ("app/resources/TrayIconTemplate%402x.png", b"icon".as_slice()),
            ("app/resources/app.asar.unpacked/node_modules/%40ant/claude-native/claude-native-binding.node", b"native".as_slice()),
        ] {
            writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(bytes).unwrap();
        }
        let (exe_hash, asar_hash) = (sha256(EXE), sha256(ASAR));
        let pin = fixture_pin(&exe_hash, &asar_hash);
        overwrite_installation(writer.finish().unwrap(), temp.path(), pin).unwrap();
        let exe = temp.path().join("Claude.exe");
        assert!(pin.matches(&exe));
        assert!(temp.path().join(NATIVE_BINDING).is_file());
        assert!(temp.path().join("resources/TrayIconTemplate@2x.png").is_file());
        assert!(verify_runtime(&exe, false).is_err());
    }

    #[tokio::test]
    #[ignore = "requires isolated, empty APPDATA and LOCALAPPDATA plus both offline archives"]
    async fn first_launch_installs_both_packages_then_reuses_them() {
        let root = PathBuf::from(std::env::var_os("YCLAUDE_TEST_ROOT").unwrap());
        let local = local_root().unwrap();
        let roaming = PathBuf::from(std::env::var_os("APPDATA").unwrap());
        assert_eq!(local, root.join("Local"));
        assert_eq!(roaming, root.join("Roaming"));
        for dir in [&local, &roaming] {
            assert!(fs::read_dir(dir).unwrap().next().is_none());
            assert_eq!(dir.canonicalize().unwrap().parent(), Some(root.canonicalize().unwrap().as_path()));
        }
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let packages = || {
            let mut desktop = desktop_packages::desktop_package("win32-x64").unwrap();
            let mut code = desktop_code::package().unwrap();
            for package in [&mut desktop, &mut code] {
                package.url = Url::parse(&format!("http://{address}{}", package.url.path())).unwrap();
            }
            (desktop, code)
        };
        let worker = std::thread::spawn(move || {
            for (path, variable) in [
                ("/yclaude/desktop/19.39161.7/windows-x64.msix", "CLAUDEMOM_OFFLINE_PACKAGE"),
                ("/yclaude/code/2.1.354/windows-x64.exe.zst", "CLAUDEMOM_OFFLINE_CODE"),
                ("/yclaude/desktop/19.39161.7/windows-x64.msix", "CLAUDEMOM_OFFLINE_PACKAGE"),
            ] {
                let (mut stream, _) = server.accept().unwrap();
                let mut line = String::new();
                io::BufRead::read_line(&mut io::BufReader::new(&stream), &mut line).unwrap();
                assert_eq!(line.trim(), format!("GET {path} HTTP/1.1"));
                let mut file = File::open(std::env::var_os(variable).unwrap()).unwrap();
                let bytes = file.metadata().unwrap().len();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {bytes}\r\nConnection: close\r\n\r\n").unwrap();
                assert_eq!(io::copy(&mut file, &mut stream).unwrap(), bytes);
            }
        });
        // Simulate OS discovery only. Use the real installers and verify the resulting files.
        let detect = || -> Result<Option<Installation>> {
            let exe = claude_local::desktop::windows_pinned_install_dir(&local_root()?, DESKTOP_VERSION)
                .join("Claude.exe");
            if !exe.is_file() { return Ok(None); }
            let version = read_version(&exe)?;
            Ok(Some((exe, version)))
        };
        assert!(detect().unwrap().is_none());
        for (install_desktop, install_code) in [(true, true), (false, false), (true, false)] {
            if install_desktop && !install_code {
                // Reproduce the 0.1.31 ZIP spelling in this test's private installation.
                let (exe, _) = detect().unwrap().unwrap();
                let dir = exe.parent().unwrap();
                let native = dir.join(NATIVE_BINDING);
                let legacy = dir.join(NATIVE_BINDING.replace('@', "%40"));
                fs::create_dir_all(legacy.parent().unwrap()).unwrap();
                fs::rename(&native, &legacy).unwrap();
                assert!(verify_launch(&exe).is_err());
            }
            let events = Mutex::new(Vec::new());
            let (desktop, code) = packages();
            prepare_packages(&|p| events.lock().unwrap().push(p), desktop, code, detect).await.unwrap();
            let events = events.into_inner().unwrap();
            for (component, expected) in [("Desktop", install_desktop), ("Code", install_code)] {
                assert_eq!(events.iter().any(|p| p.component == component && p.phase == "install"), expected);
                assert_eq!(events.iter().any(|p| p.component == component && p.phase == "download" && p.bytes == p.total), expected);
            }
            assert_eq!(events.last().unwrap().phase, "ready");
            verify_launch(&detect().unwrap().unwrap().0).unwrap();
        }
        worker.join().unwrap();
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
        let target = temp.path().join("Win 用户 [测试] & O'Neil/Programs/Claude");
        fs::create_dir_all(&target).unwrap();
        let root = target.as_path();
        fs::write(root.join("Claude.exe"), b"previous exe").unwrap();
        archive.rewind().unwrap();
        overwrite_installation(archive, root, release.pin).unwrap();
        assert!(release.pin.matches(&root.join("Claude.exe")));
        let exe = root.join("Claude.exe");
        let current = (exe.clone(), read_version(&exe).unwrap());
        assert_eq!(current.1, DESKTOP_VERSION);
        verify_installation(Some(&current), root, release.pin, true).unwrap();
        fs::remove_file(root.join("icudtl.dat")).unwrap();
        let error = verify_runtime(&root.join("Claude.exe"), false).unwrap_err();
        assert!(error.to_string().contains("icudtl.dat"));
    }
}
