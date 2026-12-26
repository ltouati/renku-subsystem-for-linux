// SPDX-License-Identifier: MIT
//! RenkuShell Control Center & Today strip widget: live Linux VM CPU/RAM telemetry meter.

use renku_shell_sdk::run_widget;
use rsl::shell_sdk::{RslResourcesWidget, SocketControlBackend};

fn main() {
    run_widget(RslResourcesWidget::new(SocketControlBackend::from_env()));
}
