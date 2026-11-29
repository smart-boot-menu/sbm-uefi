use alloc::string::String;

use crate::draw::{Framebuffer, Rgba};
use crate::layout::{Rect, layout_menu};
use crate::state::{Focus, MenuState, Screen};
use crate::theme::Theme;
use crate::typography::{FontMode, TextRenderer, TextRole, UiScale};
use crate::vector::{draw_vector_emblem, fill_rounded_panel, fill_rounded_rect};

#[derive(Clone, Debug)]
pub struct CardView {
    pub title: String,
    pub subtitle: String,
    pub hint: String,
}

const ACTIONS: [&str; 3] = ["Firmware", "Restart", "Shut down"];

#[inline]
fn on_accent_fg(accent: Rgba) -> Rgba {
    if accent.luma() > 140 {
        Rgba::rgb(0, 0, 0)
    } else {
        Rgba::rgb(255, 255, 255)
    }
}

pub fn paint_splash(fb: &mut Framebuffer, dark: bool) {
    let mut renderer = TextRenderer::new(FontMode::AtkinsonNextMono, fb.height, UiScale::default());
    paint_splash_with(fb, dark, false, false, &mut renderer);
}

pub fn paint_splash_with(
    fb: &mut Framebuffer,
    dark: bool,
    high_contrast: bool,
    tinted: bool,
    renderer: &mut TextRenderer<'_>,
) {
    renderer.set_display_height(fb.height);
    let theme = Theme::resolve_with(dark, high_contrast, tinted);
    fb.fill(theme.bg);
    let title = "Smart Boot Menu";
    let sub = "Pre-OS boot manager";
    let title_m = renderer.measure(title, TextRole::Display);
    let sub_m = renderer.measure(sub, TextRole::Caption);
    let gap = (renderer.line_metrics(TextRole::Caption).line_height / 2).max(8);
    let total_h = title_m
        .height
        .saturating_add(gap)
        .saturating_add(sub_m.height);
    let top_y = fb.height.saturating_sub(total_h) / 2;

    let title_x = fb.width.saturating_sub(title_m.width) / 2;
    renderer.draw_top(fb, title, title_x, top_y, TextRole::Display, theme.text);

    let sub_x = fb.width.saturating_sub(sub_m.width) / 2;
    let sub_y = top_y.saturating_add(title_m.height).saturating_add(gap);
    renderer.draw_top(fb, sub, sub_x, sub_y, TextRole::Caption, theme.muted);
}

pub fn paint_menu(fb: &mut Framebuffer, cards: &[CardView], state: &MenuState) {
    let mut renderer = TextRenderer::new(FontMode::AtkinsonNextMono, fb.height, UiScale::default());
    paint_menu_with(fb, cards, state, false, false, &mut renderer);
}

