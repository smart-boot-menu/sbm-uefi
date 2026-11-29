use alloc::string::String;
use alloc::vec::Vec;
#[cfg(target_arch = "x86_64")]
use core::sync::atomic::AtomicU8;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sbm_menu::flow::HandoffVar;
use sbm_types::{CpuArch, FirmwarePlatform, PlatformCapabilities, SecureBootState};
use uefi::boot::{OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol};
use uefi::proto::ProtocolPointer;
use uefi::proto::console::serial::Serial;
use uefi::proto::pci::root_bridge::PciRootBridgeIo;
use uefi::proto::rng::Rng;
use uefi::runtime::{ResetType, VariableAttributes, VariableVendor};
use uefi::{CStr16, CString16, Handle, Status, boot, cstr16, guid, runtime, system};

static SERIAL_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static GRAPHICS_ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(target_arch = "x86_64")]
static DEBUGCON_STATE: AtomicU8 = AtomicU8::new(DEBUGCON_UNPROBED);
#[cfg(target_arch = "x86_64")]
const DEBUGCON_UNPROBED: u8 = 0;
#[cfg(target_arch = "x86_64")]
const DEBUGCON_ABSENT: u8 = 1;
#[cfg(target_arch = "x86_64")]
const DEBUGCON_PRESENT: u8 = 2;

#[derive(Clone, Copy)]
pub struct Clock {
    origin: u64,
    ticks_per_us: u64,
}

impl Clock {
    pub fn start() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            let hz = cntfrq();
            Self {
                origin: cntpct(),
                ticks_per_us: (hz / 1_000_000).max(1),
            }
        }
        #[cfg(target_arch = "x86_64")]
        {
            let origin = rdtsc();
            let before = rdtsc();
            boot::stall(core::time::Duration::from_millis(1));
            let after = rdtsc();
            Self {
                origin,
                ticks_per_us: (after.saturating_sub(before) / 1_000).max(1),
            }
        }
    }

    pub fn elapsed_us(&self) -> u64 {
        ticks().saturating_sub(self.origin) / self.ticks_per_us
    }

    pub fn hz(&self) -> u64 {
        self.ticks_per_us.saturating_mul(1_000_000)
    }
}

/// Return the hardware CPU brand string when exposed by CPUID (x86-64).
pub fn cpu_brand_string() -> Option<String> {
    #[cfg(target_arch = "x86_64")]
    {
        let max_ext = core::arch::x86_64::__cpuid(0x8000_0000).eax;
        if max_ext < 0x8000_0004 {
            return None;
        }
        let mut raw = [0u8; 48];
        for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004]
            .into_iter()
            .enumerate()
        {
            let res = core::arch::x86_64::__cpuid(leaf);
            let base = i * 16;
            raw[base..base + 4].copy_from_slice(&res.eax.to_le_bytes());
            raw[base + 4..base + 8].copy_from_slice(&res.ebx.to_le_bytes());
            raw[base + 8..base + 12].copy_from_slice(&res.ecx.to_le_bytes());
            raw[base + 12..base + 16].copy_from_slice(&res.edx.to_le_bytes());
        }
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let text = core::str::from_utf8(&raw[..end]).ok()?.trim();
        let mut collapsed = String::with_capacity(text.len());
        let mut prev_space = false;
        for ch in text.chars() {
            if ch.is_ascii_whitespace() {
                if !prev_space {
                    collapsed.push(' ');
                    prev_space = true;
                }
            } else {
                collapsed.push(ch);
                prev_space = false;
            }
        }
        (!collapsed.is_empty()).then_some(collapsed)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        None
    }
}

