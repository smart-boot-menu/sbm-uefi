//! Bridges real UEFI firmware/storage discovery and `\EFI\SBM\bundle.json`
//! UI configuration into `sbm_gfx::hardware::SystemSpec` and pluggable UI
//! presets (Hardware Dashboard Compact/Detailed, Schematic, Storage, Classic,
//! or custom EFI UI chainload).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use sbm_boot::{Volume, normalize, selectable};
use sbm_gfx::LogoImage;
use sbm_gfx::hardware::{
    BootTargetView, CpuSpec, DiskRegion, DisplaySpec, FirmwareSpec, LayoutMode, MemorySpec,
    NicSpec, PartitionKind, PartitionView, ProbeState, RegionKind, SecureBootSummary, SecuritySpec,
    StorageDetail, StorageDevice, SystemSpec,
};
use sbm_menu::flow::Picker;
use sbm_menu::{MenuEntry, arch_name};
use sbm_types::{BootTargetKind, CpuArch, OsFamily, SecureBootState};

use crate::firmware;
use crate::volume::Disk;

/// Runtime UI configuration loaded from `\EFI\SBM\bundle.json` on the boot ESP.
#[derive(Clone, Debug)]
pub struct UiConfig {
    pub layout: LayoutMode,
    pub detail: StorageDetail,
    pub dark: bool,
    pub custom_ui_efi: Option<String>,
    /// Check cloud/remote directive before booting fallback target (default `true`).
    pub cloud_check: bool,
    /// Timeout in seconds for cloud check before booting fallback target (default `10`).
    pub cloud_timeout_seconds: u16,
    /// Local autoboot timer in seconds when cloud check is bypassed (default `5`).
    pub local_timeout_seconds: u16,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            layout: LayoutMode::Bento,
            detail: StorageDetail::Compact,
            dark: true,
            custom_ui_efi: None,
            cloud_check: true,
            cloud_timeout_seconds: 10,
            local_timeout_seconds: 5,
        }
    }
}

/// Read `\EFI\SBM\bundle.json` from the boot ESP when present.
pub fn load_ui_config(disks: &[Disk]) -> UiConfig {
    let mut cfg = UiConfig::default();
    let Some(boot_disk) = disks.iter().find(|d| d.boot) else {
        return cfg;
    };
    let bytes = match boot_disk.volume.read(r"\EFI\SBM\bundle.json") {
        Ok(b) => b,
        Err(_) => return cfg,
    };
    let Ok(text) = core::str::from_utf8(&bytes) else {
        return cfg;
    };

    if let Some(ui) = json_string_field(text, "ui") {
        match ui.trim().to_ascii_lowercase().as_str() {
            "classic" => {
                cfg.layout = LayoutMode::Classic;
                cfg.detail = StorageDetail::Compact;
            }
            "hardware" | "hardware-compact" | "bento" | "bento-compact" => {
                cfg.layout = LayoutMode::Bento;
                cfg.detail = StorageDetail::Compact;
            }
            "hardware-detailed" | "bento-detailed" | "detailed" => {
                cfg.layout = LayoutMode::Bento;
                cfg.detail = StorageDetail::Detailed;
            }
            "schematic" => {
                cfg.layout = LayoutMode::Schematic;
                cfg.detail = StorageDetail::Compact;
            }
            "storage" => {
                cfg.layout = LayoutMode::Storage;
                cfg.detail = StorageDetail::Detailed;
            }
            _ => {}
        }
    }

    if let Some(theme) = json_string_field(text, "default_theme") {
        if theme.eq_ignore_ascii_case("light") {
            cfg.dark = false;
        } else if theme.eq_ignore_ascii_case("dark") {
            cfg.dark = true;
        }
    }

    if let Some(custom) = json_string_field(text, "custom_ui_efi") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            cfg.custom_ui_efi = Some(normalize(trimmed));
        }
    }

    if let Some(mode) = json_string_field(text, "boot_mode") {
        match mode.trim().to_ascii_lowercase().as_str() {
            "local" | "bypass" | "bypass-cloud" | "offline" => cfg.cloud_check = false,
            "cloud" | "remote" => cfg.cloud_check = true,
            _ => {}
        }
    }
    if let Some(sec) = json_u16_field(text, "cloud_timeout_seconds") {
        cfg.cloud_timeout_seconds = sec.min(120);
    }
    if let Some(sec) = json_u16_field(text, "local_timeout_seconds") {
        cfg.local_timeout_seconds = sec.min(120);
    }

    cfg
}

