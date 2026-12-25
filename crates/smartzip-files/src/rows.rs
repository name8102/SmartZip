use gpui::{div, prelude::*, px, Div, Hsla};

/// Shared native row geometry. Both hosts supply their own icons, colors,
/// event bindings and columns, including which columns fit the current split.
#[derive(Clone, Copy)]
pub struct RowStyle {
    pub height: f32,
    pub text: Hsla,
    pub selected_text: Hsla,
    pub selection: Hsla,
    pub hover: Hsla,
    pub stripe: Option<Hsla>,
}
impl RowStyle {
    pub fn row(self, selected: bool, alternate: bool) -> Div {
        div()
            .h(px(self.height))
            .w_full()
            .flex()
            .items_center()
            .min_w_0()
            .overflow_hidden()
            .text_color(if selected {
                self.selected_text
            } else {
                self.text
            })
            .when(selected, |el| el.bg(self.selection))
            .when(!selected, |el| {
                el.when_some(self.stripe.filter(|_| alternate), |el, c| el.bg(c))
                    .hover(|s| s.bg(self.hover))
            })
    }
}

pub fn size_label(value: Option<u64>) -> String {
    let Some(n) = value else { return "—".into() };
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64;
    let mut unit = "B";
    for u in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        if value < 1024. {
            break;
        }
        value /= 1024.;
        unit = u;
    }
    if value >= 100. {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

/// Bound the strip even for catalogs with hundreds of thousands of entries.
pub fn strip_range(current: usize, len: usize, count: usize) -> std::ops::Range<usize> {
    let start = current
        .saturating_sub(count / 2)
        .min(len.saturating_sub(count));
    start..(start + count).min(len)
}
