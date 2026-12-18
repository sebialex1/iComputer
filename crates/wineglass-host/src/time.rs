//! Real host wall-clock, monotonic, and local timezone services.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnixTime {
    pub secs: i64,
    pub nanos: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTimeInfo {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// Offset from UTC in seconds (east positive, e.g. +7200 for UTC+2).
    pub utc_offset_secs: i32,
    /// Timezone abbreviation/name if available from host OS.
    pub tz_name: String,
    /// True if 24-hour clock is preferred by locale/environment.
    pub prefer_24h: bool,
}

impl LocalTimeInfo {
    /// Format suitable for the iOS-style status bar (e.g. "01:08" or "1:08").
    pub fn format_status_bar(&self) -> String {
        if self.prefer_24h {
            format!("{:02}:{:02}", self.hour, self.minute)
        } else {
            let h12 = match self.hour % 12 {
                0 => 12,
                h => h,
            };
            format!("{h12}:{:02}", self.minute)
        }
    }

    /// ISO-like display string (e.g. "2026-12-19 01:08:42 +0200").
    pub fn format_iso(&self) -> String {
        let sign = if self.utc_offset_secs >= 0 { '+' } else { '-' };
        let abs = self.utc_offset_secs.unsigned_abs();
        let oh = abs / 3600;
        let om = (abs % 3600) / 60;
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {sign}{oh:02}{om:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Real host Unix timestamp (seconds + nanoseconds since 1970-01-01T00:00:00Z).
pub fn unix_time() -> UnixTime {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => UnixTime {
            secs: d.as_secs() as i64,
            nanos: d.subsec_nanos(),
        },
        Err(e) => {
            let d = e.duration();
            UnixTime {
                secs: -(d.as_secs() as i64),
                nanos: d.subsec_nanos(),
            }
        }
    }
}

pub fn unix_time_f64() -> f64 {
    let t = unix_time();
    (t.secs as f64) + (t.nanos as f64) * 1e-9
}

/// Host monotonic time in nanoseconds since first call (1:1 `mach_timebase_info`).
pub fn monotonic_nanos() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// Detect whether the host environment prefers 24-hour clock output.
/// Checks `LC_TIME` / `LC_ALL` / `LANG` on Unix; defaults to 24h for non-US locales.
fn detect_prefer_24h() -> bool {
    for var in ["LC_TIME", "LC_ALL", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            let upper = val.to_ascii_uppercase();
            if upper.starts_with("EN_US")
                || upper.starts_with("EN_CA")
                || upper.starts_with("EN_PH")
            {
                return false;
            }
            if !upper.is_empty() && upper != "C" && upper != "POSIX" {
                return true;
            }
        }
    }
    true
}

/// Read current host local time and timezone info.
pub fn local_time() -> LocalTimeInfo {
    let now = unix_time();
    local_time_from_unix(now.secs)
}

#[cfg(unix)]
pub fn local_time_from_unix(secs: i64) -> LocalTimeInfo {
    let t: libc::time_t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    let tz_name = unsafe {
        if tm.tm_zone.is_null() {
            "LOCAL".to_string()
        } else {
            std::ffi::CStr::from_ptr(tm.tm_zone)
                .to_string_lossy()
                .into_owned()
        }
    };
    LocalTimeInfo {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1).max(1) as u32,
        day: tm.tm_mday.max(1) as u32,
        hour: tm.tm_hour.clamp(0, 23) as u32,
        minute: tm.tm_min.clamp(0, 59) as u32,
        second: tm.tm_sec.clamp(0, 60) as u32,
        utc_offset_secs: tm.tm_gmtoff as i32,
        tz_name,
        prefer_24h: detect_prefer_24h(),
    }
}

#[cfg(windows)]
pub fn local_time_from_unix(_secs: i64) -> LocalTimeInfo {
    #[repr(C)]
    struct SystemTimeWin {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTimeWin,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTimeWin,
        daylight_bias: i32,
    }
    extern "system" {
        fn GetLocalTime(lp: *mut SystemTimeWin);
        fn GetTimeZoneInformation(lp: *mut TimeZoneInformation) -> u32;
    }
    let mut st: SystemTimeWin = unsafe { std::mem::zeroed() };
    let mut tzi: TimeZoneInformation = unsafe { std::mem::zeroed() };
    let tz_state = unsafe {
        GetLocalTime(&mut st);
        GetTimeZoneInformation(&mut tzi)
    };
    let bias_mins = if tz_state == 2 {
        tzi.bias + tzi.daylight_bias
    } else {
        tzi.bias + tzi.standard_bias
    };
    let name_buf = if tz_state == 2 {
        &tzi.daylight_name
    } else {
        &tzi.standard_name
    };
    let end = name_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(name_buf.len());
    let tz_name = String::from_utf16_lossy(&name_buf[..end]);
    LocalTimeInfo {
        year: st.w_year as i32,
        month: st.w_month.max(1) as u32,
        day: st.w_day.max(1) as u32,
        hour: st.w_hour as u32,
        minute: st.w_minute as u32,
        second: st.w_second as u32,
        // Windows bias is minutes WEST of UTC (invert sign for east-positive).
        utc_offset_secs: -bias_mins * 60,
        tz_name: if tz_name.is_empty() {
            "LOCAL".to_string()
        } else {
            tz_name
        },
        prefer_24h: detect_prefer_24h(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_time_is_real_and_monotonic_advances() {
        let t1 = unix_time();
        assert!(t1.secs > 1_700_000_000, "unix time must be real: {:?}", t1);
        let m1 = monotonic_nanos();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let m2 = monotonic_nanos();
        assert!(m2 > m1, "monotonic clock must advance");
        let lt = local_time();
        assert!(lt.year >= 2024 && (1..=12).contains(&lt.month));
        assert!(lt.hour <= 23 && lt.minute <= 59);
    }

    #[test]
    fn status_bar_format_respects_12h_and_24h() {
        let mut lt = LocalTimeInfo {
            year: 2026,
            month: 12,
            day: 19,
            hour: 0,
            minute: 5,
            second: 0,
            utc_offset_secs: 7200,
            tz_name: "EET".into(),
            prefer_24h: true,
        };
        assert_eq!(lt.format_status_bar(), "00:05");
        lt.prefer_24h = false;
        assert_eq!(lt.format_status_bar(), "12:05");
        lt.hour = 15;
        assert_eq!(lt.format_status_bar(), "3:05");
    }
}