pub fn paint_menu_with(
    fb: &mut Framebuffer,
    cards: &[CardView],
    state: &MenuState,
    high_contrast: bool,
    tinted: bool,
    renderer: &mut TextRenderer<'_>,
) {
    renderer.set_display_height(fb.height);
    let theme = Theme::resolve_with(state.dark, high_contrast, tinted);

    let layout = layout_menu(
        fb.width,
        fb.height,
        cards.len(),
        ACTIONS.len(),
        state.selected,
    );
    fb.fill(theme.bg);
    fb.fill_rect(0, 0, fb.width, layout.header.h, theme.header);
    fb.fill_rect(
        0,
        layout.header.h.saturating_sub(2),
        fb.width,
        2,
        theme.accent,
    );

    // Header: baseline-aligned brand pill, application title, and status line.
    let pad = layout.font.max(12);
    let head_lm = renderer.line_metrics(TextRole::Heading);
    let header_baseline = ((layout.header.h as f32 + head_lm.cap_height) * 0.5) as u32;

    let brand_w = renderer.measure("SBM", TextRole::Heading).width;
    let badge_pad_x = (layout.font / 2).max(6);
    let badge_w = brand_w.saturating_add(badge_pad_x * 2);
    let badge_h = (head_lm.line_height + 2).min(layout.header.h.saturating_sub(8));
    let badge_y = layout.header.h.saturating_sub(badge_h) / 2;
    fill_rounded_rect(
        fb,
        pad,
        badge_y,
        badge_w,
        badge_h,
        (badge_h / 4).max(4),
        theme.accent,
    );
    renderer.draw_centered(
        fb,
        "SBM",
        Rect {
            x: pad,
            y: badge_y,
            w: badge_w,
            h: badge_h,
        },
        TextRole::Heading,
        on_accent_fg(theme.accent),
    );

    let title_x = pad
        .saturating_add(badge_w)
        .saturating_add((layout.font * 3 / 4).max(10));
    let status = status_line(state, cards.len());
    let status_w = renderer.measure(&status, TextRole::Body).width;
    let status_x = fb
        .width
        .saturating_sub(status_w)
        .saturating_sub(pad)
        .max(title_x);
    let title_budget = status_x.saturating_sub(title_x).saturating_sub(pad);
    renderer.draw_truncated_baseline(
        fb,
        "Smart Boot Menu",
        title_x,
        header_baseline,
        title_budget,
        TextRole::Heading,
        theme.text,
    );
    renderer.draw_baseline(
        fb,
        &status,
        status_x,
        header_baseline,
        TextRole::Body,
        if state.countdown_ms.is_some() && !cards.is_empty() {
            theme.accent
        } else {
            theme.muted
        },
    );

    if cards.is_empty() {
        let message = "No operating systems found";
        let m = renderer.measure(message, TextRole::Body);
        renderer.draw_top(
            fb,
            message,
            fb.width.saturating_sub(m.width) / 2,
            layout.header.h.saturating_add(layout.font * 3),
            TextRole::Body,
            theme.muted,
        );
    }

    for (index, rect) in &layout.cards {
        let Some(card) = cards.get(*index) else {
            continue;
        };
        draw_card_vector(
            fb,
            &theme,
            *rect,
            card,
            *index == state.selected && state.focus == Focus::Cards,
            state.anim_ms,
            renderer,
        );
    }

    for (index, rect) in layout.actions.iter().enumerate() {
        let selected = state.focus == Focus::Actions && state.action == index;
        let fill = if selected {
            theme.card_selected
        } else {
            theme.card
        };
        let border = if selected { theme.accent } else { theme.border };
        let thickness = if selected || theme.high_contrast {
            2
        } else {
            1
        };
        fill_rounded_panel(
            fb,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            (rect.h / 4).clamp(6, 16),
            thickness,
            fill,
            border,
        );
        let inset = (layout.font / 2).max(8);
        let inner = Rect {
            x: rect.x.saturating_add(inset),
            y: rect.y,
            w: rect.w.saturating_sub(inset * 2),
            h: rect.h,
        };
        renderer.draw_centered(
            fb,
            ACTIONS[index],
            inner,
            TextRole::Body,
            if index == 2 { theme.danger } else { theme.text },
        );
    }

    let hint = "Arrows move · Enter boot · Tab actions · T theme · G color · C recovery · D diagnostics";
    let cap_lm = renderer.line_metrics(TextRole::Caption);
    let footer_baseline = layout
        .footer
        .y
        .saturating_add(((layout.footer.h as f32 + cap_lm.cap_height) * 0.5) as u32);
    renderer.draw_truncated_baseline(
        fb,
        hint,
        pad,
        footer_baseline,
        fb.width.saturating_sub(pad * 2),
        TextRole::Caption,
        theme.muted,
    );

    if let Some((x, y)) = state.cursor {
        draw_cursor(fb, x, y, theme.accent);
    }
}

