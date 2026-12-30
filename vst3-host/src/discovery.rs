//! VST3 plugin discovery functionality

use crate::{error::Result, plugin::PluginInfo};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

/// Default time to wait for the discovery probe to introspect a single plugin before
/// treating it as hung and killing the child process.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Options controlling in-process plugin discovery introspection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryOptions {
    /// Policy governing editor GUI reporting during discovery.
    ///
    /// - [`EditorProbePolicy::ProbeOnLoad`](crate::plugin::EditorProbePolicy::ProbeOnLoad)
    ///   (default): preserves existing lightweight discovery behavior (`PluginInfo::has_gui`
    ///   reports whether the component exposes or names an edit controller, without creating an
    ///   `IPlugView`).
    /// - [`EditorProbePolicy::Lazy`](crate::plugin::EditorProbePolicy::Lazy): never treats
    ///   unprobed controller presence as proof of GUI support (`PluginInfo::has_gui` is reported
    ///   as `false` until a real editor view is opened).
    pub editor_probe_policy: crate::plugin::EditorProbePolicy,
}

impl DiscoveryOptions {
    /// Create discovery options with defaults ([`EditorProbePolicy::ProbeOnLoad`]).
    ///
    /// [`EditorProbePolicy::ProbeOnLoad`]: crate::plugin::EditorProbePolicy::ProbeOnLoad
    pub const fn new() -> Self {
        Self {
            editor_probe_policy: crate::plugin::EditorProbePolicy::ProbeOnLoad,
        }
    }

    /// Create discovery options using [`EditorProbePolicy::Lazy`].
    ///
    /// [`EditorProbePolicy::Lazy`]: crate::plugin::EditorProbePolicy::Lazy
    pub const fn lazy() -> Self {
        Self {
            editor_probe_policy: crate::plugin::EditorProbePolicy::Lazy,
        }
    }

    /// Set the editor probe policy used during discovery.
    pub const fn with_editor_probe_policy(
        mut self,
        policy: crate::plugin::EditorProbePolicy,
    ) -> Self {
        self.editor_probe_policy = policy;
        self
    }
}

/// Factory-level metadata (the plugin vendor's identity).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FactoryInfo {
    /// Vendor / manufacturer name.
    pub vendor: String,
    /// Vendor URL.
    pub url: String,
    /// Vendor contact email.
    pub email: String,
    /// Raw factory flags.
    pub flags: i32,
}

/// Factory capability flags declared by `moduleinfo.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuleFactoryFlags {
    /// Factory and class strings use Unicode.
    pub unicode: bool,
    /// Class objects may be discarded after use.
    pub classes_discardable: bool,
    /// The factory performs a license check.
    pub license_check: bool,
    /// Component objects must not be discarded.
    pub component_non_discardable: bool,
}

/// Factory metadata declared by a bundle's `moduleinfo.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuleFactoryInfo {
    /// Vendor / manufacturer name.
    pub vendor: String,
    /// Vendor URL.
    pub url: String,
    /// Vendor contact email.
    pub email: String,
    /// Factory capabilities.
    pub flags: ModuleFactoryFlags,
}

/// One class declared by a bundle's `moduleinfo.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModuleClassInfo {
    /// Canonical, uppercase 32-hex-character class id.
    pub class_id: String,
    /// VST3 class category, such as `Audio Module Class`.
    pub category: String,
    /// Display name.
    pub name: String,
    /// Class vendor.
    pub vendor: String,
    /// Class version.
    pub version: String,
    /// VST3 SDK version used to build the class.
    pub sdk_version: String,
    /// Declared VST3 sub-categories.
    pub sub_categories: Vec<String>,
    /// Raw class flags.
    pub class_flags: i32,
    /// Instantiation cardinality.
    pub cardinality: i32,
    /// UI snapshots declared for this class, with paths resolved inside the bundle.
    pub snapshots: Vec<PluginSnapshot>,
}

/// A pre-rendered VST3 plug-in UI snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PluginSnapshot {
    /// Current canonical audio-processor class id represented by the image.
    pub class_id: String,
    /// Display scale factor (`1.0` for the unscaled snapshot).
    pub scale_factor: f64,
    /// Snapshot PNG path inside the VST3 bundle.
    pub path: PathBuf,
}

/// A `moduleinfo.json` class-id migration from one or more retired ids to a current id.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClassCompatibility {
    /// Current replacement class id.
    pub new_class_id: String,
    /// Retired class ids replaced by [`Self::new_class_id`].
    pub old_class_ids: Vec<String>,
}

/// Validated metadata from a VST3 bundle's `moduleinfo.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModuleInfo {
    /// The moduleinfo file that was read.
    pub source: PathBuf,
    /// Module display name.
    pub name: String,
    /// Module version.
    pub version: String,
    /// Factory identity.
    pub factory: ModuleFactoryInfo,
    /// Classes declared by the module.
    pub classes: Vec<ModuleClassInfo>,
    /// Replacement mappings for retired class ids.
    pub compatibility: Vec<ClassCompatibility>,
}

impl ModuleInfo {
    /// Resolve a current or retired class id to the current class id exported by this module.
    pub fn resolve_class_id(&self, requested_class_id: &str) -> Option<&str> {
        if let Some(class) = self.classes.iter().find(|class| {
            crate::internal::utils::class_uid_matches(&class.class_id, requested_class_id)
        }) {
            return Some(&class.class_id);
        }
        self.compatibility.iter().find_map(|mapping| {
            mapping
                .old_class_ids
                .iter()
                .any(|old| crate::internal::utils::class_uid_matches(old, requested_class_id))
                .then_some(mapping.new_class_id.as_str())
        })
    }

    /// Return the retired class ids replaced by `current_class_id`.
    pub fn replaced_class_ids(&self, current_class_id: &str) -> &[String] {
        self.compatibility
            .iter()
            .find(|mapping| {
                crate::internal::utils::class_uid_matches(&mapping.new_class_id, current_class_id)
            })
            .map_or(&[], |mapping| mapping.old_class_ids.as_slice())
    }
}

/// Read and validate the standard `moduleinfo.json` from a VST3 bundle.
///
/// Current bundles place it in `Contents/Resources`; the SDK 3.7.5
/// `Contents/moduleinfo.json` location is accepted as a fallback. Returns `Ok(None)` when
/// neither file exists, or when the file is empty or whitespace-only so discovery falls back to
/// factory inspection. File size, collection counts, string sizes, integer ranges, and core
/// factory/class metadata are bounded and strictly validated; malformed optional `Compatibility`
/// entries are logged and skipped individually without failing the bundle.
pub fn read_module_info(path: &Path) -> Result<Option<ModuleInfo>> {
    crate::internal::module_info::read(path)
}

/// Return the class-id replacement mappings advertised by a VST3 module.
///
/// A validated `moduleinfo.json` is authoritative. When it is absent, this loads the factory,
/// locates its optional `Plugin Compatibility Class`, requests exactly
/// `IPluginCompatibility`, and parses its bounded UTF-8 JSON5 stream.
pub fn get_plugin_compatibility(path: &Path) -> Result<Vec<ClassCompatibility>> {
    if let Some(module_info) = read_module_info(path)? {
        return Ok(module_info.compatibility);
    }

    use vst3::{ComPtr, Steinberg::*};
    unsafe {
        // `module.get_factory()` configures `IPluginFactory3::setHostContext` with the shared
        // module lease's retained host context so a probe cannot overwrite an active instance's
        // module-global context pointer.
        let module = crate::internal::module_loader::load_module(path)?;
        let factory_ptr = module.get_factory()?;
        let factory = ComPtr::<IPluginFactory>::from_raw(factory_ptr).ok_or_else(|| {
            crate::Error::PluginLoadFailed("Failed to create factory ComPtr".to_string())
        })?;
        crate::internal::module_info::read_factory_compatibility(&factory)
    }
}

/// Discover standard UI snapshot PNGs for a current audio-processor class id.
///
/// Only files in `Contents/Resources/Snapshots` whose names follow
/// `<CID>_snapshot.png` or `<CID>_snapshot_<scale>x.png` are returned. This reads directory
/// metadata only; it does not open or decode images. Retired compatibility ids are not
/// resolved here—the caller must provide the current canonical class id.
pub fn discover_plugin_snapshots(
    path: &Path,
    current_class_id: &str,
) -> Result<Vec<PluginSnapshot>> {
    crate::internal::module_info::discover_snapshots(path, current_class_id)
}

/// One class exported by a plugin's factory.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClassInfo {
    /// Class display name.
    pub name: String,
    /// Class category (e.g. "Audio Module Class").
    pub category: String,
    /// Class id, hex-encoded.
    pub class_id: String,
    /// Instantiation cardinality.
    pub cardinality: i32,
    /// Version string (if available).
    pub version: String,
    /// Declared sub-categories, split on `|` (e.g. `["Instrument", "Synth"]`).
    ///
    /// Requires `IPluginFactory2` or newer; empty for a bare `IPluginFactory`. This is
    /// the per-class answer to "is it an instrument or an effect" — `category` only ever
    /// says `Audio Module Class`.
    #[serde(default)]
    pub sub_categories: Vec<String>,
    /// Class vendor, when the class declares one of its own.
    ///
    /// Often empty even for plugins that do have a vendor: the factory-wide
    /// [`FactoryInfo::vendor`] is the fallback.
    #[serde(default)]
    pub vendor: String,
    /// VST3 SDK version the class was built against, when declared.
    #[serde(default)]
    pub sdk_version: String,
}

/// One audio or event bus.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BusInfo {
    /// Bus display name.
    pub name: String,
    /// Bus type (Main = 0, Aux = 1).
    pub bus_type: i32,
    /// Raw bus flags.
    pub flags: i32,
    /// Number of channels on this bus.
    pub channel_count: i32,
}

/// The plugin's full bus layout.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BusLayout {
    /// Audio input buses.
    pub audio_inputs: Vec<BusInfo>,
    /// Audio output buses.
    pub audio_outputs: Vec<BusInfo>,
    /// Event (MIDI) input buses.
    pub event_inputs: Vec<BusInfo>,
    /// Event (MIDI) output buses.
    pub event_outputs: Vec<BusInfo>,
}

/// A deep introspection report for a VST3 plugin — factory, classes, and bus layout.
/// This is the static metadata a plugin *inspector* UI needs, beyond the lightweight
/// [`PluginInfo`]. For the parameter list, load the plugin and call
/// [`crate::Plugin::get_parameters`] (which runs the full controller logic).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedPluginInfo {
    /// The basic metadata (also part of this report for convenience).
    pub info: PluginInfo,
    /// Factory / vendor identity.
    pub factory: FactoryInfo,
    /// All classes exported by the factory.
    pub classes: Vec<ClassInfo>,
    /// Full audio + event bus layout.
    pub buses: BusLayout,
    /// Validated static bundle metadata and class-id replacement mappings, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_info: Option<ModuleInfo>,
    /// Effective current/retired class-id mappings (moduleinfo, or runtime fallback).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compatibility: Vec<ClassCompatibility>,
}

/// A complete, serializable report of a plugin: static introspection plus its parameter
/// list. Build it after loading the plugin and serialize to JSON for export (e.g. the
/// inspector's "Copy JSON", or feeding plugin metadata to other tools).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginReport {
    /// Static introspection: factory, classes, bus layout, basic info.
    pub detailed: DetailedPluginInfo,
    /// The plugin's parameters (normalized values + metadata).
    pub parameters: Vec<crate::parameters::Parameter>,
}

impl PluginReport {
    /// Bundle a [`DetailedPluginInfo`] with a parameter list (from
    /// [`crate::Plugin::get_parameters`]).
    pub fn new(
        detailed: DetailedPluginInfo,
        parameters: Vec<crate::parameters::Parameter>,
    ) -> Self {
        Self {
            detailed,
            parameters,
        }
    }

    /// Serialize the report to pretty-printed JSON.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
}

