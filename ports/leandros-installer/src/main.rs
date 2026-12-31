// LeandrOS installer GUI. Unprivileged; all disk work is done by the
// `leandros-install` backend (see backend.rs).
use cosmic::app::{Core, Settings, Task};
use cosmic::iced::{Alignment, Length, Limits, Subscription};
use cosmic::{Application, Element, theme, widget};
use futures::StreamExt;
use std::sync::Mutex;

mod backend;
mod pages;
mod setup;
use backend::{Disk, Event, Mode, Plan};
use pages::account::{Account, Existing};
use pages::keyboard::Keyboard;
use pages::timezone::Tz;

const GIB: u64 = 1 << 30;
/// Safety margin added on top of the filesystem minimum when shrinking.
const SHRINK_MARGIN_GIB: u64 = 2;
/// boot 512 MiB + log 64 MiB + home >= 2 GiB (root is chosen separately).
const FIXED_OVERHEAD: u64 = (512 << 20) + (64 << 20) + 2 * GIB;
const MIN_ROOT_GIB: u64 = 16;

/// The last page on a Raspberry Pi. The installer does not change the boot order in the board's EEPROM.
const PI_DONE: &str = "Shut down and remove the USB stick, then power on. With the stick in place the board may start from it again. \
     A card in the SD slot starts before a USB disk: if you installed to a USB disk, take the card out too. \
     The boot order of the board was not changed.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Keyboard,
    Unlock,
    Disk,
    Mode,
    Size,
    TimeZone,
    Account,
    Confirm,
    Progress,
    Done,
    ShrinkDone,
}

/// Wizard order for a mode: Keyboard, Unlock, Disk, Mode, [Size], [Time zone, Account], Confirm.
/// Shrink (session A) installs nothing, so it skips Time zone and Account.
pub fn flow(mode: Mode) -> Vec<Page> {
    let mut v = vec![Page::Keyboard, Page::Unlock, Page::Disk, Page::Mode];
    if matches!(mode, Mode::Free | Mode::Shrink) {
        v.push(Page::Size);
    }
    if mode != Mode::Shrink {
        v.extend([Page::TimeZone, Page::Account]);
    }
    v.push(Page::Confirm);
    v
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    List,
    Dry,
    Install,
    Shrink,
    ShrinkStatus,
    Recover,
}

/// Side commands that do not touch the main op state machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Aux {
    /// `live-apply`: time zone / console keymap of the running session.
    Live,
    /// `inspect`: existing installation, for the reinstall prefill.
    Inspect,
}

/// Slider bounds (GiB) for the Size page: (lo, hi, is_shrink).
fn bounds(d: &Disk, mode: Mode) -> (u64, u64) {
    match mode {
        Mode::Free => (MIN_ROOT_GIB, d.gap_bytes.saturating_sub(FIXED_OVERHEAD) / GIB),
        Mode::Shrink => {
            let lo = d.shrink_min.div_ceil(GIB) + SHRINK_MARGIN_GIB;
            // At least 19 GiB must be freed for the install.
            (lo, (d.shrink_cur / GIB).saturating_sub(19))
        }
        Mode::Erase | Mode::Finish | Mode::Reinstall => (MIN_ROOT_GIB, MIN_ROOT_GIB),
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    Next,
    Back,
    KeyEnter,
    KeyEsc,
    /// Re-request maximize once the window exists (the request made in init is dropped).
    Maximize,
    /// Jump from the Confirm summary to a page; Next returns to Confirm.
    Change(Page),
    Password(String),
    Select(usize),
    SetMode(Mode),
    Slider(u32),
    RootText(String),
    Typed(String),
    TypedErase(String),
    Backup(bool),
    Windows(bool),
    Ack(bool),
    Booted(bool),
    Backend(Event),
    Aux(Aux, Event),
    PowerOff,
    Recover,
    KbSearch(String),
    KbPick(String),
    KbVariant(usize),
    KbTest(String),
    TzSearch(String),
    TzPick(String),
    Tick,
    AcName(String),
    AcUser(String),
    AcPw(String),
    AcConfirm(String),
    AcShow,
    AcAuto(bool),
    /// Move focus to an Account field (0 name, 1 username, 2 password, 3 confirm).
    Focus(u8),
}

pub struct App {
    core: Core,
    page: Page,
    password: String,
    pw_id: widget::Id,
    disks: Vec<Disk>,
    selected: Option<usize>,
    typed: String,
    typed_erase: String,
    backed_up: bool,
    mode: Mode,
    /// Root size (free/erase) or new Linux size (shrink), in GiB.
    slider: u64,
    root_text: String,
    op: Op,
    gates: Vec<(String, String, String, String)>,
    plan: Option<Plan>,
    dry_ok: bool,
    /// The person will add LeandrOS to the firmware's boot menu (`--windows`): only Windows boots from this disk.
    windows: bool,
    /// The backend's last info line; on a Windows-only disk it says how to add that entry.
    note: String,
    steps: Vec<(String, u32)>,
    ack: bool,
    loading: bool,
    error: String,
    step: String,
    pct: u32,
    installing: bool,
    finished: bool,
    /// Phase of an interrupted shrink, asked for when the user leaves the unlock page (None = nothing to recover).
    interrupted: Option<String>,
    kb: Keyboard,
    tz: Tz,
    acct: Account,
    /// Next on Keyboard/Time zone/Account returns to Confirm (opened with a Change button).
    return_confirm: bool,
    /// `inspect` of this disk is running or done.
    inspected: Option<String>,
    inspecting: bool,
    /// (password, crypt hash) so the slow hash is computed once per password.
    pw_hash: Option<(String, String)>,
    hash_file: Option<std::path::PathBuf>,
    console_applied: Option<String>,
}

pub fn log(msg: &str) {
    eprintln!("leandros-installer: {msg}");
}

/// Self-test mode: backend streams are queued instead of becoming iced tasks,
/// and `pump` feeds them to `update` so the real page logic runs headless.
static TEST_QUEUE: Mutex<Option<Vec<(Option<Aux>, futures::channel::mpsc::UnboundedReceiver<Event>)>>> = Mutex::new(None);

fn start(args: Vec<String>, password: Option<String>) -> Task<Message> {
    spawn(None, args, password)
}

fn spawn(aux: Option<Aux>, args: Vec<String>, password: Option<String>) -> Task<Message> {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    backend::run(args, password, tx);
    if let Some(q) = TEST_QUEUE.lock().unwrap().as_mut() {
        q.push((aux, rx));
        return Task::none();
    }
    cosmic::task::stream(rx.map(move |e| {
        cosmic::Action::App(match aux {
            Some(a) => Message::Aux(a, e),
            None => Message::Backend(e),
        })
    }))
}

impl App {
    fn new(core: Core) -> Self {
        let kb = Keyboard::load();
        App {
            core,
            page: Page::Keyboard,
            password: String::new(),
            pw_id: widget::Id::unique(),
            disks: vec![],
            selected: None,
            typed: String::new(),
            typed_erase: String::new(),
            backed_up: false,
            mode: Mode::Free,
            slider: MIN_ROOT_GIB,
            root_text: String::new(),
            op: Op::List,
            gates: vec![],
            plan: None,
            dry_ok: false,
            windows: false,
            note: String::new(),
            steps: vec![],
            ack: false,
            loading: false,
            error: String::new(),
            step: String::new(),
            pct: 0,
            installing: false,
            finished: false,
            interrupted: None,
            kb,
            tz: Tz::load(),
            acct: Account::load(),
            return_confirm: false,
            inspected: None,
            inspecting: false,
            pw_hash: None,
            hash_file: None,
            console_applied: None,
        }
    }

    fn pw(&self) -> Option<String> {
        (!backend::is_root()).then(|| self.password.clone())
    }

    fn disk(&self) -> Option<Disk> {
        self.selected.and_then(|i| self.disks.get(i)).cloned()
    }

    /// The chosen disk belongs to a Raspberry Pi: the whole disk is erased, there is nothing to choose on the Mode page.
    fn pi(&self) -> bool {
        self.disk().is_some_and(|d| d.is_pi())
    }

    fn gates_view(&self) -> Element<'_, Message> {
        let mut c = widget::Column::new();
        for (id, name, status, msg) in &self.gates {
            let tag = match status.as_str() {
                "pass" => "[pass]",
                "fail" => "[FAIL]",
                _ => "[n/a] ",
            };
            c = c.push(widget::text::caption(format!("{tag} {id} {name} {msg}")));
        }
        c.into()
    }

    fn root_gib(&self) -> Option<u64> {
        (!matches!(self.mode, Mode::Shrink | Mode::Erase | Mode::Finish | Mode::Reinstall)).then_some(self.slider)
    }

    /// Flags for the account, time zone and keyboard (none for Shrink session A).
    fn setup_args(&self) -> setup::SetupArgs {
        if self.mode == Mode::Shrink {
            return setup::SetupArgs::default();
        }
        let a = &self.acct;
        let user = if a.keep() { a.has_password().then(|| a.effective_user()) } else { Some(a.username.clone()) };
        setup::SetupArgs {
            full_name: if a.keep() { String::new() } else { a.full_name.clone() },
            hash_file: if a.has_password() { self.hash_file.clone() } else { None },
            timezone: Some(self.tz.selected.clone()),
            keymap: Some(self.kb.sel.spec()),
            lock_root: user.is_some(),
            autologin: a.autologin,
            user,
        }
    }

    fn install_cmd(&self, dev: &str, dry: bool) -> Vec<String> {
        let su = self.setup_args().to_args();
        let mut a = backend::install_args_setup(dev, self.mode, self.root_gib(), dry, &su);
        if self.windows && matches!(self.mode, Mode::Free | Mode::Finish) {
            a.push("--windows".into());
        }
        if self.windows && self.mode == Mode::Erase {
            a.push("--erase-windows-boot".into());
        }
        a
    }

    /// The dry run refused only because of what the person may accept, and the gate names the flag for it: G6, nothing but
    /// Windows boots from this disk; W2, erasing it takes the start of a Windows on another disk.
    fn needs_windows(&self) -> bool {
        let mut failed = self.gates.iter().filter(|g| g.2 == "fail");
        failed.next().is_some_and(|g| match self.mode {
            Mode::Free | Mode::Finish => g.0 == "G6" && g.3.contains("--windows"),
            Mode::Erase => g.0 == "W2" && g.3.contains("--erase-windows-boot"),
            _ => false,
        })
            && failed.next().is_none()
    }

    /// Hash the password (once per value) and write the 0600 file the backend reads.
    fn prepare_hash(&mut self) -> Result<(), String> {
        self.hash_file = None;
        if self.mode == Mode::Shrink || !self.acct.has_password() {
            return Ok(());
        }
        let pw = self.acct.password.clone();
        if self.pw_hash.as_ref().is_none_or(|(p, _)| *p != pw) {
            self.pw_hash = Some((pw.clone(), setup::hash_password(&pw)?));
        }
        let h = &self.pw_hash.as_ref().unwrap().1;
        self.hash_file = Some(setup::write_hash_file(h)?);
        Ok(())
    }

    fn begin(&mut self, op: Op, args: Vec<String>) -> Task<Message> {
        self.op = op;
        self.error.clear();
        self.finished = false;
        self.gates.clear();
        self.note.clear();
        self.steps.clear();
        self.step = "starting".into();
        self.pct = 0;
        if op == Op::Dry {
            self.plan = None;
            self.dry_ok = false;
        }
        start(args, self.pw())
    }

    fn check_shrink(&mut self) -> Task<Message> {
        self.error.clear();
        self.loading = true;
        self.op = Op::ShrinkStatus;
        start(backend::shrink_status_args(), self.pw())
    }

    fn load_disks(&mut self) -> Task<Message> {
        self.disks.clear();
        self.selected = None;
        self.error.clear();
        self.loading = true;
        self.op = Op::List;
        start(backend::list_args(), self.pw())
    }

    fn aux(&self, kind: Aux, args: Vec<String>) -> Task<Message> {
        spawn(Some(kind), args, self.pw())
    }

    /// Console map of the chosen layout on the live system (after Unlock: needs root).
    fn apply_console(&mut self) -> Task<Message> {
        let spec = self.kb.sel.spec();
        match self.kb.sel.console() {
            Some(c) if self.console_applied.as_deref() != Some(&spec) => {
                self.console_applied = Some(spec);
                self.aux(Aux::Live, backend::live_apply_args(None, Some(c)))
            }
            _ => Task::none(),
        }
    }

    /// Why Next is disabled on this page (None = enabled).
    fn blocked(&self) -> Option<String> {
        match self.page {
            Page::Unlock if self.loading => Some("Looking for disks...".into()),
            Page::Disk if self.selected.is_none() => Some("Choose a disk".into()),
            Page::Size => {
                let d = self.disk().unwrap_or_default();
                let (lo, hi) = bounds(&d, self.mode);
                (hi < lo).then(|| "There is not enough room on this disk".into())
            }
            Page::TimeZone if self.tz.row(&self.tz.selected).is_none() => Some("Choose a time zone".into()),
            Page::Account if self.inspecting => Some("Reading the existing installation...".into()),
            Page::Account => self.acct.blocking_reason(),
            _ => None,
        }
    }

    fn confirm_reason(&self) -> Option<String> {
        let d = self.disk().unwrap_or_default();
        if self.mode != Mode::Shrink && !self.dry_ok {
            return Some(if self.error.is_empty() { "Waiting for the safety checks".into() } else { "A safety check failed".into() });
        }
        if self.typed.trim() != d.dev {
            return Some(format!("Type {} to confirm", d.dev));
        }
        if self.mode == Mode::Erase && self.typed_erase.trim() != "ERASE" {
            return Some("Type ERASE to confirm".into());
        }
        if !self.backed_up {
            return Some("Confirm that you have backed up your data".into());
        }
        if !self.ack {
            return Some("Confirm that you understand this cannot be undone".into());
        }
        None
    }

    fn prev_page(&self) -> Page {
        let mut f = flow(self.mode);
        if self.pi() {
            f.retain(|p| *p != Page::Mode);
        }
        match f.iter().position(|p| *p == self.page) {
            Some(i) if i > 0 => f[i - 1],
            _ => self.page,
        }
    }

    fn focus_task(&self) -> Task<Message> {
        let id = match self.page {
            Page::Keyboard => self.kb.search_id.clone(),
            Page::Unlock if backend::needs_password() && self.interrupted.is_none() => self.pw_id.clone(),
            Page::TimeZone => self.tz.search_id.clone(),
            Page::Account if self.acct.keep() => self.acct.pw_id.clone(),
            Page::Account => self.acct.name_id.clone(),
            _ => return Task::none(),
        };
        widget::text_input::focus(id)
    }

    /// Enter a page moving forward: per-page setup, and the dry run on Confirm.
    fn enter(&mut self, p: Page) -> Task<Message> {
        self.page = p;
        match p {
            Page::Size => {
                if let Some(d) = self.disk() {
                    let (lo, hi) = bounds(&d, self.mode);
                    self.slider = if self.mode == Mode::Shrink { hi.max(lo) } else { MIN_ROOT_GIB.clamp(lo, hi.max(lo)) };
                    self.root_text = self.slider.to_string();
                }
            }
            Page::TimeZone => {
                let ex = self.acct.existing.as_ref().map(|e| e.timezone.clone());
                self.tz.guess(ex.as_deref(), live_timezone(), &self.kb.sel.layout.clone());
                log(&format!("timezone guess {} suggested={}", self.tz.selected, self.tz.suggested.len()));
                if self.mode == Mode::Reinstall {
                    if let Some(d) = self.disk().filter(|d| self.inspected.as_deref() != Some(&d.dev)) {
                        self.inspected = Some(d.dev.clone());
                        self.inspecting = true;
                        self.acct.existing = None;
                        return self.aux(Aux::Inspect, backend::inspect_args(&d.dev));
                    }
                }
            }
            Page::Confirm => {
                self.typed.clear();
                self.typed_erase.clear();
                self.ack = false;
                self.backed_up = false;
                if let Err(e) = self.prepare_hash() {
                    self.error = format!("Could not prepare the password: {e}");
                    return Task::none();
                }
                if self.mode != Mode::Shrink {
                    if let Some(d) = self.disk() {
                        let a = self.install_cmd(&d.dev, true);
                        return self.begin(Op::Dry, a);
                    }
                }
            }
            _ => {}
        }
        Task::none()
    }

    /// Next page of the wizard (or Confirm after a Change).
    fn forward(&mut self) -> Task<Message> {
        let f = flow(self.mode);
        let mut tasks = vec![];
        if self.page == Page::TimeZone {
            tasks.push(self.aux(Aux::Live, backend::live_apply_args(Some(&self.tz.selected.clone()), None)));
        }
        if self.page == Page::Keyboard && self.return_confirm {
            tasks.push(self.apply_console());
        }
        let dest = if self.return_confirm && matches!(self.page, Page::Keyboard | Page::TimeZone | Page::Account) {
            Page::Confirm
        } else if self.page == Page::Keyboard {
            Page::Unlock
        } else {
            match f.iter().position(|p| *p == self.page) {
                Some(i) if i + 1 < f.len() => f[i + 1],
                _ => return Task::batch(tasks),
            }
        };
        if dest == Page::Confirm {
            self.return_confirm = false;
        }
        tasks.push(self.enter(dest));
        Task::batch(tasks)
    }
}

