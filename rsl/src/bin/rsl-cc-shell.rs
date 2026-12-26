// SPDX-License-Identifier: MIT
//! RenkuShell Control Center quick-action widget: open a Linux Terminal (`rsl`).

use renku_shell_sdk::run_widget;
use rsl::shell_sdk::{RslShellActionWidget, SocketControlBackend};

fn main() {
    run_widget(RslShellActionWidget::new(SocketControlBackend::from_env()));
}