/// Scan standard VST3 directories for plugins
pub fn scan_standard_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    #[cfg(target_os = "macos")]
    {
        paths.push(PathBuf::from("/Library/Audio/Plug-Ins/VST3"));
        if let Ok(home) = std::env::var("HOME") {
            paths.push(PathBuf::from(format!(
                "{}/Library/Audio/Plug-Ins/VST3",
                home
            )));
        }
    }

    #[cfg(target_os = "windows")]
    {
        paths.push(PathBuf::from(r"C:\Program Files\Common Files\VST3"));
        paths.push(PathBuf::from(r"C:\Program Files (x86)\Common Files\VST3"));
    }

    #[cfg(target_os = "linux")]
    {
        paths.push(PathBuf::from("/usr/lib/vst3"));
        paths.push(PathBuf::from("/usr/local/lib/vst3"));
        if let Ok(home) = std::env::var("HOME") {
            paths.push(PathBuf::from(format!("{}/.vst3", home)));
        }
    }

    paths
}

/// Scan directories for VST3 plugins
pub fn scan_directories(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut plugins = Vec::new();

    // Directories already visited, by canonical path. A symlink pointing at an ancestor makes the
    // recursion below unbounded — `is_dir()` follows symlinks — so a user whose plug-in folder
    // contains one would hang the scan while `plugins` grew forever with textually-distinct
    // duplicates of the same file (which `dedup` can't collapse, since the paths differ).
    let mut visited = std::collections::HashSet::new();
    for path in paths {
        if path.exists() {
            scan_directory(path, &mut plugins, &mut visited)?;
        }
    }

    // Remove duplicates and sort
    plugins.sort();
    plugins.dedup();

    Ok(plugins)
}

/// Recursively scan a directory for VST3 plugins.
///
/// `visited` holds the canonical path of every directory already descended into, so a symlink
/// loop terminates instead of recursing forever.
fn scan_directory(
    dir: &Path,
    plugins: &mut Vec<PathBuf>,
    visited: &mut std::collections::HashSet<PathBuf>,
) -> Result<()> {
    // Resolve through symlinks so two routes to the same directory collapse to one entry. A
    // directory we can't canonicalize (permissions, a broken link) is simply not descended into.
    match dir.canonicalize() {
        Ok(real) => {
            if !visited.insert(real) {
                return Ok(());
            }
        }
        Err(_) => return Ok(()),
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();

            // Check if it's a VST3 bundle/file
            if let Some(ext) = path.extension() {
                if ext == "vst3" {
                    plugins.push(path.clone());
                }
            }

            // Recursively scan subdirectories (but not .vst3 bundles)
            if path.is_dir() && path.extension() != Some(std::ffi::OsStr::new("vst3")) {
                scan_directory(&path, plugins, visited)?;
            }
        }
    }

    Ok(())
}

/// Get metadata for a VST3 plugin without fully loading it.
///
/// Uses [`DiscoveryOptions::default`] (`EditorProbePolicy::ProbeOnLoad` compatibility semantics:
/// checks edit-controller presence without creating an `IPlugView`). Use
/// [`get_plugin_info_with_options`] with [`DiscoveryOptions::lazy`] to avoid treating unprobed
/// controller presence as proof of GUI support.
pub fn get_plugin_info(path: &Path) -> Result<PluginInfo> {
    get_plugin_info_with_options(path, DiscoveryOptions::default())
}

/// Get metadata for a VST3 plugin using explicit [`DiscoveryOptions`].
///
/// Never calls `IEditController::createView`. Under [`EditorProbePolicy::Lazy`], `has_gui` is
/// left `false` so unprobed controller presence is never treated as proof of actual GUI support.
///
/// [`EditorProbePolicy::Lazy`]: crate::plugin::EditorProbePolicy::Lazy
pub fn get_plugin_info_with_options(path: &Path, options: DiscoveryOptions) -> Result<PluginInfo> {
    inspect_plugin_bundle(path, options, false).map(|(info, _)| info)
}

/// Shared single-pass bundle introspection backing both [`get_plugin_info_with_options`] and
/// [`get_detailed_plugin_info_with_options`] so detailed inspection loads the module and
/// instantiates `IComponent` only once instead of twice.
fn inspect_plugin_bundle(
    path: &Path,
    options: DiscoveryOptions,
    collect_details: bool,
) -> Result<(PluginInfo, Option<DetailedPluginDetails>)> {
    use vst3::Steinberg::Vst::BusDirections_::*;
    use vst3::Steinberg::Vst::BusInfo as VstBusInfo;
    use vst3::Steinberg::Vst::MediaTypes_::*;
    use vst3::{ComPtr, Interface, Steinberg::Vst::*, Steinberg::*};

    // When detailed info is requested, read static metadata before loading executable code so
    // malformed or hostile `moduleinfo.json` is rejected by the bounded parser first.
    let module_info = if collect_details {
        read_module_info(path)?
    } else {
        None
    };

    unsafe {
        // Declared before the module and factory so it drops *after* them: locals drop in
        // reverse declaration order, and `IPluginFactory3::setHostContext` stores this pointer
        // in a module-global without an addRef (the SDK's `CPluginFactory` keeps it in
        // `gPluginContext`). Releasing the host application before the module unloads would
        // leave that global dangling for the rest of the plugin's teardown.
        let host_app = crate::internal::com_implementations::create_host_application();
        let host_ctx = host_app.to_com_ptr::<IHostApplication>();
        let context = host_ctx
            .as_ref()
            .map(|p| p.as_ptr() as *mut FUnknown)
            .unwrap_or(ptr::null_mut());

        // Load the module using our shared VST3 module loader; `get_factory()` binds the
        // module-scoped `IPluginFactory3` host context without clobbering any active instance.
        let module = crate::internal::module_loader::load_module(path)?;

        // Get factory using the proper VST3 loading sequence
        let factory_ptr = module.get_factory()?;

        let factory = ComPtr::<IPluginFactory>::from_raw(factory_ptr).ok_or_else(|| {
            crate::Error::PluginLoadFailed("Failed to create factory ComPtr".to_string())
        })?;

        // Get factory info
        let mut factory_info_raw: PFactoryInfo = std::mem::zeroed();
        factory.getFactoryInfo(&mut factory_info_raw);

        let vendor = crate::internal::utils::c_str_to_string(&factory_info_raw.vendor);

        let factory_info = collect_details.then(|| FactoryInfo {
            vendor: vendor.clone(),
            url: crate::internal::utils::c_str_to_string(&factory_info_raw.url),
            email: crate::internal::utils::c_str_to_string(&factory_info_raw.email),
            flags: factory_info_raw.flags,
        });
        let mut compatibility = module_info
            .as_ref()
            .map(|info| info.compatibility.clone())
            .unwrap_or_default();
        let num_classes = crate::internal::module_info::factory_class_count(&factory)?;
        let classes = if collect_details {
            collect_classes(&factory)
        } else {
            Vec::new()
        };
        let mut buses = BusLayout::default();

        // Find audio component
        let mut plugin_name = String::new();
        let mut category = String::new();
        let mut version = String::new();
        let mut uid = String::new();
        let mut has_midi_input = false;
        let mut has_midi_output = false;
        let mut audio_inputs = 0u32;
        let mut audio_outputs = 0u32;
        let mut has_gui = false;

        for i in 0..num_classes {
            let mut class_info: PClassInfo = std::mem::zeroed();
            if factory.getClassInfo(i, &mut class_info) == kResultOk {
                let class_category = crate::internal::utils::c_str_to_string(&class_info.category);

                if class_category.contains("Audio Module Class") {
                    plugin_name = crate::internal::utils::c_str_to_string(&class_info.name);

                    // Real version + sub-categories via IPluginFactory2 (PClassInfo.category
                    // is just "Audio Module Class"; the useful sub-categories live in
                    // PClassInfo2.subCategories). Left empty rather than faked when absent.
                    if let Some(f2) = factory.cast::<IPluginFactory2>() {
                        let mut info2: PClassInfo2 = std::mem::zeroed();
                        if f2.getClassInfo2(i, &mut info2) == kResultOk {
                            version = crate::internal::utils::c_str_to_string(&info2.version);
                            category =
                                crate::internal::utils::c_str_to_string(&info2.subCategories);
                        }
                    }
                    if let Some(f3) = factory.cast::<IPluginFactory3>() {
                        let mut info3: PClassInfoW = std::mem::zeroed();
                        if f3.getClassInfoUnicode(i, &mut info3) == kResultOk {
                            let utf16 = |value: &[u16]| {
                                let end =
                                    value.iter().position(|&ch| ch == 0).unwrap_or(value.len());
                                String::from_utf16_lossy(&value[..end])
                            };
                            let unicode_name = utf16(&info3.name);
                            let unicode_version = utf16(&info3.version);
                            if !unicode_name.is_empty() {
                                plugin_name = unicode_name;
                            }
                            if !unicode_version.is_empty() {
                                version = unicode_version;
                            }
                            let unicode_category =
                                crate::internal::utils::c_str_to_string(&info3.subCategories);
                            if !unicode_category.is_empty() {
                                category = unicode_category;
                            }
                        }
                    }

                    uid = crate::internal::utils::format_class_uid(&class_info.cid);

                    // Try to create component to get bus counts (and detailed bus info if asked).
                    let mut component_ptr: *mut IComponent = ptr::null_mut();
                    let result = factory.createInstance(
                        class_info.cid.as_ptr() as *const std::os::raw::c_char,
                        IComponent::IID.as_ptr() as *const std::os::raw::c_char,
                        &mut component_ptr as *mut _ as *mut _,
                    );

                    if result == kResultOk && !component_ptr.is_null() {
                        let component =
                            ComPtr::<IComponent>::from_raw(component_ptr).ok_or_else(|| {
                                crate::error::Error::Other("Failed to wrap component".to_string())
                            })?;

                        // Initialize with a host context (null crashes u-he/Waves plugins).
                        let result = component.initialize(context);
                        if result != kResultOk {
                            // Keep the class metadata. A failed initialize must not
                            // be paired with terminate or followed by bus queries.
                            log::warn!(
                                "IComponent::initialize failed during discovery: {result:#x}"
                            );
                            break;
                        }

                        // As in PluginImpl, keep the component alive during the
                        // optional runtime query. Older JUCE plugins need it (#69).
                        if collect_details && module_info.is_none() {
                            compatibility =
                                crate::internal::module_info::optional_factory_compatibility(
                                    &factory,
                                );
                        }

                        // Get bus counts
                        audio_inputs = component.getBusCount(kAudio as i32, kInput as i32) as u32;
                        audio_outputs = component.getBusCount(kAudio as i32, kOutput as i32) as u32;

                        // MIDI capability from event bus presence.
                        has_midi_input = component.getBusCount(kEvent as i32, kInput as i32) > 0;
                        has_midi_output = component.getBusCount(kEvent as i32, kOutput as i32) > 0;

                        if collect_details {
                            let collect =
                                |media: i32, dir: i32| -> Vec<crate::discovery::BusInfo> {
                                    let mut out = Vec::new();
                                    let count = component.getBusCount(media, dir);
                                    for idx in 0..count {
                                        let mut bi: VstBusInfo = std::mem::zeroed();
                                        if component.getBusInfo(media, dir, idx, &mut bi)
                                            == kResultOk
                                        {
                                            out.push(crate::discovery::BusInfo {
                                                name: crate::internal::utils::vst_string_to_string(
                                                    &bi.name,
                                                ),
                                                bus_type: bi.busType,
                                                flags: bi.flags as i32,
                                                channel_count: bi.channelCount,
                                            });
                                        }
                                    }
                                    out
                                };
                            buses.audio_inputs = collect(kAudio as i32, kInput as i32);
                            buses.audio_outputs = collect(kAudio as i32, kOutput as i32);
                            buses.event_inputs = collect(kEvent as i32, kInput as i32);
                            buses.event_outputs = collect(kEvent as i32, kOutput as i32);
                        }

                        // GUI detection (lightweight, never calls `createView`). Under
                        // `EditorProbePolicy::Lazy`, do not treat unprobed controller presence as
                        // proof of actual GUI support; otherwise keep the backwards-compatible
                        // controller-presence check.
                        has_gui = match options.editor_probe_policy {
                            crate::plugin::EditorProbePolicy::Lazy => false,
                            crate::plugin::EditorProbePolicy::ProbeOnLoad => {
                                component.cast::<IEditController>().is_some() || {
                                    let mut cid: [std::os::raw::c_char; 16] = [0; 16];
                                    component.getControllerClassId(&mut cid) == kResultOk
                                }
                            }
                        };

                        // Cleanup
                        component.terminate();
                    }

                    break;
                }
            }
        }

        // If no audio component found, use first class
        if plugin_name.is_empty() && num_classes > 0 {
            let mut class_info: PClassInfo = std::mem::zeroed();
            if factory.getClassInfo(0, &mut class_info) == kResultOk {
                plugin_name = crate::internal::utils::c_str_to_string(&class_info.name);
            }
        }

        let info = PluginInfo {
            path: path.to_path_buf(),
            name: if plugin_name.is_empty() {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown")
                    .to_string()
            } else {
                plugin_name
            },
            vendor,
            version,
            category,
            uid,
            audio_inputs,
            audio_outputs,
            has_midi_input,
            has_midi_output,
            has_gui,
        };
        let details = factory_info.map(|factory| DetailedPluginDetails {
            factory,
            classes,
            buses,
            module_info,
            compatibility,
        });
        Ok((info, details))
    }
}