impl Application for App {
    type Executor = cosmic::executor::Default;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = "com.leandros.Installer";

    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(mut core: Core, _: ()) -> (Self, Task<Message>) {
        core.window.show_close = false;
        log("window init");
        let max = core.maximize(None, true);
        let app = App::new(core);
        let f = app.focus_task();
        // The maximize task from init runs before the toplevel exists and is dropped
        // (no xdg_toplevel.set_maximized on the wire), so ask again shortly after.
        let again = cosmic::task::future(async {
            let (tx, rx) = futures::channel::oneshot::channel();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let _ = tx.send(());
            });
            let _ = rx.await;
            cosmic::Action::App(Message::Maximize)
        });
        (app, Task::batch([f, max, again]))
    }

    fn subscription(&self) -> Subscription<Message> {
        use cosmic::iced::keyboard::{Event as KeyEvent, Key, key::Named};
        let keys = cosmic::iced::event::listen_with(|ev, status, _| match ev {
            cosmic::iced::Event::Keyboard(KeyEvent::KeyPressed { key: Key::Named(n), .. })
                if status == cosmic::iced::event::Status::Ignored =>
            {
                match n {
                    Named::Enter => Some(Message::KeyEnter),
                    Named::Escape => Some(Message::KeyEsc),
                    _ => None,
                }
            }
            _ => None,
        });
        if self.page == Page::TimeZone {
            Subscription::batch([keys, cosmic::iced::time::every(std::time::Duration::from_secs(20)).map(|_| Message::Tick)])
        } else {
            keys
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        let prev = self.page;
        let t = self.update_inner(msg);
        if self.page != prev { Task::batch([t, self.focus_task()]) } else { t }
    }

    fn view(&self) -> Element<'_, Message> {
        let sp = theme::spacing();
        let mut col = widget::Column::new().spacing(sp.space_s).padding(sp.space_l).width(Length::Fill);
        let nav = |back: bool, next: Option<(&'static str, bool)>| {
            let mut r = widget::Row::new().spacing(sp.space_s).align_y(Alignment::Center);
            if back {
                r = r.push(widget::button::standard("Back").on_press(Message::Back));
            }
            r = r.push(widget::space::horizontal());
            if let Some((l, en)) = next {
                let b = widget::button::suggested(l);
                r = r.push(b.on_press_maybe(en.then_some(Message::Next)));
            }
            r
        };
        match self.page {
            Page::Keyboard => {
                col = col.push(self.kb.view()).push(nav(false, Some(("Continue", true))));
            }
            Page::Unlock if self.interrupted.is_some() => {
                col = col
                    .push(widget::text::title1("A previous shrink was interrupted"))
                    .push(widget::text::body(format!(
                        "The last attempt to shrink your Linux partition did not finish (stopped in phase \"{}\"), \
                         for example because of a power loss. Your Linux partition may be unusable until it is \
                         recovered. Recover restores it from the undo data saved on this USB stick. Do not run \
                         fsck, GParted or other disk tools on it first. Installing and shrinking are disabled until recovery succeeds.",
                        self.interrupted.clone().unwrap_or_default()
                    )));
                if backend::needs_password() {
                    col = col
                        .push(widget::text::body("Enter your password to allow disk access:"))
                        .push(widget::secure_input("Password", &self.password, None, true).id(self.pw_id.clone()).on_input(Message::Password));
                }
                if !self.error.is_empty() {
                    col = col.push(widget::text::body(self.error.clone()));
                }
                col = col.push(widget::button::destructive("Recover").on_press(Message::Recover));
            }
            Page::Unlock => {
                col = col
                    .push(widget::text::title1(if backend::needs_password() { "Unlock the installer" } else { "Install LeandrOS" }))
                    .push(widget::text::body(
                        "This will install LeandrOS onto a disk in this computer, next to your \
                         existing system when there is room, or by erasing the disk.",
                    ));
                if cfg!(target_arch = "aarch64") {
                    col = col.push(widget::text::body("On a Raspberry Pi it is always a whole SD card or USB disk, which is erased."));
                }
                if backend::needs_password() {
                    col = col
                        .push(widget::text::body("Enter your password to allow disk access:"))
                        .push(
                            widget::secure_input("Password", &self.password, None, true)
                                .id(self.pw_id.clone())
                                .on_input(Message::Password)
                                .on_submit(|_| Message::Next),
                        )
                        .push(widget::text::caption("Live session password: leandro"))
                        .push(widget::text::caption(format!("Keyboard: {}", self.kb.describe())));
                }
                if self.loading {
                    col = col.push(widget::text::body("Looking for disks..."));
                }
                if !self.error.is_empty() {
                    col = col.push(widget::text::body(self.error.clone()));
                }
                col = col.push(nav(true, Some(("Continue", self.blocked().is_none()))));
            }
            Page::Disk => {
                col = col.push(widget::text::title2("Choose the disk to install to"));
                if self.disks.iter().any(|d| d.is_pi()) {
                    col = col.push(widget::text::body(
                        "On a Raspberry Pi, LeandrOS takes a whole SD card or USB disk and erases everything on it. \
                         The stick this system runs from cannot be chosen.",
                    ));
                }
                for (i, d) in self.disks.iter().enumerate() {
                    let mut line = format!("{}  -  {}", d.label(), d.size_human());
                    if !d.eligible {
                        line.push_str(&format!("  (unavailable: {})", d.reason));
                    }
                    let txt = widget::text::body(line);
                    let sel = self.selected == Some(i);
                    let b = widget::button::custom(txt)
                        .class(if sel { theme::Button::Suggested } else { theme::Button::Standard })
                        .width(Length::Fill)
                        .on_press_maybe(d.eligible.then_some(Message::Select(i)));
                    col = col.push(b);
                }
                if self.disks.is_empty() {
                    col = col.push(widget::text::body("No disks found."));
                }
                col = col.push(nav(true, Some(("Next", self.selected.is_some()))));
            }
            Page::Mode => {
                let d = self.disk().unwrap_or_default();
                col = col.push(widget::text::title2(format!("How should LeandrOS be installed on {}?", d.label())));
                let opt = |m: Mode, title: &str, on: bool| {
                    let sel = self.mode == m;
                    widget::button::custom(widget::text::body(title.to_string()))
                        .class(if sel { theme::Button::Suggested } else { theme::Button::Standard })
                        .width(Length::Fill)
                        .on_press_maybe(on.then_some(Message::SetMode(m)))
                };
                if d.reinstall {
                    col = col.push(opt(Mode::Reinstall, "Reinstall LeandrOS (keep home)", true));
                    col = col.push(widget::text::caption(
                        "Rewrites only the existing LeandrOS partitions and its boot files. Your other systems and your LeandrOS home are not touched.",
                    ));
                }
                col = col.push(opt(Mode::Free, "Install alongside (use free space)", d.dualboot));
                if d.dualboot {
                    col = col.push(widget::text::caption(
                        "Your existing system is not touched. LeandrOS goes into unallocated space.",
                    ));
                } else {
                    col = col.push(widget::text::caption(format!("Not available: {}", d.dualboot_reason)));
                }
                let can_shrink = !d.shrink_part.is_empty();
                col = col.push(opt(Mode::Shrink, "Shrink Linux to make room", can_shrink));
                if can_shrink {
                    col = col.push(widget::text::caption(
                        "Two sessions: this session shrinks Linux; boot Linux once to check it; \
                         then come back and install.",
                    ));
                } else {
                    col = col.push(widget::text::caption("Not available: no shrinkable Linux partition was found."));
                }
                if !d.finish.is_empty() {
                    col = col.push(opt(Mode::Finish, "Finish installation (Linux was shrunk)", true));
                    col = col.push(widget::text::caption(if d.finish == "ready_b" {
                        "Linux was shrunk and has booted since. The freed space is used for LeandrOS."
                    } else {
                        "Linux was shrunk. Confirm on the next page that it booted fine."
                    }));
                }
                col = col.push(opt(Mode::Erase, "Erase disk", true));
                if self.mode == Mode::Erase {
                    col = col.push(widget::text::title3(format!("WARNING: everything on {} will be destroyed.", d.dev)));
                }
                col = col.push(nav(true, Some(("Next", true))));
            }
            Page::Size => {
                let d = self.disk().unwrap_or_default();
                let (lo, hi) = bounds(&d, self.mode);
                col = col.push(widget::text::title2(if self.mode == Mode::Shrink {
                    "How large should Linux stay?"
                } else {
                    "How large should the LeandrOS root be?"
                }));
                if hi < lo {
                    col = col.push(widget::text::body("There is not enough room on this disk."));
                } else {
                    col = col
                        .push(widget::text::body(format!("{} GiB   (minimum {lo} GiB, maximum {hi} GiB)", self.slider)))
                        .push(widget::slider(lo as u32..=hi as u32, self.slider as u32, Message::Slider))
                        .push(widget::text_input("GiB", &self.root_text).on_input(Message::RootText));
                    if self.mode == Mode::Shrink {
                        col = col.push(widget::text::caption(format!(
                            "Linux is {} GiB now; its minimum is {} GiB plus a {} GiB margin. About {} GiB is freed.",
                            d.shrink_cur / GIB,
                            d.shrink_min.div_ceil(GIB),
                            SHRINK_MARGIN_GIB,
                            (d.shrink_cur / GIB).saturating_sub(self.slider)
                        )));
                    }
                }
                col = col.push(nav(true, Some(("Next", hi >= lo))));
            }
            Page::TimeZone => {
                col = col.push(self.tz.view());
                col = col.push(self.reason_line());
                col = col.push(nav(true, Some(("Continue", self.blocked().is_none()))));
            }
            Page::Account => {
                col = col.push(self.acct.view(&self.kb.describe()));
                col = col.push(self.reason_line());
                col = col.push(nav(true, Some(("Continue", self.blocked().is_none()))));
            }
            Page::Confirm => {
                let d = self.disk().unwrap_or_default();
                col = col.push(widget::text::title2("Confirm"));
                col = col.push(widget::text::body(format!("{}, {}", d.label(), d.size_human())));
                if self.mode != Mode::Shrink {
                    col = col.push(self.system_card());
                }
                match self.mode {
                    Mode::Erase => {
                        col = col.push(widget::text::title3(format!("ALL DATA ON {} WILL BE ERASED", d.dev)));
                        if !self.note.is_empty() {
                            col = col.push(widget::text::body(self.note.clone())); // what is on it
                        }
                        if self.windows || self.needs_windows() {
                            if let Some(g) = self.gates.iter().find(|g| g.0 == "W2") {
                                col = col.push(widget::text::body(g.3.replace(" (--erase-windows-boot accepts that)", "")));
                            }
                            let mut c = widget::checkbox(self.windows).label("Erase it all the same: a Windows on another disk may not start any more");
                            if self.dry_ok || !self.error.is_empty() {
                                c = c.on_toggle(Message::Windows);
                            }
                            col = col.push(c);
                        } else if !self.error.is_empty() {
                            col = col.push(widget::text::title3(self.error.clone())).push(self.gates_view());
                        } else if !self.dry_ok {
                            col = col.push(widget::text::body("Checking (dry run)..."));
                        } else {
                            col = col.push(self.gates_view());
                        }
                    }
                    Mode::Shrink => {
                        col = col.push(widget::text::body(format!(
                            "This session shrinks {} to {} GiB. Then boot Linux once to check it and come back to install.",
                            d.shrink_part, self.slider
                        )));
                        col = col.push(widget::text::title3("Keep the laptop plugged in and do not close the lid."));
                        col = col.push(widget::text::body(
                            "If the power fails or the laptop restarts during the resize, your Linux system will not start: it will stop at an emergency or maintenance prompt. This is deliberate, so that Linux cannot damage the half-resized disk.",
                        ));
                        col = col.push(widget::text::body(
                            "If that happens: switch the laptop off, keep this USB stick plugged in, open the boot menu and boot the stick again, then choose Recover. Do not run fsck, GParted or other disk tools on the Linux partition before that.",
                        ));
                    }
                    Mode::Free | Mode::Finish | Mode::Reinstall => {
                        if self.mode == Mode::Finish && d.finish != "ready_b" {
                            col = col.push(widget::checkbox(false).label("Linux booted fine after the shrink").on_toggle(Message::Booted));
                        }
                        if self.dry_ok {
                            col = col.push(widget::text::body("Dry run passed. Nothing has been written yet."));
                        } else if self.error.is_empty() {
                            col = col.push(widget::text::body("Checking (dry run)..."));
                        } else {
                            col = col.push(widget::text::title3(self.error.clone()));
                        }
                        col = col.push(self.gates_view());
                        if self.windows || self.needs_windows() {
                            col = col.push(widget::text::body(
                                "Only Windows starts from this disk, so there is no boot menu that LeandrOS can join. Windows stays the default. \
                                 You add LeandrOS to the firmware's boot menu yourself, from Windows; the commands are shown here before and after the installation.",
                            ));
                            let mut c = widget::checkbox(self.windows).label("I will add LeandrOS to the firmware's boot menu myself");
                            if self.dry_ok || !self.error.is_empty() {
                                c = c.on_toggle(Message::Windows);      // not while a dry run is under way
                            }
                            col = col.push(c);
                            if self.windows && self.dry_ok {
                                col = col.push(widget::text::body(self.note.clone()));
                            }
                        }
                        if let Some(p) = self.plan.as_ref().filter(|p| self.mode == Mode::Reinstall && !p.actions.is_empty()) {
                            col = col.push(widget::text::title3("Partitions (the partition table is not changed)"));
                            for a in &p.actions {
                                col = col.push(widget::text::caption(format!("  {a}")));
                            }
                            col = col.push(widget::text::body("Files rewritten on the shared boot partition (ESP):"));
                            for (path, bytes) in &p.esp_files {
                                col = col.push(widget::text::caption(format!("  {path}  ({bytes} bytes)")));
                            }
                        } else if let Some(p) = &self.plan {
                            col = col.push(widget::text::title3("Partition table"));
                            col = col.push(widget::text::body("Before:"));
                            for r in &p.old_gpt {
                                col = col.push(widget::text::caption(format!("  p{}  {} MiB  {}", r.n, r.mib(), r.name)));
                            }
                            col = col.push(widget::text::body("After:"));
                            for r in &p.new_gpt {
                                let new = !p.old_gpt.iter().any(|o| o.n == r.n);
                                col = col.push(widget::text::caption(format!(
                                    "  p{}  {} MiB  {}{}",
                                    r.n,
                                    r.mib(),
                                    r.name,
                                    if new { "   (new)" } else { "" }
                                )));
                            }
                            col = col.push(widget::text::body("Files added to the shared boot partition (ESP):"));
                            for (path, bytes) in &p.esp_files {
                                col = col.push(widget::text::caption(format!("  {path}  ({bytes} bytes)")));
                            }
                        }
                    }
                }
                col = col
                    .push(widget::text::body("Type the disk name to confirm:"))
                    .push(widget::text_input(d.dev.clone(), &self.typed).on_input(Message::Typed));
                if self.mode == Mode::Erase {
                    col = col
                        .push(widget::text::body("This erases the whole disk. Type ERASE to continue:"))
                        .push(widget::text_input("ERASE", &self.typed_erase).on_input(Message::TypedErase));
                }
                col = col
                    .push(widget::checkbox(self.backed_up).label("I have backed up my data").on_toggle(Message::Backup))
                    .push(widget::checkbox(self.ack).label("I understand this cannot be undone").on_toggle(Message::Ack));
                let mut ok = self.ack && self.backed_up && self.typed.trim() == d.dev;
                ok &= match self.mode {
                    Mode::Erase => self.dry_ok && self.typed_erase.trim() == "ERASE",
                    Mode::Free | Mode::Finish | Mode::Reinstall => self.dry_ok,
                    Mode::Shrink => true,
                };
                let label = match self.mode {
                    Mode::Shrink => "Shrink Linux",
                    Mode::Free => "Install",
                    Mode::Reinstall => "Reinstall",
                    Mode::Finish => "Finish installation",
                    Mode::Erase => "Erase and install",
                };
                if let Some(r) = self.confirm_reason().filter(|_| !ok) {
                    col = col.push(widget::text::caption(format!("{label} is disabled: {r}")));
                }
                col = col.push(nav(true, Some((label, ok))));
            }
            Page::Progress => {
                col = col
                    .push(widget::text::title2(if self.mode == Mode::Shrink { "Shrinking Linux" } else { "Installing" }))
                    .push(widget::text::body(format!("Step: {} ({}%)", self.step, self.pct)))
                    .push(widget::progress_bar::determinate_linear(self.pct as f32 / 100.0))
                    .push(self.gates_view());
                for (n, p) in &self.steps {
                    col = col.push(widget::text::caption(format!("  {n}: {}", if *p >= 100 { "done".to_string() } else { format!("{p}%") })));
                }
                col = col.push(widget::text::body(if self.mode == Mode::Erase {
                    "The system is briefly read-only while the root volume is copied. Do not power off."
                } else {
                    "Do not power off."
                }));
                if !self.error.is_empty() {
                    col = col.push(widget::text::title3(format!("Failed: {}", self.error)));
                    if !self.installing {
                        col = col.push(nav(true, None));
                    }
                }
            }
            Page::ShrinkDone => {
                col = col
                    .push(widget::text::title2("Linux has been shrunk"))
                    .push(widget::text::body(
                        "Session 1 is complete. Now restart into Linux and check that it boots and works. \
                         Then boot this installer again and choose \"Install alongside\" to finish.",
                    ))
                    .push(widget::button::destructive("Power off").on_press(Message::PowerOff));
            }
            Page::Done => {
                col = col.push(widget::text::title2("Installation complete"));
                if self.pi() {
                    col = col.push(widget::text::body(PI_DONE));
                } else if self.mode == Mode::Erase {
                    col = col.push(widget::text::body("Shut down, remove the USB stick, then power on."));
                } else if self.windows && matches!(self.mode, Mode::Free | Mode::Finish) {
                    col = col.push(widget::text::body("Write this down or take a picture before you power off:"));
                    col = col.push(widget::text::body(self.note.clone()));
                } else {
                    col = col.push(widget::text::body(
                        "Reboot and choose LeandrOS in the boot menu; Linux stays the default.",
                    ));
                }
                col = col.push(widget::button::destructive("Power off").on_press(Message::PowerOff));
            }
        }
        let page = widget::container(col).max_width(720.0);
        widget::container(widget::scrollable(
            widget::container(page).width(Length::Fill).align_x(cosmic::iced::alignment::Horizontal::Center),
        ))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

impl App {
    fn update_inner(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::Maximize => return self.core.maximize(None, true),
            Message::Password(p) => self.password = p,
            Message::Select(i) => {
                if self.disks.get(i).is_some_and(|d| d.eligible) {
                    self.selected = Some(i);
                    self.windows = false;
                }
            }
            Message::Typed(t) => self.typed = t,
            Message::TypedErase(t) => self.typed_erase = t,
            Message::Backup(a) => self.backed_up = a,
            Message::Ack(a) => self.ack = a,
            Message::SetMode(m) => {
                if m != self.mode {
                    self.windows = false; // it accepts another thing in each mode
                }
                self.mode = m;
            }
            Message::Windows(on) => {
                self.windows = on;
                if let Some(d) = self.disk() {
                    let a = self.install_cmd(&d.dev, true);
                    return self.begin(Op::Dry, a);
                }
            }
            Message::Slider(v) => {
                self.slider = v as u64;
                self.root_text = v.to_string();
            }
            Message::RootText(t) => {
                if let (Ok(v), Some(d)) = (t.trim().parse::<u64>(), self.disk()) {
                    let (lo, hi) = bounds(&d, self.mode);
                    self.slider = v.clamp(lo, hi.max(lo));
                }
                self.root_text = t;
            }
            Message::KbSearch(q) => self.kb.query = q,
            Message::KbPick(c) => {
                self.kb.pick(&c);
                return widget::text_input::focus(self.kb.test_id.clone());
            }
            Message::KbVariant(i) => {
                self.kb.pick_variant(i);
                return widget::text_input::focus(self.kb.test_id.clone());
            }
            Message::KbTest(t) => self.kb.test = t,
            Message::TzSearch(q) => self.tz.query = q,
            Message::TzPick(z) => self.tz.pick(&z),
            Message::Tick => self.tz.refresh(jiff::Timestamp::now()),
            Message::AcName(s) => self.acct.set_full_name(s),
            Message::AcUser(s) => self.acct.set_username(s),
            Message::AcPw(s) => self.acct.password = s,
            Message::AcConfirm(s) => self.acct.confirm = s,
            Message::AcShow => self.acct.show = !self.acct.show,
            Message::AcAuto(a) => self.acct.autologin = a,
            Message::Focus(n) => {
                let id = match n {
                    0 => self.acct.name_id.clone(),
                    1 => self.acct.user_id.clone(),
                    2 => self.acct.pw_id.clone(),
                    _ => self.acct.confirm_id.clone(),
                };
                return widget::text_input::focus(id);
            }
            Message::Change(p) => {
                self.return_confirm = true;
                self.page = p;
            }
            Message::KeyEnter => {
                if !matches!(self.page, Page::Confirm | Page::Progress | Page::Done | Page::ShrinkDone) && self.interrupted.is_none() {
                    return self.update_inner(Message::Next);
                }
            }
            Message::KeyEsc => {
                if !matches!(self.page, Page::Keyboard | Page::Progress | Page::Done | Page::ShrinkDone) {
                    return self.update_inner(Message::Back);
                }
            }
            Message::Back => {
                self.error.clear();
                if self.page == Page::Confirm {
                    setup::remove_hash_file();
                }
                if self.return_confirm && matches!(self.page, Page::Keyboard | Page::TimeZone | Page::Account) {
                    self.return_confirm = false;
                    self.page = Page::Confirm;
                    return Task::none();
                }
                self.page = match self.page {
                    Page::Progress if !self.installing && self.op == Op::Recover => Page::Unlock,
                    Page::Progress if !self.installing => if self.pi() { Page::Disk } else { Page::Mode },
                    Page::Keyboard | Page::Progress | Page::Done | Page::ShrinkDone => self.page,
                    _ => self.prev_page(),
                };
            }
            Message::Next => {
                if let Some(why) = self.blocked() {
                    log(&format!("next blocked on {:?}: {why}", self.page));
                    return Task::none();
                }
                match self.page {
                    Page::Keyboard => return self.forward(),
                    Page::Unlock => return self.check_shrink(),
                    Page::Disk if self.selected.is_some() => {
                        self.mode = match self.disk() {
                            Some(d) if d.finish == "ready_b" => Mode::Finish,
                            Some(d) if d.reinstall => Mode::Reinstall,
                            Some(d) if d.dualboot => Mode::Free,
                            Some(d) if !d.shrink_part.is_empty() => Mode::Shrink,
                            _ => Mode::Erase,
                        };
                        self.page = Page::Mode;
                        if self.pi() {
                            self.mode = Mode::Erase;
                            return self.forward();
                        }
                    }
                    Page::Mode | Page::Size | Page::TimeZone | Page::Account => return self.forward(),
                    Page::Confirm => {
                        let Some(d) = self.disk() else {
                            return Task::none();
                        };
                        self.page = Page::Progress;
                        self.installing = true;
                        log(&format!("start {:?} {}", self.mode, d.dev));
                        if self.mode == Mode::Shrink {
                            let a = backend::shrink_args(&d.shrink_part, self.slider * GIB);
                            return self.begin(Op::Shrink, a);
                        }
                        if let Err(e) = self.prepare_hash() {
                            self.installing = false;
                            self.error = format!("Could not prepare the password: {e}");
                            return Task::none();
                        }
                        let a = self.install_cmd(&d.dev, false);
                        return self.begin(Op::Install, a);
                    }
                    _ => {}
                }
            }
            Message::Aux(kind, ev) => match (kind, ev) {
                (Aux::Inspect, Event::Existing { user, full_name, timezone, keymap }) => {
                    log(&format!("inspect existing user={user} tz={timezone} keymap={keymap}"));
                    if !user.is_empty() {
                        let ex = Existing { user, full_name, timezone, keymap };
                        if self.page == Page::TimeZone && !self.tz.picked {
                            self.tz.guess(Some(&ex.timezone), live_timezone(), &self.kb.sel.layout.clone());
                        }
                        self.acct.existing = Some(ex);
                    }
                }
                (Aux::Inspect, Event::Exit(code, _)) => {
                    log(&format!("inspect exit {code:?}"));
                    self.inspecting = false;
                }
                (Aux::Live, Event::Exit(code, err)) => log(&format!("live-apply exit {code:?} {}", err.trim())),
                _ => {}
            },
            Message::Backend(ev) => match ev {
                Event::Disk(d) => self.disks.push(d),
                Event::Existing { .. } | Event::Setup { .. } => {
                    if let Event::Setup { user, timezone, keymap, console_keymap } = &ev {
                        log(&format!("setup user={user} tz={timezone} keymap={keymap} console={console_keymap}"));
                    }
                }
                Event::Gate { id, name, status, msg } => {
                    log(&format!("gate {id} {status}"));
                    self.gates.push((id, name, status, msg));
                }
                Event::Plan(p) => self.plan = Some(p),
                Event::Info(m) => self.note = m,
                Event::ShrinkStatus { state, phase } => {
                    log(&format!("shrink-status {state} {phase}"));
                    self.interrupted = (state == "interrupted").then_some(phase);
                }
                Event::Step { name, pct } => {
                    log(&format!("step {name} {pct}"));
                    match self.steps.iter_mut().find(|(n, _)| *n == name) {
                        Some(e) => e.1 = pct,
                        None => self.steps.push((name.clone(), pct)),
                    }
                    self.step = name;
                    self.pct = pct;
                }
                Event::Done { root_partuuid, dry_run, .. } => {
                    log(&format!("done {root_partuuid} dry={dry_run}"));
                    if dry_run {
                        // The plan of an erased disk has no partition list to show.
                        self.dry_ok = (self.plan.is_some() || self.mode == Mode::Erase) && !self.gates.iter().any(|g| g.2 == "fail");
                    } else {
                        self.finished = true;
                    }
                }
                Event::Error(m) => self.error = m,
                Event::Exit(code, stderr) => match self.op {
                    Op::Install | Op::Shrink => {
                        self.installing = false;
                        setup::remove_hash_file();
                        if self.finished {
                            self.page = if self.op == Op::Shrink { Page::ShrinkDone } else { Page::Done };
                        } else if self.error.is_empty() {
                            self.error = format!("Installer exited ({code:?}) {}", stderr.trim());
                        }
                    }
                    Op::Dry => {
                        if !self.dry_ok && self.error.is_empty() {
                            self.error = if self.gates.iter().any(|g| g.2 == "fail") {
                                "A safety check failed; nothing was written.".into()
                            } else {
                                format!("Dry run failed ({code:?}) {}", stderr.trim())
                            };
                        }
                    }
                    Op::ShrinkStatus => {
                        if code == Some(0) && self.mode == Mode::Finish {
                            if let Some(i) = self.selected {
                                self.disks[i].finish = "ready_b".into();
                            }
                            if let Some(d) = self.disk() {
                                let a = self.install_cmd(&d.dev, true);
                                return self.begin(Op::Dry, a);
                            }
                        } else if backend::wrong_password(&stderr) {
                            self.loading = false;
                            self.error = "Incorrect password.".into();
                        } else if self.interrupted.is_some() {
                            self.loading = false;
                        } else {
                            return self.load_disks();
                        }
                    }
                    Op::Recover => {
                        self.installing = false;
                        if self.finished {
                            self.interrupted = None;
                            self.error.clear();
                            self.page = Page::Unlock;
                        } else if self.error.is_empty() {
                            self.error = format!("Recovery exited ({code:?}) {}", stderr.trim());
                        }
                    }
                    Op::List => {
                        self.loading = false;
                        if backend::wrong_password(&stderr) {
                            self.error = "Incorrect password.".into();
                        } else if code != Some(0) && self.error.is_empty() {
                            self.error = format!("Could not list disks ({code:?}) {}", stderr.trim());
                        } else if self.error.is_empty() {
                            self.page = Page::Disk;
                            // Test knob (test/guiwalk.py): preselect a disk so a keyboard-only walk can continue.
                            if let Ok(dev) = std::env::var("LEANDROS_INSTALLER_AUTOSELECT") {
                                self.selected = self.disks.iter().position(|d| d.dev == dev && d.eligible);
                            }
                            return self.apply_console();
                        }
                    }
                },
            },
            Message::Recover => {
                self.mode = Mode::Shrink;
                self.page = Page::Progress;
                self.installing = true;
                return self.begin(Op::Recover, backend::recover_args());
            }
            Message::Booted(true) => {
                if self.mode == Mode::Finish {
                    return self.begin(Op::ShrinkStatus, backend::mark_verified_args());
                }
            }
            Message::Booted(false) => {}
            Message::PowerOff => {
                let _ = std::process::Command::new("poweroff").spawn();
            }
        }
        Task::none()
    }
}


