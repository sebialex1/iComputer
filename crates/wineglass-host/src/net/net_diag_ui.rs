//! Network diagnostics screen fed by real host counters.
//!
//! Every number shown by [`NetDiagScreen`] comes from the operating system:
//!
//! | Value | Source |
//! |---|---|
//! | per-interface bytes/packets/errors/drops | `/proc/net/dev` |
//! | interface MTU | `/sys/class/net/<if>/mtu` |
//! | IPv4 default route | `/proc/net/route` |
//! | IPv6 default route | `/proc/net/ipv6_route` |
//! | TCP segment/retransmit/open counters | `/proc/net/snmp` (`Tcp:` rows) |
//! | established TCP connections | `/proc/net/tcp` + `/proc/net/tcp6` |
//!
//! When a source cannot be read the screen says "unavailable" and no number is
//! printed for it; rates appear only once two samples exist. Nothing here is
//! estimated, cached from a previous build, or synthesised.
//!
//! The screen is a row model plus plain-text rendering, so the Android
//! launcher and the desktop shell can draw the same rows in the minimal
//! black/white style without this module depending on a UI toolkit.
//!
//! Each collection can emit one structured log line
//! ([`NetDiagScreen::log_line`]), for example
//! `[wineglass:net-diag] src=proc-net-dev iface=wlan0 rx_bytes=... tcp_out=...`,
//! which is the line to grep with `adb logcat -s RustStdoutStderr`.

#![allow(dead_code)]

use std::fmt::Write as _;
use std::time::Duration;

/// One interface's raw kernel counters, exactly as the OS reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
}

impl Counters {
    /// Difference between two samples. Saturating per field: a counter that
    /// went backwards (interface recreated, kernel reset) yields 0 for that
    /// field rather than an enormous wrapped value.
    pub fn delta(&self, older: &Counters) -> Counters {
        Counters {
            rx_bytes: self.rx_bytes.saturating_sub(older.rx_bytes),
            rx_packets: self.rx_packets.saturating_sub(older.rx_packets),
            rx_errors: self.rx_errors.saturating_sub(older.rx_errors),
            rx_dropped: self.rx_dropped.saturating_sub(older.rx_dropped),
            tx_bytes: self.tx_bytes.saturating_sub(older.tx_bytes),
            tx_packets: self.tx_packets.saturating_sub(older.tx_packets),
            tx_errors: self.tx_errors.saturating_sub(older.tx_errors),
            tx_dropped: self.tx_dropped.saturating_sub(older.tx_dropped),
        }
    }
}

/// Counters for one interface plus its configured MTU when sysfs exposes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceCounters {
    pub name: String,
    pub counters: Counters,
    pub mtu: Option<u32>,
}

/// Where a snapshot came from, so the screen can be honest about its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CounterSource {
    /// Read successfully from `/proc/net/dev` (Linux and Android).
    ProcNetDev,
    /// Not read; the reason is shown to the user.
    Unavailable(&'static str),
}

impl CounterSource {
    pub fn label(&self) -> &str {
        match self {
            CounterSource::ProcNetDev => "proc-net-dev",
            CounterSource::Unavailable(reason) => reason,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self, CounterSource::ProcNetDev)
    }
}

/// A point-in-time reading of every interface the OS reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountersSnapshot {
    pub interfaces: Vec<InterfaceCounters>,
    pub source: CounterSource,
}

impl CountersSnapshot {
    pub fn interface(&self, name: &str) -> Option<&InterfaceCounters> {
        self.interfaces.iter().find(|i| i.name == name)
    }
}

/// TCP counters from the kernel's `Tcp:` MIB row (`/proc/net/snmp`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TcpCounters {
    pub active_opens: u64,
    pub passive_opens: u64,
    pub attempt_fails: u64,
    pub estab_resets: u64,
    pub in_segs: u64,
    pub out_segs: u64,
    pub retrans_segs: u64,
    pub in_errs: u64,
}

impl TcpCounters {
    /// Retransmitted segments as a percentage of segments sent. `None` when
    /// nothing has been sent, because 0/0 is not a rate.
    pub fn retrans_percent(&self) -> Option<f64> {
        if self.out_segs == 0 {
            return None;
        }
        Some(self.retrans_segs as f64 * 100.0 / self.out_segs as f64)
    }
}

// ------------------------------------------------------------- parsing

/// Parses `/proc/net/dev`. The file has two header lines, then one line per
/// interface: `name:` followed by 16 numbers (8 receive, 8 transmit).
/// Unparseable lines are skipped rather than guessed at.
pub fn parse_proc_net_dev(text: &str) -> Vec<(String, Counters)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            continue;
        }
        let fields = parse_u64s(rest);
        if fields.len() < 16 {
            continue;
        }
        out.push((
            name.to_string(),
            Counters {
                rx_bytes: fields[0],
                rx_packets: fields[1],
                rx_errors: fields[2],
                rx_dropped: fields[3],
                tx_bytes: fields[8],
                tx_packets: fields[9],
                tx_errors: fields[10],
                tx_dropped: fields[11],
            },
        ));
    }
    out
}