/// Enumerate real PCI display controllers (class 0x03) via UEFI PCI Root Bridge I/O.
/// Discrete GPUs are ordered ahead of integrated graphics so the primary badge matches
/// the dedicated GPU on hybrid laptops (e.g. Intel UHD + NVIDIA GeForce GTX 1650).
pub fn pci_gpu_labels() -> Vec<String> {
    let Ok(handles) = boot::find_handles::<PciRootBridgeIo>() else {
        return Vec::new();
    };
    let mut discrete: Vec<String> = Vec::new();
    let mut integrated: Vec<String> = Vec::new();
    let mut virtual_gpu: Vec<String> = Vec::new();

    for handle in handles {
        let Ok(mut root) = open_shared::<PciRootBridgeIo>(handle) else {
            continue;
        };
        let Ok(tree) = root.enumerate() else {
            continue;
        };
        for &addr in tree.iter() {
            let Ok(reg2) = root.pci().read_one::<u32>(addr.with_register(8)) else {
                continue;
            };
            let class = ((reg2 >> 24) & 0xff) as u8;
            if class != 0x03 {
                continue;
            }
            let Ok(reg0) = root.pci().read_one::<u32>(addr.with_register(0)) else {
                continue;
            };
            let vendor = (reg0 & 0xffff) as u16;
            let device = ((reg0 >> 16) & 0xffff) as u16;
            if vendor == 0xffff || vendor == 0x0000 {
                continue;
            }
            let (is_discrete, is_virtual, label) = classify_pci_gpu(vendor, device);
            let bucket = if is_virtual {
                &mut virtual_gpu
            } else if is_discrete {
                &mut discrete
            } else {
                &mut integrated
            };
            if !bucket.iter().any(|existing| existing == label) {
                bucket.push(String::from(label));
            }
        }
    }

    let mut out = Vec::new();
    out.extend(discrete);
    out.extend(integrated);
    if out.is_empty() {
        out.extend(virtual_gpu);
    }
    out
}

fn classify_pci_gpu(vendor: u16, device: u16) -> (bool, bool, &'static str) {
    match vendor {
        0x10de => {
            let name = match device {
                0x1f82 | 0x1f91 | 0x1f95 | 0x1f99 | 0x1f9d | 0x1f9f | 0x1fb8 | 0x1fb9 => {
                    "NVIDIA GeForce GTX 1650"
                }
                0x2182 | 0x2184 | 0x2191 | 0x21c4 | 0x21d1 => "NVIDIA GeForce GTX 1660",
                0x1c02..=0x1dff => "NVIDIA GeForce GTX 10 Series",
                0x1e00..=0x1f7f => "NVIDIA GeForce RTX 20 Series",
                0x2200..=0x25ff => "NVIDIA GeForce RTX 30 Series",
                0x2600..=0x28ff => "NVIDIA GeForce RTX 40 Series",
                0x2b00..=0x2dff => "NVIDIA GeForce RTX 50 Series",
                _ => "NVIDIA GeForce GPU",
            };
            (true, false, name)
        }
        0x1002 => {
            let name = match device {
                0x1500..=0x16ff => "AMD Radeon Graphics",
                _ => "AMD Radeon RX Graphics",
            };
            let is_discrete = !(0x1500..=0x16ff).contains(&device);
            (is_discrete, false, name)
        }
        0x8086 => {
            let name = match device {
                0x5690..=0x56ff | 0xe200..=0xe2ff => "Intel Arc Graphics",
                0x9a40..=0x9a7f | 0x46a0..=0x46af | 0xa7a0..=0xa7af => "Intel Iris Xe Graphics",
                0x3e90..=0x3e9f | 0x9b00..=0x9bff | 0x4680..=0x469f | 0xa780..=0xa79f => {
                    "Intel UHD Graphics"
                }
                _ => "Intel UHD Graphics",
            };
            let is_discrete = matches!(device, 0x5690..=0x56ff | 0xe200..=0xe2ff);
            (is_discrete, false, name)
        }
        0x1234 | 0x1af4 | 0x1b36 => (false, true, "QEMU Virtual GPU"),
        _ => (false, false, "PCI Display Controller"),
    }
}

pub fn firmware_vendor_name() -> String {
    c16_to_string(system::firmware_vendor())
}

pub fn firmware_revision_text() -> String {
    alloc::format!("rev {:#x}", system::firmware_revision())
}

