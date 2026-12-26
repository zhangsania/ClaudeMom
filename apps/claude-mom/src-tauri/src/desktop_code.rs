use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::REPARSE_POINT;
use crate::download::{Package, Report};

const VERSION: &str = "2.1.354";
const ARCHIVE_BYTES: u64 = 133_244_463;
const ARCHIVE_SHA: &str = "3c0bcad9fa80dc5c31343815bd265e524e1b0e1287d127e1da342611ee663047";
const PAYLOAD_BYTES: u64 = 328_441_504;
const PAYLOAD_SHA: &str = "93abcc68fac0d2ae8fd38ad83a4e87318b899e441faf9ab1403632f380bd874f";

pub(crate) fn code_pin() -> (&'static str, &'static str) {
    (VERSION, ARCHIVE_SHA)
}

fn desktop_data() -> Result<PathBuf> {
    let roaming = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("无法定位当前用户的 APPDATA")?;
    ensure!(!roaming.to_string_lossy().starts_with(r"\\"), "不支持重定向的 Desktop 数据目录");
    data_dir(&roaming)
}

pub(super) fn verify_installed() -> Result<()> {
    ensure!(cache_ready(&desktop_data()?.join("claude-code"))?,
        "Claude Code 缓存与锁定版本 {VERSION} 不符，请重新启动以修复");
    Ok(())
}

pub(super) struct Prepared {
    data: PathBuf,
    stage: tempfile::TempDir,
}

impl Prepared {
    pub fn install(self) -> Result<()> {
        ensure!(self.data == desktop_data()?, "Desktop 数据目录已变化");
        replace_cache(&self.data, &self.stage.path().join("claude-code"))?;
        verify_installed()
    }
}

pub(super) fn package() -> Result<Package> {
    use crate::desktop_packages::DOWNLOAD_ORIGIN;
    Ok(Package {
        component: "Code", version: VERSION, url: Url::parse(&format!("{DOWNLOAD_ORIGIN}/code/{VERSION}/windows-x64.exe.zst"))?,
        bytes: ARCHIVE_BYTES, sha256: ARCHIVE_SHA,
    })
}

pub(super) async fn prepare(report: Report<'_>, package: Package) -> Result<Option<Prepared>> {
    package.stage(report, "check");
    let (data, ready) = tauri::async_runtime::spawn_blocking(move || {
        let data = desktop_data()?;
        let ready = cache_ready(&data.join("claude-code"))?;
        Ok::<_, anyhow::Error>((data, ready))
    })
    .await??;
    if ready {
        return Ok(None);
    }

    let mut archive = package.download(tempfile::tempfile_in(&data)?, report).await?;
    package.stage(report, "install");
    tauri::async_runtime::spawn_blocking(move || {
        archive.seek(SeekFrom::Start(0))?;
        let stage = tempfile::tempdir_in(&data)?;
        let prepared = stage.path().join("claude-code");
        stage_cache(archive, &prepared, PAYLOAD_BYTES, PAYLOAD_SHA)?;
        Ok(Some(Prepared { data, stage }))
    })
    .await?
}

fn data_dir(roaming: &Path) -> Result<PathBuf> {
    ensure_dir(roaming)?;
    let roaming = roaming.canonicalize()?;
    let data = roaming.join("Claude");
    match fs::symlink_metadata(&data) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&data)?,
        Err(error) => return Err(error.into()),
    }
    ensure_dir(&data)?;
    ensure!(data.canonicalize()? == data, "Claude 数据目录超出当前用户目录");
    Ok(data)
}

fn ensure_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
        "不是普通目录：{}", path.display()
    );
    Ok(())
}

fn only_entry(dir: &Path, name: &str) -> Result<bool> {
    let mut entries = fs::read_dir(dir)?;
    let Some(entry) = entries.next().transpose()? else { return Ok(false) };
    Ok(entry.file_name() == name && entries.next().transpose()?.is_none())
}