fn parse_u64s(text: &str) -> Vec<u64> {
    text.split_whitespace()
        .map(|f| f.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()
        .unwrap_or_default()
}

/// Parses the `Tcp:` pair in `/proc/net/snmp`: a header row naming the fields
/// and the value row beneath it. Column order is taken from the header, so a
/// kernel that adds a column still yields the right numbers.
pub fn parse_proc_net_snmp(text: &str) -> Option<TcpCounters> {
    let mut lines = text.lines();
    let mut header: Option<Vec<&str>> = None;
    for line in lines.by_ref() {
        if let Some(rest) = line.strip_prefix("Tcp:") {
            header = Some(rest.split_whitespace().collect());
            break;
        }
    }
    let header = header?;
    let tokens: Vec<&str> = lines
        .find_map(|line| line.strip_prefix("Tcp:"))?
        .split_whitespace()
        .collect();
    // Some columns are legitimately negative (MaxConn is -1), so each column
    // is parsed on its own and a column we need that does not parse fails the
    // whole row rather than silently reading 0.
    let values: Vec<Option<u64>> = tokens.iter().map(|t| t.parse::<u64>().ok()).collect();
    if values.len() < header.len() {
        return None;
    }
    let get = |name: &str| -> Option<u64> {
        header
            .iter()
            .position(|h| *h == name)
            .and_then(|i| values.get(i).copied().flatten())
    };
    Some(TcpCounters {
        active_opens: get("ActiveOpens")?,
        passive_opens: get("PassiveOpens")?,
        attempt_fails: get("AttemptFails")?,
        estab_resets: get("EstabResets")?,
        in_segs: get("InSegs")?,
        out_segs: get("OutSegs")?,
        retrans_segs: get("RetransSegs")?,
        in_errs: get("InErrs")?,
    })
}

/// Parses `/proc/net/route` and returns the interface carrying the usable
/// IPv4 default route (destination `00000000`, mask `00000000`, RTF_UP set).
/// This inspects the local routing table only; it sends no packets.
pub fn parse_default_ipv4_route(text: &str) -> Option<String> {
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 {
            continue;
        }
        let (interface, destination, flags, mask) = (f[0], f[1], f[3], f[7]);
        if destination != "00000000" || mask != "00000000" {
            continue;
        }
        if route_is_up(flags) {
            return Some(interface.to_string());
        }
    }
    None
}

/// Parses `/proc/net/ipv6_route`. A default route has an all-zero destination
/// with prefix length `00`; the interface name is the last column.
pub fn parse_default_ipv6_route(text: &str) -> Option<String> {
    const ZERO_DEST: &str = "00000000000000000000000000000000";
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let (destination, prefix, flags, interface) = (f[0], f[1], f[8], f[9]);
        if !destination.eq_ignore_ascii_case(ZERO_DEST) || prefix != "00" {
            continue;
        }
        if route_is_up(flags) {
            return Some(interface.to_string());
        }
    }
    None
}

fn route_is_up(flags: &str) -> bool {
    const RTF_UP: u32 = 0x1;
    u32::from_str_radix(flags, 16).is_ok_and(|f| f & RTF_UP != 0)
}

/// Counts sockets in the ESTABLISHED state (`01`) in `/proc/net/tcp` or
/// `/proc/net/tcp6`. Listening and time-wait sockets are not connections.
pub fn count_established_tcp(text: &str) -> usize {
    text.lines()
        .skip(1)
        .filter(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            f.len() > 3 && f[3] == "01"
        })
        .count()
}

/// Parses the single number in `/sys/class/net/<if>/mtu`.
pub fn parse_mtu(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok().filter(|m| *m > 0)
}

// -------------------------------------------------------- OS sampling

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Reads `/proc/net/dev` for real. Never fabricates: on any failure the
/// snapshot carries [`CounterSource::Unavailable`] with the reason.
pub fn sample_counters() -> CountersSnapshot {
    let text = match read("/proc/net/dev") {
        Some(text) => text,
        None => return unavailable(io_reason("/proc/net/dev")),
    };
    let parsed = parse_proc_net_dev(&text);
    if parsed.is_empty() {
        return unavailable("proc-net-dev empty");
    }
    let interfaces = parsed
        .into_iter()
        .map(|(name, counters)| {
            let mtu = read(&format!("/sys/class/net/{name}/mtu")).and_then(|t| parse_mtu(&t));
            InterfaceCounters {
                name,
                counters,
                mtu,
            }
        })
        .collect();
    CountersSnapshot {
        interfaces,
        source: CounterSource::ProcNetDev,
    }
}

fn unavailable(reason: &'static str) -> CountersSnapshot {
    CountersSnapshot {
        interfaces: Vec::new(),
        source: CounterSource::Unavailable(reason),
    }
}

