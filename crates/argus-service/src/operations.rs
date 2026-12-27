//! What the service does with a request: the state it keeps between requests
//! and how each operation is carried out. The wire types are in `protocol`,
//! which names none of the modules that do the work.

use argus_core::actions::{self, ActionError};
use argus_core::connections;
use argus_core::rules::{self, RuleActions};
use argus_core::services::ServiceCatalog;

use crate::protocol::{Operation, Reply};

/// 高危特权操作的审计行：只记录操作名、客户端 PID 与映像名、目标摘要与结果，
/// 不记录完整路径、命令行或账户名。写入服务诊断日志与受保护目录的审计文件，
/// 便于事后核查。
fn audit(operation: &str, client_pid: u32, target: &str, outcome: &str) {
    let image = crate::security::client_image_name(client_pid).unwrap_or_else(|| "-".to_owned());
    let detail = format!(
        "op={operation} client_pid={client_pid} client={image} target={target} outcome={outcome}"
    );
    argus_core::diagnostics::warn("privileged audit", detail.clone());
    crate::audit::record(&detail);
}

fn outcome_of<T>(result: &Result<T, ActionError>) -> &'static str {
    if result.is_ok() { "ok" } else { "failed" }
}

/// 目标名的审计摘要：去掉控制字符并截断到 64 字符。
fn audit_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(64).collect()
}

