# 隐私政策 / Privacy policy

[简体中文](#简体中文) · [English](#english)

## 简体中文

Argus 在本机处理进程、硬件、网络连接与资源占用数据，设置、历史记录（默认保留 30 天）、程序文件的数字签名校验结果和诊断日志保存在本机。Argus 不内置使用行为遥测、广告追踪或自动崩溃上报，也不会自动上传进程列表、命令行、账户名、文件内容或历史记录。

### 联网功能与控制

| 功能 | 何时联网、访问对象与发送内容 | 控制方式 |
| --- | --- | --- |
| 检查与下载更新 | 默认不自动更新。只有用户手动单击“检查更新”，或开启自动检查更新后，才从所选更新源（自动为 GitHub Releases 与官方镜像 `update.argustask.com`、`dl.argustask.com`，或用户填写的自定义 https 地址）读取清单并下载安装包；接收请求的服务可获知 IP 地址、请求时间、文件地址和 Argus 版本。 | 自动检查默认关闭，可在设置中关闭或改为仅 GitHub、仅官方镜像或自定义更新地址；开发构建停用更新。 |
| 安装或升级 PawnIO | 手动开启内核传感器并授权安装或升级驱动时，根据需要从 PawnIO 官方 GitHub Releases 及其文件分发域名下载安装包；接收请求的服务可获知 IP 地址、请求时间、文件地址和 Argus 版本。 | 内核传感器为可选功能；保持关闭即可避免此下载。恢复已保存的设置不会自动下载安装驱动。 |
| 外部链接与反馈 | 单击项目主页、发布页、PawnIO 官网、QQ 群、Discord 服务器或 Telegram 频道链接时，由浏览器或相应应用访问该服务。提交 Issue、群消息、日志或截图时，接收方获得主动提交的内容及相应账号信息。从硬件适配报告打开 GitHub 表单时，网址含标题与硬件特征码，部分标题包含处理器名称。 | 由用户打开链接、选择附件并提交。日志可能包含系统与硬件信息，以及与故障有关的实际路径（含用户目录名称）；提交前可检查并删去敏感内容。硬件适配报告含硬件型号与 BIOS 版本，不含序列号、账户名和路径。未适配的 AMD 扩展传感器另含该版本的原始采样数据、对照读数、采样时间差与功耗计量间隔，可在复制前清空采样。未适配的磁盘另含 SMART 属性，如通电时间与累计写入量。报告全文在复制前显示，由用户自行粘贴。公开 Issue 及其附件可被其他人查看。 |

AI 访问默认关闭。开启后，本机同一 Windows 用户的 AI 客户端可只读查询进程、性能、历史记录、服务与启动项数据；Argus 不提供命令行、账户名、网络连接与地址。AI 客户端可能把读取的数据发送给其使用的模型服务，适用该客户端的隐私规则。详见 [AI 访问](docs/guide/settings/ai-access.md)。

官网、文档和下载文件由 Cloudflare 提供静态托管。访问时，Cloudflare 可处理 IP 地址、请求时间、资源路径和浏览器或客户端标识。文档搜索在浏览器本地执行。通过域名邮箱发送的来信由 Cloudflare 转交维护者。详见 [Cloudflare 隐私政策](https://www.cloudflare.com/privacypolicy/)。

官网页面加载后，浏览器直接从 GitHub API 读取项目的星标与复刻数，GitHub 可获知 IP 地址、请求时间和浏览器标识；请求不附带 Cookie 和来源页面地址。

第三方服务按各自的隐私规则处理请求数据：

- GitHub 的 PawnIO 安装包下载、官网的星标与复刻数读取及 Issue 反馈：[GitHub 隐私声明](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement)。
- 内置的更新代理预设（`gh-proxy.com`、`gh-proxy.org`、`ghfast.top` 等）已移除；若用户在自定义更新地址中填写代理或自建镜像，其隐私规则见对应运营方网站（如 [GH-Proxy 隐私政策](https://gh-proxy.com/privacy)）。
- QQ 群与 QQ 服务：[腾讯产品隐私政策入口](https://www.tencent.com/zh-cn/policies/)中的 QQ 隐私保护指引。
- [Discord 隐私政策](https://discord.com/privacy)。
- Telegram 频道：[Telegram 隐私政策](https://telegram.org/privacy)。手动访问其他网站时，适用该网站公布的隐私政策。

操作说明见[更新设置](docs/guide/settings/updates.md)和[内核传感器](docs/guide/settings/kernel-sensors.md)。隐私问题可通过 [GitHub Issues](https://github.com/Ray-lea/Argus/issues) 联系维护者；涉及漏洞或敏感材料时使用[私密安全报告](https://github.com/Ray-lea/Argus/security/advisories/new)。

## English

Argus processes information about processes, hardware, network connections, and resource usage locally. Settings, history (kept for 30 days by default), the results of checking program files' digital signatures, and diagnostic logs stay on the device. Argus includes no usage telemetry, advertising trackers, or automatic crash reporting, and does not automatically upload process lists, command lines, account names, file contents, or history.

### Network features and controls

| Feature | When it connects, recipients, and data sent | Controls |
| --- | --- | --- |
| Update checks and downloads | No automatic updates by default. Only when the user clicks "Check for updates" or enables automatic checks does Argus read the manifest and download the installer from the selected source (GitHub Releases and the official mirrors `update.argustask.com` and `dl.argustask.com` in automatic mode, or a custom https address entered by the user). Services receiving requests can see the IP address, request time, file URL, and Argus version. | Automatic checks are off by default and can be disabled or set to GitHub only, official mirror only, or a custom update address; development builds disable updates. |
| PawnIO installation or upgrade | When kernel sensors are manually enabled and driver installation or upgrade is authorized, Argus downloads required installers from PawnIO's official GitHub Releases and asset delivery domains. Services receiving requests can see the IP address, request time, file URL, and Argus version. | Kernel sensors are optional; leaving them off avoids this download. Restoring saved settings does not automatically download or install drivers. |
| External links and feedback | Clicking the project, release, PawnIO, QQ group, Discord server, or Telegram channel links opens the browser or associated application. Submitting issues, group messages, logs, or screenshots shares the submitted content and associated account information with the recipient. Opening the GitHub form from the hardware support report puts the processor name and the hardware code in the address, not the report. | The user opens links, selects attachments, and submits content. Logs may contain system and hardware information and paths involved in failures, including user directory names; sensitive content can be reviewed and removed before submission. The hardware support report contains hardware models, the BIOS version, and raw sensor data, without serial numbers, account names, or paths. For a disk that is not supported yet, it also contains the SMART attributes, such as power-on hours and total data written. All of it is shown before it is copied, and the user pastes it. Public issues and their attachments are visible to others. |

AI access is off by default. When it is on, AI clients run by the same Windows user on this computer can read process, performance, history, service, and startup item data. Argus does not provide command lines, account names, network connections, or addresses. AI clients may send what they read to the model services they use, under those clients' privacy policies. See [AI access](docs/guide/settings/ai-access.md) (in Chinese).

Cloudflare serves the official website, documentation and downloads. It can process the IP address, request time, resource path and browser or client identifier. Documentation search runs in the browser. Cloudflare forwards mail addressed to the project to its maintainer. See the [Cloudflare Privacy Policy](https://www.cloudflare.com/privacypolicy/).

After a website page loads, the browser reads the project's star and fork counts directly from the GitHub API. GitHub can see the IP address, request time and browser identifier; the request carries no cookies or referring page address.

Third-party services handle request data under their own privacy rules:

- GitHub PawnIO installer downloads, star and fork counts on the website, and issue reports: [GitHub Privacy Statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement).
- The built-in update proxy presets (`gh-proxy.com`, `gh-proxy.org`, `ghfast.top`, and others) have been removed; if a user enters a proxy or self-hosted mirror as a custom update address, see that operator's website for its privacy rules (for example, the [GH-Proxy Privacy Policy](https://gh-proxy.com/privacy)).
- QQ groups and QQ services: the QQ Privacy Protection Guidelines linked from [Tencent's product policies](https://www.tencent.com/zh-cn/policies/).
- [Discord Privacy Policy](https://discord.com/privacy).
- Telegram channel: [Telegram Privacy Policy](https://telegram.org/privacy). Other websites opened manually apply their own published privacy policies.

See [update settings](docs/guide/settings/updates.md) and [kernel sensors](docs/guide/settings/kernel-sensors.md) for instructions (in Chinese). Contact the maintainer through [GitHub Issues](https://github.com/Ray-lea/Argus/issues) about privacy, or use a [private security report](https://github.com/Ray-lea/Argus/security/advisories/new) for vulnerabilities or sensitive material.
