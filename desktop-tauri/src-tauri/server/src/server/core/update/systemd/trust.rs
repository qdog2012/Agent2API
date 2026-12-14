//! 升级程序独立向构建时配置的发布源获取校验信息。

use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;

use crate::server::core::update::{integrity, version, website, UpdateError};

pub(super) struct VerifiedRelease {
    pub sha256: String,
    pub size: u64,
}

pub(super) fn verify(version: &str) -> Result<VerifiedRelease, UpdateError> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()
        .map_err(|error| UpdateError::new(format!("无法初始化升级校验：{error}")))?;
    runtime.block_on(fetch(version))
}

async fn get_with_fallback(
    client: &reqwest::Client,
    primary: &str,
    fallback: &str,
    limit: usize,
) -> Result<Vec<u8>, UpdateError> {
    match get(client, primary, limit).await {
        Ok(bytes) => Ok(bytes),
        Err(_) => get(client, fallback, limit).await,
    }
}

async fn fetch(tag: &str) -> Result<VerifiedRelease, UpdateError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("agent2api-service-updater")
        .build().map_err(|error| UpdateError::new(error.to_string()))?;
    let expected_tag = format!("v{tag}");
    let name = version::server_bundle_name().ok_or_else(|| UpdateError::new("当前架构没有服务端包"))?;
    // 本仓库的 GitHub Releases 提供 Linux 包，Windows 服务继续使用官网发布源。
    if let Some(repository) = version::GITHUB_UPDATE_REPO.filter(|_| cfg!(target_os = "linux")) {
        let url = format!("{}/tags/{expected_tag}", version::app_releases_api(repository));
        let release: Value = serde_json::from_slice(&get(&client, &url, 2 * 1024 * 1024).await?)
            .map_err(|_| UpdateError::new("GitHub 发布信息格式异常"))?;
        return verify_release(&release, repository, &expected_tag, &name, true);
    }
    let fallback_index_url = format!("{}/app.json", website::API_BASE);
    let index_bytes = get_with_fallback(&client, website::CDN_APP_INDEX_URL, &fallback_index_url, 64 * 1024).await?;
    let index: Value = serde_json::from_slice(&index_bytes)
        .map_err(|_| UpdateError::new("官网更新索引格式异常"))?;
    if index["schema"] != 1 { return Err(UpdateError::new("官网更新索引版本不受支持")); }
    let repository = index["app"]["repo"].as_str()
        .ok_or_else(|| UpdateError::new("官网更新索引缺少仓库"))?;
    if !valid_repo(repository) { return Err(UpdateError::new("官网更新索引的仓库标识无效")); }
    let mut matched_release: Option<Value> = None;
    if let Ok(feed_bytes) = get(&client, website::CDN_RELEASES_URL, 4 * 1024 * 1024).await {
        if let Ok(feed) = serde_json::from_slice::<Value>(&feed_bytes) {
            if feed["repository"].as_str() == Some(repository) {
                matched_release = feed["releases"]
                    .as_array()
                    .and_then(|items| {
                        items.iter().find(|item| {
                            item["draft"] != true && item["tag_name"].as_str() == Some(expected_tag.as_str())
                        })
                    })
                    .cloned();
            }
        }
    }
    let release = match matched_release {
        Some(release) => release,
        None => {
            let url = format!("{}/repos/{repository}/releases/tags/v{tag}", website::API_BASE);
            serde_json::from_slice(&get(&client, &url, 2 * 1024 * 1024).await?)
                .map_err(|_| UpdateError::new("官网发布信息格式异常"))?
        }
    };
    verify_release(&release, repository, &expected_tag, &name, false)
}

fn verify_release(
    release: &Value,
    repository: &str,
    expected_tag: &str,
    name: &str,
    github: bool,
) -> Result<VerifiedRelease, UpdateError> {
    if release["tag_name"].as_str() != Some(expected_tag)
        || release["draft"] == true
        || (github && release["draft"] != false)
    {
        return Err(UpdateError::new("发布版本与待安装版本不符"));
    }
    let asset = release["assets"].as_array().and_then(|items| {
        items.iter().find(|item| item["name"] == name && (!github || item["state"] == "uploaded"))
    }).ok_or_else(|| UpdateError::new("该发布没有对应架构的服务端更新包"))?;
    let url = asset["browser_download_url"].as_str().unwrap_or("");
    if !website::installer_url(url, repository, expected_tag, name) {
        return Err(UpdateError::new("发布包地址与待安装版本不匹配"));
    }
    let (sha256, size) = integrity::asset_digest(asset)
        .ok_or_else(|| UpdateError::new("发布包缺少有效的 SHA-256 摘要或大小"))?;
    Ok(VerifiedRelease { sha256, size })
}

fn valid_repo(value: &str) -> bool {
    let parts: Vec<_> = value.split('/').collect();
    parts.len() == 2 && parts.iter().all(|part| !part.is_empty() && *part != "." && *part != ".."
        && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
}

async fn get(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>, UpdateError> {
    if !website::api_url(url) && !website::github_release_api_url(url) {
        return Err(UpdateError::new("升级校验地址不属于受信的发布源"));
    }
    let response = client.get(url).send().await
        .map_err(|error| UpdateError::new(format!("发布源校验请求失败：{error}")))?;
    if !response.status().is_success() {
        return Err(UpdateError::new(format!("发布源校验返回 HTTP {}", response.status().as_u16())));
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| UpdateError::new(error.to_string()))?;
        if bytes.len().saturating_add(chunk.len()) > limit { return Err(UpdateError::new("发布源校验响应过大")); }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn github_service_bundle_must_match_published_tag_architecture_and_digest() {
        let Some(repository) = version::GITHUB_UPDATE_REPO else { return; };
        let name = "agent2api-server-linux-amd64.tar.gz";
        let tag = "v3.6.12";
        let hash = "ab".repeat(32);
        let release = json!({
            "draft": false,
            "tag_name": tag,
            "assets": [{
                "name": name,
                "state": "uploaded",
                "browser_download_url": format!("https://github.com/{repository}/releases/download/{tag}/{name}"),
                "size": 12345,
                "digest": format!("sha256:{hash}"),
            }],
        });
        let verified = verify_release(&release, repository, tag, name, true).unwrap();
        assert_eq!(verified.size, 12345);
        assert_eq!(verified.sha256, hash);
        assert!(verify_release(&release, repository, "v3.6.13", name, true).is_err());
        assert!(verify_release(&release, repository, tag, "agent2api-server-linux-arm64.tar.gz", true).is_err());

        let mut wrong_repository = release.clone();
        wrong_repository["assets"][0]["browser_download_url"] =
            json!(format!("https://github.com/other/Agent2API/releases/download/{tag}/{name}"));
        assert!(verify_release(&wrong_repository, repository, tag, name, true).is_err());

        let mut draft = release.clone();
        draft["draft"] = json!(true);
        assert!(verify_release(&draft, repository, tag, name, true).is_err());

        let mut unverified = release;
        unverified["assets"][0]["digest"] = Value::Null;
        assert!(verify_release(&unverified, repository, tag, name, true).is_err());
    }
}
