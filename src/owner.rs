//! Owner selection for devices that an external engine hands to one client at a time.
//!
//! Enabled with `--owner-dir <folder>`. The folder holds three JSON files that the engine (a service running as
//! SYSTEM) owns; this tool only reads two of them and writes the third:
//!
//! - `usbip-clients.json` (read): `{"clients": {"<name>": {"backend": "<kind>", "vm": "..."}}}` - the possible owners.
//!   A client whose backend is `none` is reserved and cannot be chosen.
//! - `usbip-status.json` (read): what the engine applies now - `requested`, `owner`, `backend`, `route`, `why`,
//!   `error`, `owner_file_error`, `updated_at`.
//! - `usbip-owner.json` (written): `{"owner": "auto|host|<client>", "set_by": "...", "set_at": "..."}`. The file is
//!   opened as it exists and rewritten in place, never created: the engine's installer grants one unelevated account
//!   write access to that one file, not to the folder. A missing file means `auto` to the engine.
//!
//! The engine decides; the menu's check mark is the request, and what the engine applies is shown beside it from the
//! status file. A status that has not been rewritten for `STALE_AFTER_SECS` is marked stale.
//!
//! While the feature is enabled, every device whose instance id starts with `USB\VID_<vid>&` (`--owner-vid`, default
//! 1050) belongs to the engine: this tool's own bind, unbind, attach, detach and auto-attach are refused for it, and
//! auto-attach by port is off.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;

pub const CLIENTS_FILE: &str = "usbip-clients.json";
pub const STATUS_FILE: &str = "usbip-status.json";
pub const OWNER_FILE: &str = "usbip-owner.json";
pub const STALE_AFTER_SECS: i64 = 150;

/// The configuration given on the command line; `None` = the feature is off and the tool behaves as upstream.
pub struct OwnerConfig {
    pub dir: PathBuf,
    pub vid: String,
}

static CONFIG: OnceLock<Option<OwnerConfig>> = OnceLock::new();

pub fn init(dir: Option<PathBuf>, vid: Option<String>) {
    let cfg = dir.map(|dir| OwnerConfig {
        dir,
        vid: vid
            .unwrap_or_else(|| "1050".to_string())
            .to_ascii_uppercase(),
    });
    CONFIG.set(cfg).ok();
}

pub fn config() -> Option<&'static OwnerConfig> {
    CONFIG.get().and_then(|c| c.as_ref())
}

/// Whether a device (by its instance id) is handed out by the engine and so not this tool's to bind or attach.
pub fn is_managed(instance_id: Option<&str>) -> bool {
    match config() {
        Some(cfg) => instance_id.is_some_and(|id| managed_by_vid(id, &cfg.vid)),
        None => false,
    }
}

fn managed_by_vid(instance_id: &str, vid: &str) -> bool {
    let prefix = format!("USB\\VID_{}&", vid);
    instance_id
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
}

const HANDED_OUT: &str = "This device is handed out by the owner engine: choose its owner in the tray menu's Owner entry instead.";

/// Refuses this tool's own bind, unbind, attach and detach for a device the engine hands out.
pub fn guard_device(instance_id: Option<&str>) -> Result<(), String> {
    if is_managed(instance_id) {
        Err(HANDED_OUT.to_string())
    } else {
        Ok(())
    }
}

fn hwid_has_vid(hw_id: &str, vid: &str) -> bool {
    hw_id.get(..4).is_some_and(|v| v.eq_ignore_ascii_case(vid)) && hw_id.get(4..5) == Some(":")
}

/// Refuses an auto-attach profile by hardware id (`VID:PID`) for the engine's vendor.
pub fn guard_hwid(hw_id: &str) -> Result<(), String> {
    match config() {
        Some(cfg) if hwid_has_vid(hw_id, &cfg.vid) => Err(HANDED_OUT.to_string()),
        _ => Ok(()),
    }
}

