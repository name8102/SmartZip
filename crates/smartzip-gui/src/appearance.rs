//! A single palette for application surfaces and the component library.
use crate::preferences::{ColorMode, Preferences};
use gpui::{
    component::{Theme, ThemeMode},
    px, rgb, App, Window,
};

pub fn apply(preferences: &Preferences, mut window: Option<&mut Window>, cx: &mut App) {
    let mode = match preferences.color_mode {
        ColorMode::Light => ThemeMode::Light,
        ColorMode::Dark => ThemeMode::Dark,
        ColorMode::System => window
            .as_ref()
            .map(|w| w.appearance())
            .unwrap_or_else(|| cx.window_appearance())
            .into(),
    };
    Theme::change(mode, window.as_deref_mut(), cx);
    let theme = Theme::global_mut(cx);
    let dark = mode.is_dark();
    theme.font_size = px(preferences.font_size);
    theme.font_family = "Noto Sans CJK SC".into();
    theme.radius = px(6.);
    theme.radius_lg = px(8.);
    theme.shadow = true;
    theme.focus_ring = true;
    let c = &mut theme.colors;
    c.background = rgb(if dark { 0x1c1d20 } else { 0xffffff }).into();
    c.foreground = rgb(if dark { 0xe8edf5 } else { 0x20222a }).into();
    c.sidebar = rgb(if dark { 0x16171b } else { 0xf1f3f6 }).into();
    c.sidebar_foreground = c.foreground;
    c.secondary = rgb(if dark { 0x292b31 } else { 0xedf0f5 }).into();
    c.secondary_foreground = c.foreground;
    c.muted = c.secondary;
    c.muted_foreground = rgb(if dark { 0xb6bcc6 } else { 0x505863 }).into();
    c.border = rgb(if dark { 0x383b42 } else { 0xdce0e7 }).into();
    c.input = c.border;
    c.primary = rgb(if dark { 0x78b6ff } else { 0x0967d0 }).into();
    c.primary_hover = rgb(if dark { 0x99c8ff } else { 0x0959ad }).into();
    c.primary_active = rgb(if dark { 0x5da7fa } else { 0x034992 }).into();
    c.primary_foreground = rgb(if dark { 0x0d213a } else { 0xffffff }).into();
    c.button_primary = c.primary;
    c.button_primary_hover = c.primary_hover;
    c.button_primary_active = c.primary_active;
    c.button_primary_foreground = c.primary_foreground;
    c.button = c.background;
    c.button_foreground = c.foreground;
    c.button_hover = c.secondary;
    c.button_active = c.secondary;
    c.ring = c.primary;
    c.progress_bar = c.primary;
    c.slider_bar = c.primary;
    c.sidebar_accent = rgb(if dark { 0x203a57 } else { 0xdceafd }).into();
    c.sidebar_accent_foreground = c.primary;
    c.accent = c.secondary;
    c.accent_foreground = c.foreground;
    c.popover = rgb(if dark { 0x25272c } else { 0xffffff }).into();
    c.popover_foreground = c.foreground;
    theme.tokens = (&theme.colors).into();
    theme.motion = Default::default();
    if preferences.reduced_motion {
        theme.motion.duration_fast = std::time::Duration::ZERO;
        theme.motion.duration_normal = std::time::Duration::ZERO;
        theme.motion.duration_slow = std::time::Duration::ZERO;
    }
    Theme::sync_base(cx);
    if let Some(window) = window {
        window.set_rem_size(px(preferences.font_size));
    }
    cx.refresh_windows();
}