pub fn cpu_arch() -> CpuArch {
    #[cfg(target_arch = "x86_64")]
    {
        CpuArch::X86_64
    }
    #[cfg(target_arch = "aarch64")]
    {
        CpuArch::Aarch64
    }
}

/// Suppress `ConOut` fallback logging once the GOP framebuffer owns the display,
/// so diagnostic markers do not draw text over or scroll the graphical UI on
/// systems without a UEFI serial port.
pub fn set_graphics_active(active: bool) {
    GRAPHICS_ACTIVE.store(active, Ordering::Relaxed);
}

/// Hide the UEFI text console cursor so firmware does not blink a cursor bar
/// over the GOP framebuffer.
pub fn disable_text_cursor() {
    let _ = system::with_stdout(|output| output.enable_cursor(false));
}

pub fn mark(text: &str) {
    emit(&alloc::format!("SBM_MARK {text}\n"));
    crate::progress::on_mark(text);
}

pub fn lab_marker(name: &str, fields: &str) {
    let line = if fields.is_empty() {
        alloc::format!("SBM-LAB-MARKER: {name}\n")
    } else {
        alloc::format!("SBM-LAB-MARKER: {name} {fields}\n")
    };
    emit(&line);
}

fn emit(line: &str) {
    let bytes = line.as_bytes();
    if !write_serial(bytes) && !GRAPHICS_ACTIVE.load(Ordering::Relaxed) {
        let _ = stdout_line(line);
    }
    debugcon(bytes);
}