/// 驱动安装只记录 INF 文件名，不记录目录。
fn inf_target(inf_path: &str) -> String {
    let name = std::path::Path::new(inf_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("-");
    format!("inf={}", audit_name(name))
}

pub(crate) struct Context {
    services: ServiceCatalog,
    network: crate::network::NetworkMonitor,
    files: crate::file_io::FileMonitor,
    sensors: crate::sensors::SensorMonitor,
    disk: crate::disk::DiskMonitor,
}

impl Context {
    pub fn new() -> Self {
        Self {
            services: ServiceCatalog::default(),
            network: crate::network::NetworkMonitor::spawn(),
            files: crate::file_io::FileMonitor::spawn(),
            sensors: crate::sensors::SensorMonitor::spawn(),
            disk: crate::disk::DiskMonitor::new(),
        }
    }

    pub fn shutdown(&self) {
        self.network.shutdown();
        self.files.shutdown();
        self.sensors.shutdown();
        self.disk.shutdown();
    }

    #[cfg(test)]
    pub fn testing() -> Self {
        Self {
            services: ServiceCatalog::default(),
            network: crate::network::NetworkMonitor::disabled(),
            files: crate::file_io::FileMonitor::disabled(),
            sensors: crate::sensors::SensorMonitor::disabled(),
            disk: crate::disk::DiskMonitor::disabled(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_readers(
        network: crate::network::NetworkMonitor,
        sensors: crate::sensors::SensorMonitor,
        disk: crate::disk::DiskMonitor,
    ) -> Self {
        Self {
            services: ServiceCatalog::default(),
            network,
            files: crate::file_io::FileMonitor::disabled(),
            sensors,
            disk,
        }
    }
}

pub fn execute(operation: Operation, context: &Context, client_pid: u32) -> Reply {
    if let Err(e) = operation.validate() {
        return Reply::Error(e);
    }
    let result = match operation {
        Operation::DiskDetails { index } => {
            // Bound hardware work across clients; a blocked storage driver must
            // not consume every connection or start concurrent reads of a disk.
            static READING: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let Ok(_reading) = READING.try_lock() else {
                return Reply::Error(ActionError::Refused);
            };
            return Reply::DiskDetails(Box::new(
                argus_core::hardware::disk_details::query_privileged(index),
            ));
        }
        // The client asks for elevation on anything but success, whatever the
        // cause: it goes to the service's own log.
        Operation::RestoreTaskManager => {
            let result = crate::taskmgr::restore().map_err(|error| {
                argus_core::diagnostics::warn(
                    "task manager restore by service",
                    error.diagnostic(),
                );
                ActionError::Failed
            });
            audit(
                "taskmgr_restore",
                client_pid,
                "taskmgr",
                outcome_of(&result),
            );
            result
        }
        Operation::FindHandles { paths } => {
            return Reply::Handles(crate::handles::scan_local(paths));
        }
        Operation::NetworkSnapshot => return Reply::Network(context.network.snapshot()),
        Operation::FileSnapshot => return Reply::Files(context.files.snapshot()),
        Operation::MemorySnapshot {} => return Reply::Memory(context.sensors.memory()),
        Operation::SmuTableSample {} => {
            return Reply::SmuTable(Box::new(crate::sensors::sample_smu_table(
                |at, tolerance| context.sensors.table_reference(at, tolerance),
            )));
        }
        Operation::SensorSnapshot {} => {
            let mut frame = context.sensors.snapshot();
            frame.memory_snapshot_available = true;
            return Reply::Sensors(Box::new(frame));
        }
        Operation::DiskSnapshot {} => {
            return match context.disk.snapshot() {
                Some(Ok(frame)) => Reply::Disk(Some(frame)),
                Some(Err(failure)) => Reply::DiskFailed(failure),
                None => Reply::Disk(None),
            };
        }
        Operation::ApplyRule {
            pid,
            create_time,
            priority,
            efficiency,
            io_priority,
            memory_priority,
            cores,
        } => {
            let rule = RuleActions {
                priority,
                efficiency,
                io_priority,
                memory_priority,
                cores,
            };
            let result = match rules::apply_rule(&rule, pid, create_time) {
                Ok(Some(limits)) => Ok(Reply::Cores(limits)),
                Ok(None) => Ok(Reply::Done),
                Err(e) => Err(e),
            };
            audit(
                "apply_rule",
                client_pid,
                &format!("pid={pid}"),
                outcome_of(&result),
            );
            return result.unwrap_or_else(Reply::Error);
        }
        Operation::Ping => {
            return Reply::Pong {
                version: crate::VERSION.into(),
                protocol: crate::PROTOCOL,
                diagnostics: crate::diagnostics::snapshot(),
                sensor_driver_version: crate::driver::cached_running_device_version(),
            };
        }
        // A client cannot ask the broker to bypass the host's self-protection.
        Operation::Terminate { pid, .. } if pid == client_pid => {
            audit("terminate", client_pid, &format!("pid={pid}"), "refused");
            Err(ActionError::Refused)
        }
        Operation::Terminate { pid, create_time } => {
            let result = actions::terminate(pid, create_time, false);
            audit(
                "terminate",
                client_pid,
                &format!("pid={pid}"),
                outcome_of(&result),
            );
            result
        }
        Operation::Priority {
            pid,
            create_time,
            priority,
        } => {
            let result = actions::set_priority(pid, create_time, priority);
            audit(
                "priority",
                client_pid,
                &format!("pid={pid}"),
                outcome_of(&result),
            );
            return match result {
                Ok(p) => Reply::Priority(p),
                Err(e) => Reply::Error(e),
            };
        }
        Operation::Efficiency {
            pid,
            create_time,
            on,
        } => {
            let result = actions::set_efficiency_mode(pid, create_time, on);
            audit(
                "efficiency",
                client_pid,
                &format!("pid={pid} on={on}"),
                outcome_of(&result),
            );
            result
        }
        Operation::IoPriority {
            pid,
            create_time,
            priority,
        } => {
            let result = actions::set_io_priority(pid, create_time, priority).map(|_| ());
            audit(
                "io_priority",
                client_pid,
                &format!("pid={pid}"),
                outcome_of(&result),
            );
            result
        }
        Operation::MemoryPriority {
            pid,
            create_time,
            priority,
        } => {
            let result = actions::set_memory_priority(pid, create_time, priority).map(|_| ());
            audit(
                "memory_priority",
                client_pid,
                &format!("pid={pid}"),
                outcome_of(&result),
            );
            result
        }
        Operation::Cores {
            pid,
            create_time,
            change,
        } => {
            let result = actions::set_cores(pid, create_time, &change);
            audit(
                "cores",
                client_pid,
                &format!("pid={pid}"),
                outcome_of(&result),
            );
            return match result {
                Ok(limits) => Reply::Cores(limits),
                Err(e) => Reply::Error(e),
            };
        }
        // Suspending the host would freeze the window that asked.
        Operation::Suspend { pid, .. } if pid == client_pid => {
            audit("suspend", client_pid, &format!("pid={pid}"), "refused");
            Err(ActionError::Refused)
        }
        Operation::Suspend {
            pid,
            create_time,
            suspend,
        } => {
            let result = actions::set_suspended(pid, create_time, suspend);
            audit(
                "suspend",
                client_pid,
                &format!("pid={pid} suspend={suspend}"),
                outcome_of(&result),
            );
            result
        }
        Operation::ControlService { name, action } => {
            let result = context.services.control(&name, action);
            audit(
                "service_control",
                client_pid,
                &format!("service={} action={action:?}", audit_name(&name)),
                outcome_of(&result),
            );
            result
        }
        Operation::ServiceStartType { name, start_type } => {
            let result = context.services.set_start_type(&name, start_type);
            audit(
                "service_start_type",
                client_pid,
                &format!("service={} start_type={start_type:?}", audit_name(&name)),
                outcome_of(&result),
            );
            result
        }
        Operation::DeleteService { name } => {
            let result = context.services.delete(&name);
            audit(
                "service_delete",
                client_pid,
                &format!("service={}", audit_name(&name)),
                outcome_of(&result),
            );
            result
        }
        Operation::ServiceStartTypeRegistry { name, start_type } => {
            let result = context
                .services
                .set_start_type_in_registry(&name, start_type);
            audit(
                "service_start_type_registry",
                client_pid,
                &format!("service={} start_type={start_type:?}", audit_name(&name)),
                outcome_of(&result),
            );
            result
        }
        Operation::CloseConnection {
            local_address,
            local_port,
            remote_address,
            remote_port,
        } => {
            let result =
                connections::close_tcp(&local_address, local_port, &remote_address, remote_port);
            audit(
                "close_connection",
                client_pid,
                &format!("local_port={local_port} remote_port={remote_port}"),
                outcome_of(&result),
            );
            result
        }
        Operation::SetDeviceState {
            instance_id,
            enable,
        } => {
            let outcome = crate::device_ops::set_device_state(&instance_id, enable);
            audit(
                "device_state",
                client_pid,
                &format!("enable={enable}"),
                if outcome.ok { "ok" } else { "failed" },
            );
            return Reply::DeviceOp(outcome);
        }
        Operation::RemoveDevice {
            instance_id,
            delete_driver,
        } => {
            let outcome = crate::device_ops::remove_device(&instance_id, delete_driver);
            audit(
                "device_remove",
                client_pid,
                &format!("delete_driver={delete_driver}"),
                if outcome.ok { "ok" } else { "failed" },
            );
            return Reply::DeviceOp(outcome);
        }
        Operation::RescanDevices { synchronous } => {
            let outcome = crate::device_ops::rescan_devices(synchronous);
            audit(
                "rescan_devices",
                client_pid,
                &format!("synchronous={synchronous}"),
                if outcome.ok { "ok" } else { "failed" },
            );
            return Reply::DeviceOp(outcome);
        }
        Operation::InstallDriver { inf_path } => {
            let outcome = crate::device_ops::install_driver(&inf_path);
            audit(
                "install_driver",
                client_pid,
                &inf_target(&inf_path),
                if outcome.ok { "ok" } else { "failed" },
            );
            return Reply::DeviceOp(outcome);
        }
        Operation::RollbackDriver { instance_id } => {
            let outcome = crate::device_ops::rollback_driver(&instance_id);
            audit(
                "rollback_driver",
                client_pid,
                "device",
                if outcome.ok { "ok" } else { "failed" },
            );
            return Reply::DeviceOp(outcome);
        }
        Operation::SetWakeArmed {
            instance_id,
            enable,
        } => {
            let outcome = crate::device_ops::set_wake_armed(&instance_id, enable);
            audit(
                "set_wake_armed",
                client_pid,
                &format!("enable={enable}"),
                if outcome.ok { "ok" } else { "failed" },
            );
            return Reply::DeviceOp(outcome);
        }
    };
    result.map_or_else(Reply::Error, |_| Reply::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::*;
    use argus_core::ProcessBirthMs;

    #[test]
    fn suspend_refuses_system_service_unresolved_and_client_targets() {
        let suspend = |pid, create_time| Operation::Suspend {
            pid,
            create_time: ProcessBirthMs::from_raw(create_time),
            suspend: true,
        };
        for (pid, create_time) in [(0, 1), (4, 1), (std::process::id(), 1), (1234, 0)] {
            assert!(matches!(
                suspend(pid, create_time).validate(),
                Err(ActionError::Refused)
            ));
        }
        assert!(suspend(1234, 1).validate().is_ok());
        assert!(matches!(
            execute(suspend(1234, 1), &Context::testing(), 1234),
            Reply::Error(ActionError::Refused)
        ));
        let valid = r#"{"op":"suspend","pid":1234,"create_time":1,"suspend":true"#;
        assert!(serde_json::from_str::<Operation>(&format!("{valid}}}")).is_ok());
        assert!(serde_json::from_str::<Operation>(&format!(r#"{valid},"tree":true}}"#)).is_err());
    }

    #[test]
    fn disk_snapshot_is_fixed_and_fits_the_reply_budget() {
        assert!(serde_json::from_str::<Operation>(r#"{"op":"diskSnapshot","pid":42}"#).is_err());
        let reply = Reply::Disk(Some(argus_core::disk_process::DiskSnapshot {
            sampled_at_ms: u64::MAX,
            counters: vec![
                (
                    u32::MAX,
                    ProcessBirthMs::from_raw(i64::MAX),
                    u64::MAX,
                    u64::MAX
                );
                argus_core::disk_process::MAX_PROCESSES
            ],
            operations: vec![(u64::MAX, u64::MAX); argus_core::disk_process::MAX_PROCESSES],
        }));
        let bytes = serde_json::to_vec(&reply).unwrap();
        assert!(bytes.len() < MAX_REPLY);
        assert!(serde_json::from_slice::<Reply>(&bytes).is_ok());
        assert!(matches!(
            execute(Operation::DiskSnapshot {}, &Context::testing(), 123),
            Reply::Disk(None)
        ));
        // A failure crosses as its category and code, nothing else.
        use argus_core::disk_process::DiskFailure;
        for failure in [
            DiskFailure::Query(0xC000_0022_u32 as i32),
            DiskFailure::Length,
            DiskFailure::Misaligned,
            DiskFailure::Truncated,
            DiskFailure::ProcessId,
            DiskFailure::TooMany,
        ] {
            let bytes = serde_json::to_vec(&Reply::DiskFailed(failure)).unwrap();
            assert!(matches!(
                serde_json::from_slice::<Reply>(&bytes).unwrap(),
                Reply::DiskFailed(back) if back == failure
            ));
        }
        assert_eq!(
            serde_json::to_string(&Reply::DiskFailed(DiskFailure::Query(-1073741790))).unwrap(),
            r#"{"kind":"diskFailed","value":{"query":-1073741790}}"#
        );
        assert!(serde_json::from_str::<Reply>(r#"{"kind":"diskFailed","value":"path"}"#).is_err());
    }
}
