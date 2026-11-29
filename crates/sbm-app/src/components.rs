use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use sbm_boot::{CodecError, VolError, Volume, atomic_write, normalize, read_durable_bounded};
use sbm_menu::flow::LaunchResult;
use sbm_protocol::{
    ARCH_LEDGER_MAX_BYTES, AppearanceConfig, COMMON_LEDGER_MAX_BYTES, ComponentLedger,
    ComponentManifest, ComponentQuarantine, MANIFEST_MAX_BYTES, MAX_LOGO_ASSETS,
    QUARANTINE_MAX_BYTES, QUARANTINE_MAX_ENTRIES, SMALL_STATE_MAX_BYTES, TRUST_KEYS_MAX_BYTES,
    TrustKeySet, UefiTrialMeta, UefiUiBootState, UefiUiSlot, UiBundleConfig, UiLaunchOptions,
    UiLaunchRole,
};
use sbm_types::{
    ComponentArch, ComponentId, KeyScope, SCHEMA_VERSION_V1, is_lower_hex, is_valid_asset_name,
};
use sbm_verify::ledger::{accept_active, accept_prev, accept_trial};
use sbm_verify::{
    BaseFloor, Expected, TrustStore, encode_capped, parse_manifest, parse_strict_json,
    parse_trust_keys, verify_manifest, verify_payload,
};
use uefi::proto::loaded_image::LoadedImage;
use uefi::runtime::{self, VariableAttributes};
use uefi::{boot, cstr16};

use crate::chainload::chainload_verified_buffer;
use crate::firmware::{self, mark};
use crate::volume::UefiVolume;

const COMPONENTS: &str = r"\EFI\sbm\components";
const COMMON: &str = r"\EFI\sbm\components\common";
const APPEARANCE: &str = r"\EFI\sbm\state\appearance.json";
const DEV_KEYS: &str = r"\EFI\sbm\trust\dev-keys.json";
const RELEASE_KEYS: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/component-release-keys.json"));

pub struct Components<'a> {
    pub volume: &'a UefiVolume,
    arch: ComponentArch,
    arch_dir: String,
    release: TrustKeySet,
    dev: Option<TrustKeySet>,
    production: bool,
    floor: BaseFloor,
    now: i64,
    arch_ledger: ComponentLedger,
    common_ledger: ComponentLedger,
    arch_quarantine: ComponentQuarantine,
    common_quarantine: ComponentQuarantine,
}

impl<'a> Components<'a> {
    pub fn new(volume: &'a UefiVolume) -> Option<Self> {
        let arch = ComponentArch::from_cpu(firmware::cpu_arch())?;
        let arch_dir = format!(r"{COMPONENTS}\{}", arch.as_str());
        let production = env!("SBM_PRODUCTION_TRUST") == "1";
        let release = parse_trust_keys(RELEASE_KEYS, KeyScope::Release).unwrap_or_else(|_| {
            mark("component release keys rejected");
            TrustKeySet::empty(KeyScope::Release)
        });
        let dev = if production {
            None
        } else {
            bounded(volume, DEV_KEYS, TRUST_KEYS_MAX_BYTES)
                .ok()
                .and_then(|bytes| parse_trust_keys(&bytes, KeyScope::Dev).ok())
        };
        let mut floor = BaseFloor::uniform(
            env!("UEFI_BASE_ABI").parse().ok()?,
            env!("UEFI_BUILD_UNIX").parse().ok()?,
            1,
        );
        for (id, epoch) in [
            (ComponentId::UefiBoot, env!("UEFI_BASE_EPOCH_UEFI_BOOT")),
            (ComponentId::UefiUi, env!("UEFI_BASE_EPOCH_UEFI_UI")),
            (ComponentId::UefiBundle, env!("UEFI_BASE_EPOCH_UEFI_BUNDLE")),
            (ComponentId::UefiLogo, env!("UEFI_BASE_EPOCH_UEFI_LOGO")),
        ] {
            floor.set_epoch(id, epoch.parse().ok()?);
        }
        let arch_ledger = ledger(volume, &arch_dir, ARCH_LEDGER_MAX_BYTES);
        let common_ledger = ledger(volume, COMMON, COMMON_LEDGER_MAX_BYTES);
        let arch_quarantine = quarantine(volume, &arch_dir);
        let common_quarantine = quarantine(volume, COMMON);
        Some(Self {
            volume,
            arch,
            arch_dir,
            release,
            dev,
            production,
            floor,
            now: firmware::firmware_unix().unwrap_or(0),
            arch_ledger,
            common_ledger,
            arch_quarantine,
            common_quarantine,
        })
    }