impl App {
    fn reason_line(&self) -> Element<'_, Message> {
        match self.blocked() {
            Some(r) => widget::text::caption(format!("Continue is disabled: {r}")).into(),
            None => widget::space::vertical().height(Length::Fixed(0.0)).into(),
        }
    }

    /// "Your system" summary of the Confirm page, one Change button per row.
    fn system_card(&self) -> Element<'_, Message> {
        let sp = theme::spacing();
        let a = &self.acct;
        let user = a.effective_user();
        let who = match &a.existing {
            Some(e) if !e.full_name.is_empty() => format!("{user} ({}) \u{b7} kept", e.full_name),
            Some(_) => format!("{user} \u{b7} kept"),
            None if a.full_name.trim().is_empty() => format!("{user} \u{b7} administrator"),
            None => format!("{user} ({}) \u{b7} administrator", a.full_name.trim()),
        };
        let who = if a.autologin { format!("{who} \u{b7} logs in automatically") } else { who };
        let tz = match self.tz.row(&self.tz.selected) {
            Some(r) => format!("{} ({})", r.zone, r.offset_text()),
            None => self.tz.selected.clone(),
        };
        let kb = match self.kb.sel.console() {
            Some(c) => format!("{} \u{b7} console {c}", self.kb.describe()),
            None => format!("{} \u{b7} console US", self.kb.describe()),
        };
        let row = |label: &'static str, value: String, p: Page| {
            widget::Row::new()
                .spacing(sp.space_s)
                .align_y(Alignment::Center)
                .push(widget::text::caption(label).width(Length::Fixed(90.0)))
                .push(widget::text::body(value).width(Length::Fill))
                .push(widget::button::standard("Change").on_press(Message::Change(p)))
        };
        let c = widget::Column::new()
            .spacing(sp.space_xs)
            .padding(sp.space_s)
            .push(widget::text::title3("Your system"))
            .push(row("Account", who, Page::Account))
            .push(row("Time zone", tz, Page::TimeZone))
            .push(row("Keyboard", kb, Page::Keyboard));
        widget::container(c).class(theme::Container::Card).width(Length::Fill).into()
    }
}