fn cache_ready(cache: &Path) -> Result<bool> {
    match fs::symlink_metadata(cache) {
        Ok(_) => ensure_dir(cache)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let version = cache.join(VERSION);
    let build = version.join(&ARCHIVE_SHA[..12]);
    if !only_entry(cache, VERSION)? {
        return Ok(false);
    }
    ensure_dir(&version)?;
    if !only_entry(&version, &ARCHIVE_SHA[..12])? {
        return Ok(false);
    }
    ensure_dir(&build)?;
    let verified = marker(&build.join(".verified"), 128)?;
    let payload = marker(&build.join(".payload"), 512)?;
    let payload = payload.as_deref().and_then(|data| serde_json::from_str::<Value>(data).ok());
    if verified.as_deref().map(str::trim) != Some(ARCHIVE_SHA)
        || !payload.is_some_and(|value| value["sha256"] == PAYLOAD_SHA && value["size"] == PAYLOAD_BYTES)
    {
        return Ok(false);
    }
    let binary = build.join("claude.exe");
    let Some(file) = regular_file(&binary, PAYLOAD_BYTES)? else { return Ok(false) };
    if file.metadata()?.len() != PAYLOAD_BYTES {
        return Ok(false);
    }
    let mut hash = Sha256::new();
    io::copy(&mut file.take(PAYLOAD_BYTES + 1), &mut hash)?;
    Ok(format!("{:x}", hash.finalize()) == PAYLOAD_SHA)
}

fn regular_file(path: &Path, limit: u64) -> Result<Option<File>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && meta.file_attributes() & REPARSE_POINT == 0,
        "不是普通文件：{}", path.display()
    );
    if meta.len() > limit {
        return Ok(None);
    }
    Ok(Some(File::open(path)?))
}

fn marker(path: &Path, limit: u64) -> Result<Option<String>> {
    let Some(file) = regular_file(path, limit)? else { return Ok(None) };
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    Ok(String::from_utf8(bytes).ok().filter(|text| text.len() as u64 <= limit))
}

fn stage_cache(archive: impl Read, prepared: &Path, bytes: u64, sha256: &str) -> Result<()> {
    let build = prepared.join(VERSION).join(&ARCHIVE_SHA[..12]);
    fs::create_dir_all(&build)?;
    let mut decoder = zstd::stream::read::Decoder::new(archive)?.take(bytes + 1);
    let mut binary = File::create(build.join("claude.exe"))?;
    let mut hash = Sha256::new();
    let mut remaining = bytes;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = decoder.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        ensure!(n as u64 <= remaining, "Claude Code 解压超过预期大小");
        remaining -= n as u64;
        hash.update(&buffer[..n]);
        binary.write_all(&buffer[..n])?;
    }
    ensure!(remaining == 0 && format!("{:x}", hash.finalize()) == sha256,
        "Claude Code 解压后未通过完整性校验");
    binary.sync_all()?;
    fs::write(build.join(".payload"), json!({ "sha256": sha256, "size": bytes }).to_string())?;
    fs::write(build.join(".verified"), ARCHIVE_SHA)?;
    Ok(())
}

