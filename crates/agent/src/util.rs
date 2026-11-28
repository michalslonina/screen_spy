pub use screen_spy_common::{now_ms, set_private_dir, set_private_file};

pub fn os_name() -> String {
    if cfg!(target_os = "linux") {
        // The session type matters for capture on Linux, so report it.
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        if session.is_empty() {
            "linux".to_string()
        } else {
            format!("linux/{session}")
        }
    } else if cfg!(target_os = "windows") {
        "windows".to_string()
    } else if cfg!(target_os = "macos") {
        "macos".to_string()
    } else {
        std::env::consts::OS.to_string()
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Make an even dimension: many encoders reject odd sizes in 4:2:0.
pub fn even(v: u32) -> u32 {
    (v / 2) * 2
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(20 * 1024 * 1024 * 1024), "20.0 GiB");
    }

    #[cfg_attr(test, test)]
    fn even_truncates() {
        assert_eq!(even(1281), 1280);
        assert_eq!(even(1280), 1280);
        assert_eq!(even(1), 0);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("human_bytes_scales", human_bytes_scales),
            ("even_truncates", even_truncates),
        ]
    }
}
