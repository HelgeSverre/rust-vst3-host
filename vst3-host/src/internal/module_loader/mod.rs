//! Platform-specific VST3 module loading implementations and shared module lease registry.
//!
//! Each unique VST3 module binary (keyed by canonical path) is initialized once while loaded and
//! shared across all concurrent plugin instances and discovery probes via [`ModuleLease`]:
//! - `ModuleEntry` / `bundleEntry` / `InitDll` runs once when the first active lease is acquired.
//! - A module-scoped [`ModuleHostContext`] is bound via `IPluginFactory3::setHostContext` and
//!   retained until *after* final `ModuleExit` / `bundleExit` / `ExitDll`, so a scan/probe or
//!   second instance closing out of order can never unload active code or leave `gPluginContext`
//!   dangling.
//! - Final unload and subsequent reloads on the same canonical path are strictly serialized.
//! - Each loaded module retains a factory reference so singleton factories survive gaps between
//!   clients. It is released before module teardown.
//! - Linux/Android and macOS CFBundle modules remain initialized, with their factory and host
//!   context, until process exit. Other loaders tear down the module when the final lease drops.

use crate::error::{Error, Result};
use crate::internal::com_implementations::HostApplication;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};
use vst3::{ComPtr, ComRef, ComWrapper, Steinberg::Vst::IHostApplication, Steinberg::*};

// Platform-specific modules
#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "macos")]
pub mod private_namespace;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod linux;

/// Trait representing a loaded VST3 module
pub trait VstModule: Send + Sync {
    /// Get the plugin factory from the module
    fn get_factory(&self) -> Result<*mut IPluginFactory>;

    /// Keep this initialized module in the registry between active leases.
    fn keep_loaded(&self) -> bool {
        false
    }

    /// Get the path to the module (diagnostics / config record)
    #[allow(dead_code)]
    fn path(&self) -> &Path;
}

impl VstModule for Box<dyn VstModule> {
    fn get_factory(&self) -> Result<*mut IPluginFactory> {
        (**self).get_factory()
    }

    fn keep_loaded(&self) -> bool {
        (**self).keep_loaded()
    }

    fn path(&self) -> &Path {
        (**self).path()
    }
}

/// Trait for platform-specific module loaders
pub trait ModuleLoader {
    /// Load a VST3 module from the given path
    fn load(path: &Path) -> Result<Box<dyn VstModule>>;
}

/// Host context retained for a shared VST3 module's lifetime and passed to
/// `IPluginFactory3::setHostContext`.
trait FactoryHostContext: Send + Sync {
    fn as_unknown_ptr(&self) -> *mut FUnknown;
}

/// Production module-scoped host context passed to `IPluginFactory3::setHostContext`.
///
/// Steinberg's `CPluginFactory::setHostContext` stores this pointer in a module-global
/// (`gPluginContext`) without taking a COM reference in older SDKs. Keeping this context inside
/// [`SharedModule`] *after* the platform module field guarantees it stays valid across every
/// instance and discovery probe sharing the lease, and throughout final `ModuleExit` /
/// `bundleExit` / `ExitDll` and static destructors.
struct ModuleHostContext {
    /// Retained COM pointer handed to `IPluginFactory3::setHostContext`.
    host_ctx: Option<ComPtr<IHostApplication>>,
    _host_app: ComWrapper<HostApplication>,
}

// SAFETY: `HostApplication` is `Send + Sync` (interior state is atomic/mutex-guarded) and
// `vst3::ComWrapper` uses atomic reference counting.
unsafe impl Send for ModuleHostContext {}
unsafe impl Sync for ModuleHostContext {}

impl ModuleHostContext {
    fn new() -> Self {
        let host_app = crate::internal::com_implementations::create_host_application();
        let host_ctx = host_app.to_com_ptr::<IHostApplication>();
        Self {
            host_ctx,
            _host_app: host_app,
        }
    }
}

impl FactoryHostContext for ModuleHostContext {
    fn as_unknown_ptr(&self) -> *mut FUnknown {
        self.host_ctx
            .as_ref()
            .map_or(ptr::null_mut(), |p| p.as_ptr().cast::<FUnknown>())
    }
}

struct SharedModule<M, C> {
    /// Serializes factory access and retains one COM reference, including between clients.
    /// Declared first so the reference releases before module teardown and host context drop.
    factory: Mutex<Option<ComPtr<IPluginFactory>>>,
    /// Underlying platform module (`ModuleExit` / `bundleExit` / `ExitDll` runs on drop).
    /// Declared before `host_context` so the context outlives module teardown.
    module: M,
    /// Module-scoped host context; outlives `module` so `gPluginContext` stays valid during
    /// final module exit and static destructors.
    host_context: C,
}

struct ActiveModule<M, C> {
    leases: usize,
    shared: Arc<SharedModule<M, C>>,
}

struct ModuleSlot<M, C> {
    /// Serializes init, lease refcount updates, final unload, and reload for one canonical path.
    state: Mutex<Option<ActiveModule<M, C>>>,
}

impl<M, C> Default for ModuleSlot<M, C> {
    fn default() -> Self {
        Self {
            state: Mutex::new(None),
        }
    }
}

struct ModuleRegistry<M, C> {
    /// Outer map lock is only held for short lookup/insert/prune operations, never across
    /// platform `dlopen` / `LoadLibrary` / `CFBundleLoadExecutable`, `ModuleEntry`, or `ModuleExit`.
    slots: Mutex<HashMap<PathBuf, Arc<ModuleSlot<M, C>>>>,
}

impl<M, C> Default for ModuleRegistry<M, C> {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
        }
    }
}

impl<M: VstModule + 'static, C: FactoryHostContext + 'static> ModuleRegistry<M, C> {
    fn acquire(
        self: &Arc<Self>,
        canonical_key: PathBuf,
        load_fn: impl FnOnce(&Path) -> Result<M>,
        context_fn: impl FnOnce() -> C,
    ) -> Result<ModuleLease<M, C>> {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(slots.entry(canonical_key.clone()).or_default())
        };