fn replace_cache(data: &Path, prepared: &Path) -> Result<()> {
    ensure_dir(data)?;
    ensure!(data.canonicalize()? == data, "Claude 数据目录已变化");
    let cache = data.join("claude-code");
    match fs::symlink_metadata(&cache) {
        Ok(_) => {
            ensure_dir(&cache)?;
            ensure!(cache.canonicalize()? == cache, "Claude Code 缓存路径已变化");
            let previous = tempfile::tempdir_in(data)?;
            let backup = previous.path().join("previous");
            fs::rename(&cache, &backup).context("无法移出旧 Claude Code 缓存，请完全退出 Claude")?;
            if let Err(error) = fs::rename(prepared, &cache) {
                if fs::rename(&backup, &cache).is_err() {
                    anyhow::bail!("旧 Claude Code 缓存已保留在 {}", previous.keep().display());
                }
                return Err(error).context("无法写入已校验的 Claude Code 缓存");
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::rename(prepared, cache).context("无法写入已校验的 Claude Code 缓存")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn embedded_engine_and_desktop_must_match() {
        use crate::desktop_packages::{DESKTOP_VERSION, package_for};
        let code = &package_for(DESKTOP_VERSION, "win32-x64").unwrap()["code"];
        assert_eq!(code["version"], VERSION);
        assert_eq!(code["sdk"], "0.3.354");
        assert_eq!(code["bytes"], ARCHIVE_BYTES);
        assert_eq!(code["sha256"], ARCHIVE_SHA);
        assert_eq!(code["payloadBytes"], PAYLOAD_BYTES);
        assert_eq!(code["payloadSha256"], PAYLOAD_SHA);
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(dir.path()).unwrap();
        let cache = data.join("claude-code");
        fs::create_dir_all(cache.join("2.1.325")).unwrap();
        fs::create_dir_all(cache.join("2.1.335")).unwrap();
        fs::write(data.join("session-example"), "untouched").unwrap();
        (dir, data, cache)
    }

    #[test]
    fn invalid_payload_is_not_published_and_old_cache_remains() {
        let (_dir, data, cache) = setup();
        let stage = tempfile::tempdir_in(&data).unwrap();
        let payload = zstd::stream::encode_all(Cursor::new(b"fixture"), 1).unwrap();
        assert!(stage_cache(Cursor::new(payload.clone()), stage.path(), 7, PAYLOAD_SHA).is_err());
        assert!(stage_cache(Cursor::new(payload), stage.path(), 1, PAYLOAD_SHA).is_err());
        assert!(cache.join("2.1.335").is_dir());
    }

    #[test]
    fn failed_swap_preserves_existing_cache() {
        let (_dir, data, cache) = setup();
        assert!(replace_cache(&data, &data.join("missing")).is_err());
        assert!(cache.join("2.1.335").is_dir());
        assert_eq!(fs::read(data.join("session-example")).unwrap(), b"untouched");
    }

    #[test]
    fn verified_replacement_removes_old_versions_without_backup() {
        let (_dir, data, cache) = setup();
        assert!(!cache_ready(&cache).unwrap());
        let stage = tempfile::tempdir_in(&data).unwrap();
        let prepared = stage.path().join("claude-code");
        let binary = b"fixture";
        let sha = format!("{:x}", Sha256::digest(binary));
        let payload = zstd::stream::encode_all(Cursor::new(binary), 1).unwrap();
        stage_cache(Cursor::new(payload), &prepared, binary.len() as u64, &sha).unwrap();
        replace_cache(&data, &prepared).unwrap();
        drop(stage);
        assert!(only_entry(&cache, VERSION).unwrap());
        let build = cache.join(VERSION).join(&ARCHIVE_SHA[..12]);
        assert_eq!(fs::read(build.join("claude.exe")).unwrap(), binary);
        assert_eq!(fs::read_to_string(build.join(".verified")).unwrap(), ARCHIVE_SHA);
        assert_eq!(fs::read_to_string(data.join("session-example")).unwrap(), "untouched");
        assert_eq!(fs::read_dir(data).unwrap().count(), 2);
    }

    #[test]
    #[ignore = "requires an existing offline copy of the official Code archive"]
    fn installs_the_official_archive_and_recognizes_a_clean_cache() {
        let (_dir, data, cache) = setup();
        let stage = tempfile::tempdir_in(&data).unwrap();
        let prepared = stage.path().join("claude-code");
        let mut archive = File::open(std::env::var_os("CLAUDEMOM_OFFLINE_CODE").unwrap()).unwrap();
        assert_eq!(archive.metadata().unwrap().len(), ARCHIVE_BYTES);
        let mut hash = Sha256::new();
        io::copy(&mut archive, &mut hash).unwrap();
        assert_eq!(format!("{:x}", hash.finalize()), ARCHIVE_SHA);
        archive.rewind().unwrap();
        stage_cache(archive, &prepared, PAYLOAD_BYTES, PAYLOAD_SHA).unwrap();
        replace_cache(&data, &prepared).unwrap();
        assert!(cache_ready(&cache).unwrap());
        fs::create_dir(cache.join("2.1.335")).unwrap();
        assert!(!cache_ready(&cache).unwrap());
    }
}
