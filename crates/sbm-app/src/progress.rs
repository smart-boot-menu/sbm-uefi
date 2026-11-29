//! UEFI launch feedback with measured progress and explicit handoff status.
//!
//! UEFI boot services execute single-threaded on the BSP. During `boot_entry()`,
//! we install a scoped `LaunchProgress` context so synchronous milestones
//! (`UefiVolume::stream` 1 MiB SHA-256 chunks, handoff writes, `LoadImage`,
//! `StartImage`) repaint the framebuffer and flush via `GOP.Blt` in real time.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};

use sbm_gfx::{Framebuffer, LoadingPhase, TextRenderer, paint_loading_with};

use crate::firmware::Clock;
use crate::present::Screen as Gop;

struct SingleThreadedCell<T>(UnsafeCell<T>);

// SAFETY: UEFI boot services run single-threaded on the BSP and no timer/IRQ
// handler accesses the launch progress state.
unsafe impl<T> Sync for SingleThreadedCell<T> {}

static ACTIVE: SingleThreadedCell<Option<NonNull<LaunchProgress<'static, 'static>>>> =
    SingleThreadedCell(UnsafeCell::new(None));
static IN_PROGRESS_CALL: AtomicBool = AtomicBool::new(false);

pub struct LaunchProgress<'a, 'f> {
    fb: &'a mut Framebuffer,
    gop: Option<&'a mut Gop>,
    text: &'a mut TextRenderer<'f>,
    clock: Clock,
    start_us: u64,
    dark: bool,
    high_contrast: bool,
    tinted: bool,
    target_name: String,
    efi_path: String,
    pct: u8,
    logs: Vec<String>,
    stream_milestones: u8,
}

impl<'a, 'f> LaunchProgress<'a, 'f> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        fb: &'a mut Framebuffer,
        gop: Option<&'a mut Gop>,
        text: &'a mut TextRenderer<'f>,
        clock: Clock,
        dark: bool,
        high_contrast: bool,
        tinted: bool,
        target_name: &str,
        efi_path: &str,
    ) -> Self {
        let start_us = clock.elapsed_us();
        Self {
            fb,
            gop,
            text,
            clock,
            start_us,
            dark,
            high_contrast,
            tinted,
            target_name: String::from(target_name),
            efi_path: String::from(efi_path),
            pct: 0,
            logs: Vec::new(),
            stream_milestones: 0,
        }
    }

    pub fn update(&mut self, pct: u8, status: &str, log: Option<&str>) {
        self.pct = pct.max(self.pct).min(100);
        self.show(
            LoadingPhase::Progress {
                percent: self.pct,
                status,
            },
            log,
        );
    }

    fn push_log(&mut self, entry: &str) {
        let elapsed_us = self.clock.elapsed_us().saturating_sub(self.start_us);
        let cs = elapsed_us / 10_000;
        let line = alloc::format!("[{}.{:02}s] {entry}", cs / 100, cs % 100);
        self.logs.push(line);
        if self.logs.len() > 24 {
            self.logs.remove(0);
        }
    }

    fn show(&mut self, phase: LoadingPhase<'_>, log: Option<&str>) {
        if let Some(entry) = log {
            self.push_log(entry);
        }
        paint_loading_with(
            self.fb,
            self.dark,
            self.high_contrast,
            self.tinted,
            &self.target_name,
            &self.efi_path,
            phase,
            &self.logs,
            self.text,
        );
        if let Some(screen) = self.gop.as_mut() {
            screen.present(self.fb);
        }
    }

    fn handle_stream_chunk(&mut self, bytes_read: u64, file_size: u64) {
        // Ignore tiny config/JSON reads; only animate large binary/UKI streams.
        if file_size < 512 * 1024 {
            return;
        }
        let clamped = bytes_read.min(file_size);
        let ratio = ((clamped.saturating_mul(100)) / file_size.max(1)).min(100) as u8;
        let pct = 12u8.saturating_add(((u32::from(ratio) * 52) / 100) as u8);
        let read_str = format_mib_tenths(clamped);
        let total_str = format_mib_tenths(file_size);

        if self.stream_milestones & 0x01 == 0 {
            self.stream_milestones |= 0x01;
            self.push_log(&alloc::format!(
                "Streaming image for SHA-256 verification ({total_str} MiB)..."
            ));
        } else if (25..50).contains(&ratio) && self.stream_milestones & 0x02 == 0 {
            self.stream_milestones |= 0x02;
            self.push_log(&alloc::format!(
                "SHA-256 stream 25% ({read_str} / {total_str} MiB)"
            ));
        } else if (50..75).contains(&ratio) && self.stream_milestones & 0x04 == 0 {
            self.stream_milestones |= 0x04;
            self.push_log(&alloc::format!(
                "SHA-256 stream 50% ({read_str} / {total_str} MiB)"
            ));
        } else if (75..100).contains(&ratio) && self.stream_milestones & 0x08 == 0 {
            self.stream_milestones |= 0x08;
            self.push_log(&alloc::format!(
                "SHA-256 stream 75% ({read_str} / {total_str} MiB)"
            ));
        }

        self.update(
            pct,
            &alloc::format!("Verifying SHA-256: {read_str} / {total_str} MiB"),
            None,
        );
    }

    fn handle_mark(&mut self, text: &str) {
        if text.starts_with("verify_done ") && text.ends_with(" result=ok") {
            self.update(
                68,
                "Recording boot attempt & handoff...",
                Some("Image SHA-256 verified OK"),
            );
        } else if text.starts_with("handoff published ") {
            self.update(
                75,
                "Published UEFI handoff variables",
                Some("Published UEFI handoff variables"),
            );
        } else if text.starts_with("load-options ") {
            self.update(75, "Prepared OS load options", Some(text));
        } else if text.starts_with("chainload method=") {
            self.update(
                92,
                "UEFI LoadImage succeeded",
                Some("UEFI LoadImage succeeded"),
            );
        } else if text.starts_with("integrity firmware-verified") {
            self.update(
                96,
                "Secure Boot signature verified",
                Some("Secure Boot verified image"),
            );
        } else if text.starts_with("integrity firmware-not-verified") {
            self.update(
                96,
                "Firmware image loaded",
                Some("Image loaded (Secure Boot off)"),
            );
        }
    }
}

