//! org.freedesktop.PolicyKit1 Authority: an authority with no rules and no
//! way to authenticate anyone yet.
//!
//! cosmic-osd registers itself as the session's polkit authentication agent
//! at startup (after asking login1 for its session id). With no authority on
//! the bus that registration failed and was logged on every login. Here it
//! succeeds and is recorded.
//!
//! Authorization answers are the conservative polkit answer for "no rule
//! grants this": a subject running as uid 0 is authorized (polkit always
//! authorizes root), and anyone else is not authorized and not offered a
//! challenge. A challenge would need polkit-agent-helper-1 to verify a
//! password, and LeandrOS does not ship one. So no caller is ever granted
//! more than its uid already has.
//!
//! On the system bus (lane fp-bus) the caller is usually a `system-bus-name`; its uid comes from the
//! broker. fprintd's verify/enroll actions and mounting removable media are granted to any local uid, see `authorize`.

use std::collections::HashMap;
use std::sync::Mutex;

use zbus::zvariant::OwnedValue;

const NAME: &str = "org.freedesktop.PolicyKit1";
const PATH: &str = "/org/freedesktop/PolicyKit1/Authority";

type Subject = (String, HashMap<String, OwnedValue>);

fn log(msg: std::fmt::Arguments<'_>) {
    crate::log("polkit", msg)
}

/// Field 22 (starttime) of a /proc/<pid>/stat line; the comm field may contain spaces and parentheses,
/// so fields are counted after the last `)`.
fn stat_start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // rest starts at field 3 (state); starttime is field 22.
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The uid a polkit subject runs as, when it can be determined.
fn subject_uid(subject: &Subject) -> Option<u32> {
    let get_u32 = |k: &str| -> Option<u32> {
        let v = subject.1.get(k)?;
        u32::try_from(v.clone()).ok().or_else(|| i32::try_from(v.clone()).ok().map(|x| x as u32))
    };
    match subject.0.as_str() {
        "unix-user" => get_u32("uid"),
        "unix-process" => {
            // The caller-supplied uid is never trusted. The pid is only trusted together with its start time
            // (guards against pid reuse); a missing or mismatching start time denies.
            let pid = get_u32("pid")?;
            let want: u64 = {
                let v = subject.1.get("start-time")?;
                u64::try_from(v.clone()).ok().or_else(|| u32::try_from(v.clone()).ok().map(u64::from))?
            };
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            if stat_start_time(&stat)? != want {
                return None;
            }
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            status
                .lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|u| u.parse().ok())
        }
        // The session's owner is not resolvable here (no logind lookup): deny rather than guess. The facade runs
        // as root, so answering with our own uid would authorize everything.
        "unix-session" => None,
        _ => None,
    }
}

/// The uid of a `system-bus-name` subject (fprintd and most system services name their caller this way),
/// asked of the bus itself: the broker's answer comes from the socket credentials, not from the caller.
async fn bus_name_uid(conn: &zbus::Connection, subject: &Subject) -> Option<u32> {
    if subject.0 != "system-bus-name" {
        return None;
    }
    let name: String = subject.1.get("name").and_then(|v| String::try_from(v.clone()).ok())?;
    let name = zbus::names::BusName::try_from(name).ok()?;
    zbus::fdo::DBusProxy::new(conn).await.ok()?.get_connection_unix_user(name).await.ok()
}

/// Regular login uids: not system accounts, not nobody (65534) or the invalid uid.
fn is_user_uid(uid: u32) -> bool {
    (1000..60000).contains(&uid)
}

/// What udisks2 asks before a user at the machine mounts, ejects or switches off a stick or a card (Linux's default rule: yes
/// for the active local session). Disks that are built in ask `filesystem-mount-system` instead, which stays root-only, as do
/// formatting and mounting at a place of one's own choice; so nobody opens the EFI partition or another system this way.
const REMOVABLE_MEDIA: [&str; 3] = [
    "org.freedesktop.udisks2.filesystem-mount",
    "org.freedesktop.udisks2.eject-media",
    "org.freedesktop.udisks2.power-off-drive",
];

/// Static rule table. Removable media: see [`REMOVABLE_MEDIA`]. polkit always authorizes root. fprintd's actions: verifying and enrolling are granted to
/// root and regular user uids only (not nobody, greeter-style or system uids). Enroll acts on the caller's own
/// prints: fprintd only acts on another user after `setusername`, which stays root-only, so a non-root caller can
/// never enroll for someone else. Everything else: root only.
fn authorize(action_id: &str, uid: Option<u32>) -> bool {
    match (action_id, uid) {
        (_, Some(0)) => true,
        ("net.reactivated.fprint.device.verify" | "net.reactivated.fprint.device.enroll", Some(u)) => is_user_uid(u),
        (a, Some(u)) if REMOVABLE_MEDIA.contains(&a) => is_user_uid(u),
        _ => false,
    }
}

struct Authority {
    agents: Mutex<Vec<(Subject, String, String)>>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
    fn register_authentication_agent(
        &self,
        subject: Subject,
        locale: String,
        object_path: String,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) {
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        log(format_args!("agent registered: {sender} {object_path} ({} {locale})", subject.0));
        let mut agents = self.agents.lock().unwrap();
        agents.retain(|a| a.2 != sender);
        agents.push((subject, object_path, sender));
    }