struct DetailedPluginDetails {
    factory: FactoryInfo,
    classes: Vec<ClassInfo>,
    buses: BusLayout,
    module_info: Option<ModuleInfo>,
    compatibility: Vec<ClassCompatibility>,
}

/// What a module's factory declares, without instantiating anything.
///
/// The result of [`list_plugin_classes`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FactoryClasses {
    /// Factory / vendor identity.
    pub factory: FactoryInfo,
    /// Every class the factory exports, in factory order.
    pub classes: Vec<ClassInfo>,
}

/// List the classes a module's factory exports — **without creating any of them**.
///
/// This is the cheap way to answer "what is in this file, and is each entry an instrument
/// or an effect". It loads the module and reads the factory; it never calls
/// `createInstance` or `IComponent::initialize`. That matters for a plugin scanner: a
/// synth typically loads wavetables, scans preset folders, and runs its licence check
/// during construction, which can take seconds per plugin.
///
/// Cheaper still is [`read_module_info`], which reads `moduleinfo.json` and does not load
/// the module at all. It only works for bundles built with SDK 3.7.5 or newer, so the
/// usual scanning order is:
///
/// ```no_run
/// # use std::path::Path;
/// # fn scan(path: &Path) -> vst3_host::Result<()> {
/// let classes = match vst3_host::discovery::read_module_info(path)? {
///     // Declared statically — nothing to load.
///     Some(module_info) => module_info.classes.len(),
///     // No moduleinfo.json: ask the factory, still without instantiating.
///     None => vst3_host::discovery::list_plugin_classes(path)?.classes.len(),
/// };
/// # let _ = classes;
/// # Ok(())
/// # }
/// ```
///
/// Use [`get_plugin_info`] or [`get_detailed_plugin_info`] when you need bus counts,
/// channel layouts, or editor presence — those genuinely require an instance.
///
/// # Errors
///
/// Returns an error if the module cannot be loaded or does not expose a factory. An empty
/// class list is not an error: a factory is allowed to export nothing.
pub fn list_plugin_classes(path: &Path) -> Result<FactoryClasses> {
    use vst3::{ComPtr, Steinberg::*};

    unsafe {
        // `module.get_factory()` binds the shared module lease's retained factory host context.
        let module = crate::internal::module_loader::load_module(path)?;
        let factory_ptr = module.get_factory()?;
        let factory = ComPtr::<IPluginFactory>::from_raw(factory_ptr).ok_or_else(|| {
            crate::Error::PluginLoadFailed("Failed to create factory ComPtr".to_string())
        })?;

        let mut fi: PFactoryInfo = std::mem::zeroed();
        factory.getFactoryInfo(&mut fi);

        Ok(FactoryClasses {
            factory: FactoryInfo {
                vendor: crate::internal::utils::c_str_to_string(&fi.vendor),
                url: crate::internal::utils::c_str_to_string(&fi.url),
                email: crate::internal::utils::c_str_to_string(&fi.email),
                flags: fi.flags,
            },
            classes: collect_classes(&factory),
        })
    }
}

/// Split a `PClassInfo2::subCategories` string into its parts.
///
/// The field is one `|`-joined run — `Instrument|Synth`, `Fx|Reverb` — and is 8-bit even
/// on the UTF-16 interface (`PClassInfoW::subCategories`). Blank parts are dropped, so a
/// trailing separator or an all-blank field yields an empty list rather than empty names.
fn split_sub_categories(joined: &str) -> Vec<String> {
    joined
        .split('|')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// Read every class a factory exports.
///
/// `IPluginFactory` alone carries the name, category, class id, and cardinality.
/// `IPluginFactory2` adds sub-categories, vendor, version, and SDK version, and
/// `IPluginFactory3` repeats them as UTF-16. Newer interfaces win where both answer.
///
/// # Safety
///
/// `factory` must be a live factory from a loaded module, and the module must outlive
/// this call.
unsafe fn collect_classes(
    factory: &vst3::ComPtr<vst3::Steinberg::IPluginFactory>,
) -> Vec<ClassInfo> {
    use vst3::Steinberg::*;

    let utf16 = |value: &[u16]| {
        let end = value.iter().position(|&ch| ch == 0).unwrap_or(value.len());
        String::from_utf16_lossy(&value[..end])
    };
    let split = split_sub_categories;

    let count = factory.countClasses();
    let mut classes = Vec::new();
    for index in 0..count {
        let mut ci: PClassInfo = std::mem::zeroed();
        if factory.getClassInfo(index, &mut ci) != kResultOk {
            continue;
        }

        let mut class = ClassInfo {
            name: crate::internal::utils::c_str_to_string(&ci.name),
            category: crate::internal::utils::c_str_to_string(&ci.category),
            class_id: crate::internal::utils::format_class_uid(&ci.cid),
            cardinality: ci.cardinality,
            ..Default::default()
        };

        if let Some(factory2) = factory.cast::<IPluginFactory2>() {
            let mut info2: PClassInfo2 = std::mem::zeroed();
            if factory2.getClassInfo2(index, &mut info2) == kResultOk {
                class.version = crate::internal::utils::c_str_to_string(&info2.version);
                class.vendor = crate::internal::utils::c_str_to_string(&info2.vendor);
                class.sdk_version = crate::internal::utils::c_str_to_string(&info2.sdkVersion);
                class.sub_categories = split(&crate::internal::utils::c_str_to_string(
                    &info2.subCategories,
                ));
            }
        }

        // The UTF-16 variant is the authority when present: it is the only one that can
        // carry a non-ASCII name or vendor. Empty fields do not overwrite what we have.
        if let Some(factory3) = factory.cast::<IPluginFactory3>() {
            let mut info3: PClassInfoW = std::mem::zeroed();
            if factory3.getClassInfoUnicode(index, &mut info3) == kResultOk {
                for (slot, value) in [
                    (&mut class.name, utf16(&info3.name)),
                    (&mut class.vendor, utf16(&info3.vendor)),
                    (&mut class.version, utf16(&info3.version)),
                    (&mut class.sdk_version, utf16(&info3.sdkVersion)),
                ] {
                    if !value.is_empty() {
                        *slot = value;
                    }
                }
                let sub_categories = split(&crate::internal::utils::c_str_to_string(
                    &info3.subCategories,
                ));
                if !sub_categories.is_empty() {
                    class.sub_categories = sub_categories;
                }
            }
        }

        classes.push(class);
    }
    classes
}

/// Deep-introspect a VST3 plugin: factory identity, exported classes, and bus layout.
///
/// Heavier than [`get_plugin_info`] (it enumerates every class and bus) but still does
/// not require driving audio. For the parameter list, load the plugin and call
/// [`crate::Plugin::get_parameters`].
///
/// **This instantiates the plugin** to read its buses. When you only need the class list
/// and their sub-categories, use [`list_plugin_classes`] instead — same class data,
/// without construction.
pub fn get_detailed_plugin_info(path: &Path) -> Result<DetailedPluginInfo> {
    get_detailed_plugin_info_with_options(path, DiscoveryOptions::default())
}

/// Deep-introspect a VST3 plugin using explicit [`DiscoveryOptions`].
pub fn get_detailed_plugin_info_with_options(
    path: &Path,
    options: DiscoveryOptions,
) -> Result<DetailedPluginInfo> {
    let (info, details) = inspect_plugin_bundle(path, options, true)?;
    let details = details.ok_or_else(|| {
        crate::Error::PluginLoadFailed("missing detailed plugin metadata".to_string())
    })?;
    Ok(DetailedPluginInfo {
        info,
        factory: details.factory,
        classes: details.classes,
        buses: details.buses,
        module_info: details.module_info,
        compatibility: details.compatibility,
    })
}

// ---------------------------------------------------------------------------
// Crash-resistant ("safe") discovery via a probe subprocess.
//
// `get_plugin_info` / `get_detailed_plugin_info` INSTANTIATE each plugin in-process to
// introspect it. Some installed plugins (licensed plugins that fail their auth check,
// etc.) call `abort()` or trigger a pure-virtual call during instantiation — which kills
// the whole host process. A Rust `catch_unwind` cannot help: an `abort()` terminates the
// process, it does not unwind. The only robust isolation is to do the risky introspection
// in a child process so the crash kills the child, not us.
//
// This path is independent of the run-time isolation IPC (`process_isolation` /
// `vst3-host-helper`): it spawns a dedicated, minimal `vst3-host-probe` binary once per
// plugin, reads one JSON line of `DetailedPluginInfo` from its stdout, and skips any
// plugin whose probe crashed / timed out / exited non-zero. Correctness over speed: a
// process spawn per plugin is slower than the in-process scan, which is the accepted
// trade-off for a crash-proof scan.
// ---------------------------------------------------------------------------

/// Why a single plugin was skipped during a safe scan. Surfaced via
/// [`SafeDiscoveryReport`] so callers can log or display *why* a plugin was omitted.
#[derive(Debug, Clone)]
pub enum SafeDiscoverySkip {
    /// The probe process crashed (e.g. the plugin called `abort()` or made a
    /// pure-virtual call) — exactly the case in-process scanning cannot survive.
    Crashed {
        /// The plugin path that was skipped.
        path: PathBuf,
        /// Human-readable detail (exit status / signal).
        detail: String,
    },
    /// The probe did not finish within the timeout and was killed.
    TimedOut {
        /// The plugin path that was skipped.
        path: PathBuf,
    },
    /// The probe ran but reported a (non-crash) failure introspecting the plugin.
    Failed {
        /// The plugin path that was skipped.
        path: PathBuf,
        /// Error detail from the probe (or this process).
        detail: String,
    },
}

impl SafeDiscoverySkip {
    /// The plugin path that was skipped.
    pub fn path(&self) -> &Path {
        match self {
            SafeDiscoverySkip::Crashed { path, .. }
            | SafeDiscoverySkip::TimedOut { path }
            | SafeDiscoverySkip::Failed { path, .. } => path,
        }
    }
}

/// Result of a crash-resistant scan: the plugins that introspected cleanly, plus a record
/// of every plugin that was skipped and why.
#[derive(Debug, Default)]
pub struct SafeDiscoveryReport {
    /// Plugins that introspected successfully.
    pub plugins: Vec<DetailedPluginInfo>,
    /// Plugins that were skipped (crashed / timed out / failed), with the reason.
    pub skipped: Vec<SafeDiscoverySkip>,
    /// Why the scan could not run at all, if it could not — the probe binary was missing or
    /// unusable, so **no plugin was examined**. An empty report with `error: None` means the
    /// scan ran and found nothing; an empty report with `error: Some(..)` means it never ran,
    /// and a host should say so rather than claim there are no plugins installed.
    pub error: Option<String>,
}

impl SafeDiscoveryReport {
    /// Whether the scan actually ran. `false` means [`Self::error`] explains why not, and
    /// [`Self::plugins`] / [`Self::skipped`] are empty for that reason alone.
    pub fn scan_ran(&self) -> bool {
        self.error.is_none()
    }
}

/// Whether this executable is itself running from a cargo `target/{debug,release}` tree — i.e.
/// it is a `cargo run` / `cargo test` / example binary rather than a deployed application.
///
/// Used to decide whether it is reasonable to go looking for sibling helper binaries in ancestor
/// directories: inside a build tree that is the whole point, and outside one it would mean
/// executing something from a path the host doesn't control.
pub(crate) fn running_from_cargo_target(exe_dir: &Path) -> bool {
    exe_dir.ancestors().any(|dir| {
        matches!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("debug") | Some("release")
        ) && dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("target")
    })
}