/// Construct a real hardware `SystemSpec` from UEFI firmware probes, CPUID,
/// discovered volumes, and cached QOI badges under `\EFI\SBM\cache\logos\`.
#[allow(clippy::too_many_arguments)]
pub fn build_uefi_system_spec(
    disks: &[Disk],
    picker: &Picker,
    arch: CpuArch,
    width: u32,
    height: u32,
    ram_mib: Option<u64>,
    secure_boot: SecureBootState,
    tpm_present: bool,
    network_present: bool,
) -> SystemSpec {
    let cpu_model = firmware::cpu_brand_string();
    let mut gpus = firmware::pci_gpu_labels();
    if gpus.is_empty()
        && let Some(inferred) = cpu_model.as_deref().and_then(infer_integrated_gpu_label)
    {
        gpus.push(inferred);
    }
    let primary_gpu = gpus.first().map(String::as_str);
    let (cpu_logo, gpu_logo) =
        load_cached_qoi_logos(disks, cpu_model.as_deref(), primary_gpu);

    let gpu_probe = if gpus.is_empty() {
        ProbeState::Unavailable
    } else {
        ProbeState::Ready(gpus)
    };

    let cpu_probe = ProbeState::Ready(CpuSpec {
        model: cpu_model,
        arch: arch_name(arch).to_string(),
        cores: None,
    });

    let memory_probe = match ram_mib {
        Some(mib) if mib > 0 => ProbeState::Ready(MemorySpec { total_mib: mib }),
        _ => ProbeState::Unavailable,
    };

    let sb_summary = match secure_boot {
        SecureBootState::Enabled => SecureBootSummary::Enabled,
        SecureBootState::Disabled => SecureBootSummary::Disabled,
        SecureBootState::SetupMode => SecureBootSummary::SetupMode,
        SecureBootState::Unsupported => SecureBootSummary::Unsupported,
    };

    let network_probe = if network_present {
        ProbeState::Ready(vec![NicSpec {
            name: String::from("UEFI Net"),
            wireless: false,
            up: true,
            address: None,
        }])
    } else {
        ProbeState::Unavailable
    };

    let storage = build_storage_devices(disks, &picker.entries, &picker.visible);

    let host_label = format!("{} UEFI", firmware::firmware_vendor_name());

    SystemSpec {
        host_label,
        sbm_version: String::from(env!("SBM_VERSION")),
        cpu: cpu_probe,
        cpu_logo,
        memory: memory_probe,
        board: ProbeState::Unavailable,
        gpu: gpu_probe,
        gpu_logo,
        firmware: ProbeState::Ready(FirmwareSpec {
            vendor: Some(firmware::firmware_vendor_name()),
            version: firmware::firmware_revision_text(),
            arch: arch_name(arch).to_string(),
        }),
        display: DisplaySpec { width, height },
        security: ProbeState::Ready(SecuritySpec {
            secure_boot: sb_summary,
            tpm_present: Some(tpm_present),
        }),
        network: network_probe,
        storage: ProbeState::Ready(storage),
        policy_note: picker.integrity_note.clone(),
        discovery_status: None,
    }
}

