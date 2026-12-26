use std::io::SeekFrom;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use futures_util::{TryStreamExt, stream};
use reqwest::{Client, Response, StatusCode, Url, header, redirect::Policy};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;

#[cfg(test)]
mod tests;

const ATTEMPTS: u8 = 3;
const CONNECTIONS: usize = 50;
const PART: usize = 1024 * 1024;
const REFRESH: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Progress {
    pub component: &'static str,
    pub version: &'static str,
    pub phase: &'static str,
    pub attempt: u8,
    pub bytes: u64,
    pub total: u64,
    pub bytes_per_second: u64,
}

pub(crate) type Report<'a> = &'a (dyn Fn(Progress) + Sync);

pub(crate) struct Package {
    pub component: &'static str,
    pub version: &'static str,
    pub url: Url,
    pub bytes: u64,
    pub sha256: &'static str,
}

struct Transfer<'a> {
    file: &'a mut File,
    report: Report<'a>,
    progress: Progress,
    last_event: Option<Instant>,
    sample: (Instant, u64),
}

impl Transfer<'_> {
    fn received(&mut self, count: usize) {
        self.progress.bytes += count as u64;
        let now = Instant::now();
        let elapsed = now.duration_since(self.sample.0);
        if elapsed >= Duration::from_secs(1) {
            self.progress.bytes_per_second =
                ((self.progress.bytes - self.sample.1) as f64 / elapsed.as_secs_f64()) as u64;
            self.sample = (now, self.progress.bytes);
        }
        // Only the verified file can publish the final 100% event.
        if self.progress.bytes < self.progress.total
            && self.last_event.is_none_or(|t| now.duration_since(t) >= REFRESH)
        {
            self.last_event = Some(now);
            (self.report)(self.progress);
        }
    }

    async fn verify(&mut self, expected: &str) -> Result<()> {
        self.file.flush().await?;
        ensure!(self.progress.bytes == self.progress.total
            && self.file.metadata().await?.len() == self.progress.total, "安装包大小不符");
        self.file.rewind().await?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 256 * 1024];
        loop {
            let n = self.file.read(&mut buffer).await?;
            if n == 0 { break; }
            hash.update(&buffer[..n]);
        }
        ensure!(format!("{:x}", hash.finalize()) == expected, "安装包 SHA-256 校验失败");
        self.file.rewind().await?;
        (self.report)(self.progress);
        Ok(())
    }
}

fn permanent(error: &anyhow::Error) -> bool {
    error.is::<std::io::Error>()
        || error.downcast_ref::<reqwest::Error>().and_then(|e| e.status())
            .is_some_and(|s| s.is_client_error() && s != StatusCode::REQUEST_TIMEOUT)
}

async fn backoff(attempt: u8) {
    tokio::time::sleep(Duration::from_millis(400 * u64::from(attempt))).await;
}

impl Package {
    fn progress(&self, phase: &'static str, attempt: u8) -> Progress {
        Progress {
            component: self.component, version: self.version, phase, attempt,
            bytes: 0, total: self.bytes, bytes_per_second: 0,
        }
    }

    pub fn stage(&self, report: Report<'_>, phase: &'static str) {
        report(self.progress(phase, 0));
    }

