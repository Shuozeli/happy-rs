//! `utils/lidState.ts`: should the client try to reconnect now?

/// Any non-loopback IPv4 interface.
pub fn has_network_connectivity() -> bool {
    if_addrs::get_if_addrs().map(|ifs| ifs.iter().any(|i| !i.is_loopback() && i.ip().is_ipv4())).unwrap_or(true)
}

/// macOS clamshell state (always false elsewhere).
pub fn is_lid_closed() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("ioreg")
            .args(["-r", "-k", "AppleClamshellState", "-d", "4"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("\"AppleClamshellState\" = Yes"))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    false
}

pub fn has_external_display() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(o) = std::process::Command::new("system_profiler").args(["SPDisplaysDataType", "-json"]).output() else { return false };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else { return false };
        v["SPDisplaysDataType"].as_array().into_iter().flatten().any(|gpu| {
            gpu["spdisplays_ndrvs"].as_array().into_iter().flatten().any(|d| {
                !(d["spdisplays_builtin"] == "spdisplays_yes" || d["spdisplays_connection_type"] == "spdisplays_internal")
            })
        })
    }
    #[cfg(not(target_os = "macos"))]
    false
}

pub fn should_reconnect() -> bool {
    // Lid-closed only blocks reconnect when there is no external display (checked lazily: the
    // display probe is slow on macOS).
    has_network_connectivity() && (!is_lid_closed() || has_external_display())
}