pub fn open_shared<P>(handle: Handle) -> uefi::Result<ScopedProtocol<P>>
where
    P: ProtocolPointer + ?Sized,
{
    unsafe {
        boot::open_protocol::<P>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
}

pub fn protocol_present<P>() -> bool
where
    P: ProtocolPointer + ?Sized,
{
    boot::get_handle_for_protocol::<P>().is_ok()
}

pub fn c16_to_string(text: &CStr16) -> String {
    text.iter().copied().map(char::from).collect()
}

pub fn ucs2_bytes(text: &str) -> Option<Vec<u8>> {
    let coded = CString16::try_from(text).ok()?;
    let units = coded.to_u16_slice_with_nul();
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    Some(bytes)
}

pub fn firmware_unix() -> Option<i64> {
    let time = runtime::get_time().ok()?;
    sbm_boot::unix_timestamp(
        i32::from(time.year()),
        u32::from(time.month()),
        u32::from(time.day()),
        u32::from(time.hour()),
        u32::from(time.minute()),
        u32::from(time.second()),
    )
}

pub fn firmware_summary() -> String {
    let vendor = c16_to_string(system::firmware_vendor());
    alloc::format!("{vendor} rev {:#x}", system::firmware_revision())
}

pub fn secure_boot_state() -> SecureBootState {
    match (
        read_u8(cstr16!("SetupMode")),
        read_u8(cstr16!("SecureBoot")),
    ) {
        (Some(1), _) => SecureBootState::SetupMode,
        (_, Some(1)) => SecureBootState::Enabled,
        (_, Some(0)) => SecureBootState::Disabled,
        _ => SecureBootState::Unsupported,
    }
}

pub fn boot_entries() -> Vec<Vec<u8>> {
    let Ok((order, _)) =
        runtime::get_variable_boxed(cstr16!("BootOrder"), &VariableVendor::GLOBAL_VARIABLE)
    else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for chunk in order.as_chunks::<2>().0 {
        let id = u16::from_le_bytes(*chunk);
        let Ok(name) = CString16::try_from(alloc::format!("Boot{id:04X}").as_str()) else {
            continue;
        };
        if let Ok((value, _)) = runtime::get_variable_boxed(&name, &VariableVendor::GLOBAL_VARIABLE)
        {
            entries.push(value.into_vec());
        }
    }
    entries
}

pub fn nvram_accepts_volatile_write() -> bool {
    let Ok(name) = CString16::try_from("SbmProbe") else {
        return false;
    };
    let vendor = sbm_vendor();
    let attributes = VariableAttributes::BOOTSERVICE_ACCESS | VariableAttributes::RUNTIME_ACCESS;
    let wrote = runtime::set_variable(&name, &vendor, attributes, b"1").is_ok();
    let _ = runtime::delete_variable(&name, &vendor);
    wrote
}

/// Sets a Spec 03 §8 variable: boot-service + runtime access, volatile,
/// NUL-terminated UTF-16.
pub fn set_handoff_var(var: HandoffVar, value: &str) -> bool {
    let (Ok(name), Some(bytes)) = (CString16::try_from(var.name()), ucs2_bytes(value)) else {
        return false;
    };
    let attributes = VariableAttributes::BOOTSERVICE_ACCESS | VariableAttributes::RUNTIME_ACCESS;
    runtime::set_variable(&name, &handoff_vendor(var), attributes, &bytes).is_ok()
}

pub fn delete_handoff_var(var: HandoffVar) {
    if let Ok(name) = CString16::try_from(var.name()) {
        let _ = runtime::delete_variable(&name, &handoff_vendor(var));
    }
}

fn handoff_vendor(var: HandoffVar) -> VariableVendor {
    if var.systemd_vendor() {
        systemd_vendor()
    } else {
        sbm_vendor()
    }
}

/// 16 bytes from `EFI_RNG_PROTOCOL` (default algorithm), if firmware has it.
pub fn rng_bytes() -> Option<[u8; 16]> {
    let handle = boot::get_handle_for_protocol::<Rng>().ok()?;
    let mut rng = open_shared::<Rng>(handle).ok()?;
    let mut bytes = [0u8; 16];
    rng.get_rng(None, &mut bytes).ok()?;
    Some(bytes)
}

/// Inputs for the derived attempt ID when there is no RNG (Spec 02 §7):
/// firmware monotonic count, RTC time and the CPU cycle counter.
pub fn entropy() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(48);
    bytes.extend_from_slice(&monotonic_count().unwrap_or(0).to_le_bytes());
    if let Ok(time) = runtime::get_time() {
        bytes.extend_from_slice(&time.year().to_le_bytes());
        bytes.extend_from_slice(&[
            time.month(),
            time.day(),
            time.hour(),
            time.minute(),
            time.second(),
        ]);
        bytes.extend_from_slice(&time.nanosecond().to_le_bytes());
    }
    bytes.extend_from_slice(&ticks().to_le_bytes());
    bytes
}

fn monotonic_count() -> Option<u64> {
    let st = uefi::table::system_table_raw()?;
    // SAFETY: the system table is valid while boot services run.
    let bs = unsafe { st.as_ref().boot_services };
    if bs.is_null() {
        return None;
    }
    let mut count = 0u64;
    // SAFETY: `count` is a valid out-pointer for the call.
    let status = unsafe { ((*bs).get_next_monotonic_count)(&mut count) };
    (status == Status::SUCCESS).then_some(count)
}

pub fn firmware_ui_supported() -> bool {
    read_u64(cstr16!("OsIndicationsSupported")).is_some_and(|bits| bits & 1 != 0)
}

pub fn reboot_to_firmware_ui() -> Result<(), &'static str> {
    if !firmware_ui_supported() {
        return Err("firmware setup is not offered by this firmware");
    }
    let bits = read_u64(cstr16!("OsIndications")).unwrap_or(0) | 1;
    runtime::set_variable(
        cstr16!("OsIndications"),
        &VariableVendor::GLOBAL_VARIABLE,
        VariableAttributes::NON_VOLATILE
            | VariableAttributes::BOOTSERVICE_ACCESS
            | VariableAttributes::RUNTIME_ACCESS,
        &bits.to_le_bytes(),
    )
    .map_err(|_| "could not set OsIndications")?;
    runtime::reset(ResetType::COLD, Status::SUCCESS, None);
}