    pub async fn download(&self, output: std::fs::File, report: Report<'_>) -> Result<std::fs::File> {
        #[cfg(test)]
        ensure!(self.url.host_str() == Some("127.0.0.1"), "Only loopback fixtures are allowed");
        // Separate TCP streams avoid sharing one HTTP/2 congestion window. A slow
        // but active transfer must not hit a wall-clock deadline for the whole file.
        let builder = Client::builder().redirect(Policy::none()).http1_only()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(40));
        #[cfg(not(test))]
        let builder = {
            ensure!(
                self.url.as_str().starts_with(&format!("{}/", crate::desktop_packages::DOWNLOAD_ORIGIN)),
                "下载地址不在允许的镜像目录中"
            );
            let ca = reqwest::Certificate::from_pem(include_bytes!(
                "../../../../crates/claude-local/runtime/mirror-ca.pem"
            ))?;
            builder.https_only(true).tls_built_in_root_certs(false).add_root_certificate(ca)
        };
        #[cfg(test)]
        let builder = builder.no_proxy().read_timeout(Duration::from_secs(5));
        let client = builder.build()?;
        let mut file = File::from_std(output);
        for attempt in 1..=ATTEMPTS {
            file.set_len(0).await?;
            file.rewind().await?;
            let progress = self.progress("download", attempt);
            report(progress);
            let mut transfer = Transfer {
                file: &mut file, report, progress, last_event: None, sample: (Instant::now(), 0),
            };
            let result = match self.begin(&client).await {
                Ok(response) if response.status() == StatusCode::PARTIAL_CONTENT
                    && self.bytes > PART as u64 => {
                    // Segment retries are local. Exhausting one must not restart the entire file.
                    self.parallel(&client, response, &mut transfer).await
                        .with_context(|| format!("{} {} 分段下载失败", self.component, self.version))?;
                    self.stage(report, "verify");
                    transfer.verify(self.sha256).await
                }
                Ok(response) => self.sequential(response, &mut transfer).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => return Ok(file.into_std().await),
                Err(error) if permanent(&error) || attempt == ATTEMPTS => {
                    return Err(error).with_context(|| format!(
                        "{} {} 下载失败（已尝试 {attempt} 次）", self.component, self.version
                    ));
                }
                Err(_) => {
                    report(Progress { phase: "retry", ..progress });
                    backoff(attempt).await;
                }
            }
        }
        unreachable!()
    }

    fn request(&self, client: &Client) -> reqwest::RequestBuilder {
        client.get(self.url.clone()).header(header::ACCEPT_ENCODING, "identity")
    }

    async fn begin(&self, client: &Client) -> Result<Response> {
        if self.bytes > PART as u64 {
            // The probe is part zero. If Range is ignored, consume that same 200 body.
            let response = self.request(client).header(header::RANGE, format!("bytes=0-{}", PART - 1))
                .send().await?;
            if !matches!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE | StatusCode::BAD_REQUEST) {
                return Ok(response.error_for_status()?);
            }
        }
        Ok(self.request(client).send().await?.error_for_status()?)
    }

    async fn sequential(&self, mut response: Response, transfer: &mut Transfer<'_>) -> Result<()> {
        ensure!(response.status() == StatusCode::OK, "安装包返回 HTTP {}", response.status());
        ensure!(response.content_length().is_none_or(|n| n == self.bytes), "安装包长度与版本清单不符");
        while let Some(chunk) = response.chunk().await? {
            ensure!(chunk.len() as u64 <= self.bytes - transfer.progress.bytes, "安装包超过固定大小");
            transfer.file.write_all(&chunk).await?;
            transfer.received(chunk.len());
        }
        transfer.verify(self.sha256).await
    }

    async fn parallel(&self, client: &Client, first: Response, transfer: &mut Transfer<'_>) -> Result<()> {
        self.validate_range(&first, 0, PART as u64)?;
        let mut first = Some(first);
        let sink = Mutex::new(transfer);
        // Bound memory to one pending chunk per connection. A free worker takes the
        // next chunk immediately, regardless of the order in which its peers finish.
        let jobs = (0..self.bytes).step_by(PART).map(|start| {
            let end = (start + PART as u64).min(self.bytes);
            Ok((start, end, first.take()))
        });
        stream::iter(jobs).try_for_each_concurrent(CONNECTIONS, |(start, end, first)| {
            self.part(client, start, end, first, &sink)
        }).await
    }

    fn validate_range(&self, response: &Response, start: u64, end: u64) -> Result<()> {
        let expected = format!("bytes {start}-{}/{}", end - 1, self.bytes);
        let headers = response.headers();
        ensure!(response.status() == StatusCode::PARTIAL_CONTENT
            && headers.get(header::CONTENT_RANGE).is_some_and(|v| v == expected.as_str())
            && headers.get(header::CONTENT_ENCODING).is_none_or(|v| v == "identity")
            && response.content_length().is_none_or(|len| len == end - start),
            "镜像返回的分段范围或长度不符");
        Ok(())
    }

    async fn part(&self, client: &Client, start: u64, end: u64, mut first: Option<Response>,
        sink: &Mutex<&mut Transfer<'_>>) -> Result<()> {
        let length = (end - start) as usize;
        let mut data = Vec::with_capacity(length);
        for attempt in 1..=ATTEMPTS {
            let offset = start + data.len() as u64;
            let result: Result<()> = async {
                let mut response = match first.take() {
                    Some(response) => response,
                    None => self.request(client)
                        .header(header::RANGE, format!("bytes={offset}-{}", end - 1))
                        .send().await?.error_for_status()?,
                };
                self.validate_range(&response, offset, end)?;
                while let Some(chunk) = response.chunk().await? {
                    ensure!(data.len() + chunk.len() <= length, "分段数据超出范围");
                    data.extend_from_slice(&chunk);
                    sink.lock().await.received(chunk.len());
                }
                ensure!(data.len() == length, "分段数据不完整");
                Ok(())
            }.await;
            match result {
                Ok(()) => {
                    let mut target = sink.lock().await;
                    target.file.seek(SeekFrom::Start(start)).await?;
                    target.file.write_all(&data).await?;
                    return Ok(());
                }
                Err(error) if permanent(&error) || attempt == ATTEMPTS || data.len() == length => {
                    return Err(error).with_context(|| format!("分段 {start} 下载失败"));
                }
                Err(_) => {
                    {
                        let target = sink.lock().await;
                        (target.report)(Progress { phase: "resume", attempt: attempt + 1, ..target.progress });
                    }
                    backoff(attempt).await;
                }
            }
        }
        unreachable!()
    }
}
