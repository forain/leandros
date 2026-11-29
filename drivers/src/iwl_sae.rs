//! The SAE (WPA3) authentication exchange of iwlwifi, independent of the hardware: the loop
//! that sends commit / confirm as Authentication frames and judges the AP's answers. The radio
//! side (`SaeLink`) sends and receives frames; the host tests drive this same loop with a
//! scripted AP. No secret is logged.
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::wifi_frame as wf;
use crate::wifi_sae as sae;

/// What waiting for the next Authentication frame from the AP produced.
pub enum SaeWait {
    Frame(Vec<u8>),
    Timeout,
    /// A deauthentication / disassociation from the BSSID (reason code).
    Deauth(u16),
}

/// The radio side of the exchange.
pub trait SaeLink<E> {
    fn tx(&mut self, frame: &[u8], channel: u8) -> Result<(), E>;
    fn wait(&mut self, timeout_ms: u64) -> Result<SaeWait, E>;
    fn now_ms(&self) -> u64;
    fn aborted(&self) -> bool;
    fn log(&self, msg: &str);
}

/// How the exchange ended badly.
pub enum SaeFail<E> {
    Superseded,
    /// An Authentication rejection / local failure (message, status code).
    Rejected(String, u16),
    /// Deauthenticated more than three times (reason code).
    Deauthed(u16),
    /// The confirm did not verify: wrong password.
    WrongKey,
    /// Timed out; `silent` = the AP never sent a valid commit (the only failure a
    /// transition-mode fallback to PSK may act on).
    Timeout { msg: String, silent: bool },
    Link(E),
}

/// SAE authentication (WPA3): commit, [anti-clogging token,] commit, confirm, confirm, as
/// Authentication frames (algorithm 3) with the AP. Returns the PMK and PMKID.
pub fn sae_auth<E, L: SaeLink<E>>(
    link: &mut L, st: &mut sae::Sae, bssid: &[u8; 6], channel: u8, own: &[u8; 6], h2e: bool,
) -> Result<(sae::Secret32, [u8; 16]), SaeFail<E>> {
    let (bssid, ch) = (*bssid, channel);
    let rej = |m: &str, s: u16| SaeFail::Rejected(String::from(m), s);
    let status = if h2e { sae::STATUS_H2E } else { sae::STATUS_SUCCESS };
    let mut token: Vec<u8> = Vec::new();
    macro_rules! send_commit { () => {
        link.tx(&wf::build_auth_frame(&bssid, own, &sae::commit_frame(status, &token, &st.commit_body())), ch).map_err(SaeFail::Link)?
    } }
    send_commit!();
    let (mut got_commit, mut got_confirm, mut sent_confirm) = (false, false, false);
    // Frames that fail validation are discarded silently (802.11-2020 12.4.8): they
    // neither end the exchange nor count as an answer. Only a confirm mismatch that is
    // still there when the exchange times out is a wrong password.
    let (mut quiet, mut ignored, mut deauths, mut bad_confirm, mut last_peer_sc) = (0u32, 0u32, 0u32, false, 0u16);
    let t_start = link.now_ms();
    macro_rules! resend { () => {
        if !got_commit { send_commit!(); }
        else if sent_confirm && !got_confirm {
            st.next_confirm();
            let cb = st.confirm_body().map_err(|_| rej("no SAE confirm", 1))?;
            link.tx(&wf::build_auth_frame(&bssid, own, &sae::confirm_frame(&cb)), ch).map_err(SaeFail::Link)?;
        }
    } }
    while !(got_commit && got_confirm) {
        if link.aborted() { return Err(SaeFail::Superseded); }
        if link.now_ms() - t_start > 15_000 { quiet = 99; }
        let w = if quiet == 99 { SaeWait::Timeout } else { link.wait(500).map_err(SaeFail::Link)? };
        match w {
            SaeWait::Frame(f) => {
                let a = match wf::auth_body(&f).and_then(sae::parse_auth) { Some(a) => a, None => continue };
                let group_ok = a.rest.get(..2).map_or(false, |g| u16::from_le_bytes([g[0], g[1]]) == sae::GROUP);
                if a.seq == 1 {
                    if a.status == sae::STATUS_ANTI_CLOGGING {
                        if got_commit || !group_ok { ignored += 1; continue; }
                        match sae::clog_request_token(h2e, a.rest) {
                            Some(t) if !t.is_empty() => {
                                token = t.to_vec();
                                link.log(&format!("SAE: the AP asks for an anti-clogging token ({} bytes)", token.len()));
                                send_commit!();
                            }
                            _ => ignored += 1,
                        }
                        continue;
                    }
                    // The status must be the one we chose (0 hunt-and-peck, 126 H2E); a refusal
                    // here is an unauthenticated frame: not believed, the exchange goes on.
                    if a.status != status || !group_ok || got_commit { ignored += 1; continue; }
                    let commit = match sae::split_commit(h2e, a.rest) { Some((_, c)) => c, None => { ignored += 1; continue; } };
                    if let Err(e) = st.process_commit(commit) { ignored += 1; link.log(&format!("SAE: discarding an invalid commit ({:?})", e)); continue; }
                    got_commit = true;
                    quiet = 0;
                    let cb = st.confirm_body().map_err(|_| rej("no SAE confirm", 1))?;
                    link.tx(&wf::build_auth_frame(&bssid, own, &sae::confirm_frame(&cb)), ch).map_err(SaeFail::Link)?;
                    sent_confirm = true;
                } else if a.seq == 2 {
                    if !got_commit || a.status != sae::STATUS_SUCCESS { ignored += 1; continue; }
                    let sc = a.rest.get(..2).map_or(0, |g| u16::from_le_bytes([g[0], g[1]]));
                    if sc == 0 || sc <= last_peer_sc { ignored += 1; continue; }
                    if st.verify_confirm(a.rest).is_err() { bad_confirm = true; ignored += 1; link.log("SAE: discarding a confirm that does not verify"); continue; }
                    last_peer_sc = sc;
                    got_confirm = true;
                }
            }
            SaeWait::Timeout => {
                quiet += 1;
                if quiet > 4 {
                    if bad_confirm { return Err(SaeFail::WrongKey); }
                    return Err(SaeFail::Timeout { msg: format!("SAE authentication timed out ({} frames discarded)", ignored), silent: !got_commit });
                }
                link.log(&format!("SAE: no answer (attempt {})", quiet));
                resend!();
            }
            // A deauthentication from the BSSID during SAE: retry, never a reason to downgrade.
            SaeWait::Deauth(r) => {
                deauths += 1;
                if deauths > 3 { return Err(SaeFail::Deauthed(r)); }
                resend!();
            }
        }
    }
    Ok((sae::Secret32(st.pmk), st.pmkid))
}