    fn read_manifest(
        &self,
        path: &str,
        id: ComponentId,
        asset: Option<&str>,
        role: UiLaunchRole,
    ) -> Option<ComponentManifest> {
        let bytes = bounded(self.volume, path, MANIFEST_MAX_BYTES).ok()?;
        let checked = (|| {
            let manifest = parse_manifest(&bytes)?;
            let trust = TrustStore {
                release: &self.release,
                dev: self.dev.as_ref(),
                production_trust: self.production,
            };
            verify_manifest(
                &manifest,
                &Expected::on(id, self.arch, asset),
                &trust,
                &self.floor,
                self.now,
            )?;
            let (ledger, quarantine) = if manifest.arch == ComponentArch::Any {
                (&self.common_ledger, &self.common_quarantine)
            } else {
                (&self.arch_ledger, &self.arch_quarantine)
            };
            if quarantine.contains(id, asset, &manifest.build_id, &manifest.payload_sha256) {
                return Err(sbm_verify::VerifyError::new(
                    sbm_types::SbmErrorCode::ComponentQuarantined,
                    "UEFI component quarantined",
                ));
            }
            match role {
                UiLaunchRole::Active => accept_active(ledger, &manifest)?,
                UiLaunchRole::Prev => accept_prev(ledger, &manifest)?,
                UiLaunchRole::Trial => accept_trial(ledger, &manifest)?,
            }
            Ok(manifest)
        })();
        checked
            .map_err(|err| mark(&format!("{id:?} {role:?} rejected: {err}")))
            .ok()
    }

    fn load(
        &self,
        path: &str,
        manifest_path: &str,
        id: ComponentId,
        asset: Option<&str>,
        role: UiLaunchRole,
    ) -> Option<(ComponentManifest, Vec<u8>)> {
        let staged_path = format!("{manifest_path}.new");
        let staged = if role == UiLaunchRole::Active {
            self.read_manifest(&staged_path, id, asset, role)
        } else {
            None
        };
        let current = self.read_manifest(manifest_path, id, asset, role);
        let limit = staged
            .as_ref()
            .into_iter()
            .chain(current.as_ref())
            .map(|manifest| manifest.payload_size as usize)
            .max()?;
        let payload = bounded(self.volume, path, limit).ok()?;
        if let Some(manifest) = staged
            && verify_payload(&manifest, &payload).is_ok()
        {
            if let Ok(bytes) = encode_capped(&manifest, MANIFEST_MAX_BYTES)
                && atomic_write(self.volume, manifest_path, &bytes).is_ok()
            {
                let _ = self.volume.remove(&staged_path);
            }
            return Some((manifest, payload));
        }
        if role == UiLaunchRole::Active && self.volume.exists(&staged_path) {
            let _ = self.volume.remove(&staged_path);
        }
        let manifest = current?;
        verify_payload(&manifest, &payload).ok()?;
        Some((manifest, payload))
    }

    pub fn bundle(&self) -> Option<UiBundleConfig> {
        let active = self.load(
            r"\EFI\sbm\bundle.json",
            &format!(r"{COMMON}\uefi-bundle.sig.json"),
            ComponentId::UefiBundle,
            None,
            UiLaunchRole::Active,
        );
        let (_, payload) = active.or_else(|| {
            self.load(
                r"\EFI\sbm\bundle.json.prev",
                &format!(r"{COMMON}\uefi-bundle.prev.sig.json"),
                ComponentId::UefiBundle,
                None,
                UiLaunchRole::Prev,
            )
        })?;
        sbm_verify::format::validate_json_bundle(&payload).ok()
    }

    pub fn logo_names(&self) -> impl Iterator<Item = &str> {
        self.common_ledger
            .slots
            .keys()
            .filter_map(|key| key.strip_prefix("uefi-logo/"))
            .filter(|name| is_valid_asset_name(name))
            .take(MAX_LOGO_ASSETS)
    }

