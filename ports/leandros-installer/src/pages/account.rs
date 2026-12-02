//! Account page: full name, username (derived until edited), password with an advisory strength hint.
use super::note;
use crate::Message;
use cosmic::iced::Length;
use cosmic::{Element, theme, widget};
use instsetup::{Strength, derive_username, password_strength, validate_full_name, validate_username};

pub const DEFAULT_USER: &str = "leandro";

/// The account of an existing LeandrOS installation (reinstall, home kept).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Existing {
    pub user: String,
    pub full_name: String,
    pub timezone: String,
    pub keymap: String,
}

pub struct Account {
    pub full_name: String,
    pub username: String,
    pub user_edited: bool,
    pub password: String,
    pub confirm: String,
    pub show: bool,
    pub autologin: bool,
    pub existing: Option<Existing>,
    /// Names of the live system's passwd/group except the uid-1000 account.
    pub taken: Vec<String>,
    pub name_id: widget::Id,
    pub user_id: widget::Id,
    pub pw_id: widget::Id,
    pub confirm_id: widget::Id,
}

impl Account {
    pub fn load() -> Self {
        let rd = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
        Account {
            full_name: String::new(),
            username: DEFAULT_USER.into(),
            user_edited: false,
            password: String::new(),
            confirm: String::new(),
            show: false,
            autologin: false,
            existing: None,
            taken: instsetup::taken_names(&rd("/etc/passwd"), &rd("/etc/group")),
            name_id: widget::Id::unique(),
            user_id: widget::Id::unique(),
            pw_id: widget::Id::unique(),
            confirm_id: widget::Id::unique(),
        }
    }

    pub fn set_full_name(&mut self, s: String) {
        self.full_name = s;
        if !self.user_edited {
            self.username = if self.full_name.trim().is_empty() { DEFAULT_USER.into() } else { derive_username(&self.full_name) };
        }
    }

    pub fn set_username(&mut self, s: String) {
        self.user_edited = !s.is_empty();
        self.username = s;
        if !self.user_edited {
            let n = self.full_name.clone();
            self.set_full_name(n);
        }
    }

    pub fn keep(&self) -> bool {
        self.existing.is_some()
    }

    /// The account name the install ends with.
    pub fn effective_user(&self) -> String {
        self.existing.as_ref().map(|e| e.user.clone()).unwrap_or_else(|| self.username.clone())
    }

    pub fn username_err(&self) -> Option<String> {
        if self.keep() {
            return None;
        }
        let taken: Vec<&str> = self.taken.iter().map(String::as_str).collect();
        validate_username(&self.username, &taken).err().map(|e| e.message().to_string())
    }

    pub fn full_name_err(&self) -> Option<String> {
        if self.keep() { None } else { validate_full_name(self.full_name.trim()).err() }
    }

    pub fn mismatch(&self) -> bool {
        self.password != self.confirm
    }

    /// Why Continue is disabled, if it is.
    pub fn blocking_reason(&self) -> Option<String> {
        if let Some(e) = self.full_name_err() {
            return Some(e);
        }
        if let Some(e) = self.username_err() {
            return Some(format!("Username: {e}"));
        }
        if self.keep() {
            if self.password.is_empty() && self.confirm.is_empty() {
                return None;
            }
        } else if self.password.is_empty() {
            return Some("Enter a password".into());
        }
        if self.mismatch() {
            return Some("Passwords do not match".into());
        }
        None
    }

    /// A new password was typed (keep-home accounts may leave it empty).
    pub fn has_password(&self) -> bool {
        !self.password.is_empty()
    }

    pub fn strength(&self) -> Strength {
        password_strength(&self.password, &self.effective_user())
    }

    pub fn view<'a>(&'a self, kb: &str) -> Element<'a, Message> {
        let sp = theme::spacing();
        let mut col = widget::Column::new().spacing(sp.space_s);
        col = col.push(widget::text::title2("Create your account"));
        let user = self.effective_user();
        if let Some(e) = &self.existing {
            let who = if e.full_name.is_empty() { e.user.clone() } else { format!("{} ({})", e.user, e.full_name) };
            col = col
                .push(widget::text::body(format!("Keep account {who}")))
                .push(widget::text::caption("The username and your home folder stay as they are. Leave the password empty to keep the current password."));
        } else {
            col = col
                .push(widget::text::caption("Full name (optional)"))
                .push(
                    widget::text_input("Your name", &self.full_name)
                        .id(self.name_id.clone())
                        .on_input(Message::AcName)
                        .on_submit(|_| Message::Focus(1)),
                );
            if let Some(e) = self.full_name_err() {
                col = col.push(note(e, false));
            }
            col = col.push(widget::text::caption("Username")).push(
                widget::text_input("username", &self.username)
                    .id(self.user_id.clone())
                    .on_input(Message::AcUser)
                    .on_submit(|_| Message::Focus(2)),
            );
            match self.username_err() {
                Some(e) => col = col.push(note(e, false)),
                None => col = col.push(note(format!("{user} will be an administrator (sudo)"), true)),
            }
        }
        col = col
            .push(widget::text::caption(if self.keep() { "New password (optional)" } else { "Password" }))
            .push(
                widget::secure_input("Password", &self.password, Some(Message::AcShow), !self.show)
                    .id(self.pw_id.clone())
                    .on_input(Message::AcPw)
                    .on_submit(|_| Message::Focus(3)),
            )
            .push(widget::text::caption("Confirm password"))
            .push(
                widget::secure_input("Confirm password", &self.confirm, Some(Message::AcShow), !self.show)
                    .id(self.confirm_id.clone())
                    .on_input(Message::AcConfirm)
                    .on_submit(|_| Message::Next),
            );
        if self.has_password() {
            let s = self.strength();
            let (label, frac) = match s {
                Strength::Weak => ("Weak", 0.25),
                Strength::Fair => ("Fair", 0.5),
                Strength::Good => ("Good", 0.75),
                Strength::Strong => ("Strong", 1.0),
            };
            col = col
                .push(widget::progress_bar::determinate_linear(frac))
                .push(widget::text::caption(format!("Strength: {label}. This is only a hint; you can use any password.")));
        }
        if !self.confirm.is_empty() && self.mismatch() {
            col = col.push(note("Passwords do not match", false));
        } else if !self.confirm.is_empty() && self.has_password() {
            col = col.push(note("Passwords match", true));
        }
        col = col.push(widget::text::caption(format!("Typed with: {kb}")));
        col = col.push(widget::text::caption(format!(
            "The root account is locked. {user} is the administrator and uses their own password for sudo."
        )));
        col = col.push(widget::toggler(self.autologin).label(String::from("Log in automatically")).on_toggle(Message::AcAuto).width(Length::Fill));
        col.into()
    }
}
