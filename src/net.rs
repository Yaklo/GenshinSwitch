use crate::{cache::Cache, progress::Progress};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Url, redirect::Policy};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub struct Http {
    client: Client,
    cache: Cache,
}

fn official(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "hyp-api.mihoyo.com"
                    | "sg-hyp-api.hoyoverse.com"
                    | "downloader-api.mihoyo.com"
                    | "sg-downloader-api.hoyoverse.com"
                    | "autopatchcn.yuanshen.com"
                    | "autopatchhk.yuanshen.com"
                    | "launcher-webstatic.mihoyo.com"
            )
        )
}

impl Http {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(25))
            .timeout(Duration::from_secs(180))
            .redirect(Policy::custom(|r| {
                if official(r.url()) && r.previous().len() < 4 {
                    r.follow()
                } else {
                    r.error("已阻止非官方地址或过多跳转")
                }
            }))
            .user_agent(concat!("GenshinSwitch/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            cache: Cache::default(),
        })
    }

    pub fn with_cache(mut self, cache: Cache) -> Self {
        self.cache = cache;
        self
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    async fn get(
        &self,
        url: &Url,
        limit: u64,
        progress: Option<&Progress>,
        reported: &mut u64,
    ) -> Result<Vec<u8>> {
        let mut response = self
            .client
            .get(url.clone())
            .send()
            .await?
            .error_for_status()?;
        ensure!(
            response.status().is_success(),
            "官方接口返回 {}",
            response.status()
        );
        ensure!(
            response.content_length().is_none_or(|size| size <= limit),
            "官方资源大小超限"
        );
        let mut body = Vec::new();
        while let Some(part) = response.chunk().await? {
            ensure!(
                (body.len() + part.len()) as u64 <= limit,
                "接收资源大小超限"
            );
            body.extend_from_slice(&part);
            if let Some(p) = progress {
                p.check()?;
                // An interrupted request can restart at byte zero. Only
                // credit bytes beyond the furthest point already reported.
                let received = body.len() as u64;
                if received > *reported {
                    p.advance(received - *reported);
                    *reported = received;
                }
            }
        }
        Ok(body)
    }

    pub async fn bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>> {
        self.download(url, limit, None).await
    }

    pub async fn bytes_progress(
        &self,
        url: &str,
        limit: u64,
        progress: &Progress,
    ) -> Result<Vec<u8>> {
        self.download(url, limit, Some(progress)).await
    }

    async fn download(
        &self,
        url: &str,
        limit: u64,
        progress: Option<&Progress>,
    ) -> Result<Vec<u8>> {
        let url = Url::parse(url)?;
        ensure!(official(&url), "拒绝非官方的接口或 CDN");
        let mut reported = 0;
        for attempt in 0..=2 {
            if let Some(p) = progress {
                p.check()?;
            }
            match self.get(&url, limit, progress, &mut reported).await {
                Ok(body) => return Ok(body),
                Err(err) => {
                    if let Some(p) = progress {
                        p.check()?;
                    }
                    let retry = err.downcast_ref::<reqwest::Error>().is_some_and(|e| {
                        e.is_timeout()
                            || e.is_connect()
                            || e.is_body()
                            || e.is_decode()
                            || e.status()
                                .is_some_and(|code| code.is_server_error() || code == 429)
                    });
                    if !retry || attempt == 2 {
                        if let Ok(e) = err.downcast::<reqwest::Error>() {
                            bail!(
                                "无法下载官方资源（{}） {}",
                                url.host_str().unwrap_or_default(),
                                e.without_url()
                            );
                        }
                        bail!(
                            "{} 返回了无效或过大的资源",
                            url.host_str().unwrap_or_default()
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(500 << attempt)).await;
                }
            }
        }
        unreachable!()
    }

    pub async fn data(&self, url: &str) -> Result<Value> {
        let bytes = self.bytes(url, 8 * 1024 * 1024).await?;
        let mut v: Value = serde_json::from_slice(&bytes).context("官方接口未返回 JSON")?;
        ensure!(
            v["retcode"] == 0,
            "官方接口拒绝请求（{}） {}",
            v["retcode"],
            v["message"].as_str().unwrap_or_default()
        );
        ensure!(v["data"].is_object(), "官方接口数据为空");
        Ok(v["data"].take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_exact_origins() {
        for raw in [
            "https://autopatchcn.yuanshen.com.example.org/",
            "https://user@hyp-api.mihoyo.com/",
            "http://hyp-api.mihoyo.com/",
            "https://hyp-api.mihoyo.com:9443/",
        ] {
            assert!(!official(&Url::parse(raw).unwrap()));
        }
        assert!(official(
            &Url::parse("https://autopatchhk.yuanshen.com/game").unwrap()
        ));
    }
}