    pub fn logo(&self, asset: &str) -> Option<Vec<u8>> {
        if !is_valid_asset_name(asset) {
            return None;
        }
        let path = format!(r"\EFI\sbm\cache\logos\{asset}.qoi");
        let base = format!(r"{COMMON}\logos\{asset}");
        self.load(
            &path,
            &format!("{base}.sig.json"),
            ComponentId::UefiLogo,
            Some(asset),
            UiLaunchRole::Active,
        )
        .or_else(|| {
            self.load(
                &format!("{path}.prev"),
                &format!("{base}.prev.sig.json"),
                ComponentId::UefiLogo,
                Some(asset),
                UiLaunchRole::Prev,
            )
        })
        .map(|(_, payload)| payload)
    }

    pub fn appearance(&self) -> Option<AppearanceConfig> {
        read_durable_bounded(self.volume, APPEARANCE, SMALL_STATE_MAX_BYTES, |bytes| {
            let config: AppearanceConfig =
                parse_strict_json(bytes, SMALL_STATE_MAX_BYTES).map_err(|_| CodecError)?;
            (config.schema_version == SCHEMA_VERSION_V1)
                .then_some(config)
                .ok_or(CodecError)
        })?
        .ok()
    }

    fn ui_paths(&self, role: UiLaunchRole) -> (String, String) {
        let suffix = match role {
            UiLaunchRole::Trial => ".trial",
            UiLaunchRole::Active => "",
            UiLaunchRole::Prev => ".prev",
        };
        let base = format!(r"{}\uefi-ui{suffix}", self.arch_dir);
        (format!("{base}.efi"), format!("{base}.sig.json"))
    }

    pub fn is_delegated_path(&self, path: &str) -> bool {
        [
            UiLaunchRole::Trial,
            UiLaunchRole::Active,
            UiLaunchRole::Prev,
        ]
        .into_iter()
        .any(|role| path.eq_ignore_ascii_case(&self.ui_paths(role).0))
    }

    pub fn delegated_manifest(
        &self,
        path: &str,
        options: &UiLaunchOptions,
    ) -> Option<ComponentManifest> {
        let (expected_path, signature) = self.ui_paths(options.role);
        if !expected_path.eq_ignore_ascii_case(path) {
            return None;
        }
        let manifest = self.read_manifest(&signature, ComponentId::UefiUi, None, options.role)?;
        (manifest.payload_sha256 == options.sha256 && manifest.build_id == options.build_id)
            .then_some(manifest)
    }

    pub fn delegate(&self) -> Option<&'static str> {
        let armed = format!(r"{}\uefi-ui.trial.armed", self.arch_dir);
        match self.volume.metadata(&armed) {
            Ok(_) if self.volume.remove(&armed).is_ok() => self.launch_trial(),
            Err(VolError::NotFound) => {}
            _ => return Some("Could not disarm the one-shot UI trial"),
        }

