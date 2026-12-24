//! 为 AI 客户端提供基于 Model Context Protocol 的只读访问。
//!
//! AI 客户端启动 `argus --mcp`（即桥接进程），通过其标准输入输出与之讲 MCP
//! 协议（`mcp`）。桥接把每次工具调用转换为一个 `Query`（`tools`），经本地管道
//! 询问正在运行的 Argus（`protocol`）；实例从已测得的数据作答（`answers`），
//! 不重新采样。回答使用自己的类型，而非采集层的类型，因此内部字段改名不会
//! 改变客户端读到的内容；它们刻意省略的内容（命令行、窗口标题、账户、网络
//! 连接）列在 `answers` 中。
//!
//! 传输层由宿主平台决定：在 Windows 上为命名管道。

pub mod answers;
pub mod format;
pub mod mcp;
pub mod protocol;
pub mod tools;

pub use protocol::{AccessStatus, LastAccess, Query, Refusal, Reply, Request};
