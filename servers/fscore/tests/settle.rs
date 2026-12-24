//! `fscore::detach::settle`: the last user of a lazily unmounted mount returns after the block device is free, whoever finishes
//! the mount. In a program of its own: the registry is a global, and so is the order of these steps.
use fscore::detach::{self, Detached};
use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}, mpsc, Arc, Mutex};
use std::time::Duration;

struct Mnt { port: u32, dev: usize, files: AtomicUsize, syncs: AtomicUsize, done: AtomicUsize, remote: bool, slow: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> }
impl Detached for Mnt {
    fn port(&self) -> u32 { self.port }
    fn dev(&self) -> Option<usize> { Some(self.dev) }
    fn busy(&self) -> bool { self.syncs.load(SeqCst) != 0 || self.in_use() }
    fn in_use(&self) -> bool { self.files.load(SeqCst) != 0 }
    fn by_last_user(&self) -> bool { !self.remote }
    fn finalize(self: Arc<Self>) {
        if let Some((begun, go)) = self.slow.lock().unwrap().take() { begun.send(()).unwrap(); go.recv().unwrap(); }
        assert!(detach::dev_busy(self.dev), "marked until the teardown is through");
        self.done.fetch_add(1, SeqCst);
    }
}
fn mnt(port: u32, files: usize, remote: bool) -> Arc<Mnt> {
    let m = Arc::new(Mnt { port, dev: port as usize + 1000, files: AtomicUsize::new(files), syncs: AtomicUsize::new(0), done: AtomicUsize::new(0), remote, slow: Mutex::new(None) });
    detach::register(m.clone());
    m
}
/// What close(2) does: the file goes, the hook notes it, the system call ends.
fn close(m: &Mnt, task: u32) -> bool {
    m.files.fetch_sub(1, SeqCst);
    detach::note(task, m.port);
    detach::settle(task, &mut || std::thread::sleep(Duration::from_millis(1)))
}

#[test]
fn the_last_user_returns_after_the_device_is_free() {
    // Nothing is detached: nothing is noted.
    detach::note(5, 1);
    assert!(!detach::noted());

    // Two users: the first leaves it, the second finishes it. Another task's system call does not.
    let m = mnt(10, 2, false);
    assert!(!close(&m, 5) && detach::dev_busy(m.dev));
    m.files.fetch_sub(1, SeqCst);
    detach::note(5, m.port);
    assert!(!detach::settle(6, &mut || panic!("not its mount")) && detach::dev_busy(m.dev));
    assert!(detach::settle(5, &mut || panic!("nobody else has it")));
    assert!(!detach::dev_busy(m.dev) && m.done.load(SeqCst) == 1 && !detach::noted());

    // The reaper is faster and slow: the last user waits for it, and only for that mount.
    let (m, other) = (mnt(20, 1, false), mnt(21, 1, false));
    let ((b, begun), (go, g)) = (mpsc::channel(), mpsc::channel());
    *m.slow.lock().unwrap() = Some((b, g));
    m.files.fetch_sub(1, SeqCst);
    let reaper = std::thread::spawn(detach::reap);
    begun.recv_timeout(Duration::from_secs(20)).unwrap();
    // One that got idle meanwhile is not held up by the slow one.
    assert!(close(&other, 7) && !detach::dev_busy(other.dev) && detach::dev_busy(m.dev));
    let back = Arc::new(AtomicBool::new(false));
    let user = { let (m, back) = (m.clone(), back.clone()); std::thread::spawn(move || {
        detach::note(8, m.port);
        let r = detach::settle(8, &mut || std::thread::sleep(Duration::from_millis(1)));
        assert!(!detach::dev_busy(m.dev));
        back.store(true, SeqCst);
        r
    }) };
    std::thread::sleep(Duration::from_millis(50));
    assert!(!back.load(SeqCst), "the device is still in use");
    go.send(()).unwrap();
    assert!(user.join().unwrap());
    reaper.join().unwrap();
    assert_eq!((m.done.load(SeqCst), other.done.load(SeqCst)), (1, 1));

    // A sync is inside when the last file closes: the close waits for its end. With another file open it does not wait.
    let m = mnt(25, 2, false);
    m.syncs.store(1, SeqCst);
    assert!(!close(&m, 5) && detach::dev_busy(m.dev));
    m.files.fetch_sub(1, SeqCst);
    detach::note(5, m.port);
    let mut waits = 0;
    assert!(detach::settle(5, &mut || {
        waits += 1;
        assert!(detach::dev_busy(m.dev) && m.done.load(SeqCst) == 0);
        if waits == 3 { m.syncs.store(0, SeqCst); }
    }));
    assert!(waits == 3 && !detach::dev_busy(m.dev) && m.done.load(SeqCst) == 1);
    // The same, and the reaper is faster once the sync has ended.
    let m = mnt(26, 1, false);
    m.syncs.store(1, SeqCst);
    m.files.fetch_sub(1, SeqCst);
    detach::note(5, m.port);
    detach::settle(5, &mut || { m.syncs.store(0, SeqCst); detach::reap(); });
    assert!(!detach::dev_busy(m.dev) && m.done.load(SeqCst) == 1);

    // The device is marked twice, by an umount that ends first and by the reaper: the umount takes only its own mark with it.
    for umount_first in [true, false] {
        let m = mnt(27, 0, false);
        let umount = umount_first.then(|| detach::Finalizing::new(Some(m.dev)));
        let ((b, begun), (go, g)) = (mpsc::channel(), mpsc::channel());
        *m.slow.lock().unwrap() = Some((b, g));
        let reaper = std::thread::spawn(detach::reap);
        begun.recv_timeout(Duration::from_secs(20)).unwrap();
        drop(umount.unwrap_or_else(|| detach::Finalizing::new(Some(m.dev))));
        detach::note(5, m.port);
        let mut waits = 0;
        assert!(detach::settle(5, &mut || {
            waits += 1;
            if waits == 1 { assert!(m.done.load(SeqCst) == 0); go.send(()).unwrap(); }
            std::thread::sleep(Duration::from_millis(1));
        }));
        assert!(waits > 0 && m.done.load(SeqCst) == 1 && !detach::dev_busy(m.dev));
        reaper.join().unwrap();
    }

    // A teardown that waits for a daemon is not for the last user, which may be the daemon.
    let m = mnt(30, 1, true);
    assert!(!close(&m, 9) && m.done.load(SeqCst) == 0);
    let ((b, begun), (go, g)) = (mpsc::channel(), mpsc::channel());
    *m.slow.lock().unwrap() = Some((b, g));
    let reaper = std::thread::spawn(detach::reap);
    begun.recv_timeout(Duration::from_secs(20)).unwrap();
    detach::note(9, m.port);
    assert!(!detach::settle(9, &mut || panic!("it must not wait")));
    go.send(()).unwrap();
    reaper.join().unwrap();
    assert!(!detach::dev_busy(m.dev));

    // More notes than there is room for, and tasks that do not come back: nothing is lost but the wait, and the gate closes.
    let m = mnt(40, 1, false);
    for t in 100..300 { detach::note(t, 41); detach::note(t, 41); }
    assert!(close(&m, 9) && detach::noted());
    detach::forget(|t| t >= 100);
    assert!(!detach::noted());
    assert_eq!(detach::count(), 0);
}