        let state_path = self.ui_boot_state_path();
        let state =
            match read_durable_bounded(self.volume, &state_path, SMALL_STATE_MAX_BYTES, |bytes| {
                let state: UefiUiBootState =
                    parse_strict_json(bytes, SMALL_STATE_MAX_BYTES).map_err(|_| CodecError)?;
                (state.schema_version == SCHEMA_VERSION_V1 && is_lower_hex(&state.sha256, 64))
                    .then_some(state)
                    .ok_or(CodecError)
            }) {
                Some(Ok(state)) => Some(state),
                Some(Err(_)) => return Some("Signed UI boot state could not be read"),
                None => None,
            };
        if state
            .as_ref()
            .is_some_and(|state| state.slot == UefiUiSlot::Prev && state.unconfirmed_boots > 0)
        {
            return Some("Signed UI and previous build failed to boot");
        }
        let mut attempted = state.is_some();
        for (role, slot) in [
            (UiLaunchRole::Active, UefiUiSlot::Active),
            (UiLaunchRole::Prev, UefiUiSlot::Prev),
        ] {
            let (path, signature) = self.ui_paths(role);
            let Some((manifest, payload)) =
                self.load(&path, &signature, ComponentId::UefiUi, None, role)
            else {
                continue;
            };
            let count = state
                .as_ref()
                .filter(|state| state.slot == slot && state.sha256 == manifest.payload_sha256)
                .map_or(0, |state| state.unconfirmed_boots);
            if count >= 2 {
                continue;
            }
            let updated = UefiUiBootState {
                schema_version: SCHEMA_VERSION_V1.to_string(),
                slot,
                sha256: manifest.payload_sha256.clone(),
                unconfirmed_boots: count + 1,
            };
            if !encode_capped(&updated, SMALL_STATE_MAX_BYTES)
                .is_ok_and(|bytes| atomic_write(self.volume, &state_path, &bytes).is_ok())
            {
                return Some("Could not record signed UI boot attempt");
            }
            let result = self.launch(&path, &payload, &manifest, role, None);
            attempted = true;
            mark(&format!("signed UI {role:?} returned: {result}"));
        }
        attempted.then_some("Signed UI could not start")
    }

    fn launch_trial(&self) {
        let (path, signature) = self.ui_paths(UiLaunchRole::Trial);
        let Some((manifest, payload)) = self.load(
            &path,
            &signature,
            ComponentId::UefiUi,
            None,
            UiLaunchRole::Trial,
        ) else {
            return;
        };
        let Some(meta) = self.trial_meta(ComponentId::UefiUi) else {
            return;
        };
        if !matches_trial(&meta, &manifest) {
            return;
        }
        let status = self.launch(
            &path,
            &payload,
            &manifest,
            UiLaunchRole::Trial,
            Some(meta.trial_nonce),
        );
        let _ = runtime::delete_variable(cstr16!("SbmUiTrialConfirmed"), &firmware::sbm_vendor());
        let failed = sbm_protocol::compact_json(&TrialFailure {
            sha256: &manifest.payload_sha256,
            status: &status,
        });
        let failed_path = format!(r"{}\uefi-ui.trial.failed", self.arch_dir);
        if let Ok(failed) = failed {
            let _ = atomic_write(self.volume, &failed_path, &failed);
        }
    }

    fn launch(
        &self,
        path: &str,
        payload: &[u8],
        manifest: &ComponentManifest,
        role: UiLaunchRole,
        nonce: Option<String>,
    ) -> String {
        let Ok(options) = (UiLaunchOptions {
            role,
            sha256: manifest.payload_sha256.clone(),
            build_id: manifest.build_id.clone(),
            nonce,
        })
        .encode() else {
            return "invalid LoadOptions".into();
        };
        let watchdog = if role == UiLaunchRole::Trial {
            cstr16!("sbm-uefi-ui-trial")
        } else {
            cstr16!("sbm-uefi-ui")
        };
        if let Err(error) = arm_watchdog(0x10001, watchdog) {
            return format!("watchdog: {:?}", error.status());
        }
        let result = chainload_verified_buffer(self.volume.device_path(), path, payload, &options);
        self.volume.forget_root();
        let _ = arm_watchdog(0x10002, cstr16!("sbm-uefi"));
        match result {
            LaunchResult::LoadFailed { status, .. } | LaunchResult::Returned { status, .. } => {
                status
            }
        }
    }

    fn ui_boot_state_path(&self) -> String {
        format!(r"{}\uefi-ui.boot-state.json", self.arch_dir)
    }

    fn trial_meta(&self, id: ComponentId) -> Option<UefiTrialMeta> {
        let path = format!(r"{}\{}.trial.meta.json", self.arch_dir, id.as_str());
        let bytes = bounded(self.volume, &path, SMALL_STATE_MAX_BYTES).ok()?;
        let meta: UefiTrialMeta = parse_strict_json(&bytes, SMALL_STATE_MAX_BYTES).ok()?;
        meta.is_well_formed().then_some(meta)
    }

    pub fn boot_trial(&self, host_path: &str) -> Option<(UefiTrialMeta, KeyScope)> {
        let base = format!(r"{}\uefi-boot.trial", self.arch_dir);
        if !host_path.eq_ignore_ascii_case(&format!("{base}.efi")) {
            return None;
        }
        let (manifest, _) = self.load(
            host_path,
            &format!("{base}.sig.json"),
            ComponentId::UefiBoot,
            None,
            UiLaunchRole::Trial,
        )?;
        let meta = self.trial_meta(ComponentId::UefiBoot)?;
        matches_trial(&meta, &manifest).then_some((meta, manifest.key_scope))
    }
}

pub fn arm_watchdog(code: u64, label: &uefi::CStr16) -> uefi::Result {
    let mut data = label.to_u16_slice_with_nul().to_vec();
    boot::set_watchdog_timer(60, code, Some(&mut data))
}

pub fn save_appearance(vol: &dyn Volume, config: &AppearanceConfig) -> Result<(), VolError> {
    let bytes = encode_capped(config, SMALL_STATE_MAX_BYTES).map_err(|_| VolError::Io)?;
    atomic_write(vol, APPEARANCE, &bytes)
}