pub fn reboot() -> ! {
    runtime::reset(ResetType::COLD, Status::SUCCESS, None);
}

pub fn shutdown() -> ! {
    runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None);
}

pub fn ram_mib() -> Option<u64> {
    use uefi::mem::memory_map::MemoryMap;
    use uefi::mem::memory_map::MemoryType;
    let map = boot::memory_map(MemoryType::LOADER_DATA).ok()?;
    let mut bytes = 0u64;
    for descriptor in map.entries() {
        if is_ram(descriptor.ty) {
            bytes = bytes.saturating_add(descriptor.page_count.saturating_mul(4096));
        }
    }
    Some(bytes / (1024 * 1024))
}

pub fn platform(
    gop: bool,
    removable: bool,
    nvram: bool,
    tpm: bool,
    network: bool,
    ram: Option<u64>,
) -> PlatformCapabilities {
    PlatformCapabilities {
        arch: cpu_arch(),
        firmware: FirmwarePlatform::UefiNative,
        page_size_bytes: 4096,
        secure_boot_state: secure_boot_state(),
        tpm_present: tpm,
        nvram_writable: nvram,
        gop_framebuffer: gop,
        uefi_networking: network,
        can_chainload_efi: true,
        can_direct_chainload_macos: false,
        external_usb_boot_supported: removable,
        ram_total_mib: ram,
    }
}

pub use sbm_menu::Key as FirmwareKey;

pub fn poll_key() -> Option<FirmwareKey> {
    let key = system::with_stdin(|input| input.read_key().ok().flatten())?;
    match key {
        uefi::proto::console::text::Key::Special(code) => match code {
            uefi::proto::console::text::ScanCode::UP => Some(FirmwareKey::Up),
            uefi::proto::console::text::ScanCode::DOWN => Some(FirmwareKey::Down),
            uefi::proto::console::text::ScanCode::LEFT => Some(FirmwareKey::Left),
            uefi::proto::console::text::ScanCode::RIGHT => Some(FirmwareKey::Right),
            uefi::proto::console::text::ScanCode::ESCAPE => Some(FirmwareKey::Escape),
            _ => None,
        },
        uefi::proto::console::text::Key::Printable(ch) => match char::from(ch) {
            '\r' | '\n' => Some(FirmwareKey::Activate),
            '\t' => Some(FirmwareKey::Tab),
            other => Some(FirmwareKey::Char(other)),
        },
    }
}

fn read_u8(name: &CStr16) -> Option<u8> {
    let (data, _) = runtime::get_variable_boxed(name, &VariableVendor::GLOBAL_VARIABLE).ok()?;
    data.first().copied()
}

