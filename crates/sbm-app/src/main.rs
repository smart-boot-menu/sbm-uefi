#![no_main]
#![no_std]

extern crate alloc;

mod chainload;
mod components;
mod dashboard;
mod firmware;
mod present;
mod progress;
mod volume;

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::OnceCell;
use core::time::Duration;

use sbm_boot::{ParsedLoadOption, Volume, normalize, parse_load_option};
use sbm_gfx::hardware::{
    ExperimentalHit, ExperimentalOptions, LayoutHitMap, LayoutMode, StorageDetail,
    draw_hardware_cursor, paint_experimental_base,
};
use sbm_gfx::{
    Focus, FontMode, Framebuffer, Input, LoadingPhase, MenuState, Outcome, Rgba, Screen,
    TextRenderer, TextRole, UiScale, layout_menu, paint_splash_with, step,
};
use sbm_menu::flow::{HandoffVar, LaunchResult, Picker, Platform};
use sbm_menu::{
    DiagFacts, Key, NO_RECOVERY_MESSAGE, Pointer, arch_name, menu_input, paint_current_with,
    recovery_position,
};
use sbm_protocol::{AppearanceConfig, UefiTrialMeta, UiLaunchRole};
use sbm_types::{CpuArch, KeyScope, PlatformCapabilities, SecureBootState};
use uefi::boot;
use uefi::proto::network::snp::SimpleNetwork;
use uefi::proto::tcg::v1::Tcg as Tcg1;
use uefi::proto::tcg::v2::Tcg as Tcg2;
use uefi::{Status, cstr16, entry, helpers};

use crate::chainload::chainload;
use crate::components::Components;
use crate::dashboard::{build_uefi_system_spec, load_ui_config};
use crate::firmware::{cpu_arch, firmware_unix, mark, poll_key};
use crate::present::{Mouse, Screen as Gop};
use crate::volume::{Disk, HostImage, host_image, scan_disks};

#[used]
#[unsafe(link_section = ".sbat")]
static SBAT: [u8; 148] = *b"\
sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md\n\
sbm,1,Smart Boot Menu,sbm,1,https://github.com/smart-boot-menu/sbm-uefi\n";

#[entry]
fn main() -> Status {
    let _ = helpers::init();
    let _ = components::arm_watchdog(0x10002, cstr16!("sbm-uefi"));
    mark(&alloc::format!(
        "sbm {} ({}, {})",
        env!("SBM_VERSION"),
        env!("SBM_SOURCE_VERSION"),
        arch_name(cpu_arch())
    ));
    let _keep = SBAT[0];
    if core::str::from_utf8(&SBAT).is_ok_and(|text| text.contains("sbat,1,")) {
        mark("sbat ok");
    }
    run()
}

/// Firmware side of [`Platform`]: the decisions live in `sbm_menu::flow`.
struct UefiPlatform {
    disks: Vec<Disk>,
    clock: firmware::Clock,
    skip: Vec<String>,
    options: Vec<ParsedLoadOption>,
    gop: bool,
    /// Probed on first use (at launch), not on the menu's critical path.
    caps: OnceCell<PlatformCapabilities>,
    boot_trial: Option<UefiTrialMeta>,
}

impl Platform for UefiPlatform {
    fn volume_count(&self) -> usize {
        self.disks.len()
    }

    fn volume(&self, index: usize) -> &dyn Volume {
        &self.disks[index].volume
    }

    fn boot_volume(&self) -> Option<usize> {
        self.disks.iter().position(|disk| disk.boot)
    }

    fn arch(&self) -> CpuArch {
        cpu_arch()
    }

    fn skip_paths(&self, index: usize) -> Vec<String> {
        if self.disks.get(index).is_some_and(|disk| disk.boot) {
            self.skip.clone()
        } else {
            Vec::new()
        }
    }

    fn load_options(&self) -> Vec<ParsedLoadOption> {
        self.options.clone()
    }

    fn now_unix(&self) -> Option<i64> {
        firmware_unix()
    }

    fn elapsed_us(&self) -> u64 {
        self.clock.elapsed_us()
    }

