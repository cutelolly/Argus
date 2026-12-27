//! 更新网络传输：读取清单、下载安装包并校验签名。
//! 更新地址由调用方以 `Url` 传入，不写死具体域名，可自由设置（只允许 https）；
//! `client`、`fetch`、`check`、`Update` 等接口保留供后续复用。
//! 应用生命周期与安装流程仍在 `updater.rs`。
#![allow(dead_code)]
use crate::update_signature::{Signatures, TrustedKeys, verify_update};
use argus_update_signature::{Arch, Artifact};
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use std::{fmt, time::Duration};
use url::Url;

/// x64 与 ARM64 的发布安装包都远小于 512 MiB。
const MAX_INSTALLER_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug)]
pub enum Error {
    Minisign,
    MissingSignedVersion,
    ReleaseNotFound,
    /// 不接受预发布版本的频道收到了带预发布的清单：来源发来的是测试频道的内容。
    Prerelease,
    Reqwest(reqwest::Error),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reqwest(error) => write!(f, "{error}"),
            Self::ReleaseNotFound | Self::Prerelease => {
                f.write_str(&argus_core::tr!("updater.notFound"))
            }
            _ => f.write_str(&argus_core::tr!("updater.signatureFailed")),
        }
    }
}
impl std::error::Error for Error {}
impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Reqwest(error)
    }
}

#[derive(Clone)]
pub struct Update {
    pub version: String,
    pub date: Option<time::OffsetDateTime>,
    pub signature: String,
    /// 使用后量子签名发布时的 ML-DSA 签名。
    pub pq_signature: Option<String>,
    pub download_url: Url,
    pub raw_json: Value,
    pub timeout: Option<Duration>,
    keys: TrustedKeys,
}

/// 清单中某个平台的条目：安装包地址与签名。
pub(crate) struct PlatformEntry {
    pub(crate) signature: String,
    pub(crate) pq_signature: Option<String>,
    pub(crate) url: Url,
}

impl PlatformEntry {
    pub(crate) fn read(platform: &Value) -> Result<Self, Error> {
        let signature = platform["signature"]
            .as_str()
            .ok_or(Error::MissingSignedVersion)?
            .to_owned();
        let url = Url::parse(platform["url"].as_str().ok_or(Error::ReleaseNotFound)?)
            .map_err(|_| Error::ReleaseNotFound)?;
        if url.scheme() != "https" {
            return Err(Error::ReleaseNotFound);
        }
        Ok(Self {
            signature,
            pq_signature: platform["pqSignature"].as_str().map(str::to_owned),
            url,
        })
    }
}
fn client(timeout: Duration) -> Result<reqwest::Client, Error> {
    // 清单与安装包均为 https；重定向不得降级为明文 http。
    Ok(reqwest::Client::builder()
        .https_only(true)
        .timeout(timeout)
        .user_agent(concat!("Argus/", env!("CARGO_PKG_VERSION")))
        .build()?)
}
/// 读取的清单大小上限；0.1 起的已安装副本也在这里停止。
const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;

/// 来源是否答复没有该文件（HTTP 404），例如更早版本拆分的清单。
pub fn not_found(error: &Error) -> bool {
    matches!(error, Error::Reqwest(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND))
}

/// 读取 `url` 的响应正文，最多 `limit` 字节；空答复（204）返回 `None`。
pub async fn fetch(url: Url, timeout: Duration, limit: usize) -> Result<Option<Vec<u8>>, Error> {
    let response = client(timeout)?.get(url).send().await?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    let total = response.content_length();
    read_installer(total, response.bytes_stream(), limit, |_, _| {})
        .await
        .map(Some)
}