/// The zone of the live session. The self-test asks for the choice of a session without one: the answer must not depend on
/// the clock of the machine it runs on.
fn live_timezone() -> Option<String> {
    if TEST_QUEUE.lock().unwrap().is_some() { None } else { setup::live_timezone() }
}

fn self_test_list() -> i32 {
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    backend::run(backend::list_args(), std::env::var("LEANDROS_INSTALL_PASSWORD").ok(), tx);
    futures::executor::block_on(async {
        println!("DEV\tSIZE\tELIGIBLE\tMODEL\tREASON");
        while let Some(ev) = rx.next().await {
            match ev {
                Event::Disk(d) => println!("{}\t{}\t{}\t{}\t{}", d.dev, d.size_human(), d.eligible, d.model, d.reason),
                Event::Exit(code, err) => {
                    if !err.trim().is_empty() {
                        eprintln!("{}", err.trim());
                    }
                    println!("exit {:?}", code);
                    return if code == Some(0) { 0 } else { 1 };
                }
                _ => {}
            }
        }
        1
    })
}

/// Run one backend command headless through the same event handling as the GUI.
/// Returns (done, dry_done, gate_failed, exit code).
fn drain(args: Vec<String>, label: &str) -> (bool, bool, bool, Option<i32>) {
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    backend::run(args, std::env::var("LEANDROS_INSTALL_PASSWORD").ok(), tx);
    futures::executor::block_on(async {
        let (mut done, mut dry, mut gfail, mut last) = (false, false, false, String::new());
        let mut plan = false;
        while let Some(ev) = rx.next().await {
            match ev {
                Event::Gate { id, name, status, msg } => {
                    gfail |= status == "fail";
                    println!("gate {id} {name} {status} {msg}");
                }
                Event::Plan(p) => {
                    plan = true;
                    println!("plan old={} new={} esp_files={}", p.old_gpt.len(), p.new_gpt.len(), p.esp_files.len());
                    for r in &p.new_gpt {
                        println!("  new p{} {} MiB {}", r.n, r.mib(), r.name);
                    }
                    for (f, b) in &p.esp_files {
                        println!("  esp {f} {b}");
                    }
                }
                Event::Step { name, pct } => {
                    if name != last {
                        println!("step {name} -> page Progress ({label})");
                        last = name;
                    }
                    if pct == 100 {
                        println!("  {last} 100");
                    }
                }
                Event::Done { root_partuuid, disk_guid, dry_run } => {
                    if dry_run {
                        dry = plan;
                        println!("dry-run done");
                    } else {
                        done = true;
                        println!("done root_partuuid={root_partuuid} disk_guid={disk_guid}");
                    }
                }
                Event::Error(m) => println!("error {m}"),
                Event::ShrinkStatus { state, phase } => println!("shrink-status {state} {phase}"),
                Event::Exit(code, err) => {
                    if !err.trim().is_empty() {
                        eprintln!("{}", err.trim());
                    }
                    return (done, dry, gfail, code);
                }
                _ => {}
            }
        }
        (done, dry, gfail, None)
    })
}

