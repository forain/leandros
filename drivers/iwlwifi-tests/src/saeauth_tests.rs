//! The real `iwl_sae::sae_auth` loop (the one iwlwifi runs) against a scripted AP: a valid
//! commit/confirm, a forged commit before the valid one, and an AP that never answers.

use crate::iwl_sae::{sae_auth, SaeFail, SaeLink, SaeWait};
use crate::wifi_frame as wf;
use crate::wifi_sae as sae;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

const AP: [u8; 6] = [0x02, 0, 0, 0, 0, 1];
const STA: [u8; 6] = [0x02, 0, 0, 0, 0, 2];

fn rng(seed: u64) -> impl FnMut(&mut [u8]) {
    let mut st = seed;
    move |b: &mut [u8]| {
        for x in b.iter_mut() {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *x = (st >> 33) as u8;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode { Valid, ForgedFirst, Silent }

struct ScriptedAp { ap: sae::Sae, inbox: VecDeque<SaeWait>, mode: Mode, clock: u64, sent: usize, h2e: bool }

impl ScriptedAp {
    fn new(mode: Mode, h2e: bool, pw: &[u8]) -> Self {
        let mut r = rng(0xa11ce);
        let pwe = sae::pwe_hunt_and_peck(pw, &AP, &STA, None, &mut r).unwrap();
        ScriptedAp { ap: sae::Sae::new(pwe, &mut r).unwrap(), inbox: VecDeque::new(), mode, clock: 0, sent: 0, h2e }
    }
    fn push(&mut self, body: Vec<u8>) { self.inbox.push_back(SaeWait::Frame(wf::build_auth_frame(&STA, &AP, &body))); }
}

impl SaeLink<()> for ScriptedAp {
    fn tx(&mut self, frame: &[u8], _ch: u8) -> Result<(), ()> {
        self.sent += 1;
        if self.mode == Mode::Silent { return Ok(()); }
        let Some(a) = wf::auth_body(frame).and_then(sae::parse_auth) else { return Ok(()) };
        if a.seq == 1 && self.inbox.is_empty() {
            let status = if self.h2e { sae::STATUS_H2E } else { sae::STATUS_SUCCESS };
            let (_, commit) = sae::split_commit(self.h2e, a.rest).unwrap();
            self.ap.process_commit(commit).unwrap();
            if self.mode == Mode::ForgedFirst {
                // Right group, a point that is not on the curve.
                let mut forged = alloc::vec![0x77u8; 96];
                forged[0] = 0;
                self.push(sae::commit_frame(status, &[], &forged));
            }
            self.push(sae::commit_frame(status, &[], &self.ap.commit_body()));
            let cb = self.ap.confirm_body().unwrap();
            self.push(sae::confirm_frame(&cb));
        }
        Ok(())
    }
    fn wait(&mut self, _ms: u64) -> Result<SaeWait, ()> {
        self.clock += 500;
        Ok(self.inbox.pop_front().unwrap_or(SaeWait::Timeout))
    }
    fn now_ms(&self) -> u64 { self.clock }
    fn aborted(&self) -> bool { false }
    fn log(&self, _m: &str) {}
}

fn run(mode: Mode, h2e: bool, sta_pw: &[u8]) -> (Result<(sae::Secret32, [u8; 16]), SaeFail<()>>, ScriptedAp) {
    let mut link = ScriptedAp::new(mode, h2e, b"correct horse");
    let mut r = rng(0xb0b);
    let pwe = sae::pwe_hunt_and_peck(sta_pw, &STA, &AP, None, &mut r).unwrap();
    let mut st = sae::Sae::new(pwe, &mut r).unwrap();
    let res = sae_auth(&mut link, &mut st, &AP, 36, &STA, h2e);
    (res, link)
}

#[test]
fn valid_commit_and_confirm_complete() {
    let (res, link) = run(Mode::Valid, false, b"correct horse");
    let (pmk, _) = res.ok().expect("SAE completes");
    assert_eq!(pmk.0, link.ap.pmk);
}

#[test]
fn a_forged_commit_is_discarded_and_the_valid_one_still_completes() {
    let (res, link) = run(Mode::ForgedFirst, false, b"correct horse");
    let (pmk, _) = res.ok().expect("the forged commit must not end the exchange");
    assert_eq!(pmk.0, link.ap.pmk);
}

#[test]
fn an_ap_that_never_answers_is_sae_silent() {
    let (res, link) = run(Mode::Silent, false, b"correct horse");
    match res { Err(SaeFail::Timeout { silent, .. }) => assert!(silent), _ => panic!("expected a silent timeout") }
    assert!(link.sent >= 2, "the commit is retransmitted");
}

#[test]
fn a_wrong_password_is_a_wrong_key_not_a_silent_timeout() {
    // The AP derived a different PWE: its commit is valid, its confirm does not verify.
    let (res, _) = run(Mode::Valid, false, b"wrong horse");
    assert!(matches!(res, Err(SaeFail::WrongKey)));
}
