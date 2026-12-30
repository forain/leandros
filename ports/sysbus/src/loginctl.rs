//! `loginctl lock-session` and its three siblings (/usr/bin/loginctl): the program the desktop's
//! lock actions run (cosmic-settings-daemon's `system_actions`, used by Super+Escape and by
//! cosmic-idle). It calls login1, which tells the lock screen. Nothing else of loginctl exists.

use std::process::ExitCode;

/// The login1.Manager method and whether it takes a session id.
fn method(verb: &str) -> Option<(&'static str, bool)> {
    match verb {
        "lock-session" => Some(("LockSession", true)),
        "unlock-session" => Some(("UnlockSession", true)),
        "lock-sessions" => Some(("LockSessions", false)),
        "unlock-sessions" => Some(("UnlockSessions", false)),
        _ => None,
    }
}

/// The bus login1 is on: in a session the alias, else the session bus at its fixed path.
fn address() -> Option<String> {
    crate::bus_address().or_else(|| {
        std::env::var("XDG_RUNTIME_DIR").ok().filter(|v| !v.is_empty()).map(|d| format!("unix:path={d}/bus"))
    })
}

async fn call(address: &str, member: &str, session: Option<&str>) -> zbus::Result<()> {
    let conn = zbus::connection::Builder::address(address)?.build().await?;
    let (dest, path, iface) =
        (Some("org.freedesktop.login1"), "/org/freedesktop/login1", Some("org.freedesktop.login1.Manager"));
    match session {
        Some(id) => conn.call_method(dest, path, iface, member, &(id,)).await?,
        None => conn.call_method(dest, path, iface, member, &()).await?,
    };
    Ok(())
}

pub fn main(args: Vec<String>) -> ExitCode {
    let Some((member, takes_id)) = args.first().and_then(|v| method(v)) else {
        eprintln!("usage: loginctl <lock-session|unlock-session [ID]|lock-sessions|unlock-sessions>");
        return ExitCode::from(1);
    };
    if args.len() > 1 + usize::from(takes_id) {
        eprintln!("loginctl: too many arguments");
        return ExitCode::from(1);
    }
    // Without an id: the caller's session, which login1 takes as the empty string.
    let session = takes_id.then(|| {
        args.get(1).cloned().or_else(|| std::env::var("XDG_SESSION_ID").ok()).unwrap_or_default()
    });
    let Some(address) = address() else {
        eprintln!("loginctl: no session bus (DBUS_SESSION_BUS_ADDRESS or XDG_RUNTIME_DIR)");
        return ExitCode::from(1);
    };
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("loginctl: tokio runtime: {e}");
            return ExitCode::from(1);
        }
    };
    match rt.block_on(call(&address, member, session.as_deref())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("loginctl: {member}: {e}");
            ExitCode::from(1)
        }
    }
}