fn build_storage_devices(
    disks: &[Disk],
    entries: &[MenuEntry],
    visible: &[usize],
) -> Vec<StorageDevice> {
    let mut devices = Vec::new();
    for (disk_idx, disk) in disks.iter().enumerate() {
        let mut targets = Vec::new();
        for (card_index, &entry_idx) in visible.iter().enumerate() {
            let entry = &entries[entry_idx];
            if entry.disk != disk_idx {
                continue;
            }
            let target = &entry.item.target;
            let family = match target.os_family {
                OsFamily::Windows => "Windows",
                OsFamily::Linux => "Linux",
                OsFamily::MacOs => "macOS",
                OsFamily::Bsd => "BSD",
                OsFamily::Recovery => "Recovery",
                OsFamily::FirmwareUtility | OsFamily::Other => "UEFI",
            };
            let is_recovery =
                target.kind == BootTargetKind::SbmCore || target.os_family == OsFamily::Recovery;
            let healthy = selectable(&entry.item);
            let loader_file = target
                .efi_path
                .as_deref()
                .and_then(|p| p.rsplit(['\\', '/']).next())
                .unwrap_or("efi")
                .to_string();
            targets.push(BootTargetView {
                card_index,
                title: target.display_name.clone(),
                family: String::from(family),
                hint: target
                    .icon_hint
                    .clone()
                    .unwrap_or_else(|| family.to_ascii_lowercase()),
                loader_file,
                esp_part: Some(1),
                os_part: Some(1),
                healthy,
                is_recovery,
                note: if healthy {
                    None
                } else {
                    Some(String::from("CORRUPT"))
                },
            });
        }

        // Only surface drives that host at least one boot target or are the boot USB.
        if targets.is_empty() && !disk.boot {
            continue;
        }

        let removable = disk.volume.removable();
        let bus = disk.volume.bus().to_string();
        let sector_size = disk.volume.sector_size().max(512);
        let start_lba = disk.volume.start_lba().max(2048);
        let sector_count = disk.volume.sector_count().max(131_072);
        let end_lba = start_lba.saturating_add(sector_count);
        let size_bytes = sector_count.saturating_mul(u64::from(sector_size));

        let designator = if removable {
            format!("USB{}", devices.len())
        } else {
            format!("D{}", devices.len())
        };
        let device_name = if disk.boot {
            String::from("SBM Boot Media")
        } else if removable {
            format!("Removable {} #{}", bus, disk_idx + 1)
        } else {
            format!("Internal {} #{}", bus, disk_idx + 1)
        };
        let part_kind = if disk.boot {
            PartitionKind::Recovery
        } else if targets.iter().any(|t| t.family == "Windows") {
            PartitionKind::Windows
        } else if targets.iter().any(|t| t.family == "Linux") {
            PartitionKind::Linux
        } else {
            PartitionKind::Esp
        };

        let partition = PartitionView {
            index: 1,
            label: if disk.boot {
                String::from("SBM ESP")
            } else {
                String::from(disk.volume.label())
            },
            kind: part_kind,
            fs: Some(String::from("FAT32")),
            free_bytes: None,
            encrypted: None,
            is_recovery: disk.boot,
            detected_os: targets.first().map(|t| t.title.clone()),
            loader_count: targets.len(),
            boot_targets: targets,
        };

        devices.push(StorageDevice {
            designator,
            device_name,
            bus,
            removable,
            model: Some(short_guid(disk.volume.partition_guid())),
            size_bytes,
            sector_size,
            total_sectors: end_lba,
            regions: vec![DiskRegion {
                start_lba,
                end_lba,
                size_bytes,
                kind: RegionKind::Partition(partition),
            }],
        });
    }
    devices
}

fn short_guid(guid: &str) -> String {
    if guid.len() > 13 {
        format!("GPT {}…", &guid[..8])
    } else {
        format!("GPT {guid}")
    }
}

fn infer_integrated_gpu_label(cpu_model: &str) -> Option<String> {
    let lower = cpu_model.to_ascii_lowercase();
    if let Some(pos) = lower.find("radeon") {
        return Some(format!("AMD {}", cpu_model[pos..].trim()));
    }
    if lower.contains("intel") {
        return Some(String::from("Intel Integrated Graphics"));
    }
    None
}