fn io_reason(path: &str) -> &'static str {
    match std::fs::read_to_string(path) {
        Err(err) => match err.kind() {
            std::io::ErrorKind::NotFound => "procfs missing",
            std::io::ErrorKind::PermissionDenied => "procfs permission denied",
            _ => "procfs unreadable",
        },
        Ok(_) => "procfs unreadable",
    }
}

pub fn read_default_ipv4_route() -> Option<String> {
    parse_default_ipv4_route(&read("/proc/net/route")?)
}

pub fn read_default_ipv6_route() -> Option<String> {
    parse_default_ipv6_route(&read("/proc/net/ipv6_route")?)
}

/// Reads the kernel's TCP counters.
pub fn sample_tcp_counters() -> Option<TcpCounters> {
    parse_proc_net_snmp(&read("/proc/net/snmp")?)
}

/// Counts established TCP connections across both address families.
/// `None` when neither table is readable, so the screen can say so.
pub fn count_established_connections() -> Option<usize> {
    let v4 = read("/proc/net/tcp");
    let v6 = read("/proc/net/tcp6");
    if v4.is_none() && v6.is_none() {
        return None;
    }
    Some(
        v4.map(|t| count_established_tcp(&t)).unwrap_or(0)
            + v6.map(|t| count_established_tcp(&t)).unwrap_or(0),
    )
}

// ---------------------------------------------------------- formatting

/// Byte count in binary units with one decimal place above 1 KiB.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Bytes-per-second between two readings of the same counter.
/// `None` when the interval is zero or the counter went backwards, because
/// neither case yields a defensible rate.
pub fn bytes_per_sec(newer: u64, older: u64, elapsed: Duration) -> Option<f64> {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 || newer < older {
        return None;
    }
    Some(newer.saturating_sub(older) as f64 / secs)
}

fn format_rate(value: f64) -> String {
    format!("{}/s", format_bytes(value.round().max(0.0) as u64))
}

// ------------------------------------------------------------- screen

/// One label/value row of the diagnostics screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagRow {
    pub label: String,
    pub value: String,
}

impl DiagRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

/// Everything one screen collection needs, all optional so a missing source
/// degrades to an honest line instead of a zero.
#[derive(Debug, Clone)]
pub struct DiagInput<'a> {
    pub now: &'a CountersSnapshot,
    /// Earlier snapshot plus the interval since it; enables rate rows.
    pub previous: Option<(&'a CountersSnapshot, Duration)>,
    pub default_route_v4: Option<&'a str>,
    pub default_route_v6: Option<&'a str>,
    pub tcp: Option<&'a TcpCounters>,
    pub established: Option<usize>,
}

impl<'a> DiagInput<'a> {
    /// Only the counter snapshot is required; every other source defaults to
    /// absent, which the screen reports as "unavailable" or "none".
    pub fn new(now: &'a CountersSnapshot) -> Self {
        Self {
            now,
            previous: None,
            default_route_v4: None,
            default_route_v6: None,
            tcp: None,
            established: None,
        }
    }
}

/// The diagnostics screen: real counters rendered as a small row list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetDiagScreen {
    pub title: &'static str,
    pub rows: Vec<DiagRow>,
    /// Set when part of the picture is missing, so the UI can say why.
    pub note: Option<String>,
    /// The TCP counters behind the "TCP" row, kept for structured logging.
    pub tcp: Option<TcpCounters>,
    /// The connection count behind the "Connections" row.
    pub established: Option<usize>,
}

impl NetDiagScreen {
    pub const TITLE: &'static str = "Network";

    /// Builds the screen from a counter snapshot and the other real readings.
    pub fn collect(input: &DiagInput<'_>) -> Self {
        let now = input.now;
        let mut rows = Vec::new();
        let mut note = None;

        if let CounterSource::Unavailable(reason) = &now.source {
            rows.push(DiagRow::new("Counters", "unavailable"));
            note = Some(format!("Interface counters unavailable: {reason}."));
        }

        rows.push(DiagRow::new(
            "Default route",
            input.default_route_v4.unwrap_or("none"),
        ));
        rows.push(DiagRow::new(
            "Default route (IPv6)",
            input.default_route_v6.unwrap_or("none"),
        ));

        match input.tcp {
            Some(tcp) => rows.push(DiagRow::new("TCP", describe_tcp(tcp))),
            None => rows.push(DiagRow::new("TCP", "unavailable")),
        }

        match input.established {
            Some(count) => rows.push(DiagRow::new("Connections", format!("{count} established"))),
            None => rows.push(DiagRow::new("Connections", "unavailable")),
        }

        for interface in &now.interfaces {
            rows.push(DiagRow::new(
                interface.name.clone(),
                describe_counters(interface),
            ));
            let rate = input.previous.and_then(|(prev, elapsed)| {
                let older = prev.interface(&interface.name)?;
                let rx = bytes_per_sec(
                    interface.counters.rx_bytes,
                    older.counters.rx_bytes,
                    elapsed,
                )?;
                let tx = bytes_per_sec(
                    interface.counters.tx_bytes,
                    older.counters.tx_bytes,
                    elapsed,
                )?;
                Some((rx, tx))
            });
            match rate {
                Some((rx, tx)) => rows.push(DiagRow::new(
                    format!("{} now", interface.name),
                    format!("RX {} · TX {}", format_rate(rx), format_rate(tx)),
                )),
                None if now.source.is_live() => rows.push(DiagRow::new(
                    format!("{} now", interface.name),
                    "collecting (first sample)",
                )),
                None => {}
            }
        }

        Self {
            title: Self::TITLE,
            rows,
            note,
            tcp: input.tcp.copied(),
            established: input.established,
        }
    }

