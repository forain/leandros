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
//! challenge. So no caller is ever granted more than its uid already has.
//!
//! The agent's dialog is used all the same, by the PackageKit facade: `Current` of the interface
//! org.leandros.AuthenticationAgents names the agent, and packagekit.rs calls it. Nothing is
//! authorized by that: sudo checks the password (src/bin/polkit-agent-helper-1.rs). Only cosmic-osd
//! can register, from outside a sandbox and while it runs, and the first one stays as long as it is on the bus.
//!
//! On the system bus (lane fp-bus) the caller is usually a `system-bus-name`; its uid comes from the
//! broker. fprintd's verify/enroll actions and mounting removable media are granted to a login user whose process belongs
//! to the active local session, see `authorize`. init knows the sessions (`session <pid>` on `/run/user/initctl`).

use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::Mutex;

use zbus::zvariant::OwnedValue;

const NAME: &str = "org.freedesktop.PolicyKit1";
const PATH: &str = "/org/freedesktop/PolicyKit1/Authority";

type Subject = (String, HashMap<String, OwnedValue>);

/// polkit's AuthorizationResult (is_authorized, is_challenge, details). `CheckAuthorization` returns one value, this struct; without the
/// outer tuple the reply would carry its three fields as three values, which libpolkit does not read.
type Answer = ((bool, bool, HashMap<String, String>),);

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

/// The process behind a subject, when it can be named without a doubt. The bus is asked for a `system-bus-name`; for a
/// `unix-process` the start time was compared by `subject_uid`.
async fn subject_pid(conn: &zbus::Connection, subject: &Subject) -> Option<u32> {
    match subject.0.as_str() {
        "unix-process" => subject.1.get("pid").and_then(|v| {
            u32::try_from(v.clone()).ok().or_else(|| i32::try_from(v.clone()).ok().and_then(|x| u32::try_from(x).ok()))
        }),
        "system-bus-name" => {
            let name: String = subject.1.get("name").and_then(|v| String::try_from(v.clone()).ok())?;
            let name = zbus::names::BusName::try_from(name).ok()?;
            zbus::fdo::DBusProxy::new(conn).await.ok()?.get_connection_unix_process_id(name).await.ok()
        }
        _ => None,
    }
}

/// Start time and real uid of a process.
fn proc_id(pid: u32) -> Option<(u64, u32)> {
    let start = stat_start_time(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let uid = status.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().next()?.parse().ok()?;
    Some((start, uid))
}

/// Ask init whether `pid` belongs to the active local session. Blocking; init answers within its supervisor tick (~250 ms).
fn init_says_active(pid: u32) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::os::unix::net::UnixStream::connect(crate::login1::INITCTL) else { return false };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    if s.write_all(format!("session {pid}\n").as_bytes()).is_err() {
        return false;
    }
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    reply.trim() == "ok"
}

/// Does the subject, which runs as `uid`, belong to the active local session? No when anything about it is unclear.
async fn in_active_session(conn: &zbus::Connection, subject: &Subject, uid: u32) -> bool {
    let Some(pid) = subject_pid(conn, subject).await else { return false };
    let Some(before) = proc_id(pid).filter(|p| p.1 == uid) else { return false };
    let yes = tokio::task::spawn_blocking(move || init_says_active(pid)).await.unwrap_or(false);
    // still the same process, and not another one that got its number
    yes && proc_id(pid) == Some(before) && subject_pid(conn, subject).await == Some(pid)
}

/// Regular login uids: not system accounts, not nobody (65534) or the invalid uid.
fn is_user_uid(uid: u32) -> bool {
    (1000..60000).contains(&uid)
}

/// What udisks2 asks before a user at the machine mounts, ejects or switches off a stick or a card. Its policy file says yes
/// for the active local session (`allow_active`) and the administrator's password for everyone else, e.g. over ssh; there is no
/// way to ask for one here, so that is a no. Disks that are built in, and the one the system runs from (`UDISKS_SYSTEM`, see
/// ports/udev), ask `filesystem-mount-system` instead, which stays root-only, as do
/// formatting and mounting at a place of one's own choice; so nobody opens the EFI partition or another system this way.
const REMOVABLE_MEDIA: [&str; 3] = [
    "org.freedesktop.udisks2.filesystem-mount",
    "org.freedesktop.udisks2.eject-media",
    "org.freedesktop.udisks2.power-off-drive",
];