    fn register_authentication_agent_with_options(
        &self,
        subject: Subject,
        locale: String,
        object_path: String,
        _options: HashMap<String, OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) {
        self.register_authentication_agent(subject, locale, object_path, hdr)
    }

    fn unregister_authentication_agent(
        &self,
        _subject: Subject,
        object_path: String,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) {
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        self.agents
            .lock()
            .unwrap()
            .retain(|a| !(a.1 == object_path && a.2 == sender));
    }

    async fn check_authorization(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        subject: Subject,
        action_id: String,
        _details: HashMap<String, String>,
        _flags: u32,
        _cancellation_id: String,
    ) -> (bool, bool, HashMap<String, String>) {
        let uid = match subject_uid(&subject) {
            Some(u) => Some(u),
            None => bus_name_uid(conn, &subject).await,
        };
        let authorized = authorize(&action_id, uid);
        log(format_args!(
            "CheckAuthorization {action_id} subject={} uid={uid:?} -> {}",
            subject.0,
            if authorized { "yes" } else { "no" }
        ));
        (authorized, false, HashMap::new())
    }

    fn cancel_check_authorization(&self, _cancellation_id: String) {}

    #[allow(clippy::type_complexity)]
    fn enumerate_actions(
        &self,
        _locale: String,
    ) -> Vec<(String, String, String, String, String, String, u32, u32, u32, HashMap<String, String>)> {
        Vec::new()
    }

    fn authentication_agent_response(&self, _cookie: String, _identity: Subject) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported("no authentication helper on LeandrOS".into()))
    }

    fn authentication_agent_response2(&self, _uid: u32, _cookie: String, _identity: Subject) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported("no authentication helper on LeandrOS".into()))
    }

    #[zbus(property)]
    fn backend_name(&self) -> &str {
        "leandros-sysbus"
    }

    #[zbus(property)]
    fn backend_version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    #[zbus(property)]
    fn backend_features(&self) -> u32 {
        0
    }
}

pub async fn serve(builder: zbus::connection::Builder<'_>) -> zbus::Result<zbus::Connection> {
    builder
        .serve_at(PATH, Authority { agents: Mutex::new(Vec::new()) })?
        .name(NAME)?
        .build()
        .await
}

#[cfg(test)]
mod tests {
    use super::{authorize, stat_start_time, subject_uid, Subject};
    use std::collections::HashMap;
    use zbus::zvariant::Value;

    fn proc_subject(pid: u32, start: Option<u64>) -> Subject {
        let mut m = HashMap::new();
        m.insert("pid".to_string(), Value::from(pid).try_into().unwrap());
        m.insert("uid".to_string(), Value::from(0u32).try_into().unwrap());
        if let Some(s) = start {
            m.insert("start-time".to_string(), Value::from(s).try_into().unwrap());
        }
        ("unix-process".to_string(), m)
    }

    #[test]
    fn unix_session_is_denied() {
        let s: Subject = ("unix-session".to_string(), HashMap::new());
        assert_eq!(subject_uid(&s), None);
    }

    #[test]
    fn stat_parse_handles_odd_comm() {
        let line = "42 (a) b (c)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 23 24";
        assert_eq!(stat_start_time(line), Some(777));
    }

    #[test]
    fn unix_process_needs_matching_start_time() {
        let pid = std::process::id();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let st = stat_start_time(&stat).unwrap();
        assert!(subject_uid(&proc_subject(pid, Some(st))).is_some());
        assert_eq!(subject_uid(&proc_subject(pid, Some(st + 1))), None);
        assert_eq!(subject_uid(&proc_subject(pid, None)), None);
    }

    #[test]
    fn users_may_mount_removable_media_only() {
        let u = Some(1000);
        for a in ["filesystem-mount", "eject-media", "power-off-drive"] {
            let a = format!("org.freedesktop.udisks2.{a}");
            assert!(authorize(&a, u) && authorize(&a, Some(0)));
            assert!(!authorize(&a, Some(65534)) && !authorize(&a, None));
        }
        for a in ["filesystem-mount-system", "filesystem-mount-other-seat", "filesystem-fstab", "modify-device", "modify-device-system", "open-device"] {
            assert!(!authorize(&format!("org.freedesktop.udisks2.{a}"), u));
        }
    }

    #[test]
    fn system_and_nobody_uids_get_nothing() {
        for u in [1u32, 999, 65534, u32::MAX] {
            assert!(!authorize("net.reactivated.fprint.device.verify", Some(u)));
            assert!(!authorize("net.reactivated.fprint.device.enroll", Some(u)));
        }
    }

    #[test]
    fn root_is_always_authorized() {
        assert!(authorize("net.reactivated.fprint.device.setusername", Some(0)));
        assert!(authorize("org.example.anything", Some(0)));
    }

    #[test]
    fn fprint_verify_and_enroll_open_to_local_users() {
        assert!(authorize("net.reactivated.fprint.device.verify", Some(1000)));
        assert!(authorize("net.reactivated.fprint.device.enroll", Some(1000)));
    }

    #[test]
    fn everything_else_is_root_only_or_unknown_caller_denied() {
        assert!(!authorize("net.reactivated.fprint.device.setusername", Some(1000)));
        assert!(!authorize("org.freedesktop.login1.reboot", Some(1000)));
        assert!(!authorize("net.reactivated.fprint.device.verify", None));
        assert!(!authorize("org.example.anything", None));
    }
}
