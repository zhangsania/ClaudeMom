use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use crate::desktop_packages::{DESKTOP_VERSION, DOWNLOAD_ORIGIN, desktop_package, package_for};
use crate::download::{Package, Report};

const PLATFORM: &str = "darwin-arm64";
const CODE_VERSION: &str = "2.1.354";
const CODE_SHA: &str = "b8afcb8ba8716f0b7a743747088b3715735c8fbff08da877e0b441d30d606db7";
const CODE_BIN: &str = "claude.app/Contents/MacOS/claude";
const CODE_EXE_SHA: &str = "288bf481ba4bbe151347ef4810cc6c9b64529193197d7c0bb55c1ad9651600be";
const TAR_BYTES: u64 = 339_650_560;

pub(crate) fn code_pin() -> (&'static str, &'static str) {
    (CODE_VERSION, CODE_SHA)
}

fn home() -> Result<PathBuf> {
    ensure!(cfg!(target_arch = "aarch64"), "自动安装需要 Apple Silicon 版 YClaude");
    let dirs = directories::BaseDirs::new().context("无法定位用户目录")?;
    Ok(dirs.home_dir().to_owned())
}

fn app_path(home: &Path) -> PathBuf {
    home.join("Applications/YClaude").join(format!("Desktop-{DESKTOP_VERSION}")).join("Claude.app")
}

pub(crate) fn managed_app() -> Result<PathBuf> {
    Ok(app_path(&home()?))
}

fn code_path(home: &Path) -> PathBuf {
    home.join("Library/Application Support/Claude/claude-code")
        .join(CODE_VERSION).join(&CODE_SHA[..12])
}

fn code_package() -> Result<Package> {
    let code = &package_for(DESKTOP_VERSION, PLATFORM).context("缺少 Mac 版本清单")?["code"];
    ensure!(code["sha256"] == CODE_SHA && code["version"] == CODE_VERSION, "Mac Code 版本不匹配");
    Ok(Package {
        component: "Code",
        version: CODE_VERSION,
        url: reqwest::Url::parse(&format!("{DOWNLOAD_ORIGIN}/static/{DESKTOP_VERSION}/objects/{CODE_SHA}"))?,
        bytes: code["bytes"].as_u64().filter(|size| *size > 0).context("缺少 Code 安装包大小")?,
        sha256: CODE_SHA,
    })
}

fn matches_file(path: &Path, sha: &str) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) { return false; }
    let Ok(mut file) = File::open(path) else { return false };
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash).is_ok() && format!("{:x}", hash.finalize()) == sha
}

fn signed(path: &Path) -> bool {
    Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"])
        .arg(path).status().is_ok_and(|status| status.success())
}

fn desktop_ready(app: &Path) -> bool {
    let Some(entry) = package_for(DESKTOP_VERSION, PLATFORM) else { return false };
    let Some(asar_sha) = entry["appAsarSha256"].as_str() else { return false };
    matches_file(&app.join("Contents/Info.plist"), "f136694b31aba0ec0bcfee030dbff9daa3d047382a102acf29e4fc9c64f00def")
        && matches_file(&app.join("Contents/MacOS/Claude"), "963811a07ac720c12a055431593682a87144917e06cc428a1bdc734d77cbc610")
        && matches_file(&app.join("Contents/Resources/app.asar"), asar_sha)
        && matches_file(&app.join("Contents/Resources/ion-dist.asar"), "36cbbf6c51c702d4a2ebef385d252a3cc8789025b8ba8bb4112cbc14f1e0a312")
        && signed(app)
}

fn code_ready(dir: &Path) -> bool {
    let marker = dir.join(".verified");
    fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && m.len() == 64)
        && fs::read_to_string(marker).is_ok_and(|s| s == CODE_SHA)
        && matches_file(&dir.join(CODE_BIN), CODE_EXE_SHA)
        && signed(&dir.join("claude.app"))
}

pub(crate) fn verify_launch(source: &Path) -> Result<()> {
    let root = home()?;
    ensure!(source == app_path(&root) && desktop_ready(source) && code_ready(&code_path(&root)),
        "Desktop 或 Code 未通过校验，请重新安装");
    Ok(())
}