/// Strictly match cached `.qoi` badges against the actual detected CPU and GPU.
/// Never displays a mismatched vendor/model badge: when no bundled logo matches,
/// returns `None` so `sbm-gfx` renders its built-in generic vector CPU/GPU icon.
fn load_cached_qoi_logos(
    disks: &[Disk],
    cpu_model: Option<&str>,
    gpu_label: Option<&str>,
) -> (Option<LogoImage>, Option<LogoImage>) {
    let Some(boot_disk) = disks.iter().find(|d| d.boot) else {
        return (None, None);
    };
    let vol = &boot_disk.volume;

    // Explicit per-host overrides (`cpu.qoi` / `gpu.qoi`) win when present.
    let explicit_cpu = read_qoi(vol, r"\EFI\SBM\cache\logos\cpu.qoi")
        .or_else(|| read_qoi(vol, r"\EFI\SBM\logos\cpu.qoi"));
    let explicit_gpu = read_qoi(vol, r"\EFI\SBM\cache\logos\gpu.qoi")
        .or_else(|| read_qoi(vol, r"\EFI\SBM\logos\gpu.qoi"));
    if explicit_cpu.is_some() && explicit_gpu.is_some() {
        return (explicit_cpu, explicit_gpu);
    }

    let cpu_lower = normalize_hw_label(cpu_model.unwrap_or(""));
    let gpu_lower = normalize_hw_label(gpu_label.unwrap_or(""));

    let mut best_cpu: Option<(u32, String)> = None;
    let mut best_gpu: Option<(u32, String)> = None;

    for dir in [r"\EFI\SBM\cache\logos", r"\EFI\SBM\logos"] {
        let Ok(entries) = vol.list(dir) else {
            continue;
        };
        for entry in entries {
            if entry.is_dir {
                continue;
            }
            let lower = entry.name.to_ascii_lowercase();
            let Some(stem) = lower.strip_suffix(".qoi") else {
                continue;
            };
            if stem == "cpu" || stem == "gpu" {
                continue;
            }
            let path = format!("{dir}\\{}", entry.name);
            if explicit_cpu.is_none()
                && let Some(score) = match_cpu_logo_score(stem, &cpu_lower)
                && best_cpu.as_ref().is_none_or(|(s, _)| score > *s)
            {
                best_cpu = Some((score, path.clone()));
            }
            if explicit_gpu.is_none()
                && let Some(score) = match_gpu_logo_score(stem, &gpu_lower)
                && best_gpu.as_ref().is_none_or(|(s, _)| score > *s)
            {
                best_gpu = Some((score, path));
            }
        }
    }

    let cpu_logo = explicit_cpu.or_else(|| best_cpu.and_then(|(_, path)| read_qoi(vol, &path)));
    let gpu_logo = explicit_gpu.or_else(|| best_gpu.and_then(|(_, path)| read_qoi(vol, &path)));
    (cpu_logo, gpu_logo)
}

