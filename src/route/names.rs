//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The names that routes are shown under, and the locks of the process-wide registries.

use super::*;

pub(super) fn recover_read_lock<'a, T>(lock: &'a RwLock<T>, name: &str) -> RwLockReadGuard<'a, T> {
    lock.read().unwrap_or_else(|poisoned| {
        warn!(lock = name, "Recovering from poisoned read lock");
        poisoned.into_inner()
    })
}

pub(super) fn recover_write_lock<'a, T>(
    lock: &'a RwLock<T>,
    name: &str,
) -> RwLockWriteGuard<'a, T> {
    lock.write().unwrap_or_else(|poisoned| {
        warn!(lock = name, "Recovering from poisoned write lock");
        poisoned.into_inner()
    })
}

pub(super) static ROUTE_DISPLAY_NAMES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();

/// Sets the name `route` is shown under in log lines, error text and DLQ metadata.
/// `route` stays the key: the registry, metric labels and default store tables keep it.
pub fn set_route_display_name(route: &str, display: &str) {
    let registry = ROUTE_DISPLAY_NAMES.get_or_init(|| RwLock::new(HashMap::new()));
    recover_write_lock(registry, "route_display_names")
        .insert(route.to_string(), display.to_string());
}

pub(super) fn display_name_of(route: &str) -> Option<String> {
    let reader = recover_read_lock(ROUTE_DISPLAY_NAMES.get()?, "route_display_names");
    reader.get(route).cloned()
}

/// The name to print for `route`: its display name, or `route` itself.
pub(crate) fn route_display_name(route: &str) -> String {
    display_name_of(route).unwrap_or_else(|| route.to_string())
}

/// Swaps the route key for its display name where text embeds it: `[route:…]` or quoted.
pub(super) fn show_route_name(text: String, name: &str, shown: &str) -> String {
    if name == shown {
        return text;
    }
    [("[route:", "]"), ("'", "'"), ("`", "`")]
        .iter()
        .fold(text, |text, (open, close)| {
            text.replace(
                &format!("{open}{name}{close}"),
                &format!("{open}{shown}{close}"),
            )
        })
}

/// [`show_route_name`] for an error. Left as it is, type included, without a display name.
pub(super) fn show_route_error(error: anyhow::Error, name: &str, shown: &str) -> anyhow::Error {
    if name == shown {
        return error;
    }
    anyhow::anyhow!(show_route_name(format!("{error:#}"), name, shown))
}