/// Find a companion executable (the isolation helper or the discovery probe) for the executable
/// in `exe_dir`, trying each of `names` at each location in turn:
///
/// 1. beside the executable;
/// 2. one level up when the executable is a cargo example (`…/examples/`), where bins land;
/// 3. in an ancestor's `target/{debug,release}`, up to the workspace root, and only when
///    [`running_from_cargo_target`] holds.
///
/// Step 3 exists for `cargo test`, whose binaries sit in `target/<profile>/deps` or deeper, out
/// of reach of the first two. For a deployed application it would be a liability: the walk
/// reaches into directories an unprivileged process can write, and the binary it finds is
/// executed and then trusted for everything the host learns about a plugin. Deployed builds
/// place the binary beside the executable or name it explicitly.
pub(crate) fn find_sibling_binary(exe_dir: &Path, names: &[String]) -> Option<PathBuf> {
    let in_dir = |dir: &Path| names.iter().map(|name| dir.join(name)).find(|p| p.exists());

    if let Some(found) = in_dir(exe_dir) {
        return Some(found);
    }
    if exe_dir.file_name() == Some(std::ffi::OsStr::new("examples")) {
        if let Some(found) = exe_dir.parent().and_then(in_dir) {
            return Some(found);
        }
    }
    if running_from_cargo_target(exe_dir) {
        let mut current = exe_dir;
        while let Some(parent) = current.parent() {
            for profile in ["debug", "release"] {
                if let Some(found) = in_dir(&parent.join("target").join(profile)) {
                    return Some(found);
                }
            }
            if parent.join("Cargo.toml").exists() {
                break;
            }
            current = parent;
        }
    }
    None
}

/// Spawn `command`, waiting out a transient "text file busy".
///
/// On Linux, `exec` fails with `ETXTBSY` while any process holds the executable open for
/// writing. A helper that was only just written or installed hits this when another thread
/// forks at the wrong moment: the forked child inherits the writer's descriptor and keeps it
/// until its own `exec`. The window is a few milliseconds, so retry briefly instead of failing.
pub(crate) fn spawn_retrying_busy(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    const ATTEMPTS: u32 = 50;
    const PAUSE: Duration = Duration::from_millis(10);

    let mut attempt = 1;
    loop {
        match command.spawn() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(PAUSE);
            }
            result => return result,
        }
    }
}

/// Locate the `vst3-host-probe` binary that does the risky introspection out-of-process.
///
/// An explicit `VST3_HOST_PROBE_PATH` wins; otherwise the probe is looked up with
/// [`find_sibling_binary`], as the isolation layer looks up `vst3-host-helper`.
fn find_probe_binary() -> std::result::Result<PathBuf, String> {
    let probe_name = format!("vst3-host-probe{}", std::env::consts::EXE_SUFFIX);

    if let Some(p) = std::env::var_os("VST3_HOST_PROBE_PATH").map(PathBuf::from) {
        if p.exists() {
            return Ok(p);
        }
        return Err(format!(
            "VST3_HOST_PROBE_PATH does not exist: {}",
            p.display()
        ));
    }

    let exe_path =
        std::env::current_exe().map_err(|e| format!("Failed to get current exe: {}", e))?;
    let exe_dir = exe_path.parent().ok_or("Failed to get exe directory")?;

    if let Some(probe) = find_sibling_binary(exe_dir, std::slice::from_ref(&probe_name)) {
        return Ok(probe);
    }

    Err(format!(
        "Probe executable '{probe_name}' not found near {} or in target/{{debug,release}}. \
         Build it with `cargo build --bin vst3-host-probe`, or set VST3_HOST_PROBE_PATH.",
        exe_dir.display()
    ))
}

/// Outcome of probing a single plugin out-of-process.
enum ProbeOutcome {
    /// Introspection succeeded.
    Ok(Box<DetailedPluginInfo>),
    /// The probe process crashed (killed by a signal / non-graceful exit).
    Crashed(String),
    /// The probe exceeded the timeout and was killed.
    TimedOut,
    /// The probe ran but reported a (non-crash) failure.
    Failed(String),
}

/// Extra time allowed for the probe's already-written output to reach us after the child has
/// exited, when the timeout budget is already spent. Bounded, unlike waiting for pipe EOF.
const PROBE_OUTPUT_GRACE: Duration = Duration::from_millis(250);

/// Run the probe binary against one plugin path with a timeout, returning the parsed
/// outcome. The crash of a misbehaving plugin kills *the probe child*, surfacing here as
/// [`ProbeOutcome::Crashed`] rather than taking down this process.
///
/// Every wait here is bounded. A plugin that spawns a grandchild (a license daemon, say)
/// hands it the inherited stdout pipe, whose write end then stays open after the probe itself
/// exits or is killed — so a read-to-EOF, or a `join()` on the thread performing it, would
/// outlive the timeout by the grandchild's lifetime and defeat the very timeout the safe scan
/// exists for. The reader thread is therefore detached and reports through a channel we only
/// ever wait on with a deadline; it reads a line at a time so the probe's single JSON line
/// arrives without EOF.
fn run_probe(probe: &Path, plugin: &Path, timeout: Duration) -> ProbeOutcome {
    use std::process::{Command, Stdio};

    let mut child = match spawn_retrying_busy(
        Command::new(probe)
            .arg(plugin)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    ) {
        Ok(c) => c,
        Err(e) => return ProbeOutcome::Failed(format!("failed to spawn probe: {e}")),
    };

    // Read stdout on a detached thread so we can enforce a wall-clock timeout on the child.
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return ProbeOutcome::Failed("probe produced no stdout pipe".to_string());
        }
    };
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut line = String::new();
        // One JSON object on one line is the probe's entire protocol, so a line read (rather
        // than read-to-end) completes as soon as it is written, whoever else holds the pipe.
        let mut reader = std::io::BufReader::new(stdout);
        let _ = reader.read_line(&mut line);
        // The receiver is gone once `run_probe` has returned; dropping the line is correct.
        let _ = tx.send(line);
    });

    /// Time left before `deadline`, never zero: a bounded grace so output the child already
    /// wrote is not thrown away just because the budget ran out at the same moment.
    fn remaining(deadline: std::time::Instant) -> Duration {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(PROBE_OUTPUT_GRACE)
    }

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Child exited; collect what it printed, still under a deadline.
                let output = rx.recv_timeout(remaining(deadline)).unwrap_or_default();
                if status.success() {
                    let line = output.trim();
                    return match serde_json::from_str::<DetailedPluginInfo>(line) {
                        Ok(info) => ProbeOutcome::Ok(Box::new(info)),
                        Err(e) => ProbeOutcome::Failed(format!(
                            "probe succeeded but its output did not parse: {e}"
                        )),
                    };
                }
                // Non-success exit. A signal-kill (segfault/abort) has no exit code on
                // Unix; treat both signal deaths and explicit non-zero exits as a crash —
                // the point of the safe path is that *neither* is fatal to us.
                return ProbeOutcome::Crashed(format!("probe exited with {status}"));
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return ProbeOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return ProbeOutcome::Failed(format!("failed to wait on probe: {e}"));
            }
        }
    }
}

/// Crash-resistantly introspect a single plugin out-of-process.
///
/// Spawns the `vst3-host-probe` binary to do the risky instantiation in a child process,
/// so a plugin that `abort()`s or makes a pure-virtual call during init kills the child
/// instead of this process. Returns `Ok(info)` on success; `Err` (with a descriptive
/// message) if the probe crashed, timed out, failed, or could not be located — callers
/// that want a "skip the bad one and keep going" scan should use
/// [`discover_plugins_safe`] instead, which never returns an error for a single bad plugin.
pub fn probe_plugin_info_isolated(path: &Path, timeout: Duration) -> Result<DetailedPluginInfo> {
    let probe = find_probe_binary().map_err(crate::Error::Other)?;
    probe_plugin_info_with(&probe, path, timeout)
}

/// The probe binary for host scans, or `None` when it cannot be located.
pub(crate) fn locate_probe_binary() -> Option<PathBuf> {
    find_probe_binary().ok()
}

/// Introspect one plugin with an already-located probe binary.
pub(crate) fn probe_plugin_info_with(
    probe: &Path,
    path: &Path,
    timeout: Duration,
) -> Result<DetailedPluginInfo> {
    match run_probe(probe, path, timeout) {
        ProbeOutcome::Ok(info) => Ok(*info),
        ProbeOutcome::Crashed(detail) => Err(crate::Error::PluginLoadFailed(format!(
            "probe crashed introspecting {}: {detail}",
            path.display()
        ))),
        ProbeOutcome::TimedOut => Err(crate::Error::PluginTimeout),
        ProbeOutcome::Failed(detail) => Err(crate::Error::PluginLoadFailed(detail)),
    }
}

/// Crash-resistantly discover plugins in `paths`: introspect every `.vst3` bundle in a
/// child process and **skip** any plugin whose probe crashes, hangs, or fails — the scan
/// always completes and returns the plugins it could introspect.
///
/// This is the robust answer to "one bad plugin in the folder takes down the scan": an
/// `abort()`/pure-virtual-call during instantiation kills the probe child, not the host.
/// Each skipped plugin is logged (`log::warn!`) and recorded in
/// [`SafeDiscoveryReport::skipped`].
///
/// Trade-off: this spawns one `vst3-host-probe` process per plugin, so it is slower than
/// the in-process [`crate::Vst3Host::discover_plugins`]. Use it for a robust "safe scan"
/// of an untrusted folder; keep the in-process path for speed when you trust the plugins.
///
/// If the probe binary cannot be located the scan cannot run at all: the returned report is
/// empty and carries the reason in [`SafeDiscoveryReport::error`]. Check
/// [`SafeDiscoveryReport::scan_ran`] before reporting "no plugins found" — the two are
/// otherwise indistinguishable.
pub fn discover_plugins_safe(paths: &[PathBuf], timeout: Duration) -> SafeDiscoveryReport {
    let probe = match find_probe_binary() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("Safe discovery unavailable: {e}");
            return SafeDiscoveryReport {
                error: Some(e),
                ..Default::default()
            };
        }
    };

    let plugin_paths = scan_directories(paths).unwrap_or_default();
    let mut report = SafeDiscoveryReport::default();

    for path in plugin_paths {
        match run_probe(&probe, &path, timeout) {
            ProbeOutcome::Ok(info) => report.plugins.push(*info),
            ProbeOutcome::Crashed(detail) => {
                log::warn!(
                    "Skipping plugin that crashed the probe: {} ({detail})",
                    path.display()
                );
                report
                    .skipped
                    .push(SafeDiscoverySkip::Crashed { path, detail });
            }
            ProbeOutcome::TimedOut => {
                log::warn!("Skipping plugin whose probe timed out: {}", path.display());
                report.skipped.push(SafeDiscoverySkip::TimedOut { path });
            }
            ProbeOutcome::Failed(detail) => {
                log::warn!(
                    "Skipping plugin the probe could not introspect: {} ({detail})",
                    path.display()
                );
                report
                    .skipped
                    .push(SafeDiscoverySkip::Failed { path, detail });
            }
        }
    }

    report
}