/// Normalize hardware brand strings so trademark markers like `Intel(R) Core(TM) i5-10300H`
/// cleanly match token phrases such as `core i5`.
fn normalize_hw_label(raw: &str) -> String {
    let lower = raw
        .to_ascii_lowercase()
        .replace("(r)", " ")
        .replace("(tm)", " ")
        .replace("(c)", " ");
    let mut out = String::with_capacity(lower.len());
    let mut prev_space = false;
    for ch in lower.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Score a bundled `.qoi` logo stem against the detected CPU brand string.
/// Returns `None` unless every vendor, family, tier, and series token in the
/// logo stem is genuinely present in `cpu_lower`.
fn match_cpu_logo_score(stem: &str, cpu_lower: &str) -> Option<u32> {
    if cpu_lower.is_empty() {
        return None;
    }
    // Reject GPU-only logos from ever matching the CPU slot.
    if stem.contains("radeon")
        || stem.contains("geforce")
        || stem.contains("rtx")
        || stem.contains("gtx")
        || stem.contains("graphics")
        || stem.contains("iris")
        || stem.contains("uhd")
        || stem.contains("arc")
    {
        return None;
    }

    let tokens: Vec<&str> = stem.split(['-', '_']).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return None;
    }

    // Check vendor prefix match first.
    match tokens[0] {
        "amd" => {
            if !cpu_lower.contains("amd")
                && !cpu_lower.contains("ryzen")
                && !cpu_lower.contains("epyc")
            {
                return None;
            }
        }
        "intel" => {
            if !cpu_lower.contains("intel")
                && !cpu_lower.contains("core")
                && !cpu_lower.contains("xeon")
            {
                return None;
            }
        }
        "apple" => {
            if !cpu_lower.contains("apple") {
                return None;
            }
        }
        "qualcomm" | "snapdragon" => {
            if !cpu_lower.contains("snapdragon") && !cpu_lower.contains("qualcomm") {
                return None;
            }
        }
        _ => return None,
    }

    // Verify every subsequent token (family, tier, series) strictly matches.
    let mut score = 100u32;
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i];
        // Pair family + tier tokens (e.g. `ryzen` + `9` -> `"ryzen 9"`, `core` + `i7` -> `"i7"`).
        if (tok == "ryzen" || tok == "core" || tok == "ultra") && i + 1 < tokens.len() {
            let next = tokens[i + 1];
            if matches!(next, "3" | "5" | "7" | "9" | "i3" | "i5" | "i7" | "i9") {
                let phrase = format!("{tok} {next}");
                let compact = format!("{tok}-{next}");
                if !cpu_lower.contains(&phrase) && !cpu_lower.contains(&compact) {
                    return None;
                }
                score = score.saturating_add(120);
                i += 2;
                continue;
            }
        }
        // Series number like `7000`, `8000`, `9000`, `13th`, `14th`:
        if tok.len() == 4 && tok.ends_with("000") && tok.bytes().all(|b| b.is_ascii_digit()) {
            let lead = &tok[..1];
            let space_lead = format!(" {lead}");
            if !cpu_lower.contains(tok) && !cpu_lower.contains(&space_lead) {
                return None;
            }
            score = score.saturating_add(100);
        } else if !cpu_lower.contains(tok) {
            return None;
        } else {
            score = score.saturating_add(60);
        }
        i += 1;
    }

    Some(score)
}

/// Score a bundled `.qoi` logo stem against the detected GPU label.
/// Returns `None` unless the logo genuinely matches the detected GPU.
fn match_gpu_logo_score(stem: &str, gpu_lower: &str) -> Option<u32> {
    if gpu_lower.is_empty() {
        return None;
    }
    let is_gpu_logo = stem.contains("radeon")
        || stem.contains("geforce")
        || stem.contains("rtx")
        || stem.contains("gtx")
        || stem.contains("graphics")
        || stem.contains("iris")
        || stem.contains("uhd")
        || stem.contains("arc");
    if !is_gpu_logo {
        return None;
    }

    let tokens: Vec<&str> = stem.split(['-', '_']).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return None;
    }

    let mut score = 100u32;
    for &tok in &tokens {
        if tok == "graphics" {
            // Optional descriptive word; match if present, don't fail if omitted on e.g. "Radeon 780M".
            if gpu_lower.contains("graphics") {
                score = score.saturating_add(20);
            }
            continue;
        }
        if !gpu_lower.contains(tok) {
            return None;
        }
        score = score.saturating_add(80);
    }

    Some(score)
}

fn read_qoi(vol: &dyn Volume, path: &str) -> Option<LogoImage> {
    let bytes = vol.read_prefix(path, 256 * 1024).ok()?;
    LogoImage::from_qoi(&bytes)
}

/// Lightweight zero-dependency string field extractor for small flat JSON files
/// such as `\EFI\SBM\bundle.json`.
fn json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)?;
    let rest = &json[start + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let after = after.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = after.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn json_u16_field(json: &str, key: &str) -> Option<u16> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)?;
    let rest = &json[start + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}
