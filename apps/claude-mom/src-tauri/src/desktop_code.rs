use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{REPARSE_POINT, download_client, download_package};

const VERSION: &str = "2.1.334";
const DOWNLOAD_URL: &str =
    "https://downloads.claude.ai/claude-code-releases/2.1.334/win32-x64/claude.exe.zst";
const ARCHIVE_BYTES: u64 = 150_220_934;
const ARCHIVE_SHA: &str = "1e0f0968ccce1f176eb083546454e3d9259ad0c8f24d218982a211851a0c8a21";
const PAYLOAD_BYTES: u64 = 419_112_096;
const PAYLOAD_SHA: &str = "2d475c75332dfeb351a5b3596afdef2d9c9a221364b8c975c52bf350a3f62886";

pub(super) async fn prepare(verify_desktop: impl Fn() -> Result<()> + Send + 'static) -> Result<()> {
    let (data, ready, verify_desktop) = tauri::async_runtime::spawn_blocking(move || {
        verify_desktop()?;
        let roaming = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .context("无法定位当前用户的 APPDATA")?;
        let data = data_dir(&roaming)?;
        let ready = cache_ready(&data.join("claude-code"))?;
        Ok::<_, anyhow::Error>((data, ready, verify_desktop))
    })
    .await??;
    if ready {
        return Ok(());
    }

    let mut archive = tokio::fs::File::from_std(tempfile::tempfile_in(&data)?);
    download_package(
        &download_client()?,
        Url::parse(DOWNLOAD_URL)?,
        ARCHIVE_BYTES,
        ARCHIVE_SHA,
        &mut archive,
    )
    .await?;
    let mut archive = archive.into_std().await;
    tauri::async_runtime::spawn_blocking(move || {
        archive.seek(SeekFrom::Start(0))?;
        let stage = tempfile::tempdir_in(&data)?;
        let prepared = stage.path().join("claude-code");
        stage_cache(archive, &prepared, PAYLOAD_BYTES, PAYLOAD_SHA)?;
        verify_desktop()?;
        replace_cache(&data, &prepared)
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
            fs::remove_dir_all(&cache).context("无法删除旧 Claude Code 缓存")?;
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
