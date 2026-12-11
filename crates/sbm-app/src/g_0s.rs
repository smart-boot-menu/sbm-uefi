//! `g-0s` (Good-OS) V1 MVP integration for `sbm-uefi`:
//! - Persists warm-reset `CrashLogHeader` (`G-0SLOG1`) payloads to `\EFI\SBM\g-0s-last-crash.jsonl`.
//! - Consumes one-shot `\EFI\SBM\sbm_trial_once.json` (atomically cleared BEFORE jump),
//!   cryptographically verifies `g-0s.img` (SHA-256 + Ed25519 + `ABI_SCHEMA_HASH`),
//!   arms the UEFI watchdog, and chainloads the `g-0s-uefi-stub` via `chainload::chainload`.

use sbm_boot::Volume;
use sbm_boot::g_0s::{
    G_0S_MAX_IMG_BYTES, G_0S_STUB_PATH_AA64, G_0S_STUB_PATH_X64, consume_trial_once,
    parse_pubkey_hex, persist_crash_log, verify_g_0s_img,
};
use sbm_menu::flow::LaunchResult;
use sbm_types::CpuArch;
use uefi::runtime::VariableVendor;
use uefi::{boot, cstr16, guid, runtime};

use crate::chainload::chainload;
use crate::firmware::mark;
use crate::volume::Disk;

const SBM_VENDOR: VariableVendor = VariableVendor(guid!("d8f4a21c-7b6e-4c91-9e32-8a5c1f0e3b40"));

/// Checks if a previous `g-0s` warm-reset left a `CrashLogHeader` address in
/// UEFI NVRAM (`SbmGoodOsCrashLogPhys`, 16 bytes: little-endian `phys: u64`, `len: u64`)
/// and persists any valid `G-0SLOG1` + CRC32C JSONL payload to `\EFI\SBM\g-0s-last-crash.jsonl`.
pub fn check_warm_crash_log(disks: &[Disk]) {
    let Some(boot_disk) = disks.iter().find(|d| d.boot) else {
        return;
    };
    let Ok((raw, _)) = runtime::get_variable_boxed(cstr16!("SbmGoodOsCrashLogPhys"), &SBM_VENDOR)
    else {
        return;
    };
    if raw.len() != 16 {
        return;
    }
    let phys = u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]);
    let len = u64::from_le_bytes([
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
    ]) as usize;
    if phys == 0 || !(48..=65536).contains(&len) {
        return;
    }
    // SAFETY: Address and bounded length (<= 64 KiB) come from SBM's own reserved crash-log
    // buffer recorded prior to warm reset; identity-mapped in UEFI boot services.
    let buf = unsafe { core::slice::from_raw_parts_mut(phys as *mut u8, len) };
    match persist_crash_log(&boot_disk.volume, buf) {
        Ok(true) => mark("g-0s crash_log persisted to \\EFI\\SBM\\g-0s-last-crash.jsonl"),
        Ok(false) => {}
        Err(err) => mark(&alloc::format!("g-0s crash_log persist error: {err:?}")),
    }
}

/// Checks for one-shot `\EFI\SBM\sbm_trial_once.json` on the boot ESP.
///
/// Safety invariant (RFC-0001 §2 / §10.2): `consume_trial_once` deletes the
/// flag on disk BEFORE returning, so any watchdog reset during the `g-0s`
/// trial automatically falls back to Linux `sbm-core` on the next boot.
pub fn try_launch_trial(disks: &[Disk], arch: CpuArch) {
    let Some(boot_disk) = disks.iter().find(|d| d.boot) else {
        return;
    };
    let req = match consume_trial_once(&boot_disk.volume) {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(err) => {
            mark(&alloc::format!(
                "g-0s trial skipped (fail-closed): {err:?}"
            ));
            return;
        }
    };

    let pinned = match req.pinned_pubkey_hex.as_deref() {
        Some(hex) => match parse_pubkey_hex(hex) {
            Some(pk) => Some(pk),
            None => {
                mark("g-0s trial rejected: malformed pinned_pubkey_hex");
                return;
            }
        },
        None => None,
    };

    let Ok(img_bytes) = boot_disk.volume.read_prefix(&req.img_path, G_0S_MAX_IMG_BYTES + 1) else {
        mark("g-0s trial rejected: failed to read g-0s.img");
        return;
    };
    let verified = match verify_g_0s_img(&img_bytes, pinned.as_ref()) {
        Ok(v) => v,
        Err(err) => {
            mark(&alloc::format!("g-0s trial verification failed: {err:?}"));
            return;
        }
    };
    mark(&alloc::format!(
        "g-0s trial verified boot_id=0x{:016x} components={} bytes={}",
        verified.boot_id,
        verified.component_count,
        verified.total_bytes
    ));

    let stub_path = if !req.stub_path.is_empty() {
        req.stub_path.as_str()
    } else {
        match arch {
            CpuArch::Aarch64 => G_0S_STUB_PATH_AA64,
            CpuArch::X86_64 => G_0S_STUB_PATH_X64,
            _ => {
                mark("g-0s trial skipped: unsupported arch");
                return;
            }
        }
    };

    let wdt_s = req.watchdog_timeout_s.clamp(5, 60) as usize;
    let _ = boot::set_watchdog_timer(wdt_s, 0x10000, None);
    let device_path = boot_disk.volume.device_path().to_vec();
    let res = chainload(&device_path, stub_path, None, &mut || {
        mark("g-0s trial stub loaded via exact device-path");
    });
    let _ = boot::set_watchdog_timer(0, 0, None);
    match res {
        LaunchResult::LoadFailed { status, .. } => {
            mark(&alloc::format!("g-0s trial stub load failed: {status}"));
        }
        LaunchResult::Returned { status, .. } => {
            mark(&alloc::format!("g-0s trial stub returned: {status}"));
        }
    }
}
