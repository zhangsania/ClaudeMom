use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, Url, redirect::Policy};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

const ATTEMPTS: u8 = 3;

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Progress {
    pub component: &'static str,
    pub version: &'static str,
    pub phase: &'static str,
    pub attempt: u8,
    pub bytes: u64,
    pub total: u64,
}

pub(crate) type Report<'a> = &'a (dyn Fn(Progress) + Sync);

pub(crate) struct Package {
    pub component: &'static str,
    pub version: &'static str,
    pub url: Url,
    pub bytes: u64,
    pub sha256: &'static str,
}

impl Package {
    pub fn stage(&self, report: Report<'_>, phase: &'static str) {
        report(Progress {
            component: self.component, version: self.version, phase,
            attempt: 0, bytes: 0, total: self.bytes,
        });
    }

    pub async fn download(&self, output: std::fs::File, report: Report<'_>) -> Result<std::fs::File> {
        #[cfg(test)]
        ensure!(self.url.host_str() == Some("127.0.0.1"), "Only loopback fixtures are allowed");
        let builder = Client::builder().redirect(Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(900));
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
        let builder = builder.no_proxy().timeout(Duration::from_secs(if self.bytes > 1024 * 1024 { 180 } else { 5 }));
        let client = builder.build()?;
        let mut file = tokio::fs::File::from_std(output);
        for attempt in 1..=ATTEMPTS {
            file.set_len(0).await?;
            file.rewind().await?;
            let progress = Progress {
                component: self.component, version: self.version, phase: "download",
                attempt, bytes: 0, total: self.bytes,
            };
            report(progress);
            match self.transfer(&client, &mut file, progress, report).await {
                Ok(()) => {
                    file.flush().await?;
                    file.rewind().await?;
                    return Ok(file.into_std().await);
                }
                Err(error) => {
                    let permanent = error.downcast_ref::<std::io::Error>().is_some()
                        || error.downcast_ref::<reqwest::Error>().and_then(|e| e.status())
                            .is_some_and(|s| s.is_client_error() && s != StatusCode::REQUEST_TIMEOUT);
                    if permanent || attempt == ATTEMPTS {
                        return Err(error).with_context(|| format!(
                            "{} {} 下载失败（已尝试 {attempt} 次）", self.component, self.version
                        ));
                    }
                    report(Progress { phase: "retry", ..progress });
                    tokio::time::sleep(Duration::from_millis(400 * u64::from(attempt))).await;
                }
            }
        }
        unreachable!()
    }

    async fn transfer(&self, client: &Client, file: &mut tokio::fs::File,
        mut progress: Progress, report: Report<'_>) -> Result<()> {
        let mut response = client.get(self.url.clone()).send().await?.error_for_status()?;
        ensure!(response.status() == StatusCode::OK, "安装包返回 HTTP {}", response.status());
        ensure!(response.content_length().is_none_or(|n| n == self.bytes), "安装包长度与版本清单不符");
        let mut hash = Sha256::new();
        let mut last_percent = 0;
        while let Some(chunk) = response.chunk().await? {
            progress.bytes += chunk.len() as u64;
            ensure!(progress.bytes <= self.bytes, "安装包超过固定大小");
            hash.update(&chunk);
            file.write_all(&chunk).await?;
            let percent = progress.bytes * 100 / self.bytes;
            if percent > last_percent && percent < 100 {
                last_percent = percent;
                report(progress);
            }
        }
        ensure!(progress.bytes == self.bytes && format!("{:x}", hash.finalize()) == self.sha256,
            "安装包大小或 SHA-256 校验失败");
        report(progress);
        Ok(())
    }
}