/// fprintd's actions on the caller's own prints. Its policy file says yes for the active local session and no for everyone else, e.g.
/// over ssh: whoever is not at the machine neither uses its reader nor adds a finger that opens the account there.
const OWN_PRINTS: [&str; 2] = ["net.reactivated.fprint.device.verify", "net.reactivated.fprint.device.enroll"];

/// Does the answer depend on the caller's session?
fn asks_for_session(action_id: &str) -> bool {
    REMOVABLE_MEDIA.contains(&action_id) || OWN_PRINTS.contains(&action_id)
}

const MOUNT: &str = "org.freedesktop.udisks2.filesystem-mount";

/// What a user may mount. `id.type` is what udev found on the disk, not what the caller asked for. That udisks2 then uses the driver of
/// that name is the matter of ports/udev/udisks2/mount_options.conf, which has the same list.
const USER_FILE_SYSTEMS: [&str; 3] = ["vfat", "exfat", "ext4"];

/// Is the volume in `details` one that `fstab` names? udisks2 mounts such a one where the file says and with its options, so without
/// `nosuid,nodev`, and a label is whatever somebody wrote on the stick: it is the administrator's.
fn in_fstab(fstab: &str, details: &HashMap<String, String>) -> bool {
    let is = |k: &str, v: &str| details.get(k).is_some_and(|d| d.eq_ignore_ascii_case(v));
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    fstab.lines().filter_map(|l| l.split_whitespace().next()).filter(|s| !s.starts_with('#')).any(|source| {
        let source = source.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
        let tag = source.split_once('=').map(|(t, v)| (t, v.trim_matches(|c| c == '"' || c == '\'')));
        match tag {
            Some(("LABEL", v)) => is("id.label", v),
            Some(("UUID", v)) => is("id.uuid", v),
            Some(("PARTLABEL", v)) => is("partition.name", v),
            Some(("PARTUUID", v)) => is("partition.uuid", v),
            _ => source.starts_with("/dev/") && details.get("device").is_some_and(|d| real(d) == real(&source)),
        }
    })
}

/// Is it a volume that a user may mount?
fn user_volume(details: &HashMap<String, String>, fstab: &str) -> bool {
    details.get("id.type").is_some_and(|t| USER_FILE_SYSTEMS.contains(&t.as_str())) && !in_fstab(fstab, details)
}

/// Static rule table; `active`: the caller belongs to the active local session. Removable media: see [`REMOVABLE_MEDIA`]; which volumes
/// may be mounted is [`user_volume`]'s matter. polkit always authorizes root. fprintd's actions: see [`OWN_PRINTS`];
/// regular user uids only (not nobody, greeter-style or system uids). Enroll acts on the caller's own
/// prints: fprintd only acts on another user after `setusername`, which stays root-only, so a non-root caller can
/// never enroll for someone else. Everything else: root only.
fn authorize(action_id: &str, uid: Option<u32>, active: bool) -> bool {
    match (action_id, uid) {
        (_, Some(0)) => true,
        (a, Some(u)) if asks_for_session(a) => active && is_user_uid(u),
        _ => false,
    }
}

struct Authority {
    agents: Mutex<Vec<(Subject, String, String)>>,
}

/// The session's dialog, by either name of the directory.
const AGENT_EXE: [&str; 2] = ["/usr/bin/cosmic-osd", "/bin/cosmic-osd"];

/// Whether the process that `pid` and `pidfd` stand for is the session's dialog; if not, the answer it gets. In a mount
/// namespace of its own any program can have that path.
pub(crate) fn is_agent(pid: u32, pidfd: BorrowedFd<'_>) -> Result<(), &'static str> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
    let ours = crate::login1::in_our_namespaces(pid);
    crate::login1::still_runs(pidfd)?;
    match (exe, ours) {
        (Ok(exe), Ok(true)) if AGENT_EXE.iter().any(|a| exe == std::path::Path::new(a)) => Ok(()),
        (Ok(_), Ok(true)) => Err("only cosmic-osd is an authentication agent here"),
        (Ok(_), Ok(false)) => Err("not from a sandbox"),
        _ => Err("the calling process cannot be looked at"),
    }
}