        let mut state = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        let shared = if let Some(active) = state.as_mut() {
            active.leases += 1;
            Arc::clone(&active.shared)
        } else {
            let host_context = context_fn();
            match load_fn(&canonical_key) {
                Ok(module) => {
                    let shared = Arc::new(SharedModule {
                        factory: Mutex::new(None),
                        module,
                        host_context,
                    });
                    *state = Some(ActiveModule {
                        leases: 1,
                        shared: Arc::clone(&shared),
                    });
                    shared
                }
                Err(err) => {
                    // Clean rollback: slot stays empty and is pruned once released.
                    drop(host_context);
                    drop(state);
                    self.prune_if_unused(&canonical_key, &slot);
                    return Err(err);
                }
            }
        };
        drop(state);

        Ok(ModuleLease {
            registry: Arc::clone(self),
            key: canonical_key,
            slot,
            shared: Some(shared),
        })
    }

    /// Tear down every resident module that has no active lease, returning how many were
    /// torn down. Each teardown holds that slot's state lock, so it is serialized against a
    /// racing acquire on the same path.
    fn unload_idle(&self) -> usize {
        let slots: Vec<_> = {
            let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            slots
                .iter()
                .map(|(key, slot)| (key.clone(), Arc::clone(slot)))
                .collect()
        };
        let mut unloaded = 0;
        for (key, slot) in slots {
            let mut state = slot.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.as_ref().is_some_and(|active| active.leases == 0) {
                drop(state.take());
                unloaded += 1;
            }
            drop(state);
            self.prune_if_unused(&key, &slot);
        }
        unloaded
    }

    fn prune_if_unused(&self, key: &Path, slot: &Arc<ModuleSlot<M, C>>) {
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        let should_remove = slots.get(key).is_some_and(|entry| {
            // Strong count == 2 means only the map entry and the caller's `slot` reference exist,
            // so no concurrent acquirer is waiting on this slot.
            Arc::ptr_eq(entry, slot)
                && Arc::strong_count(entry) == 2
                && entry.state.try_lock().is_ok_and(|state| state.is_none())
        });
        if should_remove {
            slots.remove(key);
        }
    }
}

struct ModuleLease<M: VstModule + 'static, C: FactoryHostContext + 'static> {
    registry: Arc<ModuleRegistry<M, C>>,
    key: PathBuf,
    slot: Arc<ModuleSlot<M, C>>,
    /// Kept in an `Option` so `Drop` drops this lease's `Arc` *before* dropping the final
    /// `SharedModule` while still holding `slot.state`, strictly serializing final unload against
    /// any racing reload on the same canonical path.
    shared: Option<Arc<SharedModule<M, C>>>,
}

impl<M: VstModule + 'static, C: FactoryHostContext + 'static> VstModule for ModuleLease<M, C> {
    fn get_factory(&self) -> Result<*mut IPluginFactory> {
        let shared = self.shared.as_ref().ok_or_else(|| {
            Error::PluginLoadFailed("VST3 module lease has already been released".to_string())
        })?;
        let mut retained_factory = shared.factory.lock().unwrap_or_else(|p| p.into_inner());
        let factory_ptr = shared.module.get_factory()?;
        if factory_ptr.is_null() {
            return Err(Error::PluginLoadFailed(
                "GetPluginFactory returned null".to_string(),
            ));
        }
        // Bind the module-scoped host context onto `IPluginFactory3` without consuming the
        // caller's +1 COM reference on `factory_ptr`.
        // SAFETY: `factory_ptr` is a non-null `IPluginFactory*` returned by `GetPluginFactory`.
        // `ComRef::from_raw` borrows it without altering its reference count, and `cast` releases
        // only its own `QueryInterface` reference when `factory3` drops.
        unsafe {
            if let Some(factory_ref) = ComRef::<IPluginFactory>::from_raw(factory_ptr) {
                // Preserve the caller's +1 and take exactly one additional reference for the
                // module. Keeping only the binary mapped does not keep its singleton alive.
                retained_factory.get_or_insert_with(|| factory_ref.to_com_ptr());
                if let Some(factory3) = factory_ref.cast::<IPluginFactory3>() {
                    let context = shared.host_context.as_unknown_ptr();
                    let result = factory3.setHostContext(context);
                    if result != kResultOk && result != kResultTrue {
                        log::warn!("IPluginFactory3::setHostContext failed: {result:#x}");
                    }
                }
            }
        }
        Ok(factory_ptr)
    }

    fn path(&self) -> &Path {
        self.shared
            .as_ref()
            .map_or(self.key.as_path(), |shared| shared.module.path())
    }
}

impl<M: VstModule + 'static, C: FactoryHostContext + 'static> Drop for ModuleLease<M, C> {
    fn drop(&mut self) {
        let mut state = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut final_module = None;
        if let Some(active) = state.as_mut() {
            active.leases = active.leases.saturating_sub(1);
            if active.leases == 0 && !active.shared.module.keep_loaded() {
                final_module = state.take().map(|active| active.shared);
            }
        }
        // Drop our own Arc handle before `final_module` while `slot.state` is still held so that
        // if this was the final lease, `SharedModule::drop` (calling `ModuleExit`/`bundleExit`/
        // `ExitDll` followed by `host_context` drop) completes strictly before any racing reload.
        drop(self.shared.take());
        drop(final_module);
        drop(state);
        self.registry.prune_if_unused(&self.key, &self.slot);
    }
}

fn global_registry() -> &'static Arc<ModuleRegistry<Box<dyn VstModule>, ModuleHostContext>> {
    static REGISTRY: OnceLock<Arc<ModuleRegistry<Box<dyn VstModule>, ModuleHostContext>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(ModuleRegistry::default()))
}

/// Detect if a plugin requires private namespace loading due to C symbol conflicts.
/// Only consulted by the macOS loader (private namespaces are a dyld feature).
#[cfg(target_os = "macos")]
fn requires_private_namespace(path: &Path) -> bool {
    if let Some(filename) = path.file_name().and_then(|f| f.to_str()) {
        let filename_lower = filename.to_lowercase();

        // Plugins with C symbol conflicts (not Objective-C)
        if filename_lower.contains("ozone") ||
           filename_lower.contains("rx") ||      // iZotope RX series
           filename_lower.contains("neutron") || // iZotope Neutron  
           filename_lower.contains("insight")
        // iZotope Insight
        {
            log::info!(
                "Detected plugin requiring private namespace for C symbols: {}",
                filename
            );
            return true;
        }
    }

    false
}