/// Refuses auto-attach by port while the feature is on: whatever is plugged into that port would be taken, the
/// engine's device too. Checked before anything is changed in usbipd.
pub fn guard_port() -> Result<(), String> {
    if config().is_some() {
        Err(concat!(
            "Auto-attach by port is off while the owner engine is enabled (--owner-dir): ",
            "it would take the engine's device when plugged into that port. Use auto-attach by device instead."
        )
        .to_string())
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Client {
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub vm: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClientsFile {
    clients: BTreeMap<String, Client>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub requested: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub owner_file_error: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// One choice in the menu.
pub struct Choice {
    pub name: String,
    pub label: String,
    pub selectable: bool,
}

/// What the owner file asks for. The engine treats a missing file as `auto` and keeps its last valid request while
/// the file is unreadable, torn or invalid, so the two must not look alike.
#[derive(Debug, PartialEq)]
pub enum Requested {
    Missing,
    Unreadable(String),
    Owner(String),
}

impl Requested {
    /// The owner to check in the menu: `auto` for a missing file, nothing while the file is unreadable.
    pub fn checked(&self) -> Option<&str> {
        match self {
            Requested::Missing => Some("auto"),
            Requested::Unreadable(_) => None,
            Requested::Owner(o) => Some(o),
        }
    }
}

/// Names compare as the engine compares them: trimmed and lowercased.
pub fn normalize(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn is_sharing_violation(e: &std::io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION: the engine holds the file for a moment while it reads it
    matches!(e.raw_os_error(), Some(32) | Some(33))
}

fn with_retry<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        match op() {
            Err(e) if is_sharing_violation(&e) && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let text = with_retry(|| fs::read_to_string(path))
        .map_err(|e| format!("{}: {}", path.display(), e))?;
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{}: {}", path.display(), e))
}

/// The clients file as the engine reads it: names and backends lowercased, not trimmed (a name with a space fails
/// the engine's name check and is left out by `choices`, as the engine ignores it).
pub fn read_clients(dir: &Path) -> Result<BTreeMap<String, Client>, String> {
    read_json::<ClientsFile>(&dir.join(CLIENTS_FILE)).map(|f| lower_clients(f.clients))
}

fn lower_clients(clients: BTreeMap<String, Client>) -> BTreeMap<String, Client> {
    clients
        .into_iter()
        .map(|(name, mut c)| {
            c.backend = c.backend.to_ascii_lowercase();
            (name.to_ascii_lowercase(), c)
        })
        .collect()
}

/// The backends the engine routes; any other value resolves to host there.
const ROUTED_BACKENDS: [&str; 2] = ["firewall", "hvsock"];

pub fn read_status(dir: &Path) -> Result<Status, String> {
    read_json::<Status>(&dir.join(STATUS_FILE))
}

pub fn read_requested(dir: &Path) -> Requested {
    #[derive(Deserialize)]
    struct OwnerFile {
        owner: String,
    }
    let path = dir.join(OWNER_FILE);
    if !path.exists() {
        return Requested::Missing;
    }
    match read_json::<OwnerFile>(&path) {
        Ok(f) if !f.owner.trim().is_empty() => Requested::Owner(normalize(&f.owner)),
        Ok(_) => Requested::Unreadable("no owner in it".into()),
        Err(e) => Requested::Unreadable(e),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// The menu's choices: auto, host, then every listed client; a client with backend `none` is shown but not
/// selectable.
pub fn choices(clients: &BTreeMap<String, Client>) -> Vec<Choice> {
    let mut out = vec![
        Choice {
            name: "auto".into(),
            label: "auto (the engine's default)".into(),
            selectable: true,
        },
        Choice {
            name: "host".into(),
            label: "host (nobody)".into(),
            selectable: true,
        },
    ];
    for (name, client) in clients {
        if !valid_name(name) || name == "auto" || name == "host" {
            continue;
        }
        let selectable = ROUTED_BACKENDS.contains(&client.backend.as_str());
        let label = if selectable {
            match client.vm.as_deref().filter(|vm| !vm.is_empty()) {
                Some(vm) => format!("{} ({}, {})", name, client.backend, vm),
                None => format!("{} ({})", name, client.backend),
            }
        } else if client.backend.is_empty() || client.backend == "none" {
            format!("{} (reserved, no route)", name)
        } else {
            format!("{} (unknown backend '{}', no route)", name, client.backend)
        };
        out.push(Choice {
            name: name.clone(),
            label,
            selectable,
        });
    }
    out
}

/// Whether `owner` may be written: auto, host, or a listed client with a route.
pub fn may_choose(owner: &str, clients: &BTreeMap<String, Client>) -> bool {
    choices(clients)
        .iter()
        .any(|c| c.name == owner && c.selectable)
}

/// The JSON written to the owner file.
pub fn owner_json(owner: &str, set_by: &str, set_at: &str) -> String {
    let v = serde_json::json!({ "owner": owner, "set_by": set_by, "set_at": set_at });
    format!("{}\n", serde_json::to_string_pretty(&v).unwrap_or_default())
}

/// Writes the owner file in place. Never creates it (see the module comment); the engine validates the name again.
pub fn write_owner(dir: &Path, owner: &str) -> Result<(), String> {
    // auto and host need no clients file: the key can always be handed back while that file is missing or broken
    let clients = if owner == "auto" || owner == "host" {
        BTreeMap::new()
    } else {
        read_clients(dir)?
    };
    if !may_choose(owner, &clients) {
        return Err(format!(
            "'{}' is not auto, host or a client with a route in {}",
            owner, CLIENTS_FILE
        ));
    }
    let path = dir.join(OWNER_FILE);
    let body = owner_json(owner, &set_by(), &utc_now_iso());
    let mut file = with_retry(|| fs::OpenOptions::new().write(true).truncate(true).open(&path)).map_err(|e| {
        match e.kind() {
            std::io::ErrorKind::NotFound => format!(
                "{} does not exist - the engine treats that as auto; its installer creates the file and grants this account write access to it",
                path.display()
            ),
            std::io::ErrorKind::PermissionDenied => format!(
                "this account may not write {} - the engine's installer grants one account write access to it",
                path.display()
            ),
            _ => format!("{}: {}", path.display(), e),
        }
    })?;
    file.write_all(body.as_bytes())
        .and_then(|_| file.flush())
        .map_err(|e| format!("{}: {}", path.display(), e))
}

fn set_by() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "unknown".into());
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{}\\{} (wsl-usb-manager)", domain, user),
        _ => format!("{} (wsl-usb-manager)", user),
    }
}

/// Seconds since the Unix epoch for a timestamp like `2026-11-28T14:03:11.1234567+02:00` (or `Z`); `None` if it
/// does not parse.
pub fn parse_iso(ts: &str) -> Option<i64> {
    // ASCII only: every slice below is then on a character boundary
    if !ts.is_ascii() {
        return None;
    }
    let b = ts.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |s: &str| s.parse::<i64>().ok();
    let (y, mo, d) = (num(&ts[0..4])?, num(&ts[5..7])?, num(&ts[8..10])?);
    let (h, mi, s) = (num(&ts[11..13])?, num(&ts[14..16])?, num(&ts[17..19])?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let mut rest = &ts[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let n = frac.bytes().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        rest = &frac[n..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6
            && (rest.starts_with('+') || rest.starts_with('-'))
            && &rest[3..4] == ":" =>
        {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (num(&rest[1..3])? * 3600 + num(&rest[4..6])? * 60)
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s - offset)
}

// Howard Hinnant's days_from_civil: days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

pub fn format_utc(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    let t = secs.rem_euclid(86400);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        t / 3600,
        t % 3600 / 60,
        t % 60
    )
}

pub fn utc_now_iso() -> String {
    format_utc(now_secs())
}

/// Age of the status in seconds (`None` = no or unparsable `updated_at`).
pub fn status_age(status: &Status, now: i64) -> Option<i64> {
    status
        .updated_at
        .as_deref()
        .and_then(parse_iso)
        .map(|t| now - t)
}

/// The read-only lines shown under the choices.
pub fn status_lines(
    status: Result<&Status, &str>,
    requested: &Requested,
    attached: &[String],
    now: i64,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(match requested {
        Requested::Missing => "Requested: auto (no owner file)".to_string(),
        Requested::Unreadable(e) => format!(
            "Requested: unreadable, the engine keeps its last valid request ({})",
            e
        ),
        Requested::Owner(o) => format!("Requested: {}", o),
    });
    match status {
        Err(e) => lines.push(format!("Engine status unreadable: {}", e)),
        Ok(s) => {
            let age = status_age(s, now);
            let stale = age.is_none_or(|a| a > STALE_AFTER_SECS);
            let owner = s.owner.as_deref().unwrap_or("none");
            let mut applied = format!("Applied: {}", owner);
            if let Some(b) = s.backend.as_deref().filter(|b| !b.is_empty()) {
                applied.push_str(&format!(" ({})", b));
            }
            if let Some(r) = s.route.as_deref().filter(|r| !r.is_empty()) {
                applied.push_str(&format!(", {}", r));
            }
            lines.push(applied);
            if let Some(w) = s.why.as_deref().filter(|w| !w.is_empty()) {
                lines.push(format!("Why: {}", w));
            }
            if let Some(e) = s.error.as_deref().filter(|e| !e.is_empty()) {
                lines.push(format!("Error: {}", e));
            }
            if let Some(e) = s.owner_file_error.as_deref().filter(|e| !e.is_empty()) {
                lines.push(format!("Owner file: {}", e));
            }
            let engine_requested = s.requested.as_deref().map(normalize);
            if stale {
                lines.push(match age {
                    Some(a) => format!(
                        "STALE: the engine has not updated its status for {} min - is it running?",
                        a / 60
                    ),
                    None => "STALE: the status carries no readable time - is the engine running?"
                        .to_string(),
                });
            } else if let Requested::Owner(r) = requested
                && engine_requested.as_deref() != Some(r.as_str())
            {
                lines.push("Pending: the engine has not taken the new request yet".to_string());
            }
        }
    }
    if attached.is_empty() {
        lines.push("Attached: nobody".to_string());
    } else {
        for a in attached {
            lines.push(format!("Attached: {}", a));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clients() -> BTreeMap<String, Client> {
        let f: ClientsFile = serde_json::from_str(
            r#"{"_comment":"x","clients":{"sb1":{"backend":"firewall"},"vm1":{"backend":"hvsock","vm":"Test VM"},
            "reserved1":{"backend":"none"},"reserved2":{"backend":"none","vm":"W"},"Bad Name":{"backend":"firewall"},
            "host":{"backend":"firewall"},"VM2":{"backend":"HVSOCK"},"vm3 ":{"backend":"hvsock"},
            "vm4":{"backend":" hvsock"},"vm5":{"backend":"foo"}}}"#,
        )
        .unwrap();
        lower_clients(f.clients)
    }

    #[test]
    fn choices_and_validation() {
        let c = clients();
        let ch = choices(&c);
        let names: Vec<_> = ch.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "auto",
                "host",
                "reserved1",
                "reserved2",
                "sb1",
                "vm1",
                "vm2",
                "vm4",
                "vm5"
            ]
        );
        assert!(!may_choose("vm3", &c) && !may_choose("vm4", &c) && !may_choose("vm5", &c));
        assert!(
            ch.iter()
                .any(|x| x.label == "vm5 (unknown backend 'foo', no route)")
        );
        assert!(
            may_choose("vm1", &c)
                && may_choose("vm2", &c)
                && may_choose("auto", &c)
                && may_choose("host", &c)
                && may_choose("sb1", &c)
        );
        assert!(
            !may_choose("reserved1", &c)
                && !may_choose("reserved2", &c)
                && !may_choose("bad name", &c)
                && !may_choose("other", &c)
        );
    }

    #[test]
    fn managed_vid_and_hwid() {
        assert!(managed_by_vid("USB\\VID_1050&PID_0407\\5&ABC", "1050"));
        assert!(managed_by_vid("usb\\vid_1050&pid_0407\\x", "1050"));
        assert!(!managed_by_vid("USB\\VID_10500&PID_0407", "1050"));
        assert!(!managed_by_vid("USB\\VID_046D&PID_C52B\\x", "1050"));
        assert!(!managed_by_vid("USB\\VID_10", "1050"));
        assert!(!managed_by_vid("USB\\VID_1é", "1050"));
        assert!(hwid_has_vid("1050:0407", "1050") && !hwid_has_vid("046d:c52b", "1050"));
        assert!(!hwid_has_vid("105é:0407", "1050") && !hwid_has_vid("1050", "1050"));
    }

    #[test]
    fn iso_round_trip() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso("2026-11-28T14:03:11.1234567+02:00"),
            parse_iso("2026-11-28T12:03:11Z")
        );
        assert_eq!(
            parse_iso("2024-02-29T23:59:59-05:30"),
            parse_iso("2024-03-01T05:29:59Z")
        );
        for s in [0i64, 951782400, 1_796_000_000, 4_102_444_800] {
            assert_eq!(parse_iso(&format_utc(s)), Some(s));
        }
        for bad in [
            "",
            "2026-11-28",
            "2026-13-01T00:00:00Z",
            "2026-11-28T14:03:11",
            "2026-11-28T14:03:11.Z",
            "2026-11-28T14:03:11+0200",
            "2026-11-28T14:03:1é",
            "2026-11-28T14:03:11+02é0",
        ] {
            assert_eq!(parse_iso(bad), None, "{bad}");
        }
    }

    #[test]
    fn status_lines_stale_pending() {
        let now = parse_iso("2026-11-28T12:00:00Z").unwrap();
        let mut s = Status {
            requested: Some("auto".into()),
            owner: Some("sb1".into()),
            backend: Some("firewall".into()),
            updated_at: Some("2026-11-28T13:59:30+02:00".into()),
            ..Default::default()
        };
        let req = Requested::Owner("vm1".into());
        let l = status_lines(Ok(&s), &req, &[], now);
        assert!(l.iter().any(|x| x == "Applied: sb1 (firewall)"));
        assert!(l.iter().any(|x| x.starts_with("Pending")));
        assert!(!l.iter().any(|x| x.starts_with("STALE")));
        // the engine's requested compares normalized
        s.requested = Some(" VM1".into());
        assert!(
            !status_lines(Ok(&s), &req, &[], now)
                .iter()
                .any(|x| x.starts_with("Pending"))
        );
        s.updated_at = Some("2026-11-28T11:50:00Z".into());
        let l = status_lines(
            Ok(&s),
            &Requested::Missing,
            &["1-2 by 192.0.2.3".into()],
            now,
        );
        assert!(l[0] == "Requested: auto (no owner file)");
        assert!(
            l.iter()
                .any(|x| x.starts_with("STALE: the engine has not updated its status for 10 min"))
        );
        assert!(l.iter().any(|x| x == "Attached: 1-2 by 192.0.2.3"));
        s.updated_at = None;
        let l = status_lines(Ok(&s), &Requested::Unreadable("torn".into()), &[], now);
        assert!(l[0].starts_with("Requested: unreadable, the engine keeps its last valid request"));
        assert!(
            l.iter()
                .any(|x| x.starts_with("STALE: the status carries no"))
        );
        assert!(
            status_lines(Err("gone"), &Requested::Missing, &[], now)[1]
                .starts_with("Engine status unreadable")
        );
        assert_eq!(Requested::Missing.checked(), Some("auto"));
        assert_eq!(Requested::Unreadable("x".into()).checked(), None);
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("owner-test-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(CLIENTS_FILE),
            r#"{"clients":{"vm1":{"backend":"hvsock"},"reserved1":{"backend":"none"}}}"#,
        )
        .unwrap();
        dir
    }

    /// Run by hand against a folder whose ACL refuses this account a new file but lets it write the owner file:
    /// OWNER_ACL_TEST_DIR=<folder> cargo test -- --ignored acl
    #[test]
    #[ignore]
    fn write_owner_under_real_acl() {
        let dir = PathBuf::from(std::env::var("OWNER_ACL_TEST_DIR").expect("OWNER_ACL_TEST_DIR"));
        assert!(
            fs::write(dir.join("probe-create.tmp"), "x").is_err(),
            "the folder must refuse a new file"
        );
        write_owner(&dir, "vm1").unwrap();
        assert_eq!(read_requested(&dir), Requested::Owner("vm1".into()));
        write_owner(&dir, "auto").unwrap();
        assert_eq!(read_requested(&dir), Requested::Owner("auto".into()));
    }

    #[test]
    fn write_owner_in_place_only() {
        let dir = test_dir("write");
        // missing owner file: refused, and not created
        assert_eq!(read_requested(&dir), Requested::Missing);
        let e = write_owner(&dir, "vm1").unwrap_err();
        assert!(e.contains("does not exist"), "{e}");
        assert!(!dir.join(OWNER_FILE).exists());
        // an empty (torn) file is unreadable, not auto
        fs::write(dir.join(OWNER_FILE), "").unwrap();
        assert!(matches!(read_requested(&dir), Requested::Unreadable(_)));
        // existing file: rewritten in place
        fs::write(dir.join(OWNER_FILE), "{\"owner\":\"auto\"}\n").unwrap();
        write_owner(&dir, "vm1").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join(OWNER_FILE)).unwrap()).unwrap();
        assert_eq!(v["owner"], "vm1");
        assert!(v["set_by"].as_str().unwrap().ends_with("(wsl-usb-manager)"));
        assert!(parse_iso(v["set_at"].as_str().unwrap()).is_some());
        assert_eq!(read_requested(&dir), Requested::Owner("vm1".into()));
        // a reserved or unknown client is refused before any write
        assert!(write_owner(&dir, "reserved1").is_err());
        assert!(write_owner(&dir, "../x").is_err());
        assert_eq!(read_requested(&dir), Requested::Owner("vm1".into()));
        // a hand-edited name reads normalized
        fs::write(dir.join(OWNER_FILE), "{\"owner\":\" VM1 \"}").unwrap();
        assert_eq!(read_requested(&dir), Requested::Owner("vm1".into()));
        fs::remove_dir_all(&dir).ok();
    }
}