// Never follow a symlink to a different profile or replace a system application.
fn ensure_parent(root: &Path, target: &Path) -> Result<PathBuf> {
    let parent = target.parent().context("无效的安装路径")?;
    let mut dir = root.to_owned();
    for part in parent.strip_prefix(root)?.components() {
        ensure!(matches!(part, std::path::Component::Normal(_)), "无效的安装目录");
        dir.push(part);
        if !dir.try_exists()? { fs::create_dir(&dir)?; }
        ensure!(fs::symlink_metadata(&dir)?.is_dir(), "安装目录不能是符号链接");
    }
    match fs::symlink_metadata(target) {
        Ok(meta) => ensure!(meta.is_dir(), "目标不是普通目录"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(dir)
}

struct Staged {
    dir: tempfile::TempDir,
    target: PathBuf,
}

impl Staged {
    fn new(root: &Path, target: &Path) -> Result<Self> {
        let parent = ensure_parent(root, target)?;
        Ok(Self { dir: tempfile::tempdir_in(parent)?, target: target.to_owned() })
    }

    fn publish(self, root: &Path) -> Result<()> {
        ensure_parent(root, &self.target)?;
        let previous = self.dir.path().join("previous");
        let replace = self.target.try_exists()?;
        if replace { fs::rename(&self.target, &previous)?; }
        if let Err(error) = fs::rename(self.dir.path().join("ready"), &self.target) {
            if replace && fs::rename(&previous, &self.target).is_err() {
                anyhow::bail!("安装未完成，旧版本保留在 {}", self.dir.keep().display());
            }
            return Err(error.into());
        }
        Ok(())
    }
}

fn unpack_desktop(dir: &Path) -> Result<()> {
    let status = Command::new("/usr/bin/ditto").args(["-x", "-k"])
        .arg(dir.join("package")).arg(dir.join("desktop")).status()?;
    let app = dir.join("desktop/Claude.app");
    ensure!(status.success() && desktop_ready(&app), "Mac Desktop 安装包或签名校验失败");
    fs::rename(app, dir.join("ready"))?;
    Ok(())
}

fn decode_code(archive: File, output: &mut File) -> Result<()> {
    let mut stream = zstd::stream::read::Decoder::new(archive)?.take(TAR_BYTES + 1);
    ensure!(io::copy(&mut stream, output)? == TAR_BYTES, "Code 解压大小不匹配");
    Ok(())
}

fn unpack_code(dir: &Path) -> Result<()> {
    let tar = dir.join("code.tar");
    decode_code(File::open(dir.join("package"))?, &mut File::create(&tar)?)?;
    let ready = dir.join("ready");
    fs::create_dir(&ready)?;
    let status = Command::new("/usr/bin/tar").arg("-xf").arg(tar).arg("-C").arg(&ready).status()?;
    ensure!(status.success(), "无法解压 Mac Code 安装包");
    fs::write(ready.join(".verified"), CODE_SHA)?;
    ensure!(code_ready(&ready), "Mac Code 文件或签名校验失败");
    Ok(())
}

async fn prepare(root: &Path, target: &Path, package: Package, report: Report<'_>,
                 ready: fn(&Path) -> bool, unpack: fn(&Path) -> Result<()>) -> Result<Option<Staged>> {
    package.stage(report, "check");
    let stage = Staged::new(root, target)?;
    let path = target.to_owned();
    if tauri::async_runtime::spawn_blocking(move || ready(&path)).await? { return Ok(None); }
    let archive = File::create_new(stage.dir.path().join("package"))?;
    drop(package.download(archive, report).await?);
    package.stage(report, "install");
    let dir = stage.dir.path().to_owned();
    tauri::async_runtime::spawn_blocking(move || unpack(&dir)).await??;
    Ok(Some(stage))
}

pub(crate) async fn prepare_installation(report: Report<'_>) -> Result<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.try_lock().context("正在准备 Claude Desktop，请稍候")?;
    let root = home()?;
    tauri::async_runtime::spawn_blocking(claude_local::ensure_desktop_stopped).await??;
    let desktop = prepare(&root, &app_path(&root), desktop_package(PLATFORM)?, report, desktop_ready, unpack_desktop).await?;
    let code = prepare(&root, &code_path(&root), code_package()?, report, code_ready, unpack_code).await?;
    tauri::async_runtime::spawn_blocking(move || {
        claude_local::ensure_desktop_stopped()?;
        if let Some(cache) = code { cache.publish(&root)?; }
        if let Some(app) = desktop { app.publish(&root)?; }
        verify_launch(&app_path(&root))
    }).await??;
    desktop_package(PLATFORM)?.stage(report, "ready");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_installs_in_user_directories_without_replacing_personal_app() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let target = app_path(root);
        let first = Staged::new(root, &target).unwrap();
        let original = root.join("Applications/Claude.app");
        fs::write(&original, "untouched").unwrap();
        fs::create_dir(first.dir.path().join("ready")).unwrap();
        first.publish(root).unwrap();
        fs::write(target.join("previous"), "preserved").unwrap();
        let broken = Staged::new(root, &target).unwrap();
        assert!(broken.publish(root).is_err());
        assert_eq!(fs::read_to_string(target.join("previous")).unwrap(), "preserved");
        assert_eq!(fs::read_to_string(&original).unwrap(), "untouched");
        assert!(!desktop_ready(&target));
        let code = code_package().unwrap();
        assert_eq!(code.version, "2.1.354");
        assert_eq!(code.bytes, 120487424);
        assert!(code.url.path().ends_with(CODE_SHA));
        assert!(code_path(root).ends_with("claude-code/2.1.354/b8afcb8ba871"));
        assert!(!code_ready(&code_path(root)));
    }

    #[test]
    #[ignore = "requires the verified offline macOS Desktop ZIP and Code app tar.zst"]
    fn offline_macos_packages() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let desktop = std::env::var_os("YCLAUDE_MAC_ZIP").unwrap();
        let code = std::env::var_os("YCLAUDE_MAC_CODE").unwrap();
        assert!(matches_file(Path::new(&desktop), desktop_package(PLATFORM).unwrap().sha256));
        assert!(matches_file(Path::new(&code), CODE_SHA));
        #[cfg(windows)]
        {
            let mut tar = tempfile::tempfile().unwrap();
            decode_code(File::open(code).unwrap(), &mut tar).unwrap();
            use std::io::Seek;
            tar.rewind().unwrap();
            let mut digest = Sha256::new();
            io::copy(&mut tar, &mut digest).unwrap();
            assert_eq!(format!("{:x}", digest.finalize()), "b311dafe3cb89c36eb1c0dbee48d1b9886839a5c53d33ddcbc110ae74a450cf1");
            assert!(!app_path(root).exists());
        }
        #[cfg(target_os = "macos")]
        {
            let app = Staged::new(root, &app_path(root)).unwrap();
            let cache = Staged::new(root, &code_path(root)).unwrap();
            fs::copy(desktop, app.dir.path().join("package")).unwrap();
            fs::copy(code, cache.dir.path().join("package")).unwrap();
            unpack_desktop(app.dir.path()).unwrap();
            unpack_code(cache.dir.path()).unwrap();
            cache.publish(root).unwrap();
            app.publish(root).unwrap();
            assert!(desktop_ready(&app_path(root)));
            assert!(code_ready(&code_path(root)));
        }
    }
}