/// The `Contents` folders of a Windows VST3 bundle holding a binary that a process built for
/// `arch` (a `std::env::consts::ARCH` value) can load, its own architecture's first.
///
/// Which binaries load where follows Windows on Arm ABI rules and Steinberg's plug-in format doc:
/// - `x86` loads only `x86-win`;
/// - `x86_64` loads `x86_64-win` on Intel/AMD Windows, and also `arm64ec-win` / `arm64x-win`
///   when running emulated on Arm64 Windows;
/// - `arm64ec` loads `arm64ec-win`, `arm64x-win`, and `x86_64-win` (the SDK's `module_win32.cpp`
///   order), never pure `arm64-win`;
/// - `aarch64` (native Arm64 classic) loads `arm64-win` and `arm64x-win`, never `arm64ec-win`
///   or `x86_64-win`.
///
/// Compiled into tests on every platform so CI verifies all architectures everywhere.
#[cfg(any(test, target_os = "windows"))]
fn windows_arch_folders(arch: &str, on_arm64_windows: bool) -> &'static [&'static str] {
    match arch {
        "x86" => &["x86-win"],
        "x86_64" if on_arm64_windows => &["x86_64-win", "arm64ec-win", "arm64x-win"],
        "x86_64" => &["x86_64-win"],
        "arm64ec" => &["arm64ec-win", "arm64x-win", "x86_64-win"],
        "aarch64" => &["arm64-win", "arm64x-win"],
        _ => &[],
    }
}

/// Windows binary ABI detected from a PE image's COFF machine, Load Config CHPE metadata, and
/// Dynamic Value Relocation Table (DVRT).
#[cfg(any(test, target_os = "windows"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsBinaryAbi {
    X86,
    X64,
    Arm64,
    Arm64Ec,
    Arm64X,
}

#[cfg(any(test, target_os = "windows"))]
impl WindowsBinaryAbi {
    fn name(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::X64 => "x86_64",
            Self::Arm64 => "arm64",
            Self::Arm64Ec => "arm64ec",
            Self::Arm64X => "arm64x",
        }
    }

    fn is_loadable_by(self, arch: &str, on_arm64_windows: bool) -> bool {
        match arch {
            "x86" => matches!(self, Self::X86),
            "x86_64" if on_arm64_windows => {
                matches!(self, Self::X64 | Self::Arm64Ec | Self::Arm64X)
            }
            "x86_64" => matches!(self, Self::X64),
            "arm64ec" => matches!(self, Self::Arm64Ec | Self::Arm64X | Self::X64),
            "aarch64" => matches!(self, Self::Arm64 | Self::Arm64X),
            _ => false,
        }
    }
}

/// Inspect a Windows PE file's COFF machine and hybrid ARM64 metadata (CHPE / ARM64X DVRT).
///
/// Returns `None` if the file cannot be read or is not a recognized PE image (so non-PE test
/// fixtures and callers fall back to the bundle folder layout). Reads only the PE headers,
/// Load Config directory, and DVRT entry headers in bounded I/O without loading the whole DLL.
#[cfg(any(test, target_os = "windows"))]
fn detect_windows_pe_abi_file(path: &Path) -> Option<WindowsBinaryAbi> {
    let mut file = std::fs::File::open(path).ok()?;
    detect_windows_pe_abi_reader(&mut file)
}

#[cfg(any(test, target_os = "windows"))]
fn detect_windows_pe_abi_reader<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
) -> Option<WindowsBinaryAbi> {
    use std::io::SeekFrom;

    const PE_MACHINE_I386: u16 = 0x014c;
    const PE_MACHINE_AMD64: u16 = 0x8664;
    const PE_MACHINE_ARM64: u16 = 0xaa64;
    const PE_MACHINE_ARM64EC: u16 = 0xa641;
    const PE_MACHINE_ARM64X: u16 = 0xa64e;
    const PE32_PLUS_MAGIC: u16 = 0x020b;
    const LOAD_CONFIG_DIR_INDEX: usize = 10;
    const MIN_PE32_PLUS_OPT_HEADER_FOR_LOAD_CONFIG: usize = 112 + (LOAD_CONFIG_DIR_INDEX + 1) * 8;
    const LOAD_CONFIG_CHPE_OFFSET: usize = 0xC8;
    const LOAD_CONFIG_CHPE_END: usize = 0xD0;
    const LOAD_CONFIG_DVRT_VA_OFFSET: usize = 0xC0;
    const LOAD_CONFIG_DVRT_VA_END: usize = 0xC8;
    const LOAD_CONFIG_DVRT_OFFSET_FIELD: usize = 0xE0;
    const LOAD_CONFIG_DVRT_SECTION_FIELD: usize = 0xE4;
    const LOAD_CONFIG_DVRT_SECTION_END: usize = 0xE8;
    const IMAGE_DYNAMIC_RELOCATION_ARM64X: u64 = 6;
    const MAX_PE_SECTIONS: usize = 256;
    const MAX_DVRT_ENTRIES: usize = 256;

    #[derive(Clone, Copy)]
    struct PeSection {
        virtual_size: u32,
        virtual_address: u32,
        size_of_raw_data: u32,
        pointer_to_raw_data: u32,
    }

    fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
        let slice = bytes.get(offset..offset.checked_add(2)?)?;
        Some(u16::from_le_bytes([slice[0], slice[1]]))
    }

    fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
        let slice = bytes.get(offset..offset.checked_add(4)?)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
        let slice = bytes.get(offset..offset.checked_add(8)?)?;
        Some(u64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    fn rva_to_file_offset(sections: &[PeSection], rva: u32) -> Option<u64> {
        sections.iter().find_map(|section| {
            let delta = rva.checked_sub(section.virtual_address)?;
            let within_raw = delta < section.size_of_raw_data;
            let within_virtual = section.virtual_size == 0 || delta < section.virtual_size;
            if within_raw && within_virtual {
                u64::from(section.pointer_to_raw_data).checked_add(u64::from(delta))
            } else {
                None
            }
        })
    }

    fn dvrt_has_arm64x<R: std::io::Read + std::io::Seek>(
        reader: &mut R,
        dvrt_file_offset: u64,
    ) -> bool {
        if reader.seek(SeekFrom::Start(dvrt_file_offset)).is_err() {
            return false;
        }
        let mut header = [0u8; 8];
        if reader.read_exact(&mut header).is_err() {
            return false;
        }
        let version = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let table_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
        let mut consumed = 0u64;
        for _ in 0..MAX_DVRT_ENTRIES {
            if consumed >= table_size {
                break;
            }
            match version {
                1 => {
                    if table_size - consumed < 12 {
                        break;
                    }
                    let mut entry = [0u8; 12];
                    if reader.read_exact(&mut entry).is_err() {
                        break;
                    }
                    let symbol = u64::from_le_bytes([
                        entry[0], entry[1], entry[2], entry[3], entry[4], entry[5], entry[6],
                        entry[7],
                    ]);
                    if symbol == IMAGE_DYNAMIC_RELOCATION_ARM64X {
                        return true;
                    }
                    let base_reloc_size =
                        u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
                    let Some(step) = 12u64.checked_add(u64::from(base_reloc_size)) else {
                        break;
                    };
                    if step > table_size - consumed {
                        break;
                    }
                    if base_reloc_size > 0
                        && reader
                            .seek(SeekFrom::Current(i64::from(base_reloc_size)))
                            .is_err()
                    {
                        break;
                    }
                    consumed += step;
                }
                2 => {
                    if table_size - consumed < 24 {
                        break;
                    }
                    let mut entry = [0u8; 24];
                    if reader.read_exact(&mut entry).is_err() {
                        break;
                    }
                    let header_size =
                        u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]) as u64;
                    let fixup_size =
                        u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]) as u64;
                    let symbol = u64::from_le_bytes([
                        entry[8], entry[9], entry[10], entry[11], entry[12], entry[13], entry[14],
                        entry[15],
                    ]);
                    if header_size < 24 {
                        break;
                    }
                    if symbol == IMAGE_DYNAMIC_RELOCATION_ARM64X {
                        return true;
                    }
                    let Some(step) = header_size.checked_add(fixup_size) else {
                        break;
                    };
                    if step > table_size - consumed {
                        break;
                    }
                    let skip = step - 24;
                    if skip > 0 {
                        let Ok(skip_i64) = i64::try_from(skip) else {
                            break;
                        };
                        if reader.seek(SeekFrom::Current(skip_i64)).is_err() {
                            break;
                        }
                    }
                    consumed += step;
                }
                _ => break,
            }
        }
        false
    }

    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut dos_header = [0u8; 0x40];
    reader.read_exact(&mut dos_header).ok()?;
    if &dos_header[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u64::from(read_u32_le(&dos_header, 0x3C)?);

    reader.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe_and_coff = [0u8; 24];
    reader.read_exact(&mut pe_and_coff).ok()?;
    if &pe_and_coff[0..4] != b"PE\0\0" {
        return None;
    }

    let machine = read_u16_le(&pe_and_coff, 4)?;
    let num_sections = usize::from(read_u16_le(&pe_and_coff, 6)?);
    let size_of_optional_header = usize::from(read_u16_le(&pe_and_coff, 20)?);

    match machine {
        PE_MACHINE_I386 => return Some(WindowsBinaryAbi::X86),
        PE_MACHINE_ARM64EC => return Some(WindowsBinaryAbi::Arm64Ec),
        PE_MACHINE_ARM64X => return Some(WindowsBinaryAbi::Arm64X),
        PE_MACHINE_AMD64 | PE_MACHINE_ARM64 => {}
        _ => return None,
    }

    let default_abi = if machine == PE_MACHINE_AMD64 {
        WindowsBinaryAbi::X64
    } else {
        WindowsBinaryAbi::Arm64
    };

    if size_of_optional_header < MIN_PE32_PLUS_OPT_HEADER_FOR_LOAD_CONFIG
        || num_sections == 0
        || num_sections > MAX_PE_SECTIONS
    {
        return Some(default_abi);
    }

    let mut opt_prefix = [0u8; MIN_PE32_PLUS_OPT_HEADER_FOR_LOAD_CONFIG];
    if reader.read_exact(&mut opt_prefix).is_err() {
        return Some(default_abi);
    }
    if read_u16_le(&opt_prefix, 0) != Some(PE32_PLUS_MAGIC) {
        return Some(default_abi);
    }
    let Some(image_base) = read_u64_le(&opt_prefix, 24) else {
        return Some(default_abi);
    };
    let Some(num_rva_and_sizes) = read_u32_le(&opt_prefix, 108) else {
        return Some(default_abi);
    };
    if num_rva_and_sizes as usize <= LOAD_CONFIG_DIR_INDEX {
        return Some(default_abi);
    }
    let load_config_rva = read_u32_le(&opt_prefix, 112 + LOAD_CONFIG_DIR_INDEX * 8).unwrap_or(0);
    if load_config_rva == 0 {
        return Some(default_abi);
    }

    let section_table_offset = pe_offset
        .checked_add(24)?
        .checked_add(size_of_optional_header as u64)?;
    if reader.seek(SeekFrom::Start(section_table_offset)).is_err() {
        return Some(default_abi);
    }
    let mut section_bytes = vec![0u8; num_sections * 40];
    if reader.read_exact(&mut section_bytes).is_err() {
        return Some(default_abi);
    }
    let mut sections = Vec::with_capacity(num_sections);
    for chunk in section_bytes.chunks_exact(40) {
        sections.push(PeSection {
            virtual_size: read_u32_le(chunk, 8).unwrap_or(0),
            virtual_address: read_u32_le(chunk, 12).unwrap_or(0),
            size_of_raw_data: read_u32_le(chunk, 16).unwrap_or(0),
            pointer_to_raw_data: read_u32_le(chunk, 20).unwrap_or(0),
        });
    }

    let Some(load_config_offset) = rva_to_file_offset(&sections, load_config_rva) else {
        return Some(default_abi);
    };
    if reader.seek(SeekFrom::Start(load_config_offset)).is_err() {
        return Some(default_abi);
    }
    let mut load_config_size_buf = [0u8; 4];
    if reader.read_exact(&mut load_config_size_buf).is_err() {
        return Some(default_abi);
    }
    let load_config_size = u32::from_le_bytes(load_config_size_buf) as usize;
    let to_read = load_config_size.min(LOAD_CONFIG_DVRT_SECTION_END);
    if to_read < 4 {
        return Some(default_abi);
    }
    let mut load_config = vec![0u8; to_read];
    load_config[..4].copy_from_slice(&load_config_size_buf);
    if reader.read_exact(&mut load_config[4..]).is_err() {
        return Some(default_abi);
    }

    if machine == PE_MACHINE_AMD64 {
        // Linked Arm64EC binaries carry an AMD64 COFF machine type plus a non-zero
        // CHPEMetadataPointer in their Load Config directory.
        let has_chpe = to_read >= LOAD_CONFIG_CHPE_END
            && read_u64_le(&load_config, LOAD_CONFIG_CHPE_OFFSET).unwrap_or(0) != 0;
        return Some(if has_chpe {
            WindowsBinaryAbi::Arm64Ec
        } else {
            WindowsBinaryAbi::X64
        });
    }

    // Machine == PE_MACHINE_ARM64: Arm64X carries IMAGE_DYNAMIC_RELOCATION_ARM64X in its DVRT.
    let dvrt_offset = if to_read >= LOAD_CONFIG_DVRT_SECTION_END {
        let section_1based =
            usize::from(read_u16_le(&load_config, LOAD_CONFIG_DVRT_SECTION_FIELD).unwrap_or(0));
        let rel_offset = read_u32_le(&load_config, LOAD_CONFIG_DVRT_OFFSET_FIELD).unwrap_or(0);
        if section_1based > 0 {
            sections.get(section_1based - 1).and_then(|section| {
                (rel_offset < section.size_of_raw_data)
                    .then(|| {
                        u64::from(section.pointer_to_raw_data).checked_add(u64::from(rel_offset))
                    })
                    .flatten()
            })
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| {
        if to_read < LOAD_CONFIG_DVRT_VA_END {
            return None;
        }
        let dvrt_va = read_u64_le(&load_config, LOAD_CONFIG_DVRT_VA_OFFSET)?;
        let rva = u32::try_from(dvrt_va.checked_sub(image_base)?).ok()?;
        rva_to_file_offset(&sections, rva)
    });

    if let Some(offset) = dvrt_offset {
        if dvrt_has_arm64x(reader, offset) {
            return Some(WindowsBinaryAbi::Arm64X);
        }
    }

    Some(WindowsBinaryAbi::Arm64)
}

/// The `Contents` folder of a Linux VST3 bundle holding a binary that a process built for
/// `arch` (a `std::env::consts::ARCH` value) can load.
#[cfg(any(test, target_os = "linux"))]
fn linux_arch_folders(arch: &str) -> &'static [&'static str] {
    match arch {
        "x86" => &["i386-linux"],
        "x86_64" => &["x86_64-linux"],
        "aarch64" => &["aarch64-linux"],
        _ => &[],
    }
}

