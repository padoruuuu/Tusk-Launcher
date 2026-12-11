use std::env;
use std::process::Command;
use crate::theme::{Config, format_datetime, LocalTime};

// ============================================================================
// Shared Helpers
// ============================================================================

/// Spawns a command from a string like "program arg1 arg2", optionally
/// substituting `$XDG_SESSION_ID` with the real value. Returns `true` on success.
fn spawn_command(command_str: &str) -> bool {
    let command_str = if command_str.contains("$XDG_SESSION_ID") {
        match env::var("XDG_SESSION_ID") {
            Ok(id) => command_str.replace("$XDG_SESSION_ID", &id),
            Err(_) => return false,
        }
    } else {
        command_str.to_string()
    };

    let mut parts = command_str.split_whitespace();
    match parts.next() {
        Some(program) => Command::new(program).args(parts).spawn().is_ok(),
        None => false,
    }
}

/// Tries each command in order, stopping at the first one that succeeds.
fn try_commands(commands: &[String]) -> bool {
    commands.iter().any(|cmd| spawn_command(cmd))
}

// ============================================================================
// Clock
// ============================================================================

pub fn get_current_time(config: &Config) -> String {
    format_datetime(&LocalTime::now(), config)
}

// ============================================================================
// Power
// ============================================================================

fn execute_power_action(label: &str, commands: &[String]) {
    if !try_commands(commands) {
        eprintln!("Failed to {}: No working commands found in config", label);
    }
}

pub fn power_off(config: &Config) {
    execute_power_action("power off", &config.power_commands);
}

pub fn restart(config: &Config) {
    execute_power_action("restart", &config.restart_commands);
}

pub fn logout(config: &Config) {
    execute_power_action("logout", &config.logout_commands);
}

// System tray functionality has moved to src/sni.rs which implements the full
// StatusNotifierItem host/watcher, rendering icons directly inside the launcher window.

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Config, TimeOrder};

    #[test]
    fn test_get_current_time_not_empty() {
        assert!(!get_current_time(&Config::default()).is_empty());
    }

    #[test]
    fn test_get_current_time_custom_format() {
        let mut config = Config::default();
        config.time_format = "%H:%M:%S".into();
        config.time_order = TimeOrder::YmdHms;
        assert!(!get_current_time(&config).is_empty());
    }
}