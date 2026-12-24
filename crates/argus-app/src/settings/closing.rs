//! 关闭主窗口时，Argus 退出会一并带走什么：只要屏幕上还留着一个监视器，
//! 界面就会先询问。
use super::Settings;

/// 设置所报告的当前屏幕上的监视器。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShownMonitors {
    /// 任务栏监视器（当其开启时）。
    pub taskbar: bool,
    /// 桌面监视器（当其开启且有内容可显示时，见 `DesktopMonitor::shown`）。
    pub desktop: bool,
}

impl ShownMonitors {
    pub fn any(self) -> bool {
        self.taskbar || self.desktop
    }
}

impl Settings {
    pub fn shown_monitors(&self) -> ShownMonitors {
        ShownMonitors {
            taskbar: self.taskbar_monitor.enabled,
            desktop: self.desktop_monitor.shown(),
        }
    }

    /// 关闭主窗口时会带走的监视器：屏幕上的那些，除非关闭后让 Argus 继续在
    /// 后台运行。
    pub fn closing_takes(&self) -> ShownMonitors {
        if self.close_to_tray {
            ShownMonitors::default()
        } else {
            self.shown_monitors()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ShownMonitors;
    use crate::settings::Settings;

    fn settings(close_to_tray: bool, taskbar: bool, desktop: bool) -> Settings {
        let mut settings = Settings {
            close_to_tray,
            ..Settings::default()
        };
        settings.taskbar_monitor.enabled = taskbar;
        settings.desktop_monitor.enabled = desktop;
        settings
    }

    #[test]
    fn closing_takes_the_monitors_on_screen_only_when_it_exits() {
        for (taskbar, desktop) in [(true, false), (false, true), (true, true)] {
            let takes = settings(false, taskbar, desktop).closing_takes();
            assert_eq!(takes, ShownMonitors { taskbar, desktop });
            assert!(takes.any());
            // 保持在后台运行时，监视器保留。
            assert!(!settings(true, taskbar, desktop).closing_takes().any());
        }
        assert!(!settings(false, false, false).closing_takes().any());
    }

    #[test]
    fn a_desktop_monitor_with_nothing_to_show_is_not_on_screen() {
        let mut settings = settings(false, false, true);
        assert!(settings.closing_takes().desktop);
        settings.desktop_monitor.metrics.clear();
        assert!(!settings.closing_takes().any());
    }

    #[test]
    fn by_default_closing_keeps_argus_running() {
        assert!(Settings::default().close_to_tray);
        assert!(!Settings::default().closing_takes().any());
    }
}