    fn mark(&self, text: &str) {
        mark(text);
    }

    fn random(&mut self) -> Option<[u8; 16]> {
        firmware::rng_bytes()
    }

    fn entropy(&self) -> Vec<u8> {
        firmware::entropy()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.caps
            .get_or_init(|| {
                firmware::platform(
                    self.gop,
                    self.disks.iter().any(|disk| disk.volume.removable()),
                    firmware::nvram_accepts_volatile_write(),
                    firmware::protocol_present::<Tcg2>() || firmware::protocol_present::<Tcg1>(),
                    network_present(),
                    firmware::ram_mib(),
                )
            })
            .clone()
    }

    fn network_link(&self) -> bool {
        network_present()
    }

    fn set_var(&mut self, var: HandoffVar, value: &str) -> bool {
        firmware::set_handoff_var(var, value)
    }

    fn delete_var(&mut self, var: HandoffVar) {
        firmware::delete_handoff_var(var);
    }
}

/// Facts for the diagnostics screen, read once instead of every frame.
struct Facts {
    firmware: String,
    secure_boot: SecureBootState,
    display: Option<String>,
    ram_mib: Option<u64>,
    trial: bool,
    dev_signed: bool,
    ui_fallback: Option<&'static str>,
}

/// Snapshot of visual state that requires a full UI base repaint (excluding
/// pure cursor movement within the same hover target, which is composited
/// directly onto the backbuffer in O(cursor_area) time).
#[derive(Clone, Copy, PartialEq, Eq)]
struct FrameKey {
    screen: Screen,
    dark: bool,
    focus: Focus,
    selected: usize,
    action: usize,
    countdown_sec: Option<u32>,
    cloud_checking: bool,
    anim_step: u32,
    hover: ExperimentalHit,
    classic_cursor: Option<(u32, u32)>,
    message_len: usize,
    layout: LayoutMode,
    detail: StorageDetail,
    overflow_drive: Option<usize>,
    show_hints: bool,
    scroll_x: u32,
    scroll_y: u32,
    high_contrast: bool,
    tinted: bool,
}

impl FrameKey {
    fn of(
        state: &MenuState,
        layout: LayoutMode,
        opts: ExperimentalOptions,
        hit_map: &LayoutHitMap,
    ) -> Self {
        let experimental = layout != LayoutMode::Classic && state.screen == Screen::Menu;
        let hover = if experimental {
            state
                .cursor
                .map(|(x, y)| hit_map.hit_test_experimental(x, y))
                .unwrap_or(ExperimentalHit::None)
        } else {
            ExperimentalHit::None
        };
        Self {
            screen: state.screen,
            dark: state.dark,
            focus: state.focus,
            selected: state.selected,
            action: state.action,
            countdown_sec: state.countdown_ms.map(|ms| ms.div_ceil(1000)),
            cloud_checking: opts.cloud_checking,
            anim_step: state.anim_ms.div_ceil(40),
            hover,
            classic_cursor: if experimental { None } else { state.cursor },
            message_len: state.message.len(),
            layout,
            detail: opts.detail,
            overflow_drive: opts.overflow_drive,
            show_hints: opts.show_hints,
            scroll_x: opts.scroll_x,
            scroll_y: opts.scroll_y,
            high_contrast: opts.high_contrast,
            tinted: opts.tinted,
        }
    }
}

fn copy_cursor_patch(dst: &mut Framebuffer, src: &Framebuffer, pos: (u32, u32)) {
    let x0 = pos.0.saturating_sub(2) as usize;
    let y0 = pos.1.saturating_sub(2) as usize;
    let x1 = pos.0.saturating_add(16).min(dst.width) as usize;
    let y1 = pos.1.saturating_add(20).min(dst.height) as usize;
    let w = dst.width as usize;
    for y in y0..y1 {
        let start = y * w + x0;
        let end = y * w + x1;
        dst.px[start..end].copy_from_slice(&src.px[start..end]);
    }
}