fn draw_card_vector(
    fb: &mut Framebuffer,
    theme: &Theme,
    rect: Rect,
    card: &CardView,
    selected: bool,
    anim_ms: u32,
    renderer: &mut TextRenderer<'_>,
) {
    let radius = (rect.h / 7).clamp(8, 22);
    if !theme.high_contrast {
        fill_rounded_rect(
            fb,
            rect.x.saturating_add(2),
            rect.y.saturating_add(3),
            rect.w,
            rect.h,
            radius,
            theme.shadow,
        );
    }
    let border = if selected {
        theme
            .border
            .mix(theme.accent, 160u32.saturating_sub(anim_ms.min(160)), 160)
    } else {
        theme.border
    };
    let fill = if selected {
        theme.card_selected
    } else {
        theme.card
    };
    let thickness = if selected {
        3
    } else if theme.high_contrast {
        2
    } else {
        1
    };
    fill_rounded_panel(
        fb, rect.x, rect.y, rect.w, rect.h, radius, thickness, fill, border,
    );

    let pad = (rect.h / 6).clamp(10, 32);
    let icon = (rect.h.saturating_sub(pad * 2)).clamp(24, 96);
    let icon_x = rect.x.saturating_add(pad);
    let icon_y = rect.y.saturating_add(rect.h.saturating_sub(icon) / 2);
    draw_vector_emblem(
        fb,
        &card.hint,
        &card.title,
        icon_x,
        icon_y,
        icon,
        theme.accent,
        on_accent_fg(theme.accent),
    );

    let text_x = icon_x
        .saturating_add(icon)
        .saturating_add((pad * 3 / 4).max(10));
    let text_w = rect
        .x
        .saturating_add(rect.w)
        .saturating_sub(text_x)
        .saturating_sub(pad);

    let head_lm = renderer.line_metrics(TextRole::Heading);
    let cap_lm = renderer.line_metrics(TextRole::Caption);
    let tech_lm = renderer.line_metrics(TextRole::Technical);
    let sub_h = cap_lm.line_height.max(tech_lm.line_height);
    let row_gap = (rect.h / 16).clamp(3, 10);
    let block_h = head_lm
        .line_height
        .saturating_add(row_gap)
        .saturating_add(sub_h);
    let block_top = rect.y.saturating_add(rect.h.saturating_sub(block_h) / 2);

    let title_baseline = block_top.saturating_add(libm::ceilf(head_lm.ascent) as u32);
    renderer.draw_truncated_baseline(
        fb,
        &card.title,
        text_x,
        title_baseline,
        text_w,
        TextRole::Heading,
        theme.text,
    );

    let sub_baseline = block_top
        .saturating_add(head_lm.line_height)
        .saturating_add(row_gap)
        .saturating_add(libm::ceilf(cap_lm.ascent.max(tech_lm.ascent)) as u32);

    // Separate human family label (Caption) from technical EFI filename (Technical / Mono)
    // aligned on the exact same typographic baseline.
    let trimmed_sub = card.subtitle.trim();
    if let Some((family, file)) = split_card_subtitle(trimmed_sub) {
        let fam_w = renderer.draw_truncated_baseline(
            fb,
            family,
            text_x,
            sub_baseline,
            text_w,
            TextRole::Caption,
            theme.muted,
        );
        let sep = " · ";
        let sep_w = renderer.measure(sep, TextRole::Caption).width;
        let used = fam_w.saturating_add(sep_w);
        if text_w > used.saturating_add(24) {
            renderer.draw_baseline(
                fb,
                sep,
                text_x.saturating_add(fam_w),
                sub_baseline,
                TextRole::Caption,
                theme.muted,
            );
            renderer.draw_truncated_baseline(
                fb,
                file,
                text_x.saturating_add(used),
                sub_baseline,
                text_w.saturating_sub(used),
                TextRole::Technical,
                theme.muted,
            );
        }
    } else {
        renderer.draw_truncated_baseline(
            fb,
            trimmed_sub,
            text_x,
            sub_baseline,
            text_w,
            TextRole::Caption,
            theme.muted,
        );
    }
}