async fn on_the_bus(conn: &zbus::Connection, name: &str) -> bool {
    let Ok(name) = zbus::names::BusName::try_from(name) else { return false };
    match zbus::fdo::DBusProxy::new(conn).await {
        Ok(bus) => bus.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

impl Authority {
    async fn register(&self, conn: &zbus::Connection, subject: Subject, locale: String, path: String, sender: Option<String>) -> zbus::fdo::Result<()> {
        let denied = |m: &str| Err(zbus::fdo::Error::AccessDenied(m.into()));
        let Some(sender) = sender else { return denied("no sender") };
        let name = zbus::names::BusName::try_from(sender.as_str()).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        // One answer for number and descriptor, so that it is about one process.
        let creds = match zbus::fdo::DBusProxy::new(conn).await?.get_connection_credentials(name).await {
            Ok(c) => c,
            Err(e) => {
                log(format_args!("agent refused: {sender}: {e}"));
                return denied("the caller cannot be identified");
            }
        };
        let (Some(pid), Some(pidfd)) = (creds.process_id(), creds.process_fd()) else {
            log(format_args!("agent refused: {sender}: the bus does not say which process it is"));
            return denied("the caller cannot be identified");
        };
        if let Err(why) = is_agent(pid, pidfd.as_fd()) {
            log(format_args!("agent refused: {sender}, process {pid}: {why}"));
            return denied(why);
        }
        let others: Vec<String> = self.agents.lock().unwrap().iter().map(|a| a.2.clone()).filter(|s| *s != sender).collect();
        let mut gone = Vec::new();
        for o in others {
            if on_the_bus(conn, &o).await {
                log(format_args!("agent refused: {sender}, {o} is registered"));
                return denied("an authentication agent is registered already");
            }
            gone.push(o);
        }
        let mut agents = self.agents.lock().unwrap();
        // Another one may have come while the bus was asked.
        if agents.iter().any(|a| a.2 != sender && !gone.contains(&a.2)) {
            return denied("an authentication agent is registered already");
        }
        log(format_args!("agent registered: {sender} {path} ({} {locale})", subject.0));
        agents.clear();
        agents.push((subject, path, sender));
        Ok(())
    }
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
    async fn register_authentication_agent(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        subject: Subject,
        locale: String,
        object_path: String,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        self.register(conn, subject, locale, object_path, hdr.sender().map(|s| s.to_string())).await
    }

    async fn register_authentication_agent_with_options(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        subject: Subject,
        locale: String,
        object_path: String,
        _options: HashMap<String, OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        self.register(conn, subject, locale, object_path, hdr.sender().map(|s| s.to_string())).await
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
        details: HashMap<String, String>,
        _flags: u32,
        _cancellation_id: String,
    ) -> Answer {
        let uid = match subject_uid(&subject) {
            Some(u) => Some(u),
            None => bus_name_uid(conn, &subject).await,
        };
        let active = match uid {
            Some(u) if u != 0 && asks_for_session(&action_id) => in_active_session(conn, &subject, u).await,
            _ => false,
        };
        let authorized = authorize(&action_id, uid, active)
            && (uid == Some(0)
                || action_id != MOUNT
                || match std::fs::read_to_string("/etc/fstab") {
                    Ok(t) => user_volume(&details, &t),
                    Err(e) => e.kind() == std::io::ErrorKind::NotFound && user_volume(&details, ""),
                });
        log(format_args!(
            "CheckAuthorization {action_id} subject={} uid={uid:?} -> {}",
            subject.0,
            if authorized { "yes" } else { "no" }
        ));
        ((authorized, false, HashMap::new()),)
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

/// Where the session's password dialog is, for services of the same session.
struct Agents;

#[zbus::interface(name = "org.leandros.AuthenticationAgents")]
impl Agents {
    /// Bus name and object path of the agent.
    async fn current(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(String, String)> {
        let authority = server.interface::<_, Authority>(PATH).await?;
        let agent = {
            let a = authority.get().await;
            let a = a.agents.lock().unwrap();
            a.first().map(|(_, path, sender)| (sender.clone(), path.clone()))
        };
        match agent {
            Some(a) if on_the_bus(conn, &a.0).await => Ok(a),
            _ => Err(zbus::fdo::Error::Failed("no authentication agent is registered".into())),
        }
    }
}

pub async fn serve(builder: zbus::connection::Builder<'_>) -> zbus::Result<zbus::Connection> {
    builder
        .serve_at(PATH, Authority { agents: Mutex::new(Vec::new()) })?
        .serve_at(PATH, Agents)?
        .name(NAME)?
        .build()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn a_process_is_known_by_start_time_and_uid() {
        let me = proc_id(std::process::id()).unwrap();
        // SAFETY: plain libc getter.
        assert_eq!(me.1, unsafe { libc::getuid() });
        assert_eq!(proc_id(u32::MAX), None);
    }

    #[test]
    fn users_may_mount_removable_media_only() {
        let u = Some(1000);
        for a in ["filesystem-mount", "eject-media", "power-off-drive"] {
            let a = format!("org.freedesktop.udisks2.{a}");
            assert!(authorize(&a, u, true) && authorize(&a, Some(0), false));
            assert!(!authorize(&a, u, false), "not from a session that is remote or not on the screen");
            assert!(!authorize(&a, Some(65534), true) && !authorize(&a, None, true));
        }
        for a in ["filesystem-mount-system", "filesystem-mount-other-seat", "filesystem-fstab", "modify-device", "modify-device-system", "open-device"] {
            assert!(!authorize(&format!("org.freedesktop.udisks2.{a}"), u, true));
        }
    }

    fn volume(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn users_mount_the_listed_file_systems_only() {
        for t in ["vfat", "exfat", "ext4"] {
            assert!(user_volume(&volume(&[("id.type", t)]), ""));
        }
        for t in ["xfs", "f2fs", "btrfs", "ntfs", "ext2", "VFAT", "auto", ""] {
            assert!(!user_volume(&volume(&[("id.type", t)]), ""), "{t}");
        }
        assert!(!user_volume(&volume(&[("id.label", "vfat")]), ""), "nothing was found on the disk");
    }

    #[test]
    fn volumes_of_fstab_are_the_administrators() {
        let v = volume(&[
            ("id.type", "vfat"),
            ("id.label", "My Stick"),
            ("id.uuid", "12AB-34CD"),
            ("partition.uuid", "1ead0001-01"),
            ("partition.name", "data"),
            ("device", "/dev/null"),
        ]);
        for l in ["LABEL=My\\040Stick /home", "UUID=\"12ab-34cd\" /x", "PARTUUID=1ead0001-01 /x", "PARTLABEL=data /x", " /dev/null /x"] {
            assert!(!user_volume(&v, &format!("# comment\n\n{l} auto defaults 0 0\n")), "{l}");
        }
        assert!(user_volume(&v, "#LABEL=My\\040Stick /a\nLABEL=other /b\nproc /proc proc\n/dev/zero /c\n"));
    }

    #[test]
    fn the_answer_is_one_struct() {
        let wire = |m: zbus::Result<zbus::Message>| {
            let m = m.unwrap();
            let d = m.data();
            d.windows(10).any(|w| w == b"(bba{ss})\0")
        };
        let build = || zbus::Message::signal("/a", "a.b", "C").unwrap();
        let a: Answer = ((true, false, HashMap::new()),);
        assert!(wire(build().build(&a)));
        assert!(!wire(build().build(&a.0)), "control: three values");
    }

    #[test]
    fn system_and_nobody_uids_get_nothing() {
        for u in [1u32, 999, 65534, u32::MAX] {
            assert!(!authorize("net.reactivated.fprint.device.verify", Some(u), true));
            assert!(!authorize("net.reactivated.fprint.device.enroll", Some(u), true));
        }
    }

    #[test]
    fn root_is_always_authorized() {
        assert!(authorize("net.reactivated.fprint.device.setusername", Some(0), false));
        assert!(authorize("org.example.anything", Some(0), false));
    }

    #[test]
    fn fprint_verify_and_enroll_belong_to_the_active_session() {
        for a in OWN_PRINTS {
            assert!(asks_for_session(a));
            assert!(authorize(a, Some(1000), true), "{a}");
            assert!(!authorize(a, Some(1000), false), "{a}");
            assert!(authorize(a, Some(0), false), "{a}: the login screen and sudo ask as root");
        }
    }

    #[test]
    fn everything_else_is_root_only_or_unknown_caller_denied() {
        assert!(!authorize("net.reactivated.fprint.device.setusername", Some(1000), true));
        assert!(!asks_for_session("net.reactivated.fprint.device.setusername"));
        assert!(!authorize("org.freedesktop.login1.reboot", Some(1000), false));
        assert!(!authorize("net.reactivated.fprint.device.verify", None, true));
        assert!(!authorize("org.example.anything", None, false));
    }
}
