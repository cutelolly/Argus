//! 从网络连接域名识别 AI 服务。
//!
//! 纯用户态无法读取 TLS SNI 或 DNS 查询内容，因此采用"正向域名 → IP 白名单"策略：
//! 维护一份主流 AI 服务厂商的域名表，运行时定期解析成 IP 集合缓存。
//! 采集到的 TCP 连接里，若远程 IP 命中某个厂商的 IP 集合，则把该连接的
//! 拥有进程归因到对应厂商的 AI 任务，再沿父子进程树找到主客户端。
//!
//! 隐私红线：域名表与 IP 集合可缓存，但连接 IP 不写入诊断日志。

use std::collections::HashMap;
use std::net::IpAddr;

/// 主流 AI 服务厂商域名表。键为厂商展示名，值为该厂商的若干域名。
/// 子域名自动覆盖（`chatgpt.com` 同时匹配 `api.chatgpt.com`）。
pub const AI_VENDOR_DOMAINS: &[(&str, &[&str])] = &[
    (
        "OpenAI",
        &[
            "chatgpt.com",
            "openai.com",
            "oaistatic.com",
            "oaiusercontent.com",
        ],
    ),
    (
        "Anthropic",
        &["claude.ai", "anthropic.com", "claudeusercontent.com"],
    ),
    (
        "Google Gemini",
        &[
            "gemini.google.com",
            "generativelanguage.googleapis.com",
            "deepmind.com",
        ],
    ),
    ("DeepSeek", &["chat.deepseek.com", "api.deepseek.com"]),
    (
        "Doubao",
        &["doubao.com", "volcengine.com", "ark.cn-beijing.volces.com"],
    ),
    (
        "Qwen",
        &["tongyi.aliyun.com", "dashscope.aliyuncs.com", "qwen.ai"],
    ),
    (
        "Kimi",
        &["kimi.moonshot.cn", "platform.moonshot.cn", "moonshot.cn"],
    ),
    ("Zhipu", &["chatglm.cn", "zhipuai.cn", "bigmodel.cn"]),
    ("Baidu", &["yiyan.baidu.com", "qianfan.baidubce.com"]),
    (
        "Tencent Yuanbao",
        &["yuanbao.tencent.com", "hunyuan.tencent.com"],
    ),
    ("Mistral", &["mistral.ai", "api.mistral.ai"]),
    ("Perplexity", &["perplexity.ai", "api.perplexity.ai"]),
    ("xAI", &["x.ai", "grok.com", "api.x.ai"]),
    ("Cohere", &["cohere.com", "api.cohere.com"]),
    ("Groq", &["groq.com", "api.groq.com"]),
    // ---- 以下为最初内置程序列表中、此前缺失域名的厂商 ----
    ("Antigravity", &["antigravity.google", "antigravity.com"]),
    (
        "Cursor",
        &["cursor.com", "cursor.sh", "cursorapi.com", "anysphere.com"],
    ),
    (
        "Kiro",
        &[
            "kiro.dev",
            "q.us-east-1.amazonaws.com",
            "q.eu-central-1.amazonaws.com",
        ],
    ),
    ("Trae", &["trae.ai", "trae.com.cn"]),
    (
        "Copilot",
        &["github.com", "githubcopilot.com", "copilot.microsoft.com"],
    ),
    ("Chatbox", &["chatboxai.app", "chatboxai.com"]),
    ("Cherry Studio", &["cherry-ai.com", "cherrystudio.ai"]),
    ("Jan", &["jan.ai", "jan.xyz"]),
    ("Msty", &["msty.ai", "msty.app"]),
    ("GPT4All", &["gpt4all.io", "gpt4all.ai"]),
    ("Ollama", &["ollama.com", "ollama.ai"]),
    ("LM Studio", &["lmstudio.ai", "lmstudio.gg"]),
    ("Aider", &["aider.chat"]),
];