/// Resolve `path` to the canonical filesystem key representing the underlying VST3 module.
///
/// Ensures symlink aliases, relative/unnormalized paths, and direct inner-binary paths vs bundle
/// directory paths all map to the same shared lease.
fn canonical_module_key(path: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if resolved.extension().and_then(|s| s.to_str()) == Some("vst3") {
            return Ok(resolved);
        }
        let mut current = resolved.as_path();
        while let Some(parent) = current.parent() {
            if parent.extension().and_then(|s| s.to_str()) == Some("vst3") {
                return Ok(parent.to_path_buf());
            }
            current = parent;
        }
        Ok(resolved)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let binary = if path.is_dir() {
            crate::discovery::get_vst3_binary_path(path)?
        } else {
            path.to_path_buf()
        };
        Ok(std::fs::canonicalize(&binary).unwrap_or(binary))
    }
}

fn load_platform_module(original_path: &Path, canonical_path: &Path) -> Result<Box<dyn VstModule>> {
    #[cfg(target_os = "macos")]
    {
        if requires_private_namespace(original_path) || requires_private_namespace(canonical_path) {
            log::info!(
                "Using private namespace loader for symbol isolation: {}",
                canonical_path.display()
            );
            private_namespace::PrivateNamespaceModuleLoader::load(canonical_path)
        } else {
            log::debug!(
                "Using standard CFBundle loader: {}",
                canonical_path.display()
            );
            macos::MacOSModuleLoader::load(canonical_path)
        }
    }

    #[cfg(target_os = "windows")]
    {
        let _ = original_path;
        windows::WindowsModuleLoader::load(canonical_path)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = original_path;
        linux::LinuxModuleLoader::load(canonical_path)
    }
}

/// Acquire a shared lease on the VST3 module at `path`.
///
/// Multiple active loads or discovery probes targeting the same canonical module binary share a
/// single initialized platform module and module-scoped `IPluginFactory3` host context. Platform
/// teardown runs once, serialized, when the final active lease drops for unloading loaders.
/// Linux/Android and macOS CFBundle loaders keep the initialized module, factory, and host context
/// resident until process exit to support plugins that cannot safely exit and re-enter a mapped
/// module.
pub fn load_module(path: &Path) -> Result<Box<dyn VstModule>> {
    let canonical_key = canonical_module_key(path)?;
    let lease = global_registry().acquire(
        canonical_key,
        |resolved| load_platform_module(path, resolved),
        ModuleHostContext::new,
    )?;
    Ok(Box::new(lease))
}

/// Tear down every resident module that no plugin instance or discovery probe is using.
///
/// Releases the retained factory reference, runs `ModuleExit` / `bundleExit`, then drops the
/// module host context. Returns the number of modules torn down.
pub fn unload_idle_modules() -> usize {
    global_registry().unload_idle()
}

/// Pure, platform-independent binary-header parsing for architecture-mismatch diagnostics.
///
/// Lives here (always compiled) rather than in the cfg-gated `windows`/`linux` modules so its
/// unit tests run on every CI host, including macOS. The Windows (PE/COFF) and Linux (ELF)
/// loaders call these to turn an opaque "failed to load" into an actionable arch-mismatch
/// message, mirroring the macOS Mach-O diagnostic. Unused on macOS itself, hence the allow.
#[allow(dead_code)]
pub(crate) mod arch {
    /// The architecture this host binary was built for.
    #[cfg(target_arch = "aarch64")]
    pub(crate) const HOST_ARCH: &str = "arm64";
    #[cfg(target_arch = "x86_64")]
    pub(crate) const HOST_ARCH: &str = "x86_64";
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub(crate) const HOST_ARCH: &str = "unknown";

    // PE COFF machine values (always little-endian in the file).
    pub(crate) const PE_MACHINE_I386: u16 = 0x014c;
    pub(crate) const PE_MACHINE_AMD64: u16 = 0x8664;
    pub(crate) const PE_MACHINE_ARM64: u16 = 0xaa64;

    // ELF e_machine values.
    pub(crate) const ELF_MACHINE_386: u16 = 3;
    pub(crate) const ELF_MACHINE_X86_64: u16 = 62;
    pub(crate) const ELF_MACHINE_AARCH64: u16 = 183;

    /// Parse the COFF machine field of a PE image (a Windows `.dll`/`.vst3` binary).
    ///
    /// Layout: `MZ` at 0, `e_lfanew` (u32 LE) at 0x3C, `PE\0\0` at `e_lfanew`, machine (u16 LE)
    /// at `e_lfanew + 4`. Returns `None` if the magic is wrong or the data is truncated.
    pub(crate) fn detect_pe_machine(data: &[u8]) -> Option<u16> {
        if data.len() < 0x40 || data[0] != b'M' || data[1] != b'Z' {
            return None;
        }
        let e_lfanew =
            u32::from_le_bytes([data[0x3C], data[0x3D], data[0x3E], data[0x3F]]) as usize;
        let machine_off = e_lfanew.checked_add(4)?;
        if machine_off.checked_add(2)? > data.len() {
            return None;
        }
        if &data[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
            return None;
        }
        Some(u16::from_le_bytes([
            data[machine_off],
            data[machine_off + 1],
        ]))
    }

