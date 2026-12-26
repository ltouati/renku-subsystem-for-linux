// SPDX-License-Identifier: MIT
//! RenkuShell Notification Center customizer for RSL notifications.

use renku_shell_sdk::run_notification_customizer;
use rsl::shell_sdk::{RslNotificationCustomizer, SocketControlBackend};

fn main() {
    run_notification_customizer(RslNotificationCustomizer::new(
        SocketControlBackend::from_env(),
    ));
}