/// 判断某域名是否属于某个 AI 厂商（按后缀匹配子域名）。
/// 返回命中的厂商展示名，未命中返回 None。
pub fn vendor_for_domain(domain: &str) -> Option<&'static str> {
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }
    for &(vendor, domains) in AI_VENDOR_DOMAINS {
        for &base in domains {
            let base = base.to_ascii_lowercase();
            if domain == base || domain.ends_with(&format!(".{base}")) {
                return Some(vendor);
            }
        }
    }
    None
}

/// 一个厂商的 IP 集合缓存。由解析层定时刷新。
#[derive(Default, Clone)]
pub struct VendorIpMap {
    /// 远程 IP → 命中的厂商展示名。
    ips: HashMap<IpAddr, &'static str>,
}

impl VendorIpMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// 用一次"域名 → 解析 IP"的映射重建缓存。
    /// `resolved` 形如 `("chatgpt.com", [Ipv4, ...])`。
    pub fn rebuild(&mut self, resolved: &[(&str, Vec<IpAddr>)]) {
        self.ips.clear();
        for (domain, addrs) in resolved {
            let Some(vendor) = vendor_for_domain(domain) else {
                continue;
            };
            for addr in addrs {
                self.ips.insert(*addr, vendor);
            }
        }
    }

    /// 查询某连接的远程 IP 命中哪个厂商。
    pub fn vendor_for_ip(&self, ip: &IpAddr) -> Option<&'static str> {
        self.ips.get(ip).copied()
    }

    /// 缓存是否为空（空表示尚未解析过）。
    pub fn is_empty(&self) -> bool {
        self.ips.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ips.len()
    }
}

/// 用系统解析器把每个厂商的域名正向解析成 IP 集合。
/// 阻塞调用，但仅低频（数分钟一次）于采样线程外使用；单个域名解析失败忽略。
/// 返回 `(域名, 解析到的 IP 列表)`，便于上层重建 `VendorIpMap`。
pub fn resolve_vendor_domains() -> Vec<(String, Vec<IpAddr>)> {
    use std::net::ToSocketAddrs;
    let mut out = Vec::new();
    for (_, domains) in AI_VENDOR_DOMAINS {
        for &domain in *domains {
            // 用 443 端口触发解析；只关心返回的 IP，不真正连接。
            let addrs: Vec<IpAddr> = (domain, 443_u16)
                .to_socket_addrs()
                .map(|iter| iter.map(|socket| socket.ip()).collect())
                .unwrap_or_default();
            if !addrs.is_empty() {
                out.push(((*domain).to_string(), addrs));
            }
        }
    }
    out
}

/// 网络归因依赖抽象，支持生产实现与测试 mock。
pub trait VendorTrafficSource: Send {
    /// 正向解析厂商域名表，返回 `(域名, IP 列表)`。
    fn resolve_vendor_domains(&self) -> Vec<(String, Vec<IpAddr>)>;
    /// 采集当前 TCP 连接。返回 `(pid, 远程 IP)` 列表。
    fn connections(&self) -> Vec<(u32, IpAddr)>;
}

/// 生产实现：真实 DNS 解析 + Windows 连接表。
pub struct SystemVendorTraffic;

impl VendorTrafficSource for SystemVendorTraffic {
    fn resolve_vendor_domains(&self) -> Vec<(String, Vec<IpAddr>)> {
        resolve_vendor_domains()
    }