/// 检查 `endpoint` 清单提供的版本，若有比当前副本更新的则返回。
/// `prereleases` 表示该频道是否接受预发布版本（测试频道）。
pub async fn check(
    endpoint: Url,
    keys: &TrustedKeys,
    timeout: Duration,
    prereleases: bool,
) -> Result<Option<Update>, Error> {
    let Some(bytes) = fetch(endpoint, timeout, MAX_MANIFEST_BYTES).await? else {
        return Ok(None);
    };
    let raw: Value = serde_json::from_slice(&bytes).map_err(|_| Error::ReleaseNotFound)?;
    let installed = semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("package version");
    parse_release(raw, keys, &installed, prereleases)
}
fn parse_release(
    raw: Value,
    keys: &TrustedKeys,
    installed: &semver::Version,
    prereleases: bool,
) -> Result<Option<Update>, Error> {
    let version = raw["version"]
        .as_str()
        .ok_or(Error::ReleaseNotFound)?
        .trim_start_matches('v')
        .to_owned();
    let remote = semver::Version::parse(&version).map_err(|_| Error::ReleaseNotFound)?;
    // 无论版本号如何：为另一频道发送的清单与当前频道的发布无关；否则若它低于当前
    // 版本就会在这里结束检查并撤回已保留的安装包。
    if !prereleases && !remote.pre.is_empty() {
        return Err(Error::Prerelease);
    }
    if remote <= *installed {
        return Ok(None);
    }
    let platforms = raw.get("platforms").ok_or(Error::ReleaseNotFound)?;
    let platform = crate::platform::update_targets()
        .iter()
        .find_map(|target| platforms.get(target))
        .ok_or(Error::ReleaseNotFound)?;
    let entry = PlatformEntry::read(platform)?;
    let date = raw["pub_date"].as_str().and_then(|s| {
        time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
    });
    Ok(Some(Update {
        version,
        date,
        signature: entry.signature,
        pq_signature: entry.pq_signature,
        download_url: entry.url,
        raw_json: raw,
        timeout: None,
        keys: keys.clone(),
    }))
}
/// 读取最多 `limit` 字节的响应正文：读取前拒绝声明长度超限，上报分块前拒绝正文超限。
async fn read_installer<B: AsRef<[u8]>>(
    total: Option<u64>,
    mut stream: impl Stream<Item = Result<B, reqwest::Error>> + Unpin,
    limit: usize,
    mut progress: impl FnMut(usize, Option<u64>),
) -> Result<Vec<u8>, Error> {
    if total.is_some_and(|length| length > limit as u64) {
        return Err(Error::ReleaseNotFound);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let chunk = chunk.as_ref();
        if chunk.len() > limit - bytes.len() {
            return Err(Error::ReleaseNotFound);
        }
        bytes
            .try_reserve(chunk.len())
            .map_err(|_| Error::ReleaseNotFound)?;
        bytes.extend_from_slice(chunk);
        progress(chunk.len(), total);
    }
    Ok(bytes)
}

