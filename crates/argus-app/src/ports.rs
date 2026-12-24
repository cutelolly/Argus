//! 从应用层（`argus-app`）反向抽象出的宿主/平台端口。

use std::path::Path;

use argus_core::ProcessBirthMs;
use argus_core::actions::{
    ActionError, CoreChange, CoreLimits, IoPriority, MemoryPriority, Priority,
};
use argus_core::handles::HandleReport;
use argus_core::services::{ServiceAction, StartType};

use crate::settings::{SelectedAdapter, Settings, TaskbarMonitor, Theme};

/// 由窗口启动前的应用流程（例如安装程序预检提示）请求的模态确认对话框的
/// 视觉基调与按钮布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    YesNoWarningDefaultNo,
    RetryCancelWarning,
}

/// 在宿主窗口上显示同步模态确认提示的端口。
pub trait DialogPromptPort {
    /// 当用户选择肯定按钮（`Yes` / `Retry`）时返回 `true`。
    fn confirm(&self, owner_window: usize, title: &str, message: &str, kind: PromptKind) -> bool;
}

/// 应用渲染器图形配置并枚举适配器的端口。
pub trait GraphicsPort: Send + Sync {
    fn apply(&self, settings: &Settings);
    fn list_adapters(&self, refresh: bool) -> Vec<SelectedAdapter>;
}

/// 桌面外壳集成、URL/文件夹打开、文件对话框，以及主窗口/托盘视觉同步的端口。
pub trait ShellPort: Send + Sync {
    fn open_url(&self, url: &str) -> Result<(), String>;
    fn open_folder(&self, dir: &Path) -> Result<(), String>;
    fn reveal_in_explorer(&self, path: &str) -> Result<(), String>;
    fn open_services_console(&self) -> Result<(), String>;
    fn pick_path(&self, folder: bool, task: Option<bool>) -> Option<String>;
    fn apply_language(&self);
    fn apply_theme(&self, theme: Theme);
    fn apply_tray(&self, settings: &Settings);
    fn apply_taskbar_monitor(&self, monitor: &TaskbarMonitor);
    fn show_main(&self);
    fn quit(&self);
    fn windows_system_pointer_ignored(&self) -> bool;
}

/// 当当前进程缺少管理员权限时，可被路由到特权后台服务执行的操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivilegedOperation {
    Terminate {
        pid: u32,
        create_time: ProcessBirthMs,
    },
    Priority {
        pid: u32,
        create_time: ProcessBirthMs,
        priority: Priority,
    },
    Efficiency {
        pid: u32,
        create_time: ProcessBirthMs,
        on: bool,
    },
    IoPriority {
        pid: u32,
        create_time: ProcessBirthMs,
        priority: IoPriority,
    },
    MemoryPriority {
        pid: u32,
        create_time: ProcessBirthMs,
        priority: MemoryPriority,
    },
    Cores {
        pid: u32,
        create_time: ProcessBirthMs,
        change: CoreChange,
    },
    Suspend {
        pid: u32,
        create_time: ProcessBirthMs,
        suspend: bool,
    },
    ControlService {
        name: String,
        action: ServiceAction,
    },
    ServiceStartType {
        name: String,
        start_type: StartType,
    },
    DeleteService {
        name: String,
    },
    ServiceStartTypeRegistry {
        name: String,
        start_type: StartType,
    },
    CloseConnection {
        local_address: String,
        local_port: u16,
        remote_address: String,
        remote_port: u16,
    },
    SetDeviceState {
        instance_id: String,
        enable: bool,
    },
    RemoveDevice {
        instance_id: String,
        delete_driver: bool,
    },
    RescanDevices {
        synchronous: bool,
    },
    InstallDriver {
        inf_path: String,
    },
    RollbackDriver {
        instance_id: String,
    },
    SetWakeArmed {
        instance_id: String,
        enable: bool,
    },
}

/// 特权服务执行返回的回复。
#[derive(Debug, Clone)]
pub enum PrivilegedReply {
    Done,
    Priority(Priority),
    #[cfg(windows)]
    DeviceOp(argus_service::DeviceOpOutcome),
    Cores(CoreLimits),
    Error(ActionError),
}

/// 内核传感器无法准备就绪的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSensorError {
    pub message: String,
    /// 安装因需要 Windows 重启而停止。只有用户显式操作才能继续。
    pub reboot_required: bool,
    /// 其他软件在其官方目录之外注册了该共享驱动：经先询问，官方安装程序
    /// 可以替换它。
    pub replaceable: bool,
    /// 界面上指南中讲解如何解决该错误的小节名称（若存在）。
    pub help: Option<&'static str>,
}

impl From<String> for KernelSensorError {
    fn from(message: String) -> Self {
        Self {
            message,
            reboot_required: false,
            replaceable: false,
            help: None,
        }
    }
}

/// [`PrivilegeRouter::route`] 返回的路由结果。
#[derive(Debug, Clone)]
pub enum PrivilegedRoute {
    Absent,
    Outdated,
    Replied(Box<PrivilegedReply>),
}

/// 抽象提权路由、服务身份/驱动安装以及特权句柄扫描的端口。
pub trait PrivilegeRouter: Send + Sync {
    fn is_own_service(&self, name: &str) -> bool;
    fn validate_operation(&self, op: &PrivilegedOperation) -> Result<(), ActionError>;
    fn route(&self, op: &PrivilegedOperation) -> Result<PrivilegedRoute, String>;
    /// 只有在用户同意替换某个可替换的 [`KernelSensorError`] 所报告的驱动后，
    /// 才传 `replace`。
    fn ensure_kernel_sensors_ready(&self, replace: bool) -> Result<(), KernelSensorError>;
    fn kernel_sensors_diagnostic_status(&self) -> String;
    fn find_handle_lockers(&self, paths: Vec<String>) -> HandleReport;
}