/// Split `"Linux  vmlinuz.efi"` into `("Linux", "vmlinuz.efi")` when a technical
/// filename/identifier suffix is present.
fn split_card_subtitle(subtitle: &str) -> Option<(&str, &str)> {
    let (left, right) = subtitle.split_once("  ")?;
    let left = left.trim();
    let right = right.trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

pub fn paint_error(fb: &mut Framebuffer, dark: bool, message: &str) {
    let mut renderer = TextRenderer::new(FontMode::AtkinsonNextMono, fb.height, UiScale::default());
    paint_error_with(fb, dark, false, false, message, &mut renderer);
}

pub fn paint_error_with(
    fb: &mut Framebuffer,
    dark: bool,
    high_contrast: bool,
    tinted: bool,
    message: &str,
    renderer: &mut TextRenderer<'_>,
) {
    renderer.set_display_height(fb.height);
    let theme = Theme::resolve_with(dark, high_contrast, tinted);
    fb.fill(theme.bg);
    let pad = (fb.width / 20).clamp(20, 72);
    let mut y = (fb.height / 10).clamp(28, 96);
    let head_lm = renderer.line_metrics(TextRole::Heading);
    renderer.draw_truncated(
        fb,
        "Cannot start this operating system",
        pad,
        y,
        fb.width.saturating_sub(pad * 2),
        TextRole::Heading,
        theme.danger,
    );
    y = y.saturating_add(head_lm.line_height).saturating_add(16);
    let body_h = renderer.draw_wrapped(
        fb,
        message,
        pad,
        y,
        fb.width.saturating_sub(pad * 2),
        12,
        TextRole::Body,
        theme.text,
    );
    y = y.saturating_add(body_h).saturating_add(24);
    renderer.draw_top(
        fb,
        "Enter or Esc returns to the menu",
        pad,
        y,
        TextRole::Caption,
        theme.muted,
    );
}

pub fn paint_diagnostics(fb: &mut Framebuffer, dark: bool, lines: &[&str]) {
    let mut renderer = TextRenderer::new(FontMode::AtkinsonNextMono, fb.height, UiScale::default());
    paint_diagnostics_with(fb, dark, false, false, lines, &mut renderer);
}

pub fn paint_diagnostics_with(
    fb: &mut Framebuffer,
    dark: bool,
    high_contrast: bool,
    tinted: bool,
    lines: &[&str],
    renderer: &mut TextRenderer<'_>,
) {
    renderer.set_display_height(fb.height);
    let theme = Theme::resolve_with(dark, high_contrast, tinted);
    fb.fill(theme.bg);
    let pad = (fb.width / 24).clamp(18, 64);
    let head_lm = renderer.line_metrics(TextRole::Heading);
    let tech_lm = renderer.line_metrics(TextRole::Technical);
    let cap_lm = renderer.line_metrics(TextRole::Caption);

    let mut y = pad;
    renderer.draw_top(fb, "Diagnostics", pad, y, TextRole::Heading, theme.accent);
    y = y.saturating_add(head_lm.line_height).saturating_add(14);
    fb.fill_rect(
        pad,
        y.saturating_sub(6),
        fb.width.saturating_sub(pad * 2),
        1,
        theme.border,
    );

    let bottom_limit = fb
        .height
        .saturating_sub(cap_lm.line_height)
        .saturating_sub(pad)
        .saturating_sub(8);
    let max_w = fb.width.saturating_sub(pad * 2);
    for line in lines {
        if y.saturating_add(tech_lm.line_height) > bottom_limit {
            break;
        }
        renderer.draw_truncated(fb, line, pad, y, max_w, TextRole::Technical, theme.text);
        y = y.saturating_add(tech_lm.line_height).saturating_add(3);
    }

    renderer.draw_top(
        fb,
        "Esc closes · T theme · G color",
        pad,
        fb.height
            .saturating_sub(cap_lm.line_height)
            .saturating_sub(pad / 2),
        TextRole::Caption,
        theme.muted,
    );
}

/// Visible state during verification and the synchronous firmware calls that follow.
pub enum LoadingPhase<'a> {
    Progress { percent: u8, status: &'a str },
    FirmwareLoad,
    Handoff,
}

/// Show verification progress or the next screen the user is waiting for.
#[allow(clippy::too_many_arguments)]
pub fn paint_loading_with(
    fb: &mut Framebuffer,
    dark: bool,
    high_contrast: bool,
    tinted: bool,
    target_name: &str,
    efi_path: &str,
    phase: LoadingPhase<'_>,
    log_lines: &[String],
    renderer: &mut TextRenderer<'_>,
) {
    renderer.set_display_height(fb.height);
    let theme = Theme::resolve_with(dark, high_contrast, tinted);
    fb.fill(theme.bg);

    let card_w = (fb.width * 76 / 100).clamp(440.min(fb.width.saturating_sub(24)), 920);
    let card_h = (fb.height * 66 / 100).clamp(300.min(fb.height.saturating_sub(24)), 540);
    let cx = fb.width.saturating_sub(card_w) / 2;
    let cy = fb.height.saturating_sub(card_h) / 2;
    let pad = 28u32.min(card_w / 14);
    let inner_w = card_w.saturating_sub(pad * 2);

    fill_rounded_panel(fb, cx, cy, card_w, card_h, 14, 1, theme.card, theme.border);

    let head_lm = renderer.line_metrics(TextRole::Heading);
    let body_lm = renderer.line_metrics(TextRole::Body);
    let tech_lm = renderer.line_metrics(TextRole::Technical);
    let cap_lm = renderer.line_metrics(TextRole::Caption);

    // Header row: brand badge and target name.
    let mut y = cy + pad;
    let badge_w = renderer
        .measure("SBM", TextRole::Caption)
        .width
        .saturating_add(18);
    let badge_h = cap_lm.line_height.saturating_add(8);
    fill_rounded_rect(fb, cx + pad, y, badge_w, badge_h, 6, theme.accent);
    renderer.draw_centered(
        fb,
        "SBM",
        Rect {
            x: cx + pad,
            y,
            w: badge_w,
            h: badge_h,
        },
        TextRole::Caption,
        on_accent_fg(theme.accent),
    );
    let verb = if matches!(phase, LoadingPhase::Handoff) {
        "Starting"
    } else {
        "Loading"
    };
    let title = alloc::format!("{verb} {target_name}");
    renderer.draw_truncated(
        fb,
        &title,
        cx + pad + badge_w + 14,
        y.saturating_sub(2),
        inner_w.saturating_sub(badge_w + 14),
        TextRole::Heading,
        theme.text,
    );
    y = y
        .saturating_add(head_lm.line_height.max(badge_h))
        .saturating_add(8);

    // Target EFI path subtitle
    if !efi_path.is_empty() {
        renderer.draw_truncated(
            fb,
            efi_path,
            cx + pad,
            y,
            inner_w,
            TextRole::Technical,
            theme.muted,
        );
        y = y.saturating_add(tech_lm.line_height).saturating_add(16);
    } else {
        y = y.saturating_add(10);
    }

    match phase {
        LoadingPhase::Progress { percent, status } => {
            let pct = percent.min(100);
            let pct_str = alloc::format!("{pct}%");
            let pct_w = renderer.measure(&pct_str, TextRole::Body).width;
            renderer.draw_truncated(
                fb,
                status,
                cx + pad,
                y,
                inner_w.saturating_sub(pct_w + 12),
                TextRole::Body,
                theme.text,
            );
            renderer.draw_top(
                fb,
                &pct_str,
                cx + pad + inner_w.saturating_sub(pct_w),
                y,
                TextRole::Body,
                theme.accent,
            );
            y = y.saturating_add(body_lm.line_height).saturating_add(10);

            let bar_h = 14u32;
            fill_rounded_panel(
                fb,
                cx + pad,
                y,
                inner_w,
                bar_h,
                7,
                1,
                theme.bg,
                theme.border,
            );
            if pct > 0 {
                let track_w = inner_w.saturating_sub(2);
                let fill_w = ((track_w * u32::from(pct)) / 100).max(8).min(track_w);
                fill_rounded_rect(
                    fb,
                    cx + pad + 1,
                    y + 1,
                    fill_w,
                    bar_h.saturating_sub(2),
                    6,
                    theme.accent,
                );
            }
            y = y.saturating_add(bar_h);
        }
        LoadingPhase::FirmwareLoad | LoadingPhase::Handoff => {
            let status = if matches!(phase, LoadingPhase::FirmwareLoad) {
                "Firmware is loading the boot image"
            } else {
                "Waiting for the next screen"
            };
            renderer.draw_truncated(fb, status, cx + pad, y, inner_w, TextRole::Body, theme.text);
            y = y.saturating_add(body_lm.line_height).saturating_add(4);
            renderer.draw_truncated(
                fb,
                "Startup continues automatically",
                cx + pad,
                y,
                inner_w,
                TextRole::Caption,
                theme.muted,
            );
            y = y.saturating_add(cap_lm.line_height);
        }
    }
    y = y.saturating_add(18);

    // Embedded terminal progress log panel
    let term_h = (cy + card_h).saturating_sub(y + pad);
    if term_h > tech_lm.line_height + 24 {
        fill_rounded_panel(
            fb,
            cx + pad,
            y,
            inner_w,
            term_h,
            10,
            1,
            theme.bg,
            theme.border,
        );
        let tpad = 12u32;
        let line_step = tech_lm.line_height.saturating_add(4);
        let max_lines = (term_h.saturating_sub(tpad * 2) / line_step.max(1)) as usize;
        let start = log_lines.len().saturating_sub(max_lines);
        let mut ly = y + tpad;
        for (idx, line) in log_lines[start..].iter().enumerate() {
            let is_latest = start + idx + 1 == log_lines.len();
            let col = if is_latest { theme.ok } else { theme.muted };
            renderer.draw_truncated(
                fb,
                line,
                cx + pad + tpad,
                ly,
                inner_w.saturating_sub(tpad * 2),
                TextRole::Technical,
                col,
            );
            ly = ly.saturating_add(line_step);
        }
    }
}

fn status_line(state: &MenuState, n_cards: usize) -> String {
    if state.screen == Screen::Error {
        return String::from("Error");
    }
    match state.countdown_ms {
        Some(ms) if n_cards > 0 => {
            let seconds = ms.div_ceil(1000);
            alloc::format!("Booting in {seconds}s")
        }
        _ => String::from("Choose an operating system"),
    }
}

fn draw_cursor(fb: &mut Framebuffer, x: u32, y: u32, color: Rgba) {
    fb.fill_rect(x.saturating_sub(1), y, 2, 14, color);
    fb.fill_rect(x, y.saturating_sub(1), 10, 2, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::text_width;

    #[test]
    fn menu_pixels_follow_the_theme_and_selection() {
        let cards = alloc::vec![
            CardView {
                title: "Windows".into(),
                subtitle: "Windows  bootmgfw.efi".into(),
                hint: "windows".into()
            },
            CardView {
                title: "Fedora Linux".into(),
                subtitle: "Linux  vmlinuz.efi".into(),
                hint: "linux".into()
            },
            CardView {
                title: "SBM Core Slot A".into(),
                subtitle: "Recovery  sbm-core.efi".into(),
                hint: "recovery".into()
            },
        ];
        let mut dark = Framebuffer::new(1024, 768);
        let state = MenuState::new(0, true, Some(8_000));
        paint_menu(&mut dark, &cards, &state);
        assert_eq!(dark.pixel(1, 1).unwrap(), Theme::dark().header);
        let layout = layout_menu(1024, 768, 3, 3, 0);
        let card = layout.cards[0].1;
        let sample = dark
            .pixel(card.x + card.w / 2, card.y + card.h / 2)
            .unwrap();
        assert_ne!(sample, Theme::dark().bg);
        let mut light = Framebuffer::new(1024, 768);
        let mut light_state = MenuState::new(1, false, None);
        paint_menu(&mut light, &cards, &light_state);
        assert_ne!(light.pixel(1, 1).unwrap(), dark.pixel(1, 1).unwrap());
        light_state.screen = Screen::Error;
        light_state.message = "load error".into();
        paint_error(&mut light, false, &light_state.message);
        assert_eq!(light.pixel(0, 0).unwrap(), Theme::light().bg);
    }

    #[test]
    fn six_titles_fit_at_1024x768() {
        let layout = layout_menu(1024, 768, 6, 3, 0);
        assert!(layout.cols <= 3, "cols {}", layout.cols);
        assert_eq!(layout.cards.len(), 6);
        let tr = TextRenderer::new(FontMode::AtkinsonNextMono, 768, UiScale::default());
        for title in ["Windows", "Fedora Linux", "systemd-boot", "SBM Core Slot A"] {
            for (_, rect) in &layout.cards {
                // Legacy bitmap constraint still holds
                let font = (rect.h / 5).max(8);
                let icon = font.saturating_mul(2).min(rect.h.saturating_sub(font));
                let text_w = rect
                    .w
                    .saturating_sub(font / 2)
                    .saturating_sub(icon)
                    .saturating_sub(font / 2)
                    .saturating_sub(font / 2);
                assert!(
                    text_width(title, font) <= text_w,
                    "{title} needs more than {text_w} at {font}px in {rect:?}"
                );
                // Vector Atkinson Heading also fits without truncation!
                let pad = (rect.h / 6).clamp(10, 32);
                let vicon = (rect.h.saturating_sub(pad * 2)).clamp(24, 96);
                let vtext_w = rect
                    .w
                    .saturating_sub(pad)
                    .saturating_sub(vicon)
                    .saturating_sub((pad * 3 / 4).max(10))
                    .saturating_sub(pad);
                assert!(
                    tr.measure(title, TextRole::Heading).width <= vtext_w,
                    "vector {title} width {} > {vtext_w} in {rect:?}",
                    tr.measure(title, TextRole::Heading).width
                );
            }
        }
    }

    #[test]
    fn all_three_font_modes_render_distinct_frames() {
        let cards = alloc::vec![
            CardView {
                title: "Fedora Linux".into(),
                subtitle: "Linux  vmlinuz-6.12.efi".into(),
                hint: "linux".into(),
            },
            CardView {
                title: "Windows".into(),
                subtitle: "Windows  bootmgfw.efi".into(),
                hint: "windows".into(),
            },
        ];
        let state = MenuState::new(0, true, Some(5_000));
        let mut frames = alloc::vec::Vec::new();
        for mode in FontMode::ALL {
            let mut fb = Framebuffer::new(1024, 768);
            let mut tr = TextRenderer::new(mode, 768, UiScale::default());
            paint_menu_with(&mut fb, &cards, &state, false, false, &mut tr);
            frames.push(fb.px);
        }
        assert_ne!(
            frames[0], frames[1],
            "Bitmap8x8 and AtkinsonNext must differ"
        );
        assert_ne!(
            frames[1], frames[2],
            "AtkinsonNext and AtkinsonNextMono must differ on Technical filenames"
        );
    }

    #[test]
    fn loading_screen_hides_percentages_while_waiting_for_firmware() {
        let mut tr = TextRenderer::new(FontMode::AtkinsonNextMono, 768, UiScale::default());
        let mut fb0 = Framebuffer::new(1024, 768);
        let mut fb50 = Framebuffer::new(1024, 768);
        let mut fb_load = Framebuffer::new(1024, 768);
        let mut fb_handoff = Framebuffer::new(1024, 768);
        let logs = alloc::vec![
            String::from("[0.01s] Preparing Recovery Linux"),
            String::from("[0.82s] Verifying UKI SHA-256 (10.0 / 19.4 MiB)"),
        ];
        let mut paint = |fb, phase| {
            paint_loading_with(
                fb,
                true,
                false,
                false,
                "Recovery Linux",
                "\\EFI\\sbm\\recovery\\slot-a\\sbm-core-x86_64.efi",
                phase,
                &logs,
                &mut tr,
            );
        };
        paint(
            &mut fb0,
            LoadingPhase::Progress {
                percent: 5,
                status: "Preparing",
            },
        );
        paint(
            &mut fb50,
            LoadingPhase::Progress {
                percent: 50,
                status: "Verifying SHA-256",
            },
        );
        paint(&mut fb_load, LoadingPhase::FirmwareLoad);
        paint(&mut fb_handoff, LoadingPhase::Handoff);
        assert_eq!(fb0.pixel(0, 0).unwrap(), Theme::dark().bg);
        assert_eq!(fb0.pixel(512, 160).unwrap(), Theme::dark().card);
        assert_ne!(fb0.px, fb50.px);
        assert_ne!(fb_load.px, fb_handoff.px);
        // Mono themes use the text color as the accent, so a global accent-pixel
        // count also includes labels. The progress bar is the only long solid run.
        let longest_accent_run = |fb: &Framebuffer| {
            let accent = Theme::dark().accent.0;
            let mut best = 0usize;
            for row in fb.px.chunks(fb.width as usize) {
                let mut run = 0usize;
                for pixel in row {
                    if *pixel == accent {
                        run += 1;
                        best = best.max(run);
                    } else {
                        run = 0;
                    }
                }
            }
            best
        };
        assert!(longest_accent_run(&fb50) > longest_accent_run(&fb_load));
        assert_eq!(
            longest_accent_run(&fb_load),
            longest_accent_run(&fb_handoff)
        );
    }
}