fn read_u64(name: &CStr16) -> Option<u64> {
    let (data, _) = runtime::get_variable_boxed(name, &VariableVendor::GLOBAL_VARIABLE).ok()?;
    let bytes: [u8; 8] = data.get(..8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

pub(crate) fn sbm_vendor() -> VariableVendor {
    VariableVendor(guid!("d8f4a21c-7b6e-4c91-9e32-8a5c1f0e3b40"))
}

fn systemd_vendor() -> VariableVendor {
    VariableVendor(guid!("4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"))
}

fn is_ram(kind: uefi::mem::memory_map::MemoryType) -> bool {
    use uefi::mem::memory_map::MemoryType;
    matches!(
        kind,
        MemoryType::CONVENTIONAL
            | MemoryType::LOADER_CODE
            | MemoryType::LOADER_DATA
            | MemoryType::BOOT_SERVICES_CODE
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::RUNTIME_SERVICES_CODE
            | MemoryType::RUNTIME_SERVICES_DATA
            | MemoryType::ACPI_RECLAIM
    )
}

fn write_serial(bytes: &[u8]) -> bool {
    let Ok(handles) = boot::find_handles::<Serial>() else {
        return false;
    };
    if handles.is_empty() {
        return false;
    }
    let slot = SERIAL_SLOT.load(Ordering::Relaxed);
    if slot < handles.len() && write_one(handles[slot], bytes) {
        return true;
    }
    for (index, handle) in handles.into_iter().enumerate() {
        if write_one(handle, bytes) {
            SERIAL_SLOT.store(index, Ordering::Relaxed);
            return true;
        }
    }
    false
}

fn write_one(handle: Handle, bytes: &[u8]) -> bool {
    let Ok(mut serial) = open_shared::<Serial>(handle) else {
        return false;
    };
    let mut mode = *serial.io_mode();
    if mode.timeout == 0 || mode.timeout > 20_000 {
        mode.timeout = 20_000;
        let _ = serial.set_attributes(&mode);
    }
    serial.write(bytes).is_ok()
}

fn stdout_line(text: &str) -> bool {
    let Ok(coded) = CString16::try_from(text) else {
        return false;
    };
    system::with_stdout(|output| output.output_string(&coded).is_ok())
}

#[cfg(target_arch = "x86_64")]
fn debugcon_available() -> bool {
    match DEBUGCON_STATE.load(Ordering::Relaxed) {
        DEBUGCON_PRESENT => return true,
        DEBUGCON_ABSENT => return false,
        _ => {}
    }
    // Never touch I/O port 0x402 on bare-metal x86-64 hardware, where
    // 0x400..0x47F commonly belongs to chipset ACPI PM / EC registers.
    // Only probe QEMU's `isa-debugcon` (read signature 0xE9) when running
    // under a hypervisor (CPUID.1:ECX[31]) or QEMU TCG CPU emulation.
    let present = is_virtual_x86() && probe_debugcon_port();
    DEBUGCON_STATE.store(
        if present {
            DEBUGCON_PRESENT
        } else {
            DEBUGCON_ABSENT
        },
        Ordering::Relaxed,
    );
    present
}

#[cfg(target_arch = "x86_64")]
fn is_virtual_x86() -> bool {
    let leaf1 = core::arch::x86_64::__cpuid(1);
    if leaf1.ecx & (1 << 31) != 0 {
        return true;
    }
    let max_ext = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    if max_ext < 0x8000_0004 {
        return false;
    }
    let mut brand = [0u8; 48];
    for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004]
        .into_iter()
        .enumerate()
    {
        let res = core::arch::x86_64::__cpuid(leaf);
        let base = i * 16;
        brand[base..base + 4].copy_from_slice(&res.eax.to_le_bytes());
        brand[base + 4..base + 8].copy_from_slice(&res.ebx.to_le_bytes());
        brand[base + 8..base + 12].copy_from_slice(&res.ecx.to_le_bytes());
        brand[base + 12..base + 16].copy_from_slice(&res.edx.to_le_bytes());
    }
    brand.windows(4).any(|w| w == b"QEMU")
}

#[cfg(target_arch = "x86_64")]
fn probe_debugcon_port() -> bool {
    let value: u8;
    // SAFETY: Only called after `is_virtual_x86()` confirms a virtualized or
    // QEMU-emulated environment; QEMU/Bochs `isa-debugcon` responds with 0xE9
    // on port 0x402.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") 0x402u16,
            out("al") value,
            options(nomem, nostack, preserves_flags)
        );
    }
    value == 0xE9
}

fn debugcon(bytes: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        if !debugcon_available() {
            return;
        }
        for &byte in bytes {
            unsafe {
                core::arch::asm!(
                    "out dx, al",
                    in("dx") 0x402u16,
                    in("al") byte,
                    options(nomem, nostack, preserves_flags)
                );
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = bytes;
}

#[cfg(target_arch = "aarch64")]
fn cntpct() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!(
            "mrs {value}, cntpct_el0",
            value = out(reg) value,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}

#[cfg(target_arch = "aarch64")]
fn cntfrq() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!(
            "mrs {value}, cntfrq_el0",
            value = out(reg) value,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}

#[cfg(target_arch = "x86_64")]
fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

fn ticks() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        cntpct()
    }
    #[cfg(target_arch = "x86_64")]
    {
        rdtsc()
    }
}