pub fn confirm_ui(
    volume: &dyn Volume,
    arch: sbm_types::CpuArch,
    options: &UiLaunchOptions,
) -> bool {
    if options.role == UiLaunchRole::Trial {
        let Some(nonce) = &options.nonce else {
            return false;
        };
        let meta = UefiTrialMeta {
            schema_version: SCHEMA_VERSION_V1.to_string(),
            trial_sha256: options.sha256.clone(),
            build_id: options.build_id.clone(),
            trial_nonce: nonce.clone(),
        };
        return publish_trial(cstr16!("SbmUiTrialConfirmed"), &meta);
    }
    let Some(arch) = ComponentArch::from_cpu(arch) else {
        return false;
    };
    let path = format!(r"{COMPONENTS}\{}\uefi-ui.boot-state.json", arch.as_str());
    for record in [&format!("{path}.tmp"), &path] {
        if let Err(VolError::Io) = volume.remove(record) {
            return false;
        }
    }
    true
}

#[derive(serde::Serialize)]
struct TrialFailure<'a> {
    sha256: &'a str,
    status: &'a str,
}

fn matches_trial(meta: &UefiTrialMeta, manifest: &ComponentManifest) -> bool {
    meta.trial_sha256 == manifest.payload_sha256 && meta.build_id == manifest.build_id
}

fn publish_trial(name: &uefi::CStr16, meta: &UefiTrialMeta) -> bool {
    let Ok(bytes) = encode_capped(meta, SMALL_STATE_MAX_BYTES) else {
        return false;
    };
    runtime::set_variable(
        name,
        &firmware::sbm_vendor(),
        VariableAttributes::BOOTSERVICE_ACCESS | VariableAttributes::RUNTIME_ACCESS,
        &bytes,
    )
    .is_ok()
}

pub fn confirm_boot_trial(meta: &UefiTrialMeta) -> bool {
    publish_trial(cstr16!("SbmTrialConfirmed"), meta)
}

pub fn is_boot_trial(path: &str) -> bool {
    normalize(path)
        .rsplit('\\')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("uefi-boot.trial.efi"))
}

pub fn launch_options() -> Result<Option<UiLaunchOptions>, ()> {
    let image = firmware::open_shared::<LoadedImage>(boot::image_handle()).map_err(|_| ())?;
    let Some(bytes) = image.load_options_as_bytes() else {
        return Ok(None);
    };
    if bytes.len() > 1024 || !bytes.len().is_multiple_of(2) {
        return Err(());
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes);
    let text: String = char::decode_utf16(units)
        .collect::<Result<_, _>>()
        .map_err(|_| ())?;
    UiLaunchOptions::parse(&text).map_err(|_| ())
}

fn bounded(vol: &dyn Volume, path: &str, cap: usize) -> Result<Vec<u8>, VolError> {
    let bytes = vol.read_prefix(path, cap + 1)?;
    if bytes.len() > cap {
        return Err(VolError::Io);
    }
    Ok(bytes)
}

fn ledger(vol: &dyn Volume, dir: &str, cap: usize) -> ComponentLedger {
    match bounded(vol, &format!(r"{dir}\ledger.json"), cap) {
        Ok(bytes) => match parse_strict_json::<ComponentLedger>(&bytes, cap) {
            Ok(ledger) if ledger.schema_version == SCHEMA_VERSION_V1 => return ledger,
            _ => mark("component ledger rejected; using empty floor"),
        },
        Err(VolError::NotFound) => {}
        Err(VolError::Io) => mark("component ledger unreadable; using empty floor"),
    }
    ComponentLedger::default()
}

fn quarantine(vol: &dyn Volume, dir: &str) -> ComponentQuarantine {
    if let Ok(bytes) = bounded(
        vol,
        &format!(r"{dir}\quarantine.json"),
        QUARANTINE_MAX_BYTES,
    ) && let Ok(quarantine) =
        parse_strict_json::<ComponentQuarantine>(&bytes, QUARANTINE_MAX_BYTES)
        && quarantine.schema_version == SCHEMA_VERSION_V1
        && quarantine.entries.len() <= QUARANTINE_MAX_ENTRIES
    {
        return quarantine;
    }
    ComponentQuarantine::default()
}