    /// Samples every real source once and returns the screen plus the counter
    /// snapshot to keep as the baseline for the next rate computation.
    pub fn sample(previous: Option<(&CountersSnapshot, Duration)>) -> (Self, CountersSnapshot) {
        let now = sample_counters();
        let tcp = sample_tcp_counters();
        let established = count_established_connections();
        let route_v4 = read_default_ipv4_route();
        let route_v6 = read_default_ipv6_route();
        let screen = Self::collect(&DiagInput {
            now: &now,
            previous,
            default_route_v4: route_v4.as_deref(),
            default_route_v6: route_v6.as_deref(),
            tcp: tcp.as_ref(),
            established,
        });
        (screen, now)
    }

    /// Plain-text rendering: title, then `label: value` per row, then the note.
    /// The Android UI draws the same rows in its own minimal style.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = vec![self.title.to_string()];
        for row in &self.rows {
            lines.push(format!("{}: {}", row.label, row.value));
        }
        if let Some(note) = &self.note {
            lines.push(note.clone());
        }
        lines
    }

    /// One structured log line describing the counters just read. Contains no
    /// URLs, payloads or addresses — counters and interface names only.
    pub fn log_line(&self, now: &CountersSnapshot) -> String {
        let mut line = String::from("[wineglass:net-diag]");
        let _ = write!(line, " src={}", now.source.label().replace(' ', "-"));
        if now.interfaces.is_empty() {
            line.push_str(" iface=none");
        }
        for interface in &now.interfaces {
            let c = &interface.counters;
            let _ = write!(
                line,
                " iface={} rx_bytes={} tx_bytes={} rx_err={} tx_err={} rx_drop={} tx_drop={}",
                interface.name,
                c.rx_bytes,
                c.tx_bytes,
                c.rx_errors,
                c.tx_errors,
                c.rx_dropped,
                c.tx_dropped
            );
            if let Some(mtu) = interface.mtu {
                let _ = write!(line, " mtu={mtu}");
            }
            let _ = write!(line, " state={}", describe_state(interface));
        }
        for (label, value) in [
            ("Default route", self.value_of("Default route")),
            (
                "Default route (IPv6)",
                self.value_of("Default route (IPv6)"),
            ),
        ] {
            let _ = write!(line, " {}={}", slug(label), value.replace(' ', "_"));
        }
        match &self.tcp {
            Some(tcp) => {
                let _ = write!(
                    line,
                    " tcp_in_segs={} tcp_out_segs={} tcp_retrans={}",
                    tcp.in_segs, tcp.out_segs, tcp.retrans_segs
                );
                match tcp.retrans_percent() {
                    Some(percent) => {
                        let _ = write!(line, " tcp_retrans_pct={percent:.2}");
                    }
                    None => line.push_str(" tcp_retrans_pct=na"),
                }
                let _ = write!(
                    line,
                    " tcp_attempt_fails={} tcp_estab_resets={}",
                    tcp.attempt_fails, tcp.estab_resets
                );
            }
            None => line.push_str(" tcp=unavailable"),
        }
        match self.established {
            Some(count) => {
                let _ = write!(line, " established={count}");
            }
            None => line.push_str(" established=unavailable"),
        }
        line
    }

    fn value_of(&self, label: &str) -> String {
        self.rows
            .iter()
            .find(|r| r.label == label)
            .map(|r| r.value.clone())
            .unwrap_or_else(|| "none".to_string())
    }
}