/// Regular files with `extension` inside `bundle_path/Contents/<folder>`, ordered
/// deterministically: the VST3 spec's `<bundle_stem>.<extension>` first when present, then
/// remaining candidates sorted by path.
#[cfg(any(test, target_os = "windows", target_os = "linux"))]
fn folder_binaries(bundle_path: &Path, folder: &str, extension: &str) -> Vec<PathBuf> {
    let dir = bundle_path.join("Contents").join(folder);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let expected_name = bundle_path
        .file_stem()
        .map(|stem| Path::new(stem).with_extension(extension));
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension() == Some(std::ffi::OsStr::new(extension)))
        .collect();
    candidates.sort();
    if let Some(expected_name) = expected_name {
        let expected_path = dir.join(expected_name);
        if let Some(position) = candidates.iter().position(|path| path == &expected_path) {
            candidates[..=position].rotate_right(1);
        }
    }
    candidates
}

/// The first binary with `extension` in the first of the bundle's `Contents/<folder>` folders
/// that holds one, selected deterministically.
#[cfg(any(test, target_os = "linux"))]
fn find_arch_binary(bundle_path: &Path, folders: &[&str], extension: &str) -> Option<PathBuf> {
    folders.iter().find_map(|folder| {
        folder_binaries(bundle_path, folder, extension)
            .into_iter()
            .next()
    })
}

/// The error for a bundle without a binary this process can load. The bundle exists, so this is
/// a failure to load it rather than a missing plugin.
#[cfg(any(test, target_os = "windows", target_os = "linux"))]
fn no_loadable_binary_for(bundle_path: &Path, arch: &str, folders: &[&str]) -> crate::Error {
    let searched = if folders.is_empty() {
        "none".to_owned()
    } else {
        folders.join(", ")
    };
    crate::Error::PluginLoadFailed(format!(
        "{} has no binary this {arch} process can load (Contents folders searched: {searched})",
        bundle_path.display(),
    ))
}

/// Select the deterministic Windows VST3 binary from `bundle_path` for a process running as
/// `arch` (and `on_arm64_windows`), verifying PE ABI metadata when a candidate is a PE image.
#[cfg(any(test, target_os = "windows"))]
fn select_windows_binary(
    bundle_path: &Path,
    arch: &str,
    on_arm64_windows: bool,
) -> Result<PathBuf> {
    let folders = windows_arch_folders(arch, on_arm64_windows);
    let mut rejected: Option<(PathBuf, WindowsBinaryAbi)> = None;

    for folder in folders {
        for candidate in folder_binaries(bundle_path, folder, "vst3") {
            match detect_windows_pe_abi_file(&candidate) {
                Some(abi) if !abi.is_loadable_by(arch, on_arm64_windows) => {
                    log::warn!(
                        "skipping {}: {} binary is not loadable by this {arch} process",
                        candidate.display(),
                        abi.name(),
                    );
                    if rejected.is_none() {
                        rejected = Some((candidate, abi));
                    }
                }
                _ => return Ok(candidate),
            }
        }
    }

    if let Some((rejected_path, abi)) = rejected {
        let searched = if folders.is_empty() {
            "none".to_owned()
        } else {
            folders.join(", ")
        };
        return Err(crate::Error::PluginLoadFailed(format!(
            "{} has no binary this {arch} process can load: found {} binary at {} \
             (Contents folders searched: {searched})",
            bundle_path.display(),
            abi.name(),
            rejected_path.display(),
        )));
    }

    Err(no_loadable_binary_for(bundle_path, arch, folders))
}