fn self_test_dualboot(dev: &str) -> i32 {
    println!("page Confirm: dry run");
    let (_, dry, gfail, _) = drain(backend::install_args(dev, Mode::Free, None, true), "dry");
    if gfail || !dry {
        println!("dry run -> page Confirm (blocked: gate failed or no plan)");
        return 1;
    }
    println!("dry run ok -> Install enabled");
    let (done, _, gfail, code) = drain(backend::install_args(dev, Mode::Free, None, false), "install");
    println!("exit {:?} -> page {}", code, if done { "Done" } else { "Error" });
    if done && !gfail && code == Some(0) { 0 } else { 1 }
}

fn self_test_reinstall(dev: &str) -> i32 {
    println!("page Mode: Reinstall LeandrOS (keep home); dry run");
    let (_, dry, gfail, _) = drain(backend::install_args(dev, Mode::Reinstall, None, true), "dry");
    if gfail || !dry {
        println!("dry run -> page Confirm (blocked: gate failed or no plan)");
        return 1;
    }
    println!("dry run ok -> Reinstall enabled");
    let (done, _, gfail, code) = drain(backend::install_args(dev, Mode::Reinstall, None, false), "install");
    println!("exit {:?} -> page {}", code, if done { "Done" } else { "Error" });
    if done && !gfail && code == Some(0) { 0 } else { 1 }
}