fn slug(label: &str) -> String {
    let mut out = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

fn describe_counters(interface: &InterfaceCounters) -> String {
    let c = &interface.counters;
    let mut out = format!(
        "RX {} · TX {}",
        format_bytes(c.rx_bytes),
        format_bytes(c.tx_bytes)
    );
    if let Some(mtu) = interface.mtu {
        let _ = write!(out, " · MTU {mtu}");
    }
    let errors = c.rx_errors.saturating_add(c.tx_errors);
    let dropped = c.rx_dropped.saturating_add(c.tx_dropped);
    if errors > 0 || dropped > 0 {
        let _ = write!(out, " · {errors} err · {dropped} drop");
    }
    out
}

fn describe_tcp(tcp: &TcpCounters) -> String {
    let mut out = format!(
        "{} out · {} in segs",
        format_count(tcp.out_segs),
        format_count(tcp.in_segs)
    );
    match tcp.retrans_percent() {
        Some(percent) => {
            let _ = write!(
                out,
                " · {} retrans ({percent:.2}%)",
                format_count(tcp.retrans_segs)
            );
        }
        None => out.push_str(" · no segments sent"),
    }
    if tcp.attempt_fails > 0 || tcp.estab_resets > 0 {
        let _ = write!(
            out,
            " · {} failed · {} resets",
            format_count(tcp.attempt_fails),
            format_count(tcp.estab_resets)
        );
    }
    out
}

/// Segment and connection counts are plain counts; formatting them with byte
/// units (KiB/MiB) would misstate what the number measures.
fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn describe_state(interface: &InterfaceCounters) -> &'static str {
    let c = &interface.counters;
    if c.rx_bytes == 0 && c.tx_bytes == 0 {
        "idle"
    } else {
        "active"
    }
}

// -------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    const DEV_SAMPLE: &str = "Inter-|   Receive                                                |  Transmit\n\
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
    lo: 2048  16    0    0    0     0          0         0     2048  16    0    0    0     0       0          0\n\