/// RAII guard that registers a `LaunchProgress` as active for the duration of
/// `boot_entry()` and guarantees deregistration on drop.
pub struct ScopeGuard;

impl ScopeGuard {
    /// Install `progress` as the active launch progress overlay.
    ///
    /// # Safety
    /// The caller must keep `progress` pinned in place and not access it directly
    /// until the returned `ScopeGuard` is dropped.
    pub unsafe fn install<'a, 'f>(progress: &mut LaunchProgress<'a, 'f>) -> Self {
        let ptr = NonNull::from(progress).cast::<LaunchProgress<'static, 'static>>();
        // SAFETY: Single-threaded UEFI BSP; cleared in `Drop`.
        unsafe {
            *ACTIVE.0.get() = Some(ptr);
        }
        Self
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        // SAFETY: Single-threaded UEFI BSP; removes the scoped pointer before
        // the stack-allocated `LaunchProgress` is dropped or reused.
        unsafe {
            *ACTIVE.0.get() = None;
        }
    }
}

fn with_active(f: impl FnOnce(&mut LaunchProgress<'static, 'static>)) {
    if IN_PROGRESS_CALL
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    // SAFETY: Single-threaded UEFI BSP; `ScopeGuard` guarantees validity while
    // `ACTIVE` is `Some`, and `IN_PROGRESS_CALL` prevents re-entrant aliasing.
    unsafe {
        if let Some(mut ptr) = *ACTIVE.0.get() {
            f(ptr.as_mut());
        }
    }
    IN_PROGRESS_CALL.store(false, Ordering::Release);
}

pub fn wait(phase: LoadingPhase<'_>, log: &str) {
    with_active(|p| p.show(phase, Some(log)));
}

pub fn on_stream_chunk(bytes_read: u64, file_size: u64) {
    with_active(|p| p.handle_stream_chunk(bytes_read, file_size));
}

pub fn on_mark(text: &str) {
    with_active(|p| p.handle_mark(text));
}

fn format_mib_tenths(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10) / (1024 * 1024);
    alloc::format!("{}.{}", tenths / 10, tenths % 10)
}