    fn connections(&self) -> Vec<(u32, IpAddr)> {
        #[cfg(windows)]
        {
            argus_core::connections::list()
                .into_iter()
                .filter_map(|conn| {
                    let ip = conn.remote_address?.parse().ok()?;
                    Some((conn.pid, ip))
                })
                .collect()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_vendor_by_exact_and_subdomain() {
        assert_eq!(vendor_for_domain("chatgpt.com"), Some("OpenAI"));
        assert_eq!(vendor_for_domain("api.chatgpt.com"), Some("OpenAI"));
        assert_eq!(vendor_for_domain("api.deepseek.com"), Some("DeepSeek"));
        assert_eq!(vendor_for_domain("tongyi.aliyun.com"), Some("Qwen"));
    }

    #[test]
    fn ignores_unrelated_domains() {
        assert_eq!(vendor_for_domain("example.com"), None);
        assert_eq!(vendor_for_domain("notopenai.com"), None);
        assert_eq!(vendor_for_domain(""), None);
    }

    #[test]
    fn ip_map_attributed_by_resolved_vendor() {
        let ip: IpAddr = "104.18.32.7".parse().unwrap();
        let other: IpAddr = "93.184.216.34".parse().unwrap();
        let mut map = VendorIpMap::new();
        map.rebuild(&[("chatgpt.com", vec![ip]), ("example.com", vec![other])]);
        assert_eq!(map.vendor_for_ip(&ip), Some("OpenAI"));
        // example.com 不在厂商表，其 IP 不应被归因
        assert_eq!(map.vendor_for_ip(&other), None);
        assert!(!map.is_empty());
    }

    #[test]
    fn recognizes_all_newly_added_vendors() {
        // 刚补充的 12 个厂商逐一验证域名能命中
        assert_eq!(vendor_for_domain("antigravity.google"), Some("Antigravity"));
        assert_eq!(vendor_for_domain("api.cursorapi.com"), Some("Cursor"));
        assert_eq!(
            vendor_for_domain("runtime.us-east-1.kiro.dev"),
            Some("Kiro")
        );
        assert_eq!(vendor_for_domain("trae.ai"), Some("Trae"));
        assert_eq!(vendor_for_domain("api.githubcopilot.com"), Some("Copilot"));
        assert_eq!(vendor_for_domain("chatboxai.app"), Some("Chatbox"));
        assert_eq!(vendor_for_domain("cherrystudio.ai"), Some("Cherry Studio"));
        assert_eq!(vendor_for_domain("jan.ai"), Some("Jan"));
        assert_eq!(vendor_for_domain("msty.ai"), Some("Msty"));
        assert_eq!(vendor_for_domain("gpt4all.io"), Some("GPT4All"));
        assert_eq!(vendor_for_domain("ollama.com"), Some("Ollama"));
        assert_eq!(vendor_for_domain("lmstudio.ai"), Some("LM Studio"));
        assert_eq!(vendor_for_domain("aider.chat"), Some("Aider"));
    }

    #[test]
    fn no_vendor_domain_is_empty_or_duplicated() {
        let mut seen = std::collections::HashSet::new();
        for (vendor, domains) in AI_VENDOR_DOMAINS {
            assert!(!vendor.is_empty());
            for d in *domains {
                assert!(!d.is_empty(), "empty domain for {vendor}");
                assert!(seen.insert((vendor, d)), "duplicate ({vendor}, {d})");
            }
        }
    }

    #[test]
    fn rebuild_replaces_previous_ip_set() {
        let ip: IpAddr = "104.18.32.7".parse().unwrap();
        let mut map = VendorIpMap::new();
        map.rebuild(&[("chatgpt.com", vec![ip])]);
        assert_eq!(map.vendor_for_ip(&ip), Some("OpenAI"));
        // 重建后旧集合被替换（这里 example 不在表中，视为清空）
        map.rebuild(&[]);
        assert!(map.is_empty());
        assert_eq!(map.vendor_for_ip(&ip), None);
    }

    #[test]
    fn unresolved_domain_is_ignored_by_ip_map() {
        // example.com 不在厂商表，其 IP 不被归因（即使 rebuild 传入）
        let ip: IpAddr = "93.184.216.34".parse().unwrap();
        let mut map = VendorIpMap::new();
        map.rebuild(&[("example.com", vec![ip])]);
        assert!(map.is_empty());
        assert_eq!(map.vendor_for_ip(&ip), None);
    }
}