enp2s0: 11601956996 9182478    3 34265    0     0          0       682 795113406 1565756    5    2    0     0       0          0\n";

    const SNMP_SAMPLE: &str = "Ip: Forwarding DefaultTTL InReceives\n\
Ip: 2 64 1239265\n\
Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors\n\
Tcp: 1 200 120000 -1 12345 678 9 10 11 200000 190000 55 2 30 0\n\
Udp: InDatagrams NoPorts\n\
Udp: 10 2\n";

    fn snapshot(interface: &str, rx: u64, tx: u64) -> CountersSnapshot {
        CountersSnapshot {
            interfaces: vec![InterfaceCounters {
                name: interface.to_string(),
                counters: Counters {
                    rx_bytes: rx,
                    tx_bytes: tx,
                    ..Counters::default()
                },
                mtu: Some(1500),
            }],
            source: CounterSource::ProcNetDev,
        }
    }

    fn input<'a>(now: &'a CountersSnapshot) -> DiagInput<'a> {
        DiagInput::new(now)
    }

    #[test]
    fn parses_proc_net_dev_receive_and_transmit_fields() {
        let parsed = parse_proc_net_dev(DEV_SAMPLE);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "lo");
        assert_eq!(
            parsed[0].1,
            Counters {
                rx_bytes: 2048,
                rx_packets: 16,
                rx_errors: 0,
                rx_dropped: 0,
                tx_bytes: 2048,
                tx_packets: 16,
                tx_errors: 0,
                tx_dropped: 0,
            }
        );
        let wan = parsed[1].1;
        assert_eq!(wan.rx_bytes, 11_601_956_996);
        assert_eq!(wan.tx_bytes, 795_113_406);
        assert_eq!(wan.rx_errors, 3);
        assert_eq!(wan.rx_dropped, 34_265);
        assert_eq!(wan.tx_errors, 5);
        assert_eq!(wan.tx_dropped, 2);
    }

    #[test]
    fn skips_header_and_malformed_lines() {
        let text = "Inter-| x | y\n face | a | b\nbad-line\neth0: 1 2 3\neth1: 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16\n";
        let parsed = parse_proc_net_dev(text);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "eth1");
        assert_eq!(parsed[0].1.rx_bytes, 1);
        assert_eq!(parsed[0].1.tx_bytes, 9);
        assert_eq!(parsed[0].1.tx_dropped, 12);
    }

    #[test]
    fn delta_saturates_when_a_counter_resets() {
        let older = Counters {
            rx_bytes: 100,
            tx_bytes: 500,
            ..Counters::default()
        };
        let newer = Counters {
            rx_bytes: 40,
            tx_bytes: 900,
            ..Counters::default()
        };
        let d = newer.delta(&older);
        assert_eq!(d.rx_bytes, 0);
        assert_eq!(d.tx_bytes, 400);
    }

    #[test]
    fn rate_needs_a_positive_interval_and_monotonic_counter() {
        assert_eq!(
            bytes_per_sec(2000, 1000, Duration::from_secs(2)),
            Some(500.0)
        );
        assert_eq!(bytes_per_sec(2000, 1000, Duration::ZERO), None);
        assert_eq!(bytes_per_sec(10, 1000, Duration::from_secs(1)), None);
        assert_eq!(bytes_per_sec(1000, 1000, Duration::from_secs(1)), Some(0.0));
    }

    #[test]
    fn formats_bytes_in_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(11_601_956_996), "10.8 GiB");
    }

    #[test]
    fn parses_tcp_mib_by_header_name() {
        let tcp = parse_proc_net_snmp(SNMP_SAMPLE).expect("Tcp row");
        assert_eq!(tcp.active_opens, 12_345);
        assert_eq!(tcp.passive_opens, 678);
        assert_eq!(tcp.attempt_fails, 9);
        assert_eq!(tcp.estab_resets, 10);
        assert_eq!(tcp.in_segs, 200_000);
        assert_eq!(tcp.out_segs, 190_000);
        assert_eq!(tcp.retrans_segs, 55);
        assert_eq!(tcp.in_errs, 2);
        assert_eq!(tcp.retrans_percent(), Some(55.0 * 100.0 / 190_000.0));
    }

    #[test]
    fn tcp_retrans_percent_is_absent_without_traffic() {
        assert_eq!(TcpCounters::default().retrans_percent(), None);
        let tcp = TcpCounters {
            out_segs: 1000,
            retrans_segs: 5,
            ..TcpCounters::default()
        };
        assert_eq!(tcp.retrans_percent(), Some(0.5));
    }

    #[test]
    fn tcp_mib_negative_column_does_not_poison_the_row() {
        // This is the real kernel shape: MaxConn is -1 on Linux.
        let text = "Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors\n\
Tcp: 1 200 120000 -1 7 2 3 4 5 10 20 1 0 6 0\n";
        let tcp = parse_proc_net_snmp(text).expect("row with a negative column");
        assert_eq!(tcp.active_opens, 7);
        assert_eq!(tcp.passive_opens, 2);
        assert_eq!(tcp.attempt_fails, 3);
        assert_eq!(tcp.estab_resets, 4);
        assert_eq!(tcp.in_segs, 10);
        assert_eq!(tcp.out_segs, 20);
        assert_eq!(tcp.retrans_segs, 1);
        assert_eq!(tcp.in_errs, 0);

        // A row missing a column we report is rejected, not zero-filled.
        let short = "Tcp: ActiveOpens OutSegs\nTcp: -1 5\n";
        assert_eq!(parse_proc_net_snmp(short), None);
    }

    #[test]
    fn snmp_without_tcp_rows_is_none() {
        assert_eq!(parse_proc_net_snmp("Ip: A B\nIp: 1 2\n"), None);
        assert_eq!(parse_proc_net_snmp(""), None);
    }

    #[test]
    fn parses_default_route_only_when_up() {
        let table =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
enp2s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
ztabc\t001EB70A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(parse_default_ipv4_route(table), Some("enp2s0".to_string()));

        let no_up = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
wlan0\t00000000\t0101A8C0\t0002\t0\t0\t600\t00000000\n";
        assert_eq!(parse_default_ipv4_route(no_up), None);
        assert_eq!(parse_default_ipv4_route("Iface\tDestination\n"), None);
    }

    #[test]
    fn parses_ipv6_default_route() {
        let text = "2a022f0ae1021f000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000064 00000001 00000000 00000001   enp2s0\n\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 00000400 00000001 00000000 00000003    wlan0\n";
        assert_eq!(parse_default_ipv6_route(text), Some("wlan0".to_string()));

        let down = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 00000400 00000001 00000000 00000002 wlan0\n";
        assert_eq!(parse_default_ipv6_route(down), None);
        assert_eq!(parse_default_ipv6_route(""), None);
    }

    #[test]
    fn counts_only_established_tcp_sockets() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:193F 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 27167 1\n\
   1: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 27168 1\n\
   2: 0100007F:1F90 0100007F:C351 01 00000000:00000000 00:00000000 00000000  1000        0 27169 1\n\
   3: 0100007F:1F90 0100007F:C352 06 00000000:00000000 00:00000000 00000000  1000        0 27170 1\n";
        assert_eq!(count_established_tcp(table), 2);
        assert_eq!(count_established_tcp("header only\n"), 0);
        assert_eq!(count_established_tcp(""), 0);
    }

    #[test]
    fn parses_mtu_and_rejects_garbage() {
        assert_eq!(parse_mtu("1500\n"), Some(1500));
        assert_eq!(parse_mtu("0"), None);
        assert_eq!(parse_mtu("nope"), None);
    }

    #[test]
    fn unavailable_source_shows_no_fake_numbers() {
        let snap = CountersSnapshot {
            interfaces: Vec::new(),
            source: CounterSource::Unavailable("procfs permission denied"),
        };
        let screen = NetDiagScreen::collect(&input(&snap));
        let text = screen.render_lines().join("\n");
        assert!(text.contains("Counters: unavailable"), "{text}");
        assert!(text.contains("Default route: none"), "{text}");
        assert!(text.contains("TCP: unavailable"), "{text}");
        assert!(!text.contains("0 B"), "no fabricated counters: {text}");
        assert!(screen
            .note
            .as_deref()
            .is_some_and(|n| n.contains("permission denied")));
        let line = screen.log_line(&snap);
        assert!(line.contains("iface=none"), "{line}");
        assert!(line.contains("default_route=none"), "{line}");
        assert!(line.contains("tcp=unavailable"), "{line}");
        assert!(line.contains("established=unavailable"), "{line}");
    }

    #[test]
    fn screen_reports_rates_only_after_a_second_sample() {
        let first = snapshot("enp2s0", 1000, 1000);
        let second = snapshot("enp2s0", 5000, 3000);

        let cold = NetDiagScreen::collect(&DiagInput {
            default_route_v4: Some("enp2s0"),
            ..DiagInput::new(&first)
        });
        let cold_text = cold.render_lines().join("\n");
        assert!(
            cold_text.contains("collecting (first sample)"),
            "{cold_text}"
        );

        let warm = NetDiagScreen::collect(&DiagInput {
            previous: Some((&first, Duration::from_secs(2))),
            default_route_v4: Some("enp2s0"),
            default_route_v6: Some("enp2s0"),
            tcp: Some(&TcpCounters {
                out_segs: 1000,
                retrans_segs: 5,
                ..TcpCounters::default()
            }),
            established: Some(3),
            ..DiagInput::new(&second)
        });
        let warm_text = warm.render_lines().join("\n");
        assert!(warm_text.contains("RX 2.0 KiB/s"), "{warm_text}");
        assert!(warm_text.contains("TX 1000 B/s"), "{warm_text}");
        assert!(warm_text.contains("Default route: enp2s0"), "{warm_text}");
        assert!(
            warm_text.contains("Connections: 3 established"),
            "{warm_text}"
        );
        assert!(warm_text.contains("0.50%"), "{warm_text}");

        let line = warm.log_line(&second);
        assert!(
            line.starts_with("[wineglass:net-diag] src=proc-net-dev"),
            "{line}"
        );
        assert!(
            line.contains("iface=enp2s0 rx_bytes=5000 tx_bytes=3000"),
            "{line}"
        );
        assert!(line.contains("mtu=1500"), "{line}");
        assert!(line.contains("established=3"), "{line}");
        assert!(line.contains("tcp_out_segs=1000"), "{line}");
        assert!(line.contains("tcp_retrans_pct=0.50"), "{line}");
    }

    #[test]
    fn screen_without_a_zero_interval_rate_is_not_infinite() {
        let first = snapshot("lo", 100, 100);
        let second = snapshot("lo", 900, 900);
        let screen = NetDiagScreen::collect(&DiagInput {
            previous: Some((&first, Duration::ZERO)),
            ..DiagInput::new(&second)
        });
        let text = screen.render_lines().join("\n");
        assert!(!text.contains("inf"), "{text}");
        assert!(!text.contains("NaN"), "{text}");
    }

    /// Reads the machine's real counters. Asserts only what the OS promises:
    /// the files parse, byte counters do not decrease, and the log line is
    /// well formed. Skipped (with a printed reason) only if the OS refuses.
    #[test]
    fn live_proc_net_dev_counters_are_monotonic() {
        let first = sample_counters();
        if !first.source.is_live() {
            println!("skipped: {}", first.source.label());
            return;
        }
        assert!(!first.interfaces.is_empty());
        let total: u64 = first.interfaces.iter().map(|i| i.counters.rx_bytes).sum();
        assert!(total > 0, "host reported all-zero counters");

        std::thread::sleep(Duration::from_millis(60));
        let second = sample_counters();
        assert_eq!(second.source, CounterSource::ProcNetDev);
        for interface in &second.interfaces {
            if let Some(older) = first.interface(&interface.name) {
                assert!(
                    interface.counters.rx_bytes >= older.counters.rx_bytes,
                    "{} rx went backwards",
                    interface.name
                );
                assert!(interface.counters.tx_bytes >= older.counters.tx_bytes);
            }
        }
        let screen = NetDiagScreen::collect(&DiagInput {
            now: &second,
            previous: Some((&first, Duration::from_millis(60))),
            default_route_v4: read_default_ipv4_route().as_deref(),
            default_route_v6: read_default_ipv6_route().as_deref(),
            tcp: sample_tcp_counters().as_ref(),
            established: count_established_connections(),
        });
        let text = screen.render_lines().join("\n");
        assert_eq!(text.lines().next(), Some("Network"), "{text}");
        assert!(!text.contains("NaN") && !text.contains("inf"), "{text}");
        println!("{text}");
        let line = screen.log_line(&second);
        assert!(line.contains("src=proc-net-dev"), "{line}");
        println!("{line}");
    }

    /// The screen must agree exactly with the raw procfs files it claims to
    /// read. One reading of each file feeds both sides, so this is a real
    /// comparison rather than two racing samples.
    #[test]
    fn live_screen_matches_raw_procfs_values() {
        let Some(dev) = read("/proc/net/dev") else {
            println!("skipped: no /proc/net/dev");
            return;
        };
        let interfaces: Vec<InterfaceCounters> = parse_proc_net_dev(&dev)
            .into_iter()
            .map(|(name, counters)| {
                let mtu = read(&format!("/sys/class/net/{name}/mtu")).and_then(|t| parse_mtu(&t));
                InterfaceCounters {
                    name,
                    counters,
                    mtu,
                }
            })
            .collect();
        assert!(!interfaces.is_empty(), "host reported no interfaces");
        let now = CountersSnapshot {
            interfaces: interfaces.clone(),
            source: CounterSource::ProcNetDev,
        };
        let tcp = read("/proc/net/snmp").and_then(|t| parse_proc_net_snmp(&t));
        let established = count_established_connections();
        let route_v4 = read_default_ipv4_route();
        let route_v6 = read_default_ipv6_route();
        let screen = NetDiagScreen::collect(&DiagInput {
            now: &now,
            previous: None,
            default_route_v4: route_v4.as_deref(),
            default_route_v6: route_v6.as_deref(),
            tcp: tcp.as_ref(),
            established,
        });

        for interface in &interfaces {
            let row = screen
                .rows
                .iter()
                .find(|r| r.label == interface.name)
                .unwrap_or_else(|| panic!("row for {}", interface.name));
            assert!(
                row.value
                    .contains(&format_bytes(interface.counters.rx_bytes)),
                "{} shows {} but kernel says {}",
                interface.name,
                row.value,
                format_bytes(interface.counters.rx_bytes)
            );
            assert!(row
                .value
                .contains(&format_bytes(interface.counters.tx_bytes)));
            if let Some(mtu) = interface.mtu {
                assert!(row.value.contains(&format!("MTU {mtu}")), "{}", row.value);
            }
        }
        if let Some(tcp) = tcp {
            let row = screen.rows.iter().find(|r| r.label == "TCP").unwrap();
            assert!(
                row.value.contains(&format_count(tcp.out_segs)),
                "{} vs {}",
                row.value,
                tcp.out_segs
            );
        }
        if let Some(count) = established {
            let row = screen
                .rows
                .iter()
                .find(|r| r.label == "Connections")
                .unwrap();
            assert_eq!(row.value, format!("{count} established"));
        }
        if let Some(route) = route_v4 {
            let row = screen
                .rows
                .iter()
                .find(|r| r.label == "Default route")
                .unwrap();
            assert_eq!(row.value, route);
        }
        println!("{}", screen.render_lines().join("\n"));
    }

    /// Sends real bytes over the loopback device and checks the kernel's own
    /// counter for `lo` grew by at least that much. This is the end-to-end
    /// path: traffic in, counters out, screen rendered from them.
    #[test]
    fn loopback_traffic_moves_real_counters_into_the_screen() {
        let before = sample_counters();
        if !before.source.is_live() {
            println!("skipped: {}", before.source.label());
            return;
        }
        let Some(lo_before) = before.interface("lo").cloned() else {
            println!("skipped: no loopback interface");
            return;
        };
        let started = std::time::Instant::now();

        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) => {
                println!("skipped: cannot bind loopback: {err}");
                return;
            }
        };
        let addr = listener.local_addr().unwrap();
        let reader = std::thread::spawn(move || {
            use std::io::Read;
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64 * 1024];
            let mut total = 0usize;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n;
            }
            total
        });

        const PAYLOAD: usize = 512 * 1024;
        {
            use std::io::Write;
            let mut client = std::net::TcpStream::connect(addr).unwrap();
            let chunk = [0x5au8; 4096];
            let mut sent = 0;
            while sent < PAYLOAD {
                client.write_all(&chunk).unwrap();
                sent += chunk.len();
            }
            client.flush().unwrap();
        }
        let received = reader.join().unwrap();
        assert_eq!(received, PAYLOAD);

        let elapsed = started.elapsed();
        let after = sample_counters();
        let lo_after = after.interface("lo").expect("lo still present");
        let grew = lo_after
            .counters
            .rx_bytes
            .saturating_sub(lo_before.counters.rx_bytes);
        assert!(
            grew >= PAYLOAD as u64,
            "loopback rx counters grew only {grew} bytes for {PAYLOAD}"
        );

        let screen = NetDiagScreen::collect(&DiagInput {
            previous: Some((&before, elapsed)),
            default_route_v4: read_default_ipv4_route().as_deref(),
            ..DiagInput::new(&after)
        });
        let text = screen.render_lines().join("\n");
        println!("{text}");
        let row = screen
            .rows
            .iter()
            .find(|r| r.label == "lo now")
            .expect("rate row for lo");
        assert!(row.value.contains("RX "), "{}", row.value);
        assert!(!row.value.contains("inf"), "{}", row.value);
        // The rate must be consistent with the bytes the kernel counted over
        // the interval this test actually measured.
        let rate = bytes_per_sec(
            lo_after.counters.rx_bytes,
            lo_before.counters.rx_bytes,
            elapsed,
        )
        .expect("measured rate");
        assert!(
            row.value.contains(&format_rate(rate)),
            "row {} disagrees with {rate} B/s",
            row.value
        );
    }
}