fn self_test_after_shrink(dev: &str) -> i32 {
    let (_, _, _, sc) = drain(backend::shrink_status_args(), "status");
    println!("shrink-status exit {:?}", sc);
    println!("page Mode: Finish installation (Linux was shrunk); dry run");
    let (_, dry, gfail, _) = drain(backend::install_args(dev, Mode::Finish, None, true), "dry");
    if gfail || !dry {
        println!("dry run -> page Confirm (blocked: gate failed or no plan)");
        return 1;
    }
    println!("dry run ok -> Finish enabled");
    let (done, _, gfail, code) = drain(backend::install_args(dev, Mode::Finish, None, false), "install");
    println!("exit {:?} -> page {}", code, if done { "Done" } else { "Error" });
    if done && !gfail && code == Some(0) { 0 } else { 1 }
}

fn parse_size(s: &str) -> u64 {
    let (n, mul) = match s.chars().last() {
        Some('G') | Some('g') => (&s[..s.len() - 1], GIB),
        Some('M') | Some('m') => (&s[..s.len() - 1], 1 << 20),
        _ => (s, 1),
    };
    n.parse::<u64>().unwrap_or(0) * mul
}

fn self_test_shrink(dev: &str, size: &str) -> i32 {
    let to = parse_size(size);
    if to == 0 {
        println!("bad size {size}");
        return 2;
    }
    // Find the shrinkable partition the list reports for this disk; else dev is the partition.
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    backend::run(backend::list_args(), std::env::var("LEANDROS_INSTALL_PASSWORD").ok(), tx);
    let part = futures::executor::block_on(async {
        let mut part = dev.to_string();
        while let Some(ev) = rx.next().await {
            match ev {
                Event::Disk(d) if d.dev == dev && !d.shrink_part.is_empty() => part = d.shrink_part,
                Event::Exit(..) => break,
                _ => {}
            }
        }
        part
    });
    println!("page Confirm -> shrink {part} to {to} bytes");
    let (done, _, gfail, code) = drain(backend::shrink_args(&part, to), "shrink");
    println!("exit {:?} -> page {}", code, if done { "ShrinkDone" } else { "Error" });
    let (_, _, _, sc) = drain(backend::shrink_status_args(), "status");
    println!("shrink-status exit {:?}", sc);
    if done && !gfail && code == Some(0) { 0 } else { 1 }
}

/// Startup flow of the GUI: shrink-status; if interrupted show the Recover banner and
/// run the recovery (as the Recover button does); the status must then be clear.
fn self_test_recover() -> i32 {
    let st = |label: &str| -> Option<String> {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        backend::run(backend::shrink_status_args(), std::env::var("LEANDROS_INSTALL_PASSWORD").ok(), tx);
        let r = futures::executor::block_on(async {
            let mut r = None;
            while let Some(ev) = rx.next().await {
                match ev {
                    Event::ShrinkStatus { state, phase } => {
                        println!("shrink-status {state} {phase} ({label})");
                        r = Some(if state == "interrupted" { phase } else { String::new() });
                    }
                    Event::Exit(..) => break,
                    _ => {}
                }
            }
            r
        });
        r
    };
    match st("startup") {
        Some(p) if !p.is_empty() => println!("page Welcome: banner interrupted phase={p}; Install/Shrink hidden; Recover enabled"),
        _ => {
            println!("no interrupted shrink");
            return 1;
        }
    }
    let (done, _, _, code) = drain(backend::recover_args(), "recover");
    println!("exit {:?} -> page {}", code, if done { "Welcome (recovered)" } else { "Error" });
    if !done || code != Some(0) {
        return 1;
    }
    match st("after") {
        Some(p) if p.is_empty() => {
            println!("banner cleared; Install/Shrink modes available");
            0
        }
        _ => 1,
    }
}

/// Drain queued backend streams into `update` (self-test mode only).
fn pump(app: &mut App) {
    loop {
        let item = TEST_QUEUE.lock().unwrap().as_mut().and_then(|q| (!q.is_empty()).then(|| q.remove(0)));
        let Some((aux, mut rx)) = item else { break };
        futures::executor::block_on(async {
            while let Some(ev) = rx.next().await {
                let m = match aux {
                    Some(a) => Message::Aux(a, ev),
                    None => Message::Backend(ev),
                };
                let _ = app.update_inner(m);
            }
        });
    }
}

fn send(app: &mut App, m: Message) {
    let _ = app.update_inner(m);
    pump(app);
}

/// The backend of the self-test: it answers like leandros-install and writes to no disk.
const FAKE_BACKEND: &str = include_str!("../test/fake-backend.sh");