/// Platform-specific VST3 binary path resolution.
///
/// A path to a file is returned as given. On macOS the binary comes from `Contents/MacOS`. On
/// Windows and Linux only the `Contents/<arch>` folders holding a binary this process can load
/// are searched, its own architecture's first, preferring `<bundle_stem>.<ext>` and otherwise
/// sorting deterministically. On Windows, PE headers (including Arm64EC CHPE metadata and
/// Arm64X dynamic value relocations) are checked when present so a mispackaged binary is skipped
/// in favor of a loadable fallback or rejected with `Error::PluginLoadFailed`.
pub fn get_vst3_binary_path(bundle_path: &Path) -> Result<PathBuf> {
    // If it's already pointing to the binary, use it
    if bundle_path.is_file() {
        return Ok(bundle_path.to_path_buf());
    }

    // Platform-specific VST3 bundle handling
    #[cfg(target_os = "macos")]
    {
        // macOS: .vst3 bundle structure
        if bundle_path.extension() == Some(std::ffi::OsStr::new("vst3")) {
            let contents_path = bundle_path.join("Contents").join("MacOS");
            if let Ok(entries) = std::fs::read_dir(&contents_path) {
                for entry in entries.flatten() {
                    let file_path = entry.path();
                    if file_path.is_file() {
                        if let Some(name) = file_path.file_name() {
                            if let Some(name_str) = name.to_str() {
                                // Skip hidden files and common non-binary files
                                if !name_str.starts_with('.')
                                    && !name_str.ends_with(".plist")
                                    && !name_str.ends_with(".txt")
                                {
                                    return Ok(file_path);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        // Windows: .vst3 file or folder structure
        if bundle_path.is_dir() {
            // Only the per-arch Contents folders this process can load; a bundle may ship
            // binaries for several architectures side by side.
            return select_windows_binary(
                bundle_path,
                std::env::consts::ARCH,
                crate::internal::module_loader::windows::runs_on_arm64_windows(),
            );
        }
    }

    #[cfg(target_os = "linux")]
    {
        // Linux: Similar to Windows
        if bundle_path.is_dir() {
            let folders = linux_arch_folders(std::env::consts::ARCH);
            return find_arch_binary(bundle_path, folders, "so").ok_or_else(|| {
                no_loadable_binary_for(bundle_path, std::env::consts::ARCH, folders)
            });
        }
    }

    Err(crate::Error::PluginNotFound(format!(
        "Could not find VST3 binary in bundle: {}",
        bundle_path.display()
    )))
}

#[cfg(test)]
mod bundle_binary_tests {
    use super::*;

    /// A bundle in the temp dir with an empty `Test.<extension>` in each of `folders`, removed
    /// on drop.
    struct TempBundle(PathBuf);

    impl TempBundle {
        fn new(folders: &[&str], extension: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let bundle = std::env::temp_dir().join(format!(
                "vst3-host-multi-arch-{}-{}.vst3",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            // A bundle left by a killed run with the same process id would add stray binaries.
            let _ = std::fs::remove_dir_all(&bundle);
            for folder in folders {
                let dir = bundle.join("Contents").join(folder);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(format!("Test.{extension}")), b"").unwrap();
            }
            Self(bundle)
        }
    }

    impl Drop for TempBundle {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The folders each kind of Windows process looks in, in order, written out apart from
    /// `windows_arch_folders` so a wrong entry there can't become its own expectation.
    #[test]
    fn a_windows_process_looks_only_in_folders_it_can_load_its_own_first() {
        // (process architecture, runs on Arm64 Windows, folders looked in)
        let cases: &[(&str, bool, &[&str])] = &[
            ("x86", false, &["x86-win"]),
            ("x86_64", false, &["x86_64-win"]),
            ("x86_64", true, &["x86_64-win", "arm64ec-win", "arm64x-win"]),
            (
                "arm64ec",
                true,
                &["arm64ec-win", "arm64x-win", "x86_64-win"],
            ),
            ("aarch64", true, &["arm64-win", "arm64x-win"]),
        ];
        for &(arch, on_arm64, expected) in cases {
            assert_eq!(
                windows_arch_folders(arch, on_arm64),
                expected,
                "{arch} process, on Arm64 Windows: {on_arm64}"
            );
        }
    }

    /// The folder each kind of Linux process looks in.
    #[test]
    fn a_linux_process_looks_only_in_its_own_folder() {
        for (arch, expected) in [
            ("x86", "i386-linux"),
            ("x86_64", "x86_64-linux"),
            ("aarch64", "aarch64-linux"),
        ] {
            assert_eq!(linux_arch_folders(arch), [expected], "{arch} process");
        }
    }

    /// The first listed folder that holds a binary wins: without the process's own binary the
    /// next folder it can load is taken, and folders it can't load are never looked in.
    #[test]
    fn a_missing_native_binary_falls_back_in_order_to_a_loadable_one() {
        let bundle = TempBundle::new(&["fallback-a", "fallback-b", "unloadable"], "vst3");
        let found_in = |folders: &[&str]| {
            let binary = find_arch_binary(&bundle.0, folders, "vst3")?;
            Some(binary.parent()?.file_name()?.to_str()?.to_owned())
        };
        let a_first = found_in(&["native", "fallback-a", "fallback-b"]);
        assert_eq!(a_first.as_deref(), Some("fallback-a"));
        let b_first = found_in(&["native", "fallback-b", "fallback-a"]);
        assert_eq!(b_first.as_deref(), Some("fallback-b"));
        assert_eq!(found_in(&["native"]), None);
    }

    /// Build a minimal valid PE binary fixture for a given Windows ABI.
    fn pe_fixture(abi: WindowsBinaryAbi, dvrt_version: u32, use_va_dvrt: bool) -> Vec<u8> {
        let pe_off = 0x80usize;
        let opt_size = 240usize;
        let sec_off = pe_off + 24 + opt_size;
        let raw_off = 0x300usize;
        let load_config_off = raw_off;
        let dvrt_rel_off = 0x100usize;
        let dvrt_off = raw_off + dvrt_rel_off;
        let image_base = 0x1_8000_0000u64;
        let sec_rva = 0x1000u32;

        let mut data = vec![0u8; 0x500];
        data[0..2].copy_from_slice(b"MZ");
        data[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
        data[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");

        let machine: u16 = match abi {
            WindowsBinaryAbi::X86 => 0x014c,
            WindowsBinaryAbi::X64 | WindowsBinaryAbi::Arm64Ec => 0x8664,
            WindowsBinaryAbi::Arm64 | WindowsBinaryAbi::Arm64X => 0xaa64,
        };
        data[pe_off + 4..pe_off + 6].copy_from_slice(&machine.to_le_bytes());
        data[pe_off + 6..pe_off + 8].copy_from_slice(&1u16.to_le_bytes());
        data[pe_off + 20..pe_off + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());

        if abi == WindowsBinaryAbi::X86 {
            return data;
        }

        let opt_off = pe_off + 24;
        // PE32+ magic, ImageBase, NumberOfRvaAndSizes, DataDirectory[10] (Load Config).
        data[opt_off..opt_off + 2].copy_from_slice(&0x020bu16.to_le_bytes());
        data[opt_off + 24..opt_off + 32].copy_from_slice(&image_base.to_le_bytes());
        data[opt_off + 108..opt_off + 112].copy_from_slice(&16u32.to_le_bytes());
        let load_config_dir = opt_off + 112 + 10 * 8;
        data[load_config_dir..load_config_dir + 4].copy_from_slice(&sec_rva.to_le_bytes());
        data[load_config_dir + 4..load_config_dir + 8].copy_from_slice(&0x100u32.to_le_bytes());

        // Single section header backing both Load Config and DVRT.
        data[sec_off..sec_off + 6].copy_from_slice(b".rdata");
        data[sec_off + 8..sec_off + 12].copy_from_slice(&0x200u32.to_le_bytes());
        data[sec_off + 12..sec_off + 16].copy_from_slice(&sec_rva.to_le_bytes());
        data[sec_off + 16..sec_off + 20].copy_from_slice(&0x200u32.to_le_bytes());
        data[sec_off + 20..sec_off + 24].copy_from_slice(&(raw_off as u32).to_le_bytes());

        // IMAGE_LOAD_CONFIG_DIRECTORY64.Size = 0x100
        data[load_config_off..load_config_off + 4].copy_from_slice(&0x100u32.to_le_bytes());

        match abi {
            WindowsBinaryAbi::Arm64Ec => {
                // CHPEMetadataPointer at +0xC8
                data[load_config_off + 0xC8..load_config_off + 0xD0]
                    .copy_from_slice(&(image_base + 0x2000).to_le_bytes());
            }
            WindowsBinaryAbi::Arm64X => {
                data[load_config_off + 0xC8..load_config_off + 0xD0]
                    .copy_from_slice(&(image_base + 0x2000).to_le_bytes());
                if use_va_dvrt {
                    let dvrt_va = image_base + u64::from(sec_rva) + dvrt_rel_off as u64;
                    data[load_config_off + 0xC0..load_config_off + 0xC8]
                        .copy_from_slice(&dvrt_va.to_le_bytes());
                } else {
                    data[load_config_off + 0xE0..load_config_off + 0xE4]
                        .copy_from_slice(&(dvrt_rel_off as u32).to_le_bytes());
                    data[load_config_off + 0xE4..load_config_off + 0xE6]
                        .copy_from_slice(&1u16.to_le_bytes());
                }
                // IMAGE_DYNAMIC_RELOCATION_TABLE with a preceding non-ARM64X entry + ARM64X.
                data[dvrt_off..dvrt_off + 4].copy_from_slice(&dvrt_version.to_le_bytes());
                if dvrt_version == 1 {
                    let table_size = 16u32 + 12u32;
                    data[dvrt_off + 4..dvrt_off + 8].copy_from_slice(&table_size.to_le_bytes());
                    // Entry 0: symbol=1, base_reloc_size=4
                    data[dvrt_off + 8..dvrt_off + 16].copy_from_slice(&1u64.to_le_bytes());
                    data[dvrt_off + 16..dvrt_off + 20].copy_from_slice(&4u32.to_le_bytes());
                    // Entry 1: IMAGE_DYNAMIC_RELOCATION_ARM64X (6)
                    data[dvrt_off + 24..dvrt_off + 32].copy_from_slice(&6u64.to_le_bytes());
                    data[dvrt_off + 32..dvrt_off + 36].copy_from_slice(&0u32.to_le_bytes());
                } else {
                    let table_size = 28u32 + 24u32;
                    data[dvrt_off + 4..dvrt_off + 8].copy_from_slice(&table_size.to_le_bytes());
                    // Entry 0 (V2): header_size=24, fixup_size=4, symbol=1
                    data[dvrt_off + 8..dvrt_off + 12].copy_from_slice(&24u32.to_le_bytes());
                    data[dvrt_off + 12..dvrt_off + 16].copy_from_slice(&4u32.to_le_bytes());
                    data[dvrt_off + 16..dvrt_off + 24].copy_from_slice(&1u64.to_le_bytes());
                    // Entry 1 (V2): header_size=24, fixup_size=0, symbol=6 (ARM64X)
                    data[dvrt_off + 36..dvrt_off + 40].copy_from_slice(&24u32.to_le_bytes());
                    data[dvrt_off + 40..dvrt_off + 44].copy_from_slice(&0u32.to_le_bytes());
                    data[dvrt_off + 44..dvrt_off + 52].copy_from_slice(&6u64.to_le_bytes());
                }
            }
            WindowsBinaryAbi::X86 | WindowsBinaryAbi::X64 | WindowsBinaryAbi::Arm64 => {}
        }

        data
    }

    fn temp_windows_bundle(name: &str, entries: &[(&str, &str, Vec<u8>)]) -> TempBundle {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "vst3-host-win-abi-{}-{}-{name}.vst3",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (folder, file_name, bytes) in entries {
            let dir = root.join("Contents").join(folder);
            std::fs::create_dir_all(&dir).expect("create arch dir");
            std::fs::write(dir.join(file_name), bytes).expect("write fixture binary");
        }
        TempBundle(root)
    }

    #[test]
    fn pe_detector_distinguishes_x86_x64_arm64_arm64ec_and_arm64x() {
        use std::io::Cursor;

        let detect = |bytes: Vec<u8>| detect_windows_pe_abi_reader(&mut Cursor::new(bytes));

        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::X86, 1, false)),
            Some(WindowsBinaryAbi::X86)
        );
        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::X64, 1, false)),
            Some(WindowsBinaryAbi::X64)
        );
        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::Arm64, 1, false)),
            Some(WindowsBinaryAbi::Arm64)
        );
        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::Arm64Ec, 1, false)),
            Some(WindowsBinaryAbi::Arm64Ec)
        );
        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::Arm64X, 1, false)),
            Some(WindowsBinaryAbi::Arm64X)
        );
        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::Arm64X, 2, false)),
            Some(WindowsBinaryAbi::Arm64X)
        );
        assert_eq!(
            detect(pe_fixture(WindowsBinaryAbi::Arm64X, 1, true)),
            Some(WindowsBinaryAbi::Arm64X)
        );
        assert_eq!(detect(Vec::new()), None);
        assert_eq!(detect(b"not a pe binary".to_vec()), None);
    }

    #[test]
    fn deterministic_selection_prefers_bundle_named_file_and_ignores_directories() {
        let bundle = temp_windows_bundle("Synth", &[]);
        let stem = bundle.0.file_stem().unwrap().to_str().unwrap().to_owned();
        let dir = bundle.0.join("Contents/x86_64-win");
        std::fs::create_dir_all(dir.join("000-dir.vst3")).expect("create subdir");
        std::fs::write(
            dir.join("aaa-helper.vst3"),
            pe_fixture(WindowsBinaryAbi::X64, 1, false),
        )
        .expect("write helper");
        std::fs::write(
            dir.join(format!("{stem}.vst3")),
            pe_fixture(WindowsBinaryAbi::X64, 1, false),
        )
        .expect("write bundle-named binary");

        let selected = select_windows_binary(&bundle.0, "x86_64", false).expect("select");
        assert_eq!(
            selected.file_name(),
            Some(std::ffi::OsStr::new(&format!("{stem}.vst3")))
        );

        // Without the bundle-named file, selection ignores directories and sorts deterministically.
        std::fs::remove_file(dir.join(format!("{stem}.vst3"))).expect("remove main");
        std::fs::write(
            dir.join("zzz-helper.vst3"),
            pe_fixture(WindowsBinaryAbi::X64, 1, false),
        )
        .expect("write zzz");
        let fallback = select_windows_binary(&bundle.0, "x86_64", false).expect("fallback");
        assert_eq!(
            fallback.file_name(),
            Some(std::ffi::OsStr::new("aaa-helper.vst3"))
        );
    }

    #[test]
    fn mixed_windows_bundle_selects_native_abi_and_respects_fallbacks() {
        let all_five = temp_windows_bundle(
            "AllArch",
            &[
                (
                    "x86-win",
                    "AllArch.vst3",
                    pe_fixture(WindowsBinaryAbi::X86, 1, false),
                ),
                (
                    "x86_64-win",
                    "AllArch.vst3",
                    pe_fixture(WindowsBinaryAbi::X64, 1, false),
                ),
                (
                    "arm64-win",
                    "AllArch.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64, 1, false),
                ),
                (
                    "arm64ec-win",
                    "AllArch.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64Ec, 1, false),
                ),
                (
                    "arm64x-win",
                    "AllArch.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64X, 1, false),
                ),
            ],
        );

        let folder_of = |res: Result<PathBuf>| -> String {
            res.expect("expected loadable binary")
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };

        assert_eq!(
            folder_of(select_windows_binary(&all_five.0, "x86", false)),
            "x86-win"
        );
        assert_eq!(
            folder_of(select_windows_binary(&all_five.0, "x86_64", false)),
            "x86_64-win"
        );
        assert_eq!(
            folder_of(select_windows_binary(&all_five.0, "x86_64", true)),
            "x86_64-win"
        );
        assert_eq!(
            folder_of(select_windows_binary(&all_five.0, "arm64ec", true)),
            "arm64ec-win"
        );
        assert_eq!(
            folder_of(select_windows_binary(&all_five.0, "aarch64", true)),
            "arm64-win"
        );

        // Native ARM64 falls back to ARM64X when arm64-win is absent, and rejects ARM64EC-only.
        let arm64x_and_ec = temp_windows_bundle(
            "Arm64X",
            &[
                (
                    "arm64ec-win",
                    "Arm64X.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64Ec, 1, false),
                ),
                (
                    "arm64x-win",
                    "Arm64X.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64X, 1, false),
                ),
            ],
        );
        assert_eq!(
            folder_of(select_windows_binary(&arm64x_and_ec.0, "aarch64", true)),
            "arm64x-win"
        );
        assert_eq!(
            folder_of(select_windows_binary(&arm64x_and_ec.0, "x86_64", true)),
            "arm64ec-win"
        );
        // Intel/AMD x64 cannot load ARM64EC or ARM64X.
        let err = select_windows_binary(&arm64x_and_ec.0, "x86_64", false)
            .expect_err("x64 on Intel cannot load ARM64EC/ARM64X");
        assert!(matches!(err, crate::Error::PluginLoadFailed(_)));
        assert!(err.to_string().contains("this x86_64 process"), "{err}");

        // ARM64EC-only + x64 bundle: arm64ec & x64 load it; native aarch64 rejects it clearly.
        let ec_and_x64 = temp_windows_bundle(
            "EcOnly",
            &[
                (
                    "arm64ec-win",
                    "EcOnly.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64Ec, 1, false),
                ),
                (
                    "x86_64-win",
                    "EcOnly.vst3",
                    pe_fixture(WindowsBinaryAbi::X64, 1, false),
                ),
            ],
        );
        let err = select_windows_binary(&ec_and_x64.0, "aarch64", true)
            .expect_err("native arm64 cannot load arm64ec/x64");
        assert!(matches!(err, crate::Error::PluginLoadFailed(_)));
        assert!(err.to_string().contains("this aarch64 process"), "{err}");
        assert!(err.to_string().contains("arm64-win, arm64x-win"), "{err}");

        // Pure ARM64-only bundle: arm64ec and x64 on Arm64 Windows reject it.
        let arm64_only = temp_windows_bundle(
            "Arm64Only",
            &[(
                "arm64-win",
                "Arm64Only.vst3",
                pe_fixture(WindowsBinaryAbi::Arm64, 1, false),
            )],
        );
        assert!(select_windows_binary(&arm64_only.0, "arm64ec", true).is_err());
        assert!(select_windows_binary(&arm64_only.0, "x86_64", true).is_err());
    }

    #[test]
    fn mispackaged_pe_header_is_skipped_for_valid_fallback_or_reported_clearly() {
        // An Arm64EC PE mistakenly placed in arm64-win is skipped by a native aarch64 host in
        // favor of a genuine Arm64X PE in arm64x-win.
        let mispackaged_with_fallback = temp_windows_bundle(
            "Mispackaged",
            &[
                (
                    "arm64-win",
                    "Mispackaged.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64Ec, 1, false),
                ),
                (
                    "arm64x-win",
                    "Mispackaged.vst3",
                    pe_fixture(WindowsBinaryAbi::Arm64X, 1, false),
                ),
            ],
        );
        let selected = select_windows_binary(&mispackaged_with_fallback.0, "aarch64", true)
            .expect("falls back past incompatible PE");
        assert_eq!(
            selected.parent().and_then(|p| p.file_name()),
            Some(std::ffi::OsStr::new("arm64x-win"))
        );

        // An Arm64EC PE mistakenly placed in x86_64-win is rejected on Intel/AMD x64 with a
        // message naming both the detected ABI and the host architecture.
        let ec_in_x64 = temp_windows_bundle(
            "EcInX64",
            &[(
                "x86_64-win",
                "EcInX64.vst3",
                pe_fixture(WindowsBinaryAbi::Arm64Ec, 1, false),
            )],
        );
        let err = select_windows_binary(&ec_in_x64.0, "x86_64", false)
            .expect_err("Arm64EC PE inside x86_64-win must fail on x64 Windows");
        assert!(matches!(err, crate::Error::PluginLoadFailed(_)));
        let msg = err.to_string();
        assert!(msg.contains("arm64ec"), "{msg}");
        assert!(msg.contains("this x86_64 process"), "{msg}");

        // A plain Arm64 PE (without ARM64X DVRT) inside arm64x-win is rejected by arm64ec.
        let plain_arm64_in_x = temp_windows_bundle(
            "PlainArm64InX",
            &[(
                "arm64x-win",
                "PlainArm64InX.vst3",
                pe_fixture(WindowsBinaryAbi::Arm64, 1, false),
            )],
        );
        let err = select_windows_binary(&plain_arm64_in_x.0, "arm64ec", true)
            .expect_err("plain Arm64 PE inside arm64x-win is not loadable by arm64ec");
        let msg = err.to_string();
        assert!(msg.contains("arm64"), "{msg}");
        assert!(msg.contains("this arm64ec process"), "{msg}");
    }

    #[cfg(target_os = "windows")]
    const ALL_FOLDERS: &[&str] = &[
        "arm64-win",
        "arm64ec-win",
        "arm64x-win",
        "x86-win",
        "x86_64-win",
    ];
    #[cfg(target_os = "windows")]
    const EXTENSION: &str = "vst3";

    #[cfg(target_os = "linux")]
    const ALL_FOLDERS: &[&str] = &["aarch64-linux", "i386-linux", "x86_64-linux"];
    #[cfg(target_os = "linux")]
    const EXTENSION: &str = "so";

    /// This process's own folder, and folders holding binaries it can never load, written out
    /// apart from the code under test.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    fn own_and_unloadable_folders() -> (&'static str, &'static [&'static str]) {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", "x86") => (
                "x86-win",
                &["arm64-win", "arm64ec-win", "arm64x-win", "x86_64-win"],
            ),
            ("windows", "x86_64") => ("x86_64-win", &["arm64-win", "x86-win"]),
            ("windows", "arm64ec") => ("arm64ec-win", &["arm64-win", "x86-win"]),
            ("windows", "aarch64") => ("arm64-win", &["arm64ec-win", "x86-win", "x86_64-win"]),
            ("linux", "x86") => ("i386-linux", &["aarch64-linux", "x86_64-linux"]),
            ("linux", "x86_64") => ("x86_64-linux", &["aarch64-linux", "i386-linux"]),
            ("linux", "aarch64") => ("aarch64-linux", &["i386-linux", "x86_64-linux"]),
            (os, arch) => panic!("no VST3 bundle folder is known for {arch} {os}"),
        }
    }

    /// `get_vst3_binary_path` resolves a bundle that ships every architecture's binary to this
    /// process's own. With the old fixed search order, x64 hosts picked the Arm64 binary.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_multi_arch_bundle_resolves_to_this_processs_own_binary() {
        let (own, _) = own_and_unloadable_folders();
        let bundle = TempBundle::new(ALL_FOLDERS, EXTENSION);
        let found = get_vst3_binary_path(&bundle.0).unwrap();
        assert_eq!(
            found.parent().and_then(|folder| folder.file_name()),
            Some(std::ffi::OsStr::new(own)),
            "{}",
            found.display()
        );
    }

    /// Loading a bundle that only ships other architectures' binaries fails as a load failure
    /// naming this process's architecture, not with the OS's error for loading the folder.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_bundle_with_only_other_architectures_binaries_fails_to_load_saying_so() {
        let (_, unloadable) = own_and_unloadable_folders();
        let bundle = TempBundle::new(unloadable, EXTENSION);
        let Err(error) = crate::internal::module_loader::load_module(&bundle.0) else {
            panic!("loaded a bundle with only other architectures' binaries");
        };
        assert!(
            matches!(error, crate::Error::PluginLoadFailed(_)),
            "{error}"
        );
        let arch = std::env::consts::ARCH;
        assert!(
            error.to_string().contains(&format!("this {arch} process")),
            "{error}"
        );
    }
}