impl Update {
    pub async fn download(
        &self,
        progress: impl FnMut(usize, Option<u64>),
        finished: impl FnOnce(),
    ) -> Result<Vec<u8>, Error> {
        let response = client(self.timeout.unwrap_or(Duration::from_secs(300)))?
            .get(self.download_url.clone())
            .send()
            .await?
            .error_for_status()?;
        let total = response.content_length();
        let bytes = read_installer(
            total,
            response.bytes_stream(),
            MAX_INSTALLER_BYTES,
            progress,
        )
        .await?;
        let signatures = Signatures {
            minisign: &self.signature,
            pq: self.pq_signature.as_deref(),
        };
        let artifact = Artifact::Installer(Arch::current());
        verify_update(&bytes, signatures, &self.keys, artifact, &self.version)
            .map_err(|_| Error::Minisign)?;
        finished();
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_installer_length_is_rejected_before_reading_the_body() {
        let mut polled = false;
        let stream = futures_util::stream::iter([Ok([1u8])]).inspect(|_| polled = true);
        let result = smol::block_on(read_installer(
            Some(MAX_INSTALLER_BYTES as u64 + 1),
            stream,
            MAX_INSTALLER_BYTES,
            |_, _| {},
        ));
        assert!(matches!(result, Err(Error::ReleaseNotFound)));
        assert!(!polled);
    }

    #[test]
    fn streamed_installer_enforces_the_limit_before_reporting_a_chunk() {
        for total in [None, Some(2)] {
            let chunks = [Ok([1, 2]), Ok([3, 4]), Ok([5, 6])];
            let mut progress = Vec::new();
            let result = smol::block_on(read_installer(
                total,
                futures_util::stream::iter(chunks),
                4,
                |size, advertised| progress.push((size, advertised)),
            ));
            assert!(matches!(result, Err(Error::ReleaseNotFound)));
            assert_eq!(progress, [(2, total), (2, total)]);
        }
        let chunks = futures_util::stream::iter([Ok([1, 2]), Ok([3, 4])]);
        let bytes = smol::block_on(read_installer(Some(4), chunks, 4, |_, _| {})).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4]);
    }

    /// 当前副本的版本，与 `check` 读取的一致。
    fn installed() -> semver::Version {
        semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap()
    }

    #[test]
    fn a_manifest_without_a_signed_artifact_cannot_be_offered() {
        // 使用本机自身的平台：在 ARM64 上，x86_64 条目不算发布。
        let [platform, _] = crate::platform::update_targets();
        assert!(matches!(
            parse_release(
                serde_json::json!({"version":"999.0.0","platforms":{platform:{"url":"https://example.invalid/update.exe"}}}),
                &TrustedKeys::default(),
                &installed(),
                false
            ),
            Err(Error::MissingSignedVersion)
        ));
    }

    /// 稳定频道的清单中出现预发布版本，说明它来自测试频道：无论该预发布低于、
    /// 等于还是高于当前副本都算来源错误，而不是没有更新。版本只按版本号比较，
    /// 测试频道接受预发布版本。
    #[test]
    fn a_prerelease_fails_the_stable_channel_whatever_its_version() {
        let [platform, _] = crate::platform::update_targets();
        let installed = semver::Version::parse("1.2.0-beta.2").unwrap();
        let parse = |version: &str, prereleases: bool| {
            parse_release(
                serde_json::json!({
                    "version": version,
                    "platforms": {
                        &platform: {
                            "url": "https://example.invalid/update.exe",
                            "signature": "signature"
                        }
                    }
                }),
                &TrustedKeys::default(),
                &installed,
                prereleases,
            )
        };
        let (stable, beta) = (false, true);
        for version in ["1.2.0-beta.1", "1.2.0-beta.2", "1.2.0-beta.3"] {
            assert!(
                matches!(parse(version, stable), Err(Error::Prerelease)),
                "{version}"
            );
        }
        assert!(matches!(parse("1.2.0-beta.2", beta), Ok(None)));
        let offered = parse("1.2.0-beta.3", beta).unwrap().unwrap();
        assert_eq!(offered.version, "1.2.0-beta.3");
        for prereleases in [stable, beta] {
            assert!(matches!(parse("1.1.0", prereleases), Ok(None)));
            assert_eq!(
                parse("1.2.0", prereleases).unwrap().unwrap().version,
                "1.2.0"
            );
        }
    }
    #[test]
    fn the_post_quantum_signature_comes_with_the_platform_entry() {
        let [platform, _] = crate::platform::update_targets();
        let entry = |extra: Value| {
            let mut fields = serde_json::json!({
                "url": "https://example.invalid/update.exe",
                "signature": "signature",
            });
            fields
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parse_release(
                serde_json::json!({ "version": "999.0.0", "platforms": { &platform: fields } }),
                &TrustedKeys::default(),
                &installed(),
                false,
            )
            .unwrap()
            .unwrap()
        };
        let signed = entry(serde_json::json!({ "pqSignature": "pq" }));
        assert_eq!(signed.signature, "signature");
        assert_eq!(signed.pq_signature.as_deref(), Some("pq"));
        // 更早的发布清单没有后量子签名。
        assert_eq!(entry(serde_json::json!({})).pq_signature, None);
    }
    #[test]
    fn unsafe_download_schemes_are_rejected() {
        let [platform, _] = crate::platform::update_targets();
        for scheme in ["http", "file", "javascript"] {
            assert!(
                parse_release(
                    serde_json::json!({
                        "version": "999.0.0",
                        "platforms": {
                            &platform: {
                                "url": format!("{scheme}://example.invalid/update"),
                                "signature": "signature"
                            }
                        }
                    }),
                    &TrustedKeys::default(),
                    &installed(),
                    false
                )
                .is_err()
            );
        }
    }
}