fn run() -> Status {
    let clock = firmware::Clock::start();
    mark("uefi_entry");
    mark(&alloc::format!("clock hz={}", clock.hz()));
    let arch = cpu_arch();
    let host = host_image();
    let host_path = host.path.as_deref().unwrap_or_default();
    let boot_trial = components::is_boot_trial(host_path);
    let launch = components::launch_options();
    let mut gop = Gop::open();
    let (width, height) = gop
        .as_ref()
        .map(|screen| (screen.width(), screen.height()))
        .unwrap_or((1024, 768));
    let mut fb = Framebuffer::new(width, height);
    let mut text = TextRenderer::new(FontMode::AtkinsonNextMono, height, UiScale::default());
    if let Some(screen) = gop.as_mut() {
        firmware::set_graphics_active(true);
        firmware::disable_text_cursor();
        paint_splash_with(&mut fb, true, false, false, &mut text);
        screen.present(&fb);
        mark(&alloc::format!("gop {}", screen.describe()));
        mark(&alloc::format!(
            "backbuffer bytes={}",
            fb.px.len().saturating_mul(4)
        ));
    } else {
        mark("gop missing");
    }
    let first_frame_us = clock.elapsed_us();
    mark(&alloc::format!("first_frame us={first_frame_us}"));

    let before_pages = conventional_pages();
    let disks = scan_disks(&host);
    let (ui_cfg, running_ui, trial_boot, ui_fallback) = {
        let checks = disks
            .iter()
            .find(|disk| disk.boot)
            .and_then(|disk| Components::new(&disk.volume));
        let running_ui = if let Ok(Some(options)) = &launch {
            let Some(manifest) = checks
                .as_ref()
                .and_then(|checks| checks.delegated_manifest(host_path, options))
            else {
                return Status::SECURITY_VIOLATION;
            };
            Some((options, manifest.key_scope))
        } else {
            None
        };
        if running_ui.is_none()
            && checks
                .as_ref()
                .is_some_and(|checks| checks.is_delegated_path(host_path))
        {
            return Status::SECURITY_VIOLATION;
        }
        let ui_fallback = if !boot_trial && matches!(launch, Ok(None)) {
            checks.as_ref().and_then(Components::delegate)
        } else {
            None
        };
        let trial_boot = checks
            .as_ref()
            .and_then(|checks| checks.boot_trial(host_path));
        (
            load_ui_config(checks.as_ref()),
            running_ui,
            trial_boot,
            ui_fallback,
        )
    };

    let skip = self_skip(&host, arch);
    let options = firmware::boot_entries()
        .iter()
        .filter_map(|bytes| parse_load_option(bytes))
        .collect::<Vec<_>>();
    let mut platform = UefiPlatform {
        disks,
        clock,
        skip,
        options,
        gop: gop.is_some(),
        caps: OnceCell::new(),
        boot_trial: None,
    };
    let mut early = None;
    let mut picker = Picker::start(&mut platform, &mut || {
        early = poll_key();
        early.is_some()
    });
    if let (Some(before), Some(after)) = (before_pages, conventional_pages()) {
        let delta = before.saturating_sub(after);
        mark(&alloc::format!(
            "mem conventional_pages={after} delta={delta}"
        ));
    }
    for &index in &picker.visible {
        mark(&alloc::format!(
            "target {}",
            picker.entries[index].item.target.display_name
        ));
    }
    let secure_boot = firmware::secure_boot_state();
    let ram_mib = firmware::ram_mib();
    let tpm_present = firmware::protocol_present::<Tcg2>() || firmware::protocol_present::<Tcg1>();
    let facts = Facts {
        firmware: firmware::firmware_summary(),
        secure_boot,
        display: gop.as_ref().map(Gop::describe),
        ram_mib,
        trial: boot_trial
            || running_ui.is_some_and(|(options, _)| options.role == UiLaunchRole::Trial),
        dev_signed: running_ui.is_some_and(|(_, scope)| scope == KeyScope::Dev)
            || trial_boot
                .as_ref()
                .is_some_and(|(_, scope)| *scope == KeyScope::Dev),
        ui_fallback,
    };
    let spec = build_uefi_system_spec(
        &platform.disks,
        &picker,
        arch,
        width,
        height,
        ram_mib,
        secure_boot,
        tpm_present,
        network_present(),
    );
    let mut layout = ui_cfg.layout;
    let mut opts = ExperimentalOptions {
        detail: ui_cfg.detail,
        high_contrast: ui_cfg.high_contrast,
        tinted: ui_cfg.tinted,
        ..ExperimentalOptions::default()
    };
    mark(&alloc::format!(
        "ui layout={} detail={}",
        layout.id(),
        opts.detail.id()
    ));

    let discovery_us = picker.timings.discovery_us;
    let mut state = picker.initial_state(ui_cfg.dark);
    // Default boot-ASAP behavior: if policy did not already start a countdown
    // or one-shot boot, start the configured Cloud Check (10s default) or
    // bypassed local timer, highlighting the fallback target with the same UX.
    if state.screen == Screen::Menu
        && state.countdown_ms.is_none()
        && !picker.visible.is_empty()
        && early.is_none()
        && !picker.return_requested()
    {
        let fallback_card = picker
            .visible
            .iter()
            .enumerate()
            .find(|(_, entry_idx)| {
                let item = &picker.entries[**entry_idx].item;
                item.target.kind != sbm_types::BootTargetKind::SbmCore && sbm_boot::selectable(item)
            })
            .map(|(card_idx, _)| card_idx)
            .unwrap_or(state.selected);
        state.selected = fallback_card;
        let timeout_s = if ui_cfg.cloud_check {
            opts.cloud_checking = true;
            ui_cfg.cloud_timeout_seconds
        } else {
            opts.cloud_checking = false;
            ui_cfg.local_timeout_seconds
        };
        let ms = u32::from(timeout_s).saturating_mul(1000);
        state.countdown_ms = Some(ms);
        state.countdown_total_ms = ms;
        let fallback_name = picker
            .entry_for_card(fallback_card)
            .map(|idx| picker.entries[idx].item.target.display_name.as_str())
            .unwrap_or("default");
        mark(&alloc::format!(
            "boot_timer mode={} timeout_s={} fallback={}",
            if ui_cfg.cloud_check { "cloud" } else { "local" },
            timeout_s,
            fallback_name
        ));
    }
    let mut base_fb = Framebuffer::new(width, height);
    let mut mouse = Mouse::open(width, height);
    let mut hit_map = paint_frame(
        &mut base_fb,
        layout,
        &spec,
        &picker,
        &facts,
        &state,
        opts,
        first_frame_us,
        discovery_us,
        None,
        &mut text,
    );
    fb.px.copy_from_slice(&base_fb.px);
    if let Some((cx, cy)) = state.cursor
        && layout != LayoutMode::Classic
        && state.screen == Screen::Menu
    {
        draw_hardware_cursor(&mut fb, cx, cy, state.dark, opts.high_contrast, opts.tinted);
    }
    let mut drawn_cursor = state.cursor;
    let presented = gop.as_mut().is_some_and(|screen| screen.present(&fb));
    if let Some((options, _)) = running_ui {
        let confirmed = presented
            && platform
                .disks
                .iter()
                .find(|disk| disk.boot)
                .is_some_and(|disk| components::confirm_ui(&disk.volume, arch, options));
        if !confirmed {
            mark("could not confirm signed UI");
            return Status::DEVICE_ERROR;
        }
        mark(&alloc::format!(
            "signed UI {} confirmed",
            options.role.as_str()
        ));
    }
    if presented {
        platform.boot_trial = trial_boot.map(|(meta, _)| meta);
    }
    if !boot_trial && presented {
        let _ = boot::set_watchdog_timer(0, 0, None);
    }
    let menu_ready_us = platform.clock.elapsed_us();
    mark(&alloc::format!("menu_ready us={menu_ready_us}"));
    let cache = text.cache_stats();
    mark(&alloc::format!(
        "glyph_cache glyphs={} bytes={} hits={} misses={}",
        cache.entries,
        cache.bytes,
        cache.hits,
        cache.misses
    ));
    firmware::lab_marker(
        "menu-ready",
        &alloc::format!(
            "us={menu_ready_us} arch={} targets={}",
            arch_name(arch),
            picker.visible.len()
        ),
    );
    let mut last_frame = FrameKey::of(&state, layout, opts, &hit_map);
    let mut pending = early;
    if state.countdown_ms == Some(0)
        && let Some(index) = picker.entry_for_card(state.selected)
    {
        boot_entry(
            &mut platform,
            &mut picker,
            index,
            &mut state,
            first_frame_us,
            &mut fb,
            gop.as_mut(),
            &mut text,
            opts.high_contrast,
            opts.tinted,
        );
    }

    let mut last_us = platform.clock.elapsed_us();
    loop {
        let old_appearance = (state.dark, opts.high_contrast, opts.tinted);
        let now = platform.clock.elapsed_us();
        let dt_ms = u32::try_from(now.saturating_sub(last_us) / 1_000)
            .unwrap_or(1000)
            .min(1000);
        last_us = now;
        let key = pending.take().or_else(poll_key);
        let sample = mouse.poll(width, height);
        if sample.active {
            state.cursor = Some((sample.x, sample.y));
        }

        // Handle modular UI hotkeys (`v` detail, `l` layout preset, `h`/`?` hints).
        let mut consumed_key = false;
        if let Some(Key::Char(ch)) = key {
            match ch {
                'v' | 'V' => {
                    opts.detail = opts.detail.toggle();
                    opts.overflow_drive = None;
                    consumed_key = true;
                }
                'l' | 'L' => {
                    layout = layout.next();
                    opts.overflow_drive = None;
                    opts.scroll_x = 0;
                    opts.scroll_y = 0;
                    consumed_key = true;
                }
                '?' | 'h' | 'H' => {
                    opts.show_hints = !opts.show_hints;
                    consumed_key = true;
                }
                'g' | 'G' => {
                    opts.tinted = !opts.tinted;
                    consumed_key = true;
                }
                _ => {}
            }
        }

        let effective_key = if consumed_key { None } else { key };
        let cards = picker.visible.len();
        let mut input = None;
        let mut force_redraw = false;

        if layout != LayoutMode::Classic && state.screen == Screen::Menu && sample.clicked {
            match hit_map.hit_test_experimental(sample.x, sample.y) {
                ExperimentalHit::Card(idx) => {
                    opts.overflow_drive = None;
                    if idx == state.selected {
                        input = Some(Input::Activate);
                    } else {
                        state.selected = idx;
                        state.focus = Focus::Cards;
                        state.countdown_ms = None;
                        force_redraw = true;
                    }
                }
                ExperimentalHit::Action(act) => {
                    opts.overflow_drive = None;
                    state.focus = Focus::Actions;
                    state.action = act;
                    input = Some(Input::Activate);
                }
                ExperimentalHit::AbortAutoboot => {
                    state.countdown_ms = None;
                    force_redraw = true;
                }
                ExperimentalHit::SetDetail(detail) => {
                    opts.detail = detail;
                    opts.overflow_drive = None;
                    force_redraw = true;
                }
                ExperimentalHit::ToggleHints => {
                    opts.show_hints = !opts.show_hints;
                    force_redraw = true;
                }
                ExperimentalHit::ToggleTheme => {
                    state.dark = !state.dark;
                    force_redraw = true;
                }
                ExperimentalHit::ToggleTint => {
                    opts.tinted = !opts.tinted;
                    force_redraw = true;
                }
                ExperimentalHit::ToggleOverflow(drive) => {
                    opts.overflow_drive = if opts.overflow_drive == Some(drive) {
                        None
                    } else {
                        Some(drive)
                    };
                    force_redraw = true;
                }
                ExperimentalHit::CloseOverflow => {
                    opts.overflow_drive = None;
                    force_redraw = true;
                }
                ExperimentalHit::ScrollDelta(delta) => {
                    opts.scroll_y = apply_scroll(opts.scroll_y, delta, hit_map.max_scroll_y);
                    force_redraw = true;
                }
                ExperimentalHit::ScrollTo(pos) => {
                    opts.scroll_y = pos.min(hit_map.max_scroll_y);
                    force_redraw = true;
                }
                ExperimentalHit::ScrollXDelta(delta) => {
                    opts.scroll_x = apply_scroll(opts.scroll_x, delta, hit_map.max_scroll_x);
                    force_redraw = true;
                }
                ExperimentalHit::ScrollXTo(pos) => {
                    opts.scroll_x = pos.min(hit_map.max_scroll_x);
                    force_redraw = true;
                }
                ExperimentalHit::None => {}
            }
        }

        if input.is_none() {
            let pointer = if layout == LayoutMode::Classic || state.screen != Screen::Menu {
                Pointer {
                    x: sample.x,
                    y: sample.y,
                    moved: sample.moved,
                    clicked: sample.clicked,
                }
            } else {
                Pointer::default()
            };
            input = menu_input(
                effective_key,
                &pointer,
                width,
                height,
                cards,
                state.selected,
            );
        }

        if effective_key.is_some() {
            match input {
                Some(Input::Activate) => mark("key ret"),
                Some(Input::Theme) => mark("key t"),
                Some(Input::Recovery) => mark("key c"),
                _ => {}
            }
        }

        let cols = if layout == LayoutMode::Classic {
            layout_menu(width, height, cards, 3, state.selected).cols
        } else {
            hit_map.cols.max(1)
        };
        let outcome = step(&mut state, input, cards, cols, dt_ms);
        let appearance = (state.dark, opts.high_contrast, opts.tinted);
        if old_appearance != appearance
            && let Some(disk) = platform.disks.iter().find(|disk| disk.boot)
            && components::save_appearance(
                &disk.volume,
                &AppearanceConfig::new(appearance.0, appearance.1, appearance.2),
            )
            .is_err()
        {
            mark("could not save appearance");
        }
        match outcome {
            Outcome::Boot => {
                if let Some(index) = picker.entry_for_card(state.selected) {
                    boot_entry(
                        &mut platform,
                        &mut picker,
                        index,
                        &mut state,
                        first_frame_us,
                        &mut fb,
                        gop.as_mut(),
                        &mut text,
                        opts.high_contrast,
                        opts.tinted,
                    );
                    force_redraw = true;
                }
            }
            Outcome::Recovery => match recovery_position(&picker.entries) {
                Some(index) => {
                    boot_entry(
                        &mut platform,
                        &mut picker,
                        index,
                        &mut state,
                        first_frame_us,
                        &mut fb,
                        gop.as_mut(),
                        &mut text,
                        opts.high_contrast,
                        opts.tinted,
                    );
                    force_redraw = true;
                }
                None => {
                    state.screen = Screen::Error;
                    state.message = String::from(NO_RECOVERY_MESSAGE);
                    force_redraw = true;
                }
            },
            Outcome::Action(0) => match firmware::reboot_to_firmware_ui() {
                Ok(()) => {}
                Err(message) => {
                    state.screen = Screen::Error;
                    state.message = String::from(message);
                    force_redraw = true;
                }
            },
            Outcome::Action(1) => firmware::reboot(),
            Outcome::Action(2) => firmware::shutdown(),
            Outcome::Action(_) | Outcome::Exit | Outcome::None => {}
        }
        if state.countdown_ms.is_none() && opts.cloud_checking {
            opts.cloud_checking = false;
            force_redraw = true;
        }
        let frame_key = FrameKey::of(&state, layout, opts, &hit_map);
        let experimental = layout != LayoutMode::Classic && state.screen == Screen::Menu;
        if force_redraw || frame_key != last_frame {
            hit_map = paint_frame(
                &mut base_fb,
                layout,
                &spec,
                &picker,
                &facts,
                &state,
                opts,
                first_frame_us,
                discovery_us,
                Some(menu_ready_us),
                &mut text,
            );
            fb.px.copy_from_slice(&base_fb.px);
            if experimental && let Some((cx, cy)) = state.cursor {
                draw_hardware_cursor(&mut fb, cx, cy, state.dark, opts.high_contrast, opts.tinted);
            }
            drawn_cursor = state.cursor;
            if let Some(screen) = gop.as_mut() {
                screen.present(&fb);
            }
            last_frame = FrameKey::of(&state, layout, opts, &hit_map);
        } else if experimental && state.cursor != drawn_cursor {
            // Fast O(cursor_area) cursor overlay update: zero full-screen
            // software repaint and dirty-band GOP.Blt of only the cursor box.
            if let Some(prev) = drawn_cursor {
                copy_cursor_patch(&mut fb, &base_fb, prev);
            }
            if let Some((cx, cy)) = state.cursor {
                draw_hardware_cursor(&mut fb, cx, cy, state.dark, opts.high_contrast, opts.tinted);
            }
            drawn_cursor = state.cursor;
            if let Some(screen) = gop.as_mut() {
                screen.present(&fb);
            }
        }
        if !sample.moved && key.is_none() {
            boot::stall(Duration::from_millis(8));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_frame(
    fb: &mut Framebuffer,
    layout: LayoutMode,
    spec: &sbm_gfx::hardware::SystemSpec,
    picker: &Picker,
    facts: &Facts,
    state: &MenuState,
    opts: ExperimentalOptions,
    first_frame_us: u64,
    discovery_us: u64,
    menu_ready_us: Option<u64>,
    text: &mut TextRenderer<'_>,
) -> LayoutHitMap {
    let hit_map = if layout != LayoutMode::Classic && state.screen == Screen::Menu {
        paint_experimental_base(fb, layout, spec, state, opts, text)
    } else {
        paint_current_with(
            fb,
            &picker.entries,
            &picker.visible,
            state,
            &diag_lines(picker, facts, first_frame_us, discovery_us, menu_ready_us),
            opts.high_contrast,
            opts.tinted,
            text,
        );
        LayoutHitMap::default()
    };
    if state.screen == Screen::Menu {
        paint_component_badges(fb, text, facts);
    }
    hit_map
}

fn paint_component_badges(fb: &mut Framebuffer, text: &mut TextRenderer<'_>, facts: &Facts) {
    let ink = Rgba::rgb(33, 29, 17);
    let background = Rgba::rgb(255, 221, 142);
    let mut right = fb.width.saturating_sub(8);
    for label in [
        facts.trial.then_some("TRIAL"),
        facts.dev_signed.then_some("DEV-SIGNED"),
        facts.ui_fallback,
    ]
    .into_iter()
    .flatten()
    {
        let width = (text.measure_advance(label, TextRole::Caption) as u32).saturating_add(16);
        if let Some(x) = right.checked_sub(width) {
            sbm_gfx::fill_rounded_rect(fb, x, 8, width, 24, 6, background);
            text.draw_top(fb, label, x + 8, 10, TextRole::Caption, ink);
            right = x.saturating_sub(6);
        }
    }
}

fn apply_scroll(current: u32, delta: i32, max: u32) -> u32 {
    if delta < 0 {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        current.saturating_add(delta as u32).min(max)
    }
}

/// Prepare (checks, verification, persistence, handoff), then `LoadImage`
/// and `StartImage`. Any problem ends on the error screen; nothing else is
/// started in its place.
#[allow(clippy::too_many_arguments)]
fn boot_entry(
    platform: &mut UefiPlatform,
    picker: &mut Picker,
    index: usize,
    state: &mut MenuState,
    first_frame_us: u64,
    fb: &mut Framebuffer,
    gop: Option<&mut Gop>,
    text: &mut TextRenderer<'_>,
    high_contrast: bool,
    tinted: bool,
) {
    state.countdown_ms = None;
    let (target_name, efi_path, is_recovery) = picker
        .entries
        .get(index)
        .map(|entry| {
            let target = &entry.item.target;
            (
                target.display_name.clone(),
                target.efi_path.clone().unwrap_or_default(),
                target.kind == sbm_types::BootTargetKind::SbmCore,
            )
        })
        .unwrap_or_else(|| (String::from("Operating System"), String::new(), false));
    let mut progress_ui = progress::LaunchProgress::new(
        fb,
        gop,
        text,
        platform.clock,
        state.dark,
        high_contrast,
        tinted,
        &target_name,
        &efi_path,
    );
    progress_ui.update(
        5,
        if is_recovery {
            "Preparing Recovery Linux..."
        } else {
            "Preparing boot entry..."
        },
        Some(&alloc::format!("Selected target: {target_name}")),
    );
    // SAFETY: `progress_ui` remains pinned on this stack frame and is not
    // touched directly until `_guard` drops at the end of this block.
    let message = {
        let _guard = unsafe { progress::ScopeGuard::install(&mut progress_ui) };
        match picker.prepare(platform, index, first_frame_us) {
            Err(message) => Some(message),
            Ok(plan) => {
                progress::wait(LoadingPhase::FirmwareLoad, "Calling UEFI LoadImage");
                let device_path = platform.disks[plan.volume].volume.device_path().to_vec();
                let _ = boot::set_watchdog_timer(0, 0, None);
                let result = chainload(
                    &device_path,
                    &plan.path,
                    plan.load_options.as_deref(),
                    &mut || {
                        picker.loaded(platform, &plan);
                        if is_recovery && let Some(meta) = &platform.boot_trial {
                            mark(if components::confirm_boot_trial(meta) {
                                "boot trial confirmed"
                            } else {
                                "could not confirm boot trial"
                            });
                        }
                        progress::wait(LoadingPhase::Handoff, "Invoking UEFI StartImage");
                    },
                );
                for disk in &platform.disks {
                    disk.volume.forget_root();
                }
                if let LaunchResult::Returned { status, .. } = &result {
                    firmware::lab_marker("chainload-returned", &alloc::format!("status={status}"));
                }
                picker.finish(platform, &plan, &result)
            }
        }
    };
    match message {
        Some(message) => {
            state.screen = Screen::Error;
            state.message = message;
        }
        None => {
            state.screen = Screen::Menu;
            state.message.clear();
        }
    }
    let _ = boot::set_watchdog_timer(0, 0, None);
}

fn diag_lines(
    picker: &Picker,
    facts: &Facts,
    first_us: u64,
    discovery_us: u64,
    menu_us: Option<u64>,
) -> Vec<String> {
    sbm_menu::diag_lines(
        &picker.entries,
        &DiagFacts {
            firmware: &facts.firmware,
            arch: cpu_arch(),
            secure_boot: facts.secure_boot,
            display: facts.display.as_deref(),
            ram_mib: facts.ram_mib,
            first_frame_us: first_us,
            discovery_us,
            menu_us,
            integrity: picker.integrity_note.as_deref(),
        },
    )
}

fn self_skip(host: &HostImage, arch: CpuArch) -> Vec<String> {
    let standard = match arch {
        CpuArch::X86_64 => Some("\\EFI\\BOOT\\BOOTX64.EFI"),
        CpuArch::Aarch64 => Some("\\EFI\\BOOT\\BOOTAA64.EFI"),
        CpuArch::Ia32 => Some("\\EFI\\BOOT\\BOOTIA32.EFI"),
        CpuArch::Riscv64 => None,
    };
    let mut skip = [
        r"\EFI\SBM\COMPONENTS\",
        r"\EFI\SBM\SBM-*",
        r"\EFI\BOOT\BOOTX64.EFI",
        r"\EFI\BOOT\BOOTAA64.EFI",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    match &host.path {
        Some(path) => {
            skip.push(normalize(path));
            let name = path.rsplit('\\').next().unwrap_or("");
            if let Some(standard) = standard
                && standard
                    .rsplit('\\')
                    .next()
                    .is_some_and(|file| file.eq_ignore_ascii_case(name))
                && !skip.iter().any(|item| item.eq_ignore_ascii_case(standard))
            {
                skip.push(String::from(standard));
            }
        }
        None => skip.extend(standard.map(String::from)),
    }
    skip
}

fn network_present() -> bool {
    firmware::protocol_present::<SimpleNetwork>()
}

fn conventional_pages() -> Option<u64> {
    use uefi::mem::memory_map::{MemoryMap, MemoryType};
    let map = boot::memory_map(MemoryType::LOADER_DATA).ok()?;
    let mut pages = 0u64;
    for descriptor in map.entries() {
        if descriptor.ty == MemoryType::CONVENTIONAL {
            pages = pages.saturating_add(descriptor.page_count);
        }
    }
    Some(pages)
}