#[cfg(test)]
mod class_listing_tests {
    use super::*;

    #[test]
    fn sub_categories_split_on_the_separator() {
        assert_eq!(
            split_sub_categories("Instrument|Synth"),
            vec!["Instrument", "Synth"]
        );
        assert_eq!(split_sub_categories("Fx"), vec!["Fx"]);
    }

    /// Blank parts are dropped rather than turned into empty names. Plugins do ship
    /// trailing separators, and an empty sub-category would read as a real one.
    #[test]
    fn blank_parts_are_dropped() {
        assert_eq!(split_sub_categories("Fx|"), vec!["Fx"]);
        assert_eq!(split_sub_categories("|Fx||Delay|"), vec!["Fx", "Delay"]);
        assert!(split_sub_categories("").is_empty());
        assert!(split_sub_categories("||").is_empty());
        assert!(split_sub_categories("   ").is_empty());
    }

    /// Surrounding whitespace is trimmed, but an inner space is part of the name
    /// (`Spatial` and `Up-Downmix` are separate, `Sample Player` is one).
    #[test]
    fn only_the_edges_are_trimmed() {
        assert_eq!(
            split_sub_categories(" Instrument | Sample Player "),
            vec!["Instrument", "Sample Player"]
        );
    }

    /// A class with no declared sub-categories serializes and reads back as an empty
    /// list — older reports simply lack the field.
    #[test]
    fn a_class_without_sub_categories_round_trips() {
        let json = r#"{
            "name": "Old",
            "category": "Audio Module Class",
            "class_id": "AABB",
            "cardinality": 2147483647,
            "version": "1.0"
        }"#;
        let class: ClassInfo = serde_json::from_str(json).expect("older reports still read");
        assert!(class.sub_categories.is_empty());
        assert!(class.vendor.is_empty());
        assert!(class.sdk_version.is_empty());

        let back: ClassInfo =
            serde_json::from_str(&serde_json::to_string(&class).unwrap()).expect("round-trip");
        assert_eq!(back.name, "Old");
        assert!(back.sub_categories.is_empty());
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use crate::plugin::PluginInfo;

    #[test]
    fn plugin_report_serializes_and_round_trips() {
        let detail = DetailedPluginInfo {
            info: PluginInfo {
                path: std::path::PathBuf::from("/x/Dexed.vst3"),
                name: "Dexed".into(),
                vendor: "Digital Suburban".into(),
                version: "1.0.0".into(),
                category: "Instrument|Synth".into(),
                uid: "ABCD".into(),
                audio_inputs: 0,
                audio_outputs: 1,
                has_midi_input: true,
                has_midi_output: true,
                has_gui: true,
            },
            factory: FactoryInfo {
                vendor: "Digital Suburban".into(),
                ..Default::default()
            },
            classes: vec![ClassInfo {
                name: "Dexed".into(),
                ..Default::default()
            }],
            buses: BusLayout::default(),
            module_info: None,
            compatibility: Vec::new(),
        };
        let report = PluginReport::new(detail, Vec::new());
        let json = report.to_json().expect("to_json");
        // The export round-trips and preserves the accurate metadata.
        let back: PluginReport = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(back.detailed.info.name, "Dexed");
        assert_eq!(back.detailed.info.category, "Instrument|Synth");
        assert!(back.detailed.info.has_midi_output);
        assert_eq!(back.detailed.classes.len(), 1);
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    /// A symlink pointing back at an ancestor makes the recursive scan unbounded, because
    /// `Path::is_dir` follows symlinks. It hung and grew `plugins` forever with textually distinct
    /// duplicates of the same file — which `dedup` cannot collapse, since the paths differ.
    #[cfg(unix)]
    #[test]
    fn scan_terminates_on_a_symlink_cycle_and_does_not_duplicate() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("vst3-scan-cycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mk root");
        std::fs::create_dir_all(root.join("Real.vst3")).expect("mk bundle");
        // Three branches, each looping back to the root: without a visited set this explodes.
        for name in ["a", "b", "c"] {
            let sub = root.join(name);
            std::fs::create_dir_all(&sub).expect("mk sub");
            symlink(&root, sub.join("loop")).expect("symlink");
        }

        let found = scan_directories(std::slice::from_ref(&root)).expect("scan");

        let bundles: Vec<_> = found
            .iter()
            .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("Real.vst3")))
            .collect();
        assert_eq!(
            bundles.len(),
            1,
            "the same bundle was reported {} times through symlink routes: {found:?}",
            bundles.len()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_options_default_and_lazy_policies() {
        assert_eq!(
            DiscoveryOptions::default().editor_probe_policy,
            crate::plugin::EditorProbePolicy::ProbeOnLoad
        );
        assert_eq!(
            DiscoveryOptions::new().editor_probe_policy,
            crate::plugin::EditorProbePolicy::ProbeOnLoad
        );
        assert_eq!(
            DiscoveryOptions::lazy().editor_probe_policy,
            crate::plugin::EditorProbePolicy::Lazy
        );
        assert_eq!(
            DiscoveryOptions::new()
                .with_editor_probe_policy(crate::plugin::EditorProbePolicy::Lazy)
                .editor_probe_policy,
            crate::plugin::EditorProbePolicy::Lazy
        );
    }
}
