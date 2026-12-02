pub mod account;
pub mod keyboard;
pub mod timezone;

use crate::Message;
use cosmic::iced::Length;
use cosmic::{Element, widget};

/// Red/green helper line under a field.
pub fn note<'a>(text: impl Into<String>, ok: bool) -> Element<'a, Message> {
    let t = text.into();
    let c = if ok { cosmic::iced::Color::from_rgb(0.25, 0.65, 0.35) } else { cosmic::iced::Color::from_rgb(0.85, 0.25, 0.25) };
    widget::text::caption(t).class(cosmic::theme::Text::Color(c)).width(Length::Fill).into()
}
