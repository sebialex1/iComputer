//! Real host OS battery reading.
//!
//! - Linux: reads `/sys/class/power_supply/*/capacity` and `status`, ignoring
//!   non-battery devices (`type != "Battery"`). Averages sensibly across
//!   multiple batteries when present.
//! - Windows: calls `GetSystemPowerStatus`.
//! - Desktop / no battery: `level = -1.0` and `state = BatteryState::Unknown`
//!   (never fabricates a fake laptop percentage).

use std::path::Path;

/// Matches `UIDevice.BatteryState` raw values on iOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum BatteryState {
    Unknown = 0,
    Unplugged = 1,
    Charging = 2,
    Full = 3,
}

impl BatteryState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Unplugged => "unplugged",
            Self::Charging => "charging",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatteryInfo {
    /// `0.0..=1.0` when a real battery is present, or `-1.0` when unknown/desktop.
    pub level: f32,
    pub state: BatteryState,
    /// True when plugged into AC or no battery exists (desktop power).
    pub is_plugged_in: bool,
    /// True when a physical battery was detected.
    pub has_battery: bool,
}

impl BatteryInfo {
    pub fn unknown_desktop() -> Self {
        Self {
            level: -1.0,
            state: BatteryState::Unknown,
            is_plugged_in: true,
            has_battery: false,
        }
    }

    pub fn percent(&self) -> Option<u8> {
        if self.has_battery && self.level >= 0.0 {
            Some((self.level.clamp(0.0, 1.0) * 100.0).round() as u8)
        } else {
            None
        }
    }
}

/// Read the real host battery status.
pub fn read_battery() -> BatteryInfo {
    read_battery_os()
}

#[cfg(target_os = "linux")]
fn read_battery_os() -> BatteryInfo {
    read_linux_power_supply(Path::new("/sys/class/power_supply"))
}

#[cfg(any(target_os = "linux", test))]
pub fn read_linux_power_supply(root: &Path) -> BatteryInfo {
    let Ok(entries) = std::fs::read_dir(root) else {
        return BatteryInfo::unknown_desktop();
    };
    let mut sum_cap = 0.0_f32;
    let mut count = 0u32;
    let mut any_charging = false;
    let mut any_discharging = false;
    let mut all_full = true;

    for entry in entries.flatten() {
        let dir = entry.path();
        let ty = std::fs::read_to_string(dir.join("type"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if !ty.eq_ignore_ascii_case("battery") {
            continue;
        }
        let Ok(cap_str) = std::fs::read_to_string(dir.join("capacity")) else {
            continue;
        };
        let Ok(cap) = cap_str.trim().parse::<f32>() else {
            continue;
        };
        let status = std::fs::read_to_string(dir.join("status"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        sum_cap += (cap / 100.0).clamp(0.0, 1.0);
        count += 1;
        match status.as_str() {
            "charging" => {
                any_charging = true;
                all_full = false;
            }
            "discharging" => {
                any_discharging = true;
                all_full = false;
            }
            "full" => {}
            _ => {
                all_full = false;
            }
        }
    }

    if count == 0 {
        return BatteryInfo::unknown_desktop();
    }
    let level = (sum_cap / count as f32).clamp(0.0, 1.0);
    let state = if any_charging {
        BatteryState::Charging
    } else if all_full {
        BatteryState::Full
    } else if any_discharging {
        BatteryState::Unplugged
    } else {
        BatteryState::Unknown
    };
    BatteryInfo {
        level,
        state,
        is_plugged_in: !any_discharging,
        has_battery: true,
    }
}

#[cfg(windows)]
fn read_battery_os() -> BatteryInfo {
    #[repr(C)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }
    extern "system" {
        fn GetSystemPowerStatus(lp: *mut SystemPowerStatus) -> i32;
    }
    let mut sps: SystemPowerStatus = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetSystemPowerStatus(&mut sps) };
    if ok == 0 {
        return BatteryInfo::unknown_desktop();
    }
    // 128 = no system battery, 255 = unknown status
    if (sps.battery_flag & 128) != 0 || sps.battery_life_percent == 255 {
        return BatteryInfo::unknown_desktop();
    }
    let level = (sps.battery_life_percent.min(100) as f32) / 100.0;
    let charging = (sps.battery_flag & 8) != 0;
    let plugged = sps.ac_line_status == 1;
    let state = if charging {
        BatteryState::Charging
    } else if plugged && level >= 0.99 {
        BatteryState::Full
    } else if !plugged {
        BatteryState::Unplugged
    } else {
        BatteryState::Unknown
    };
    BatteryInfo {
        level,
        state,
        is_plugged_in: plugged,
        has_battery: true,
    }
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
fn read_battery_os() -> BatteryInfo {
    BatteryInfo::unknown_desktop()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_power_supply_handles_desktop_single_and_multi_battery() {
        let base = std::env::temp_dir().join(format!("wg_bat_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Empty -> desktop unknown
        let empty = read_linux_power_supply(&base);
        assert!(!empty.has_battery);
        assert_eq!(empty.level, -1.0);
        assert_eq!(empty.state, BatteryState::Unknown);

        // Non-battery AC device ignored
        let ac = base.join("AC0");
        std::fs::create_dir_all(&ac).unwrap();
        std::fs::write(ac.join("type"), "Mains\n").unwrap();
        assert!(!read_linux_power_supply(&base).has_battery);

        // Single battery charging at 73%
        let b0 = base.join("BAT0");
        std::fs::create_dir_all(&b0).unwrap();
        std::fs::write(b0.join("type"), "Battery\n").unwrap();
        std::fs::write(b0.join("capacity"), "73\n").unwrap();
        std::fs::write(b0.join("status"), "Charging\n").unwrap();
        let one = read_linux_power_supply(&base);
        assert!(one.has_battery);
        assert_eq!(one.percent(), Some(73));
        assert_eq!(one.state, BatteryState::Charging);
        assert!(one.is_plugged_in);

        // Multi-battery: BAT0 (73% Charging) + BAT1 (27% Discharging) -> avg 50%
        let b1 = base.join("BAT1");
        std::fs::create_dir_all(&b1).unwrap();
        std::fs::write(b1.join("type"), "Battery\n").unwrap();
        std::fs::write(b1.join("capacity"), "27\n").unwrap();
        std::fs::write(b1.join("status"), "Discharging\n").unwrap();
        let multi = read_linux_power_supply(&base);
        assert!(multi.has_battery);
        assert_eq!(multi.percent(), Some(50));
        assert_eq!(multi.state, BatteryState::Charging);

        let _ = std::fs::remove_dir_all(&base);
    }
}
