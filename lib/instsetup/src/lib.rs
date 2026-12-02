//! Shared installer setup logic (account, time zone, keyboard).
//!
//! One implementation used by the GUI (live feedback) and the CLI (authority).
//! All functions are pure: text in, text out (only `validate_timezone` touches
//! the file system, read-only).
#![forbid(unsafe_code)]

mod etc;
mod keymap;
mod strength;
mod tz;
mod user;

pub use etc::{
    account_name_of_uid, days_since_epoch, rewrite_group, rewrite_passwd, rewrite_shadow,
    rewrite_subid, taken_names, INSTALL_UID,
};
pub use keymap::{
    console_keymap, greetd_autologin, parse_evdev_lst, x11_keyboard_conf, xkb_config_ron,
    Keymap, LayoutInfo, VariantInfo, XkbCatalog,
};
pub use strength::{password_strength, Strength};
pub use tz::{suggested_zones, validate_timezone, zone_index, ZoneRow};
pub use user::{
    derive_username, validate_crypt_hash, validate_full_name, validate_username, UserErr,
    RESERVED_NAMES,
};