/// The wizard pages of the account/time zone/keyboard work, driven through the real `update`
/// against the fake backend; the exact backend argv is read back from FAKE_ARGV_LOG.
fn self_test_setup() -> i32 {
    let tmp = std::env::temp_dir().join(format!("leandros-installer-selftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let argv_log = tmp.join("argv.log");
    // Single-threaded here: no other thread reads the environment yet.
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", &tmp);
        std::env::set_var("XDG_CONFIG_HOME", tmp.join("config"));
        std::env::set_var("FAKE_ARGV_LOG", &argv_log);
        std::env::set_var("FAKE_DELAY", "0");
        std::env::set_var("LEANDROS_INSTALL_NOSUDO", "1");
        std::env::set_var("FAKE_REINSTALL", "1");
        if std::env::var_os("LEANDROS_INSTALL_BIN").is_none() {
            use std::os::unix::fs::PermissionsExt;
            let fake = tmp.join("fake-backend.sh");
            std::fs::write(&fake, FAKE_BACKEND).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::env::set_var("LEANDROS_INSTALL_BIN", &fake);
        }
    }
    *TEST_QUEUE.lock().unwrap() = Some(vec![]);
    let (mut pass, mut total) = (0, 0);
    macro_rules! check {
        ($c:expr, $($m:tt)*) => {{
            total += 1;
            if $c { pass += 1; println!("ok   {}", format!($($m)*)); } else { println!("FAIL {}", format!($($m)*)); }
        }};
    }
    let argv = || -> Vec<String> {
        let t = std::fs::read_to_string(&argv_log).unwrap_or_default();
        let _ = std::fs::write(&argv_log, "");
        t.lines().map(str::to_string).collect()
    };
    let hash_path = tmp.join("leandros-installer").join("pw.hash");
    let kbdev = |d: &str| d.to_string();
    let _ = kbdev;

    println!("== flow");
    let names = |m: Mode| flow(m).iter().map(|p| format!("{p:?}")).collect::<Vec<_>>().join(">");
    check!(names(Mode::Free) == "Keyboard>Unlock>Disk>Mode>Size>TimeZone>Account>Confirm", "free flow {}", names(Mode::Free));
    check!(names(Mode::Shrink) == "Keyboard>Unlock>Disk>Mode>Size>Confirm", "shrink skips Time zone and Account: {}", names(Mode::Shrink));
    check!(names(Mode::Erase) == "Keyboard>Unlock>Disk>Mode>TimeZone>Account>Confirm", "erase flow {}", names(Mode::Erase));
    check!(names(Mode::Reinstall) == names(Mode::Finish), "reinstall and finish flow {}", names(Mode::Reinstall));

    println!("== Keyboard");
    let mut app = App::new(Core::default());
    check!(app.page == Page::Keyboard, "starts on Keyboard (page {:?})", app.page);
    check!(!app.kb.matches().is_empty(), "common layouts listed ({})", app.kb.matches().len());
    send(&mut app, Message::KbSearch("german".into()));
    check!(app.kb.matches().iter().any(|c| c == "de"), "search 'german' finds de: {:?}", app.kb.matches());
    send(&mut app, Message::KbPick("de".into()));
    let vi = app.kb.variant_codes.iter().position(|c| c == "nodeadkeys");
    check!(vi.is_some(), "German has the variant nodeadkeys");
    send(&mut app, Message::KbVariant(vi.unwrap_or(0)));
    send(&mut app, Message::KbTest("hallo".into()));
    check!(app.kb.sel.spec() == "de:nodeadkeys", "layout spec {}", app.kb.sel.spec());
    check!(app.kb.console_line() == "Text console: de-latin1-nodeadkeys", "{}", app.kb.console_line());
    let cfg = std::fs::read_to_string(setup::xkb_config_path()).unwrap_or_default();
    check!(cfg.contains("layout: \"de\"") && cfg.contains("variant: \"nodeadkeys\""), "live xkb_config written");
    send(&mut app, Message::Next);
    check!(app.page == Page::Unlock, "Keyboard -> Unlock (page {:?})", app.page);

    println!("== Unlock and Disk");
    send(&mut app, Message::Password("leandro".into()));
    send(&mut app, Message::Next);
    check!(app.page == Page::Disk && !app.disks.is_empty(), "Unlock -> Disk with {} disks", app.disks.len());
    let lines = argv();
    check!(lines.iter().any(|l| l == "live-apply|--console-keymap|de-latin1-nodeadkeys|--json"), "console keymap applied to the live system: {lines:?}");
    let di = app.disks.iter().position(|d| d.dev == "/dev/nvme0n1").unwrap_or(0);
    send(&mut app, Message::Select(di));
    send(&mut app, Message::Next);
    check!(app.page == Page::Mode && app.mode == Mode::Free, "Disk -> Mode ({:?})", app.mode);
    send(&mut app, Message::Next);
    check!(app.page == Page::Size, "Mode -> Size (page {:?})", app.page);
    send(&mut app, Message::Next);
    check!(app.page == Page::TimeZone, "Size -> Time zone (page {:?})", app.page);

    println!("== Time zone");
    check!(!app.tz.rows.is_empty(), "{} zones listed", app.tz.rows.len());
    if !app.tz.rows.is_empty() {
        check!(app.tz.suggested.iter().any(|z| z == "Europe/Berlin") && app.tz.selected == "Europe/Berlin", "German keyboard suggests Europe/Berlin (selected {}, suggested {:?})", app.tz.selected, app.tz.suggested);
        let dup = usize::from(app.tz.suggested.contains(&app.tz.selected));
        check!(!app.tz.suggested_rest().contains(&app.tz.selected.as_str()) && app.tz.suggested_rest().len() + dup == app.tz.suggested.len(), "suggestions omit the current selection ({:?})", app.tz.suggested_rest());
        app.tz.selected = "UTC".into();
        check!(app.tz.suggested_rest().len() == app.tz.suggested.len(), "a suggestion is listed again once it is not the selection");
        app.tz.selected = app.tz.suggested.first().cloned().unwrap_or_default();
        check!(app.tz.suggested.is_empty() || app.tz.suggested_rest().len() + 1 == app.tz.suggested.len(), "the selected suggestion is not repeated");
        let has = |app: &App, q: &str, z: &str| app.tz.search(q).iter().any(|r| r.zone == z);
        check!(has(&app, "germany", "Europe/Berlin"), "search by country");
        check!(has(&app, "tokyo", "Asia/Tokyo"), "search by city");
        check!(has(&app, "+5:30", "Asia/Kolkata") && has(&app, "UTC+05:30", "Asia/Kolkata"), "search by offset");
        check!(has(&app, "JP", "Asia/Tokyo"), "search by ISO code");
        check!(has(&app, "Asia/Kolkata", "Asia/Kolkata"), "search by zone id");
        let ab = app.tz.row("America/New_York").map(|r| r.abbr.clone()).unwrap_or_default();
        check!(!ab.is_empty() && has(&app, &ab, "America/New_York"), "search by abbreviation {ab}");
        check!(app.tz.row("Europe/Berlin").is_some_and(|r| r.hhmm.len() == 5), "rows carry a clock");
    }
    send(&mut app, Message::TzPick("Europe/Berlin".into()));
    send(&mut app, Message::Next);
    check!(app.page == Page::Account, "Time zone -> Account (page {:?})", app.page);
    let lines = argv();
    check!(lines.iter().any(|l| l == "live-apply|--timezone|Europe/Berlin|--json"), "time zone applied to the live session");

    println!("== Account");
    send(&mut app, Message::Next);
    check!(app.page == Page::Account && app.blocked().is_some(), "Next blocked while the password is empty: {:?}", app.blocked());
    check!(app.acct.username == "leandro", "default username {}", app.acct.username);
    send(&mut app, Message::AcName("Jos\u{e9} \u{c1}lvarez".into()));
    check!(app.acct.username == "jose", "username derived from the full name: {}", app.acct.username);
    send(&mut app, Message::AcUser("bad name".into()));
    check!(app.acct.username_err().is_some_and(|e| e.contains("Use only")), "invalid name message: {:?}", app.acct.username_err());
    send(&mut app, Message::AcUser("root".into()));
    check!(app.acct.username_err().is_some(), "root refused: {:?}", app.acct.username_err());
    send(&mut app, Message::AcUser("alice".into()));
    send(&mut app, Message::AcName("Alice Test".into()));
    check!(app.acct.username == "alice", "edited username is not re-derived");
    send(&mut app, Message::AcPw("correct horse".into()));
    send(&mut app, Message::AcConfirm("different".into()));
    check!(app.blocked().as_deref() == Some("Passwords do not match"), "mismatch blocks: {:?}", app.blocked());
    send(&mut app, Message::Next);
    check!(app.page == Page::Account, "Next ignored on mismatch");
    send(&mut app, Message::AcConfirm("correct horse".into()));
    check!(app.blocked().is_none(), "valid account unblocks Next");
    send(&mut app, Message::Next);
    check!(app.page == Page::Confirm, "Account -> Confirm (page {:?})", app.page);
    check!(app.dry_ok, "dry run with the setup passed (gates {}, error {:?})", app.gates.len(), app.error);
    use std::os::unix::fs::PermissionsExt;
    let hm = std::fs::metadata(&hash_path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
    let hc = std::fs::read_to_string(&hash_path).unwrap_or_default();
    check!(hm == 0o600 && hc.starts_with("$6$rounds=65536$") && !hc.contains("correct horse"), "password hash file 0{hm:o} {}", &hc[..hc.len().min(16)]);
    let dry = argv();
    let want_setup = format!(
        "--user|alice|--full-name|Alice Test|--password-hash-file|{}|--timezone|Europe/Berlin|--keymap|de:nodeadkeys|--lock-root",
        hash_path.display()
    );
    let want_dry = format!("install|--target|/dev/nvme0n1|--mode|dualboot|--use-free|--root-gib|16|{want_setup}|--yes|--json|--dry-run");
    check!(dry.iter().any(|l| *l == want_dry), "dry-run argv exact: {dry:?}");

    println!("== Confirm");
    send(&mut app, Message::Change(Page::TimeZone));
    send(&mut app, Message::TzPick("Europe/Paris".into()));
    send(&mut app, Message::Next);
    check!(app.page == Page::Confirm && app.dry_ok, "Change Time zone returns to Confirm (page {:?})", app.page);
    send(&mut app, Message::Change(Page::Account));
    send(&mut app, Message::Back);
    check!(app.page == Page::Confirm, "Back from a Change page returns to Confirm");
    let _ = argv();
    send(&mut app, Message::Change(Page::TimeZone));
    send(&mut app, Message::TzPick("Europe/Berlin".into()));
    send(&mut app, Message::Next);
    let _ = argv();
    check!(app.confirm_reason().is_some(), "Install disabled until confirmed: {:?}", app.confirm_reason());
    send(&mut app, Message::Typed("/dev/nvme0n1".into()));
    send(&mut app, Message::Backup(true));
    send(&mut app, Message::Ack(true));
    check!(app.confirm_reason().is_none(), "Install enabled once confirmed");
    send(&mut app, Message::Next);
    check!(app.page == Page::Done, "install reaches Done (page {:?}, error {:?})", app.page, app.error);
    let inst = argv();
    let want_inst = format!("install|--target|/dev/nvme0n1|--mode|dualboot|--use-free|--root-gib|16|{want_setup}|--yes|--json");
    check!(inst.iter().any(|l| *l == want_inst), "install argv exact: {inst:?}");
    check!(inst.iter().all(|l| !l.contains("correct horse")), "no plaintext password in any argv");
    check!(inst.iter().any(|l| l == "HASHFILE mode=600 crypt6=1"), "backend saw a 0600 crypt hash file");
    check!(app.steps.iter().any(|(n, p)| n == "personalize" && *p == 100), "personalize step reported");
    check!(!hash_path.exists(), "hash file deleted after the run");

    println!("== Only Windows on the disk");
    unsafe { std::env::set_var("FAKE_WINDOWS", "1") }; // single-threaded, as above
    // The install above deleted the password hash; the way over the Account page writes it again.
    send(&mut app, Message::Change(Page::Account));
    send(&mut app, Message::Next);
    let _ = argv();
    send(&mut app, Message::Windows(false));
    check!(!app.dry_ok && app.needs_windows(), "refused, and the choice is offered (gates {:?})", app.gates.iter().filter(|g| g.2 == "fail").collect::<Vec<_>>());
    check!(app.confirm_reason().is_some(), "Install disabled: {:?}", app.confirm_reason());
    check!(argv().iter().all(|l| !l.contains("--windows")), "--windows is not passed unasked");
    send(&mut app, Message::Windows(true));
    check!(app.dry_ok && app.note.contains("bcdedit"), "accepted: dry run passes and says how ({:?})", app.note);
    check!(argv().iter().any(|l| l.ends_with("--yes|--json|--dry-run|--windows")), "--windows in the dry run");
    let same = app.selected.unwrap_or(0);
    send(&mut app, Message::Select(same));
    check!(!app.windows, "another disk asks again");
    println!("== Erase a disk that starts a Windows elsewhere");
    send(&mut app, Message::SetMode(Mode::Erase));
    send(&mut app, Message::Change(Page::Account));
    send(&mut app, Message::Next);
    let _ = argv();
    send(&mut app, Message::Windows(false));
    check!(!app.dry_ok && app.needs_windows(), "refused, and the choice is offered (gates {:?})", app.gates);
    check!(app.confirm_reason().is_some(), "Erase disabled: {:?}", app.confirm_reason());
    check!(argv().iter().all(|l| !l.contains("--erase-windows-boot")), "--erase-windows-boot is not passed unasked");
    send(&mut app, Message::Windows(true));
    check!(app.dry_ok, "accepted: dry run passes ({:?})", app.error);
    check!(argv().iter().any(|l| l.ends_with("--yes|--json|--dry-run|--erase-windows-boot")), "--erase-windows-boot in the dry run");
    send(&mut app, Message::SetMode(Mode::Free));
    check!(!app.windows, "another mode asks again");
    unsafe { std::env::remove_var("FAKE_WINDOWS") };

    println!("== Shrink session A");
    let mut sh = App::new(Core::default());
    sh.password = "leandro".into();
    send(&mut sh, Message::Next);
    send(&mut sh, Message::Next);
    let si = sh.disks.iter().position(|d| !d.shrink_part.is_empty()).unwrap_or(0);
    send(&mut sh, Message::Select(si));
    send(&mut sh, Message::Next);
    check!(sh.page == Page::Mode && sh.mode == Mode::Shrink, "shrink disk -> Mode Shrink");
    send(&mut sh, Message::Next);
    send(&mut sh, Message::Next);
    check!(sh.page == Page::Confirm && sh.setup_args() == setup::SetupArgs::default(), "Size -> Confirm skips Time zone and Account (page {:?})", sh.page);
    send(&mut sh, Message::Back);
    check!(sh.page == Page::Size, "Back from Confirm -> Size");

    println!("== Reinstall prefill");
    let _ = argv();
    let mut re = App::new(Core::default());
    send(&mut re, Message::Next);
    re.password = "leandro".into();
    send(&mut re, Message::Next);
    let ri = re.disks.iter().position(|d| d.reinstall).unwrap_or(0);
    send(&mut re, Message::Select(ri));
    send(&mut re, Message::Next);
    check!(re.mode == Mode::Reinstall, "reinstall disk -> Mode Reinstall");
    send(&mut re, Message::Next);
    check!(re.page == Page::TimeZone && re.acct.existing.as_ref().is_some_and(|e| e.user == "bob"), "inspect prefilled the account: {:?}", re.acct.existing);
    if !re.tz.rows.is_empty() {
        check!(re.tz.selected == "Europe/Berlin", "time zone prefilled from the old install: {}", re.tz.selected);
    }
    send(&mut re, Message::Next);
    check!(re.page == Page::Account && re.blocked().is_none(), "kept account needs no password (reason {:?})", re.blocked());
    send(&mut re, Message::Next);
    check!(re.page == Page::Confirm && re.dry_ok, "Account -> Confirm, dry run ok");
    let l = argv();
    let ks = re.kb.sel.spec();
    let want = format!("install|--target|/dev/nvme2n1|--mode|dualboot|--reinstall|--timezone|{}|--keymap|{ks}|--yes|--json|--dry-run", re.tz.selected);
    check!(l.iter().any(|x| *x == want), "reinstall argv keeps the account (no --user): {l:?}");
    send(&mut re, Message::Change(Page::Account));
    send(&mut re, Message::AcPw("newpass1".into()));
    send(&mut re, Message::AcConfirm("newpass1".into()));
    send(&mut re, Message::Next);
    let l = argv();
    check!(l.iter().any(|x| x.contains("--user|bob|--password-hash-file|") && x.contains("--lock-root") && !x.contains("newpass1")), "new password for the kept account: {l:?}");
    setup::remove_hash_file();
    // The password hash is written only into a directory that is private to this user.
    let rt = tmp.join("leandros-installer");
    let mode = |m: u32| { let _ = std::fs::set_permissions(&rt, std::os::unix::fs::PermissionsExt::from_mode(m)); };
    mode(0o755);
    check!(setup::write_hash_file("x").is_err() && !hash_path.exists(), "no hash in a directory open to others");
    mode(0o700);
    check!(setup::write_hash_file("x").is_ok(), "hash written to the private directory");
    setup::remove_hash_file();

    println!("== Raspberry Pi");
    unsafe { std::env::set_var("FAKE_BOARD", "rpi5") }; // single-threaded, as above
    let mut pi = App::new(Core::default());
    send(&mut pi, Message::Next);
    pi.password = "leandro".into();
    send(&mut pi, Message::Next);
    check!(pi.page == Page::Disk && pi.disks.iter().all(|d| d.is_pi()), "disks of the board listed ({})", pi.disks.len());
    let at = |a: &App, dev: &str| a.disks.iter().position(|d| d.dev == dev).unwrap_or(99);
    let (stick, card) = (at(&pi, "/dev/sda"), at(&pi, "/dev/mmcblk0"));
    send(&mut pi, Message::Select(stick));
    check!(pi.selected.is_none() && pi.blocked().is_some(), "the stick it runs from cannot be chosen");
    send(&mut pi, Message::Select(card));
    check!(pi.disk().is_some_and(|d| d.label().starts_with("SD card")), "the card is named: {:?}", pi.disk().map(|d| d.label()));
    send(&mut pi, Message::Next);
    check!(pi.page == Page::TimeZone && pi.mode == Mode::Erase, "Disk -> Time zone, no Mode page (page {:?}, {:?})", pi.page, pi.mode);
    send(&mut pi, Message::Back);
    check!(pi.page == Page::Disk, "Back from Time zone -> Disk (page {:?})", pi.page);
    send(&mut pi, Message::Next);
    send(&mut pi, Message::TzPick("Europe/Berlin".into()));
    send(&mut pi, Message::Next);
    send(&mut pi, Message::AcUser("alice".into()));
    send(&mut pi, Message::AcPw("correct horse".into()));
    send(&mut pi, Message::AcConfirm("correct horse".into()));
    let _ = argv();
    send(&mut pi, Message::Next);
    check!(pi.page == Page::Confirm && pi.dry_ok && !pi.needs_windows(), "Account -> Confirm, dry run ok (page {:?}, error {:?})", pi.page, pi.error);
    let l = argv();
    check!(l.iter().any(|x| x.starts_with("install|--target|/dev/mmcblk0|--user|alice|") && x.ends_with("|--yes|--json|--dry-run")), "dry-run argv: {l:?}");
    send(&mut pi, Message::Typed("/dev/mmcblk0".into()));
    send(&mut pi, Message::Backup(true));
    send(&mut pi, Message::Ack(true));
    check!(pi.confirm_reason().is_some(), "Erase disabled without ERASE: {:?}", pi.confirm_reason());
    send(&mut pi, Message::TypedErase("ERASE".into()));
    check!(pi.confirm_reason().is_none(), "Erase enabled once confirmed");
    unsafe { std::env::set_var("FAKE_FAIL", "1") };
    send(&mut pi, Message::Next);
    check!(pi.page == Page::Progress && !pi.error.is_empty(), "a failure stays on Progress ({:?})", pi.error);
    unsafe { std::env::remove_var("FAKE_FAIL") };
    send(&mut pi, Message::Back);
    check!(pi.page == Page::Disk, "Back from a failure -> Disk (page {:?})", pi.page);
    for _ in 0..3 {
        send(&mut pi, Message::Next);
    }
    check!(pi.page == Page::Confirm && pi.confirm_reason().is_some(), "the confirmations are asked for again");
    send(&mut pi, Message::Typed("/dev/mmcblk0".into()));
    send(&mut pi, Message::TypedErase("ERASE".into()));
    send(&mut pi, Message::Backup(true));
    send(&mut pi, Message::Ack(true));
    send(&mut pi, Message::Next);
    check!(pi.page == Page::Done && pi.pi(), "install reaches Done (page {:?}, error {:?})", pi.page, pi.error);
    unsafe { std::env::remove_var("FAKE_BOARD") };

    println!("self-test-setup: {pass}/{total} passed");
    let _ = std::fs::remove_dir_all(&tmp);
    if pass == total { 0 } else { 1 }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--self-test-setup") => std::process::exit(self_test_setup()),
        Some("--self-test-list") => std::process::exit(self_test_list()),
        Some("--self-test-install") => {
            let dev = args.get(1).map(String::as_str).unwrap_or("/dev/fake");
            let (done, _, _, code) = drain(backend::install_args(dev, Mode::Erase, None, false), "install");
            println!("exit {:?} -> page {}", code, if done { "Done" } else { "Error" });
            std::process::exit(if done && code == Some(0) { 0 } else { 1 });
        }
        Some("--self-test-dualboot") => {
            let dev = args.get(1).map(String::as_str).unwrap_or("/dev/nvme0n1");
            std::process::exit(self_test_dualboot(dev));
        }
        Some("--self-test-reinstall") => {
            let dev = args.get(1).map(String::as_str).unwrap_or("/dev/nvme0n1");
            std::process::exit(self_test_reinstall(dev));
        }
        Some("--self-test-recover") => std::process::exit(self_test_recover()),
        Some("--self-test-after-shrink") => {
            let dev = args.get(1).map(String::as_str).unwrap_or("/dev/nvme0n1");
            std::process::exit(self_test_after_shrink(dev));
        }
        Some("--self-test-shrink") => {
            let dev = args.get(1).map(String::as_str).unwrap_or("/dev/nvme0n1");
            let size = args.get(2).map(String::as_str).unwrap_or("30G");
            std::process::exit(self_test_shrink(dev, size));
        }
        _ => {}
    }
    let settings = Settings::default().size_limits(Limits::NONE.min_width(560.0).min_height(420.0));
    cosmic::app::run::<App>(settings, ())?;
    Ok(())
}