    /// Parse the `e_machine` field of an ELF image (a Linux `.so` binary).
    ///
    /// Honors `EI_DATA` (offset 5: 1 = little-endian, 2 = big-endian) when reading the u16 at
    /// offset 18. Returns `None` on bad magic or truncation.
    pub(crate) fn detect_elf_machine(data: &[u8]) -> Option<u16> {
        if data.len() < 20 || &data[0..4] != b"\x7fELF" {
            return None;
        }
        let bytes = [data[18], data[19]];
        Some(if data[5] == 2 {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    /// Human name for a PE machine value, or `None` if we don't map it.
    pub(crate) fn pe_machine_name(machine: u16) -> Option<&'static str> {
        match machine {
            PE_MACHINE_AMD64 => Some("x86_64"),
            PE_MACHINE_ARM64 => Some("arm64"),
            PE_MACHINE_I386 => Some("x86"),
            _ => None,
        }
    }

    /// Human name for an ELF machine value, or `None` if we don't map it.
    pub(crate) fn elf_machine_name(machine: u16) -> Option<&'static str> {
        match machine {
            ELF_MACHINE_X86_64 => Some("x86_64"),
            ELF_MACHINE_AARCH64 => Some("arm64"),
            ELF_MACHINE_386 => Some("x86"),
            _ => None,
        }
    }

    /// If `binary_arch` is known and differs from the host, an actionable sentence; else `None`.
    ///
    /// Returns `None` when the host arch is unknown (an exotic target we don't map) — we can't
    /// reliably claim a mismatch or suggest a "universal/unknown" build.
    pub(crate) fn mismatch_detail(kind: &str, binary_arch: Option<&str>) -> Option<String> {
        if HOST_ARCH == "unknown" {
            return None;
        }
        match binary_arch {
            Some(arch) if arch != HOST_ARCH => Some(format!(
                "Failed to load {kind}: plugin is {arch}-only but this host is {HOST_ARCH}. \
                 Use a universal/{HOST_ARCH} build of the plugin."
            )),
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Minimal PE: MZ, e_lfanew=0x80, PE\0\0 header, machine at +4.
        fn pe_fixture(machine: u16) -> Vec<u8> {
            let mut data = vec![0u8; 0x88];
            data[0] = b'M';
            data[1] = b'Z';
            data[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            data[0x80..0x84].copy_from_slice(b"PE\0\0");
            data[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
            data
        }

        /// Minimal ELF: magic, EI_DATA endianness at 5, e_machine at 18.
        fn elf_fixture(machine: u16, big_endian: bool) -> Vec<u8> {
            let mut data = vec![0u8; 20];
            data[0..4].copy_from_slice(b"\x7fELF");
            data[5] = if big_endian { 2 } else { 1 };
            let m = if big_endian {
                machine.to_be_bytes()
            } else {
                machine.to_le_bytes()
            };
            data[18..20].copy_from_slice(&m);
            data
        }

        #[test]
        fn pe_machine_detected() {
            assert_eq!(
                detect_pe_machine(&pe_fixture(PE_MACHINE_AMD64)),
                Some(PE_MACHINE_AMD64)
            );
            assert_eq!(
                detect_pe_machine(&pe_fixture(PE_MACHINE_ARM64)),
                Some(PE_MACHINE_ARM64)
            );
            assert_eq!(pe_machine_name(PE_MACHINE_AMD64), Some("x86_64"));
            assert_eq!(pe_machine_name(PE_MACHINE_ARM64), Some("arm64"));
        }

        #[test]
        fn pe_rejects_garbage_and_truncation() {
            assert_eq!(detect_pe_machine(&[0u8; 4]), None);
            assert_eq!(
                detect_pe_machine(b"not a pe file at all..............."),
                None
            );
            let mut short = pe_fixture(PE_MACHINE_AMD64);
            short.truncate(0x82); // cut off the machine field
            assert_eq!(detect_pe_machine(&short), None);
        }

        #[test]
        fn elf_machine_detected_both_endians() {
            assert_eq!(
                detect_elf_machine(&elf_fixture(ELF_MACHINE_X86_64, false)),
                Some(ELF_MACHINE_X86_64)
            );
            assert_eq!(
                detect_elf_machine(&elf_fixture(ELF_MACHINE_AARCH64, false)),
                Some(ELF_MACHINE_AARCH64)
            );
            // Big-endian EI_DATA must be honored.
            assert_eq!(
                detect_elf_machine(&elf_fixture(ELF_MACHINE_AARCH64, true)),
                Some(ELF_MACHINE_AARCH64)
            );
            assert_eq!(elf_machine_name(ELF_MACHINE_X86_64), Some("x86_64"));
            assert_eq!(elf_machine_name(ELF_MACHINE_AARCH64), Some("arm64"));
        }

        #[test]
        fn elf_rejects_garbage() {
            assert_eq!(detect_elf_machine(&[0u8; 8]), None);
            assert_eq!(detect_elf_machine(b"\x7fELF"), None); // too short
        }

        #[test]
        fn mismatch_detail_is_actionable() {
            // A binary whose arch differs from the host yields a message naming both.
            let other = if HOST_ARCH == "arm64" {
                "x86_64"
            } else {
                "arm64"
            };
            let msg =
                mismatch_detail("DLL", Some(other)).expect("mismatch should produce a detail");
            assert!(msg.contains(other), "names the binary arch: {msg}");
            assert!(msg.contains(HOST_ARCH), "names the host arch: {msg}");
            // Matching arch (or unknown) yields nothing.
            assert_eq!(mismatch_detail("DLL", Some(HOST_ARCH)), None);
            assert_eq!(mismatch_detail("DLL", None), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Barrier;
    use vst3::{
        Class,
        Steinberg::Vst::{IHostApplicationTrait, String128},
    };

    #[derive(Default)]
    struct LifecycleLog {
        events: Mutex<Vec<&'static str>>,
        inits: AtomicUsize,
        exits: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl LifecycleLog {
        fn record_init(&self) {
            self.inits.fetch_add(1, Ordering::AcqRel);
            let now = self.active.fetch_add(1, Ordering::AcqRel) + 1;
            self.max_active.fetch_max(now, Ordering::AcqRel);
            self.events.lock().unwrap().push("init");
        }

        fn record_exit(&self) {
            self.active.fetch_sub(1, Ordering::AcqRel);
            self.exits.fetch_add(1, Ordering::AcqRel);
            self.events.lock().unwrap().push("exit");
        }

        fn events(&self) -> Vec<&'static str> {
            self.events.lock().unwrap().clone()
        }
    }

    struct TrackedContext {
        alive: Arc<AtomicBool>,
        log: Arc<LifecycleLog>,
        inner: ModuleHostContext,
    }

    impl TrackedContext {
        fn new(alive: Arc<AtomicBool>, log: Arc<LifecycleLog>) -> Self {
            alive.store(true, Ordering::Release);
            Self {
                alive,
                log,
                inner: ModuleHostContext::new(),
            }
        }
    }

    impl FactoryHostContext for TrackedContext {
        fn as_unknown_ptr(&self) -> *mut FUnknown {
            self.inner.as_unknown_ptr()
        }
    }

    impl Drop for TrackedContext {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::Release);
            self.log.events.lock().unwrap().push("context_drop");
        }
    }

    struct MockFactory {
        seen_contexts: Arc<Mutex<Vec<usize>>>,
        queried_host_names: Arc<Mutex<Vec<bool>>>,
        on_drop: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl Drop for MockFactory {
        fn drop(&mut self) {
            if let Some(hook) = &self.on_drop {
                hook();
            }
        }
    }

    impl Class for MockFactory {
        type Interfaces = (IPluginFactory, IPluginFactory2, IPluginFactory3);
    }

    impl IPluginFactoryTrait for MockFactory {
        unsafe fn getFactoryInfo(&self, _info: *mut PFactoryInfo) -> tresult {
            kResultOk
        }

        unsafe fn countClasses(&self) -> int32 {
            0
        }

        unsafe fn getClassInfo(&self, _index: int32, _info: *mut PClassInfo) -> tresult {
            kInvalidArgument
        }

        unsafe fn createInstance(
            &self,
            _cid: FIDString,
            _iid: FIDString,
            _obj: *mut *mut std::ffi::c_void,
        ) -> tresult {
            kNotImplemented
        }
    }

    impl IPluginFactory2Trait for MockFactory {
        unsafe fn getClassInfo2(&self, _index: int32, _info: *mut PClassInfo2) -> tresult {
            kInvalidArgument
        }
    }

    impl IPluginFactory3Trait for MockFactory {
        unsafe fn getClassInfoUnicode(&self, _index: int32, _info: *mut PClassInfoW) -> tresult {
            kInvalidArgument
        }

        unsafe fn setHostContext(&self, context: *mut FUnknown) -> tresult {
            self.seen_contexts.lock().unwrap().push(context as usize);
            // Prove the pointer handed to setHostContext is a live IHostApplication.
            let valid = ComRef::<FUnknown>::from_raw(context)
                .and_then(|u| u.cast::<IHostApplication>())
                .map(|host| {
                    let mut name: String128 = [0; 128];
                    host.getName(&mut name) == kResultOk
                })
                .unwrap_or(false);
            self.queried_host_names.lock().unwrap().push(valid);
            kResultOk
        }
    }

    struct MockModule {
        path: PathBuf,
        log: Arc<LifecycleLog>,
        context_alive: Arc<AtomicBool>,
        context_was_alive_at_exit: Arc<AtomicBool>,
        factory: ComWrapper<MockFactory>,
        on_exit: Option<Box<dyn FnOnce() + Send>>,
    }

    // SAFETY: `MockModule` only holds Send/Sync state and a `FnOnce` called exclusively in `Drop`
    // (which takes `&mut self`).
    unsafe impl Sync for MockModule {}

    impl MockModule {
        fn new(
            path: PathBuf,
            log: Arc<LifecycleLog>,
            context_alive: Arc<AtomicBool>,
            context_was_alive_at_exit: Arc<AtomicBool>,
            seen_contexts: Arc<Mutex<Vec<usize>>>,
            queried_host_names: Arc<Mutex<Vec<bool>>>,
        ) -> Self {
            log.record_init();
            Self {
                path,
                log,
                context_alive,
                context_was_alive_at_exit,
                factory: ComWrapper::new(MockFactory {
                    seen_contexts,
                    queried_host_names,
                    on_drop: None,
                }),
                on_exit: None,
            }
        }
    }

    impl VstModule for MockModule {
        fn get_factory(&self) -> Result<*mut IPluginFactory> {
            self.factory
                .to_com_ptr::<IPluginFactory>()
                .map(ComPtr::into_raw)
                .ok_or_else(|| Error::PluginLoadFailed("mock factory failed".to_string()))
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for MockModule {
        fn drop(&mut self) {
            self.context_was_alive_at_exit.store(
                self.context_alive.load(Ordering::Acquire),
                Ordering::Release,
            );
            if let Some(hook) = self.on_exit.take() {
                hook();
            }
            self.log.record_exit();
        }
    }

    /// Models a singleton factory whose last Release destroys it while its module still
    /// holds the address. Detect the stale pointer without deliberately invoking UB.
    struct SingletonModule {
        path: PathBuf,
        first_factory: Mutex<Option<ComPtr<IPluginFactory>>>,
        factory_ptr: usize,
        factory_alive: Arc<AtomicBool>,
        keep_loaded: bool,
        log: Arc<LifecycleLog>,
    }

    impl SingletonModule {
        fn new(
            path: &Path,
            log: &Arc<LifecycleLog>,
            alive: &Arc<AtomicBool>,
            keep_loaded: bool,
        ) -> Self {
            log.record_init();
            let factory_alive = Arc::clone(alive);
            let factory_log = Arc::clone(log);
            let factory = ComWrapper::new(MockFactory {
                seen_contexts: Arc::new(Mutex::new(Vec::new())),
                queried_host_names: Arc::new(Mutex::new(Vec::new())),
                on_drop: Some(Box::new(move || {
                    factory_alive.store(false, Ordering::Release);
                    factory_log.events.lock().unwrap().push("factory_drop");
                })),
            })
            .to_com_ptr::<IPluginFactory>()
            .unwrap();
            Self {
                path: path.to_path_buf(),
                factory_ptr: factory.as_ptr() as usize,
                first_factory: Mutex::new(Some(factory)),
                factory_alive: Arc::clone(alive),
                keep_loaded,
                log: Arc::clone(log),
            }
        }
    }

    impl VstModule for SingletonModule {
        fn get_factory(&self) -> Result<*mut IPluginFactory> {
            if let Some(factory) = self.first_factory.lock().unwrap().take() {
                return Ok(factory.into_raw());
            }
            if !self.factory_alive.load(Ordering::Acquire) {
                return Err(Error::PluginLoadFailed(
                    "singleton factory was destroyed".into(),
                ));
            }
            // SAFETY: the test checks the factory is alive, and the registry serializes
            // factory access. The returned pointer owns a fresh reference for the caller.
            let factory = unsafe {
                ComRef::<IPluginFactory>::from_raw(self.factory_ptr as *mut IPluginFactory)
                    .unwrap()
                    .to_com_ptr()
            };
            Ok(factory.into_raw())
        }

        fn keep_loaded(&self) -> bool {
            self.keep_loaded
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for SingletonModule {
        fn drop(&mut self) {
            self.log.record_exit();
        }
    }

    #[test]
    fn singleton_factory_survives_gaps_between_factory_clients() {
        let registry = Arc::new(ModuleRegistry::<SingletonModule, TrackedContext>::default());
        let log = Arc::new(LifecycleLog::default());
        let alive = Arc::new(AtomicBool::new(true));
        let ctx_alive = Arc::new(AtomicBool::new(false));
        let lease = registry
            .acquire(
                PathBuf::from("/virtual/singleton.vst3"),
                |path| Ok(SingletonModule::new(path, &log, &alive, false)),
                || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
            )
            .unwrap();
        for _ in 0..3 {
            // A discovery probe can release its factory while another lease keeps the
            // module initialized. A later client must receive a live +1 reference.
            let factory = unsafe { ComPtr::from_raw(lease.get_factory().unwrap()).unwrap() };
            drop(factory);
            assert!(
                alive.load(Ordering::Acquire),
                "module must retain its singleton factory"
            );
        }
        drop(lease);
        assert!(!alive.load(Ordering::Acquire));
        assert_eq!(
            log.events(),
            vec!["init", "factory_drop", "exit", "context_drop"]
        );
    }

    #[test]
    fn resident_module_reuses_factory_and_context_after_last_lease() {
        // Use the same boxed module type as the production registry so policy forwarding
        // through Box<dyn VstModule> is covered too.
        let registry = Arc::new(ModuleRegistry::<Box<dyn VstModule>, TrackedContext>::default());
        let log = Arc::new(LifecycleLog::default());
        let alive = Arc::new(AtomicBool::new(true));
        let ctx_alive = Arc::new(AtomicBool::new(false));
        let key = PathBuf::from("/virtual/resident.vst3");
        let acquire = || {
            registry
                .acquire(
                    key.clone(),
                    |path| {
                        Ok(Box::new(SingletonModule::new(path, &log, &alive, true))
                            as Box<dyn VstModule>)
                    },
                    || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
                )
                .unwrap()
        };
        let mut original_factory = None;
        let mut original_context = None;
        for _ in 0..3 {
            let first = acquire();
            let second = acquire();
            let context = first.shared.as_ref().unwrap().host_context.as_unknown_ptr();
            assert_eq!(*original_context.get_or_insert(context), context);
            let f1 = unsafe { ComPtr::from_raw(first.get_factory().unwrap()).unwrap() };
            let f2 = unsafe { ComPtr::from_raw(second.get_factory().unwrap()).unwrap() };
            assert_eq!(*original_factory.get_or_insert(f1.as_ptr()), f2.as_ptr());
            drop(f1);
            drop(first);
            drop(f2);
            drop(second);
            assert!(
                alive.load(Ordering::Acquire),
                "factory must survive the final lease"
            );
            assert!(
                ctx_alive.load(Ordering::Acquire),
                "context must survive the final lease"
            );
            assert_eq!(
                log.inits.load(Ordering::Acquire),
                1,
                "reload must not re-enter"
            );
            assert_eq!(
                log.exits.load(Ordering::Acquire),
                0,
                "last lease must not exit"
            );
        }
        // The process-wide production registry never drops. A scoped test registry still
        // releases exactly its one retained factory reference before module/context teardown.
        drop(registry);
        assert!(!alive.load(Ordering::Acquire));
        assert!(!ctx_alive.load(Ordering::Acquire));
        assert_eq!(
            log.events(),
            vec!["init", "factory_drop", "exit", "context_drop"]
        );
    }

    #[test]
    fn unload_idle_tears_down_resident_modules_but_not_leased_ones() {
        let registry = Arc::new(ModuleRegistry::<SingletonModule, TrackedContext>::default());
        let idle_log = Arc::new(LifecycleLog::default());
        let idle_alive = Arc::new(AtomicBool::new(true));
        let busy_log = Arc::new(LifecycleLog::default());
        let busy_alive = Arc::new(AtomicBool::new(true));
        let acquire = |name: &str, log: &Arc<LifecycleLog>, alive: &Arc<AtomicBool>| {
            let lease = registry
                .acquire(
                    PathBuf::from(name),
                    |path| Ok(SingletonModule::new(path, log, alive, true)),
                    || TrackedContext::new(Arc::new(AtomicBool::new(false)), Arc::clone(log)),
                )
                .unwrap();
            drop(unsafe { ComPtr::from_raw(lease.get_factory().unwrap()).unwrap() });
            lease
        };
        drop(acquire("/virtual/idle.vst3", &idle_log, &idle_alive));
        let busy = acquire("/virtual/busy.vst3", &busy_log, &busy_alive);

        assert_eq!(registry.unload_idle(), 1);
        assert_eq!(
            idle_log.events(),
            vec!["init", "factory_drop", "exit", "context_drop"]
        );
        assert!(busy_alive.load(Ordering::Acquire));
        assert_eq!(busy_log.exits.load(Ordering::Acquire), 0);
        assert_eq!(registry.slots.lock().unwrap().len(), 1);

        assert_eq!(registry.unload_idle(), 0);
        drop(busy);
        assert_eq!(registry.unload_idle(), 1);
        assert!(registry.slots.lock().unwrap().is_empty());
    }

    #[test]
    fn shared_lease_handles_two_instances_out_of_order_close_and_retains_host_context() {
        let registry = Arc::new(ModuleRegistry::<MockModule, TrackedContext>::default());
        let log = Arc::new(LifecycleLog::default());
        let ctx_alive = Arc::new(AtomicBool::new(false));
        let ctx_alive_at_exit = Arc::new(AtomicBool::new(false));
        let seen_contexts = Arc::new(Mutex::new(Vec::new()));
        let queried_names = Arc::new(Mutex::new(Vec::new()));

        let key = PathBuf::from("/virtual/shared-plugin.vst3");
        let acquire_one = || {
            let log = Arc::clone(&log);
            let ctx_alive = Arc::clone(&ctx_alive);
            let ctx_alive_at_exit = Arc::clone(&ctx_alive_at_exit);
            let seen_contexts = Arc::clone(&seen_contexts);
            let queried_names = Arc::clone(&queried_names);
            let ctx_alive_for_ctx = Arc::clone(&ctx_alive);
            let log_for_ctx = Arc::clone(&log);
            registry
                .acquire(
                    key.clone(),
                    move |p| {
                        Ok(MockModule::new(
                            p.to_path_buf(),
                            log,
                            ctx_alive,
                            ctx_alive_at_exit,
                            seen_contexts,
                            queried_names,
                        ))
                    },
                    move || TrackedContext::new(ctx_alive_for_ctx, log_for_ctx),
                )
                .unwrap()
        };

        // Instance 1 loads and binds the module-scoped factory host context.
        let lease1 = acquire_one();
        let f1 = unsafe { ComPtr::from_raw(lease1.get_factory().unwrap()).unwrap() };

        // Instance 2 (or a discovery probe) shares the same lease without re-running init.
        let lease2 = acquire_one();
        let f2 = unsafe { ComPtr::from_raw(lease2.get_factory().unwrap()).unwrap() };
        assert_eq!(log.inits.load(Ordering::Acquire), 1);
        assert_eq!(log.exits.load(Ordering::Acquire), 0);

        // Both factories received the exact same non-null, live IHostApplication context.
        let contexts = seen_contexts.lock().unwrap().clone();
        assert_eq!(contexts.len(), 2);
        assert_ne!(contexts[0], 0);
        assert_eq!(contexts[0], contexts[1]);
        assert_eq!(*queried_names.lock().unwrap(), vec![true, true]);

        // Out-of-order close: dropping lease1 FIRST must NOT unload or drop the host context.
        drop(f1);
        drop(lease1);
        assert_eq!(log.exits.load(Ordering::Acquire), 0);
        assert!(ctx_alive.load(Ordering::Acquire));

        // Discovery probe while lease2 is active acquires and drops cleanly without unloading.
        {
            let probe = acquire_one();
            let fp = unsafe { ComPtr::from_raw(probe.get_factory().unwrap()).unwrap() };
            drop(fp);
        }
        assert_eq!(log.inits.load(Ordering::Acquire), 1);
        assert_eq!(log.exits.load(Ordering::Acquire), 0);
        assert!(ctx_alive.load(Ordering::Acquire));

        // Dropping the final active lease runs exit once while host context is still alive,
        // and drops the host context strictly afterwards.
        drop(f2);
        drop(lease2);
        assert_eq!(log.inits.load(Ordering::Acquire), 1);
        assert_eq!(log.exits.load(Ordering::Acquire), 1);
        assert!(
            ctx_alive_at_exit.load(Ordering::Acquire),
            "factory host context must still be valid while ModuleExit runs"
        );
        assert!(
            !ctx_alive.load(Ordering::Acquire),
            "factory host context must drop once final exit finishes"
        );
        assert_eq!(log.events(), vec!["init", "exit", "context_drop"]);
        assert!(registry.slots.lock().unwrap().is_empty());
    }

    #[test]
    fn failed_load_rolls_back_cleanly_and_allows_subsequent_load() {
        let registry = Arc::new(ModuleRegistry::<MockModule, TrackedContext>::default());
        let log = Arc::new(LifecycleLog::default());
        let ctx_alive = Arc::new(AtomicBool::new(false));
        let ctx_alive_at_exit = Arc::new(AtomicBool::new(false));
        let seen_contexts = Arc::new(Mutex::new(Vec::new()));
        let queried_names = Arc::new(Mutex::new(Vec::new()));
        let key = PathBuf::from("/virtual/rollback.vst3");

        let err = registry.acquire(
            key.clone(),
            |_| {
                Err(Error::PluginLoadFailed(
                    "simulated ModuleEntry failure".into(),
                ))
            },
            || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
        );
        assert!(err.is_err());
        assert!(!ctx_alive.load(Ordering::Acquire));
        assert!(
            registry.slots.lock().unwrap().is_empty(),
            "failed load must prune empty slot"
        );

        let lease = registry
            .acquire(
                key,
                |p| {
                    Ok(MockModule::new(
                        p.to_path_buf(),
                        Arc::clone(&log),
                        Arc::clone(&ctx_alive),
                        Arc::clone(&ctx_alive_at_exit),
                        Arc::clone(&seen_contexts),
                        Arc::clone(&queried_names),
                    ))
                },
                || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
            )
            .expect("load after rollback must succeed");
        assert_eq!(log.inits.load(Ordering::Acquire), 1);
        drop(lease);
        assert_eq!(log.exits.load(Ordering::Acquire), 1);
        assert!(registry.slots.lock().unwrap().is_empty());
    }

    #[test]
    fn final_unload_and_concurrent_reload_are_strictly_serialized() {
        let registry = Arc::new(ModuleRegistry::<MockModule, TrackedContext>::default());
        let log = Arc::new(LifecycleLog::default());
        let ctx_alive = Arc::new(AtomicBool::new(false));
        let ctx_alive_at_exit = Arc::new(AtomicBool::new(false));
        let seen_contexts = Arc::new(Mutex::new(Vec::new()));
        let queried_names = Arc::new(Mutex::new(Vec::new()));
        let key = PathBuf::from("/virtual/serialized-reload.vst3");

        let exit_started = Arc::new(Barrier::new(2));
        let exit_started_hook = Arc::clone(&exit_started);
        let lease1 = registry
            .acquire(
                key.clone(),
                |p| {
                    let mut m = MockModule::new(
                        p.to_path_buf(),
                        Arc::clone(&log),
                        Arc::clone(&ctx_alive),
                        Arc::clone(&ctx_alive_at_exit),
                        Arc::clone(&seen_contexts),
                        Arc::clone(&queried_names),
                    );
                    m.on_exit = Some(Box::new(move || {
                        // Signal the reloading thread that final ModuleExit is now in progress,
                        // then sleep briefly so an unserialized reload would overlap us.
                        exit_started_hook.wait();
                        std::thread::sleep(std::time::Duration::from_millis(30));
                    }));
                    Ok(m)
                },
                || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
            )
            .unwrap();

        let reload_thread = {
            let registry = Arc::clone(&registry);
            let log = Arc::clone(&log);
            let ctx_alive = Arc::clone(&ctx_alive);
            let ctx_alive_at_exit = Arc::clone(&ctx_alive_at_exit);
            let seen_contexts = Arc::clone(&seen_contexts);
            let queried_names = Arc::clone(&queried_names);
            let key = key.clone();
            let exit_started = Arc::clone(&exit_started);
            std::thread::spawn(move || {
                // Wait until lease1 is inside ModuleExit, then immediately attempt a reload.
                exit_started.wait();
                let lease2 = registry
                    .acquire(
                        key,
                        |p| {
                            Ok(MockModule::new(
                                p.to_path_buf(),
                                Arc::clone(&log),
                                Arc::clone(&ctx_alive),
                                Arc::clone(&ctx_alive_at_exit),
                                Arc::clone(&seen_contexts),
                                Arc::clone(&queried_names),
                            ))
                        },
                        || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
                    )
                    .unwrap();
                drop(lease2);
            })
        };

        // Ensure lease1 is moved and dropped on this thread to enter `on_exit`.
        let _ = lease1.path();
        drop(lease1);
        reload_thread.join().unwrap();

        assert_eq!(
            log.max_active.load(Ordering::Acquire),
            1,
            "reload must never overlap with an in-progress final unload"
        );
        assert_eq!(
            log.events(),
            vec![
                "init",
                "exit",
                "context_drop",
                "init",
                "exit",
                "context_drop"
            ]
        );
    }

    #[test]
    fn concurrent_multi_thread_leases_maintain_single_active_module() {
        let registry = Arc::new(ModuleRegistry::<MockModule, TrackedContext>::default());
        let log = Arc::new(LifecycleLog::default());
        let key = PathBuf::from("/virtual/concurrent.vst3");
        let barrier = Arc::new(Barrier::new(8));

        std::thread::scope(|scope| {
            for _ in 0..8 {
                let registry = Arc::clone(&registry);
                let log = Arc::clone(&log);
                let key = key.clone();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..10 {
                        let ctx_alive = Arc::new(AtomicBool::new(false));
                        let ctx_alive_at_exit = Arc::new(AtomicBool::new(false));
                        let seen = Arc::new(Mutex::new(Vec::new()));
                        let names = Arc::new(Mutex::new(Vec::new()));
                        let lease = registry
                            .acquire(
                                key.clone(),
                                |p| {
                                    Ok(MockModule::new(
                                        p.to_path_buf(),
                                        Arc::clone(&log),
                                        Arc::clone(&ctx_alive),
                                        Arc::clone(&ctx_alive_at_exit),
                                        Arc::clone(&seen),
                                        Arc::clone(&names),
                                    ))
                                },
                                || TrackedContext::new(Arc::clone(&ctx_alive), Arc::clone(&log)),
                            )
                            .unwrap();
                        let factory =
                            unsafe { ComPtr::from_raw(lease.get_factory().unwrap()).unwrap() };
                        drop(factory);
                        drop(lease);
                    }
                });
            }
        });

        assert_eq!(log.max_active.load(Ordering::Acquire), 1);
        assert_eq!(
            log.inits.load(Ordering::Acquire),
            log.exits.load(Ordering::Acquire)
        );
        assert!(log.inits.load(Ordering::Acquire) >= 1);
        assert!(registry.slots.lock().unwrap().is_empty());
    }

    #[test]
    fn canonical_module_key_unifies_relative_and_symlink_alias_paths() {
        let root = std::env::temp_dir().join(format!(
            "vst3-lease-alias-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let bundle = root.join("AliasTest.vst3");

        #[cfg(target_os = "macos")]
        let inner_binary = {
            let dir = bundle.join("Contents").join("MacOS");
            std::fs::create_dir_all(&dir).unwrap();
            let bin = dir.join("AliasTest");
            std::fs::write(&bin, b"fake").unwrap();
            bin
        };

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let inner_binary = {
            #[cfg(target_arch = "x86_64")]
            let arch_dir = "x86_64-linux";
            #[cfg(target_arch = "aarch64")]
            let arch_dir = "aarch64-linux";
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            let arch_dir = "unknown-linux";
            let dir = bundle.join("Contents").join(arch_dir);
            std::fs::create_dir_all(&dir).unwrap();
            let bin = dir.join("AliasTest.so");
            std::fs::write(&bin, b"fake").unwrap();
            bin
        };

        #[cfg(target_os = "windows")]
        let inner_binary = {
            #[cfg(target_arch = "x86_64")]
            let arch_dir = "x86_64-win";
            #[cfg(target_arch = "aarch64")]
            let arch_dir = "arm64-win";
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            let arch_dir = "x86_64-win";
            let dir = bundle.join("Contents").join(arch_dir);
            std::fs::create_dir_all(&dir).unwrap();
            let bin = dir.join("AliasTest.vst3");
            std::fs::write(&bin, b"fake").unwrap();
            bin
        };

        let key_bundle = canonical_module_key(&bundle).unwrap();
        let key_dot = canonical_module_key(&root.join(".").join("AliasTest.vst3")).unwrap();
        let key_inner = canonical_module_key(&inner_binary).unwrap();
        assert_eq!(key_bundle, key_dot);
        assert_eq!(key_bundle, key_inner);

        #[cfg(unix)]
        {
            let symlink = root.join("SymlinkAlias.vst3");
            std::os::unix::fs::symlink(&bundle, &symlink).unwrap();
            let key_symlink = canonical_module_key(&symlink).unwrap();
            assert_eq!(key_bundle, key_symlink);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
