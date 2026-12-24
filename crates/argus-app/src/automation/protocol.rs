//! 桥接进程通过本地管道向正在运行的 Argus 提出什么请求，以及它收到什么回复。
//! 每条连接一次请求、一次回复，各为一条 JSON 消息。
//!
//! 两端通常来自同一构建；桥接进程与实例版本不同的情况，出现在实例尚未因更新
//! 而重启，或便携版与安装版共用同一标识符时。每当查询或回答的结构发生变化
//! `PROTOCOL` 就会变更（两次发布之间至多一次），实例会在读取请求之前拒绝
//! 其他协议的请求，从而避免任何一方误读对方。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL: u32 = 3;
/// 实例读取的最长请求。
pub const MAX_REQUEST: usize = 64 * 1024;
/// 桥接进程读取的最长回复。
pub const MAX_REPLY: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub protocol: u32,
    pub query: Query,
}

/// 一次工具调用所提出的请求。时间均为 Unix 毫秒；桥接进程已从客户端的自然
/// 语言中读出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Query {
    Overview,
    Processes {
        sort: ProcessSort,
        limit: usize,
        /// 只列出名称（忽略大小写）包含此子串的进程。
        name: Option<String>,
        /// 每个可执行文件名一行，汇总其全部进程。
        by_name: bool,
    },
    Process {
        pid: u32,
    },
    HistoryMetrics {
        from: i64,
        to: i64,
    },
    HistorySeries {
        metrics: SeriesMetrics,
        from: i64,
        to: i64,
        points: usize,
    },
    HistoryEvents {
        from: i64,
        to: i64,
        limit: usize,
    },
    HistoryProcesses {
        from: i64,
        to: i64,
        sort: HistorySort,
        limit: usize,
    },
    HistoryMoment {
        at: i64,
        limit: usize,
    },
    Services {
        /// `running` or `stopped`; every state without it.
        state: Option<String>,
        name: Option<String>,
        limit: usize,
    },
    Startup,
    Tasks,
    Hardware,
    Devices {
        class: Option<String>,
        state: Option<String>,
        name: Option<String>,
        include_hidden: bool,
        details: bool,
        limit: usize,
    },
    InstalledApps {
        name: Option<String>,
        limit: usize,
    },
    DriverPackages,
    Cleanup,
    FirewallProducts,
    TaskSeries {
        task_id: Option<u64>,
        from: i64,
        to: i64,
        points: usize,
        include_processes: bool,
    },
    NetworkTopology,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeriesMetrics {
    Keys(Vec<String>),
    Adapter(String),
}

impl SeriesMetrics {
    // 桥接进程与实例都会在读历史之前校验所选指标。
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Keys(keys) if !(1..=8).contains(&keys.len()) => {
                Err("Ask for one to eight metric keys.")
            }
            Self::Adapter(name) if name.trim().is_empty() => Err("Provide an adapter name."),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessSort {
    Cpu,
    Memory,
    Disk,
    Network,
    Gpu,
}

pub use argus_core::history::TableSort as HistorySort;

/// 实例的回复：回答内容，或为什么没有回答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Reply {
    Answer(Value),
    Refused { reason: Refusal, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Refusal {
    /// 查询本身不合理（未知指标、范围颠倒）。
    Invalid,
    /// 查询所读的内容尚不存在：尚未采样、没有历史记录。
    Unavailable,
    /// 桥接进程使用其他协议：两端版本不同。
    Protocol,
}

impl Reply {
    pub fn refused(reason: Refusal, message: impl Into<String>) -> Self {
        Self::Refused {
            reason,
            message: message.into(),
        }
    }
}

/// 读取请求，并在解析其查询之前拒绝其他协议的请求：较新的桥接进程可能
/// 提出本实例无法解析的内容。
pub fn read_request(bytes: &[u8]) -> Result<Request, Reply> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| Reply::refused(Refusal::Invalid, "The request is not JSON."))?;
    match value.get("protocol").and_then(Value::as_u64) {
        Some(protocol) if protocol == u64::from(PROTOCOL) => {}
        _ => {
            return Err(Reply::refused(
                Refusal::Protocol,
                format!(
                    "This Argus speaks protocol {PROTOCOL}; the program the AI client started is another version. Restart Argus, or point the client at the Argus that is running."
                ),
            ));
        }
    }
    serde_json::from_value(value)
        .map_err(|e| Reply::refused(Refusal::Invalid, format!("Unreadable request: {e}")))
}

/// 设置页显示的 AI 访问状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AccessStatus {
    /// 管道已为 AI 客户端打开。
    pub listening: bool,
    /// 为什么打不开：系统错误码。
    pub failure: Option<u32>,
    /// AI 客户端启动什么：这个程序加这些参数。
    pub program: String,
    pub args: Vec<String>,
    /// 自 Argus 启动以来最近一次被回答的请求。
    pub last: Option<LastAccess>,
}

impl AccessStatus {
    /// 命令行形式的命令：程序名含空格时加引号，与客户端"command"输入框或
    /// shell 接收的形式一致。
    pub fn command_line(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .map(|part| {
                if part.is_empty() || part.contains([' ', '\t']) {
                    format!("\"{part}\"")
                } else {
                    part.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// 多数客户端配置文件采用的条目（`mcpServers`，一个经标准输入输出启动的
    /// 命令）。
    pub fn client_config(&self) -> String {
        let config = serde_json::json!({
            "mcpServers": {
                "argus": {
                    "command": self.program,
                    "args": self.args,
                }
            }
        });
        serde_json::to_string_pretty(&config).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LastAccess {
    /// Unix 毫秒。
    pub at: i64,
    /// 启动桥接进程的程序，以 Argus 的叫法；无法判断时为 None。
    pub client: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_request_of_another_protocol_is_refused_before_its_query_is_read() {
        let bytes =
            serde_json::to_vec(&json!({"protocol": 99, "query": {"kind": "teleport"}})).unwrap();
        let Err(Reply::Refused { reason, .. }) = read_request(&bytes) else {
            panic!("accepted");
        };
        assert_eq!(reason, Refusal::Protocol);
    }

    #[test]
    fn a_request_round_trips() {
        let request = Request {
            protocol: PROTOCOL,
            query: Query::Processes {
                sort: ProcessSort::Memory,
                limit: 5,
                name: Some("chrome".into()),
                by_name: true,
            },
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert_eq!(read_request(&bytes).unwrap(), request);
    }

    #[test]
    fn a_client_is_told_the_program_and_its_arguments() {
        let status = AccessStatus {
            program: r"C:\Program Files\Argus\argus.exe".into(),
            args: vec!["--mcp".into()],
            ..Default::default()
        };
        assert_eq!(
            status.command_line(),
            r#""C:\Program Files\Argus\argus.exe" --mcp"#
        );
        let config: Value = serde_json::from_str(&status.client_config()).unwrap();
        assert_eq!(
            config,
            json!({"mcpServers": {"argus": {"command": r"C:\Program Files\Argus\argus.exe", "args": ["--mcp"]}}})
        );
    }

    #[test]
    fn unknown_fields_and_queries_are_invalid() {
        for value in [
            json!({"protocol": PROTOCOL, "query": {"kind": "overview"}, "extra": 1}),
            json!({"protocol": PROTOCOL, "query": {"kind": "killProcess", "pid": 4}}),
        ] {
            let bytes = serde_json::to_vec(&value).unwrap();
            let Err(Reply::Refused { reason, .. }) = read_request(&bytes) else {
                panic!("accepted {value}");
            };
            assert_eq!(reason, Refusal::Invalid);
        }
    }
}
