//! The commands that make the virtio-gpu resources with pages of the guest behind them, kept so that they can be sent
//! once more when a sleep has made the host forget everything (`virtio_gpu::set_up_again`). Pure logic, host-tested in
//! drivers/uapi-tests.
//!
//! The rule: what is in the list names pages that still belong to the resource. A resource therefore leaves the list
//! before its RESOURCE_UNREF is tried, whether or not the device can take that, and when a command that makes it fails:
//! in both cases the caller gives the pages back.

use alloc::vec::Vec;

const CREATE_2D: u32 = 0x0101;
const ATTACH_BACKING: u32 = 0x0106;
const CREATE_BLOB: u32 = 0x010c;
const CREATE_3D: u32 = 0x0204;
const BLOB_MEM_GUEST: u32 = 1;

pub struct Cmd { pub resource_id: u32, pub head: Vec<u8>, pub payload: Vec<u8> }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent {
    Done,
    Refused,
    /// The device does not answer.
    TimedOut,
}

#[derive(Default)]
pub struct Replay { cmds: Vec<Cmd> }

fn word(head: &[u8], o: usize) -> u32 {
    head.get(o..o + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn copy(b: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(b.len()).ok()?;
    v.extend_from_slice(b);
    Some(v)
}

impl Replay {
    pub const fn new() -> Self { Replay { cmds: Vec::new() } }

    /// Is this a command that makes a resource, or gives it its pages?
    pub fn makes(hdr_type: u32) -> bool { matches!(hdr_type, CREATE_2D | CREATE_3D | ATTACH_BACKING | CREATE_BLOB) }

    /// The resource a command of `makes` is for.
    pub fn resource_of(head: &[u8]) -> u32 { word(head, 24) }

    /// Keep a command that was sent. A blob in a context or in the host's memory cannot be made again and is left out;
    /// so is all of a resource when memory is short.
    pub fn note(&mut self, head: &[u8], payload: &[u8]) {
        let (hdr_type, id) = (word(head, 0), Self::resource_of(head));
        match hdr_type {
            CREATE_2D | CREATE_3D => {}
            // The context is at 16, the kind of memory at 28.
            CREATE_BLOB if word(head, 16) == 0 && word(head, 28) == BLOB_MEM_GUEST => {}
            ATTACH_BACKING if self.cmds.iter().any(|c| c.resource_id == id) => {}
            _ => return,
        }
        match (copy(head), copy(payload), self.cmds.try_reserve(1)) {
            (Some(head), Some(payload), Ok(())) => self.cmds.push(Cmd { resource_id: id, head, payload }),
            _ => self.forget(id),
        }
    }

    /// The resource goes, or was not made: its pages are about to be used for something else.
    pub fn forget(&mut self, resource_id: u32) { self.cmds.retain(|c| c.resource_id != resource_id); }

    /// A 2D resource: complete in the guest's memory.
    pub fn is_2d(&self, resource_id: u32) -> bool {
        self.cmds.iter().any(|c| c.resource_id == resource_id && word(&c.head, 0) == CREATE_2D)
    }

    /// Send everything again, in order. A resource that is refused is dropped with its other commands. The first
    /// timeout ends it: each further command would wait as long. The list stays for the next sleep. True: all done.
    pub fn resend(&mut self, mut send: impl FnMut(&Cmd) -> Sent) -> bool {
        let (mut i, mut all) = (0, true);
        while i < self.cmds.len() {
            match send(&self.cmds[i]) {
                Sent::Done => i += 1,
                Sent::TimedOut => return false,
                Sent::Refused => {
                    all = false;
                    let id = self.cmds[i].resource_id;
                    i -= self.cmds[..i].iter().filter(|c| c.resource_id == id).count();
                    self.forget(id);
                }
            }
        }
        all
    }
}
