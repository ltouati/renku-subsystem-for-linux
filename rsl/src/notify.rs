// SPDX-License-Identifier: MIT
//! Host desktop notification emitter for RSL (`rsld` / `rsl`).
//!
//! Dispatches notifications to RenkuOS `notification_server` via `/boot/system/bin/notify`
//! using group `"RSL"` so RenkuShell's Notification Center and our `rsl-notify-customizer`
//! SDK plugin can group, badge, and attach interactive actions to RSL alerts.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

/// Notification group shared across `rsld`, `rsl-gui`, and the RenkuShell SDK plugins.
pub const RSL_NOTIFICATION_GROUP: &str = "RSL";

const NOTIFY_QUEUE_CAPACITY: usize = 16;
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(3);

/// Severity level mapped to RenkuOS `notify --type`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyLevel {
    Information,
    Important,
    Error,
}

impl NotifyLevel {
    #[must_use]
    pub const fn as_notify_type(self) -> &'static str {
        match self {
            Self::Information => "information",
            Self::Important => "important",
            Self::Error => "error",
        }
    }
}

/// Sink for emitting host desktop notifications from `rsld`.
pub trait NotificationSink: Send + Sync + 'static {
    fn send(&self, level: NotifyLevel, title: &str, body: &str);
}

fn sanitize_field(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|&c| c == ' ' || !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Build safe CLI arguments for RenkuOS `/boot/system/bin/notify`.
///
/// RenkuOS `notify` rejects `--` as an unrecognized option; prefix any leading `-`
/// in the body with a single space to prevent option injection (e.g. `--onClickApp`).
#[must_use]
pub fn build_rsl_notify_args(level: NotifyLevel, title: &str, body: &str) -> Vec<String> {
    let safe_title = sanitize_field(title, 96);
    let safe_title = if safe_title.is_empty() {
        "RSL".to_string()
    } else {
        safe_title
    };
    let safe_body = sanitize_field(body, 256);

    let mut args = vec![
        "--type".to_string(),
        level.as_notify_type().to_string(),
        "--group".to_string(),
        RSL_NOTIFICATION_GROUP.to_string(),
        "--title".to_string(),
        safe_title,
    ];
    if !safe_body.is_empty() {
        if safe_body.starts_with('-') {
            args.push(format!(" {safe_body}"));
        } else {
            args.push(safe_body);
        }
    }
    args
}

fn wait_bounded(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return,
        }
    }
}

fn dispatch_notify_cli(level: NotifyLevel, title: &str, body: &str) {
    let bin = if Path::new("/boot/system/bin/notify").is_file() {
        "/boot/system/bin/notify"
    } else {
        return;
    };
    let args = build_rsl_notify_args(level, title, body);
    if let Ok(mut child) = Command::new(bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        wait_bounded(&mut child, NOTIFY_TIMEOUT);
    }
}

struct NotifyJob {
    level: NotifyLevel,
    title: String,
    body: String,
}

/// Non-blocking, bounded-queue host notification sink backed by a single worker thread.
///
/// Guarantees that emitting notifications from `rsld` never blocks the accept loop,
/// VM control requests, or agent reader thread, and drops excess bursts instead of
/// spawning unbounded child processes.
pub struct RenkuNotificationSink {
    tx: SyncSender<NotifyJob>,
}

impl RenkuNotificationSink {
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel::<NotifyJob>(NOTIFY_QUEUE_CAPACITY);
        let _ = thread::Builder::new()
            .name("rsld-notify".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    dispatch_notify_cli(job.level, &job.title, &job.body);
                }
            });
        Self { tx }
    }

    /// Fire-and-forget one-shot notification helper for CLI / startup paths.
    pub fn send_once(level: NotifyLevel, title: &str, body: &str) {
        let title = title.to_string();
        let body = body.to_string();
        let _ = thread::Builder::new()
            .name("rsl-notify-once".to_string())
            .spawn(move || {
                dispatch_notify_cli(level, &title, &body);
            });
    }
}

impl Default for RenkuNotificationSink {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationSink for RenkuNotificationSink {
    fn send(&self, level: NotifyLevel, title: &str, body: &str) {
        let _ = self.tx.try_send(NotifyJob {
            level,
            title: title.to_string(),
            body: body.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_uses_rsl_group_and_type() {
        let args = build_rsl_notify_args(
            NotifyLevel::Information,
            "Linux VM Started",
            "ubuntu (4 vCPU, 2048 MiB) is ready.",
        );
        assert_eq!(
            args,
            vec![
                "--type",
                "information",
                "--group",
                "RSL",
                "--title",
                "Linux VM Started",
                "ubuntu (4 vCPU, 2048 MiB) is ready.",
            ]
        );
    }

    #[test]
    fn build_args_guards_leading_dash_in_body() {
        let args = build_rsl_notify_args(
            NotifyLevel::Error,
            "Linux VM Error",
            "--onClickApp /evil/bin",
        );
        assert_eq!(args.last().map(String::as_str), Some(" --onClickApp /evil/bin"));
    }

    #[test]
    fn build_args_strips_control_chars_and_falls_back_on_empty_title() {
        let args = build_rsl_notify_args(
            NotifyLevel::Important,
            "\x1b\n\t",
            "line1\nline2",
        );
        assert_eq!(args[5], "RSL");
        assert_eq!(args[6], "line1line2");
    }
}
