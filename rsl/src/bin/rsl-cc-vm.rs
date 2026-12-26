// SPDX-License-Identifier: MIT
//! RenkuShell Control Center widget: Linux VM start/stop toggle tile.

use renku_shell_sdk::run_widget;
use rsl::shell_sdk::{RslVmToggleWidget, SocketControlBackend};

fn main() {
    run_widget(RslVmToggleWidget::new(SocketControlBackend::from_env()));
}
