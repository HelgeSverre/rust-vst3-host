//! Linux-specific VST3 module loading
//!
//! According to VST3 specification:
//! - ModuleEntry/ModuleExit functions are REQUIRED on Linux
//! - Must call ModuleEntry after dlopen and before GetPluginFactory
//! - Must call ModuleExit before dlclose or on program termination
//! - Host must reject plugins not exporting these functions
//!
//! # Unload policy (keep-mapped)
//!
//! Some Linux VST3 plugins (notably JUCE-based plugins) signal internal worker threads to stop
//! inside `ModuleExit` and return before those threads have exited. Unmapping the shared object
//! via `dlclose` while those threads are still unwinding causes a host `SIGSEGV`.
//!
//! The shared registry therefore keeps successfully loaded modules initialized until process
//! exit, including a factory reference and the factory's host context. Keeping only the mapping
//! while cycling `ModuleExit` / `ModuleEntry` can leave a JUCE singleton factory dangling on
//! reload. A subsequent lease reuses the same initialized module without repeating `dlopen`.
//! [`LinuxModule::drop`] still pairs entry with exit for modules used outside the registry,
//! and skips `dlclose` to protect outstanding vendor threads.

use super::{ModuleLoader, VstModule};
use crate::error::{Error, Result};
use std::path::Path;
use vst3::Steinberg::IPluginFactory;

#[cfg(any(target_os = "linux", target_os = "android"))]
use libloading::Library;

/// Function signature for ModuleEntry: `bool ModuleEntry (void* sharedLibraryHandle)`. The
/// module receives the handle `dlopen` returned for it, which the SDK keeps to find the
/// module's own resources.
type ModuleEntryFunc = unsafe extern "C" fn(*mut std::ffi::c_void) -> bool;

/// Function signature for ModuleExit
type ModuleExitFunc = unsafe extern "C" fn() -> bool;

/// Function signature for GetPluginFactory
type GetPluginFactoryFunc = unsafe extern "C" fn() -> *mut IPluginFactory;

/// Linux VST3 module implementation.
pub struct LinuxModule {
    /// `libloading::Library` handle. Kept in an `Option` so `Drop` can intentionally leak it via
    /// `std::mem::forget` after calling `ModuleExit`, keeping the `.so` mapped until process exit.
    library: Option<Library>,
    /// Path to the module
    path: std::path::PathBuf,
    /// ModuleExit function pointer (for cleanup)
    module_exit: ModuleExitFunc,
    /// GetPluginFactory function pointer
    get_factory_fn: GetPluginFactoryFunc,
}

/// Best-effort: read the plugin's ELF header and, if its architecture differs from the host's,
/// return an actionable error sentence. `None` if the file can't be read/parsed or the arch
/// matches — the caller falls back to the generic message.
fn arch_mismatch_detail(binary: &Path) -> Option<String> {
    use super::arch;
    let data = std::fs::read(binary).ok()?;
    let name = arch::elf_machine_name(arch::detect_elf_machine(&data)?);
    arch::mismatch_detail("shared object", name)
}

impl LinuxModule {
    /// Load a VST3 shared object using the correct Linux sequence.
    fn load_internal(path: &Path) -> Result<Self> {
        unsafe {
            log::info!("=== Linux VST3 MODULE LOADING START ===");
            log::info!("Loading VST3 shared object: {}", path.display());

            // A modern VST3 is a bundle DIRECTORY (Contents/x86_64-linux/foo.so); resolve to the
            // inner .so so dlopen gets a file (and the arch diagnostic can read its header).
            // A bundle with no binary for this process's architecture fails here, saying so.
            // Anything else is the legacy single-file layout and loads as given.
            let binary = if path.is_dir() {
                crate::discovery::get_vst3_binary_path(path)?
            } else {
                path.to_path_buf()
            };

            // Step 1: Load the library
            log::debug!("Step 1: Loading shared object: {}", binary.display());
            let library = Library::new(&binary).map_err(|e| {
                // Diagnose an architecture mismatch from the ELF header when possible.
                arch_mismatch_detail(&binary)
                    .map(Error::PluginLoadFailed)
                    .unwrap_or_else(|| {
                        Error::PluginLoadFailed(format!("Failed to load shared object: {}", e))
                    })
            })?;
            log::debug!("Shared object loaded successfully");

            // ModuleEntry receives the dlopen handle. libloading hands it out only by
            // converting the library to its raw form, so take it and wrap it again.
            let library: libloading::os::unix::Library = library.into();
            let handle = library.into_raw();
            let library: Library = libloading::os::unix::Library::from_raw(handle).into();

            // Step 2: Get ModuleEntry function (REQUIRED)
            log::debug!("Step 2: Getting ModuleEntry function...");
            let module_entry: ModuleEntryFunc = *library
                .get::<ModuleEntryFunc>(b"ModuleEntry")
                .map_err(|_| {
                    Error::PluginLoadFailed(
                        "Shared object does not export the required 'ModuleEntry' function"
                            .to_string(),
                    )
                })?;
            log::debug!("ModuleEntry function found");

            // Step 3: Get ModuleExit function (REQUIRED)
            log::debug!("Step 3: Getting ModuleExit function...");
            let module_exit: ModuleExitFunc =
                *library.get::<ModuleExitFunc>(b"ModuleExit").map_err(|_| {
                    Error::PluginLoadFailed(
                        "Shared object does not export the required 'ModuleExit' function"
                            .to_string(),
                    )
                })?;
            log::debug!("ModuleExit function found");

            // Step 4: Call ModuleEntry (MUST be called before GetPluginFactory)
            log::debug!("Step 4: Calling ModuleEntry...");
            let entry_result = module_entry(handle);
            if !entry_result {
                // ModuleEntry already executed vendor code and may have spawned background
                // threads; keep the mapping alive rather than calling `dlclose`.
                std::mem::forget(library);
                return Err(Error::PluginLoadFailed(
                    "ModuleEntry function returned false".to_string(),
                ));
            }
            log::debug!("ModuleEntry called successfully");

            // Step 5: Get GetPluginFactory function (REQUIRED)
            log::debug!("Step 5: Getting GetPluginFactory function...");
            let get_factory_fn: GetPluginFactoryFunc =
                match library.get::<GetPluginFactoryFunc>(b"GetPluginFactory") {
                    Ok(sym) => *sym,
                    Err(e) => {
                        // Cleanup on failure: pair ModuleEntry with ModuleExit, and keep the .so
                        // mapped so any threads started by ModuleEntry cannot fault on unmapped code.
                        let _ = module_exit();
                        std::mem::forget(library);
                        return Err(Error::PluginLoadFailed(format!(
                            "Failed to find GetPluginFactory: {}",
                            e
                        )));
                    }
                };

            log::debug!("GetPluginFactory function found");

            log::info!("=== Linux VST3 MODULE LOADING COMPLETE ===");
            log::info!("Shared object loaded successfully: {}", path.display());

            Ok(LinuxModule {
                library: Some(library),
                path: path.to_path_buf(),
                module_exit,
                get_factory_fn,
            })
        }
    }
}

impl VstModule for LinuxModule {
    fn keep_loaded(&self) -> bool {
        true
    }

    fn get_factory(&self) -> Result<*mut IPluginFactory> {
        let factory = unsafe { (self.get_factory_fn)() };
        if factory.is_null() {
            Err(Error::PluginLoadFailed(
                "GetPluginFactory returned null".to_string(),
            ))
        } else {
            Ok(factory)
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LinuxModule {
    fn drop(&mut self) {
        unsafe {
            log::debug!("=== Linux VST3 MODULE CLEANUP START ===");

            // Step 1: Call ModuleExit (REQUIRED)
            log::debug!("Calling ModuleExit...");
            let exit_result = (self.module_exit)();
            if exit_result {
                log::debug!("ModuleExit called successfully");
            } else {
                log::warn!("ModuleExit returned false");
            }

            // Step 2: Intentionally keep the shared object mapped until process exit (do not
            // call `dlclose`). Plugins such as JUCE-based VST3s may signal worker threads in
            // `ModuleExit` and return before those threads exit; unmapping the text segment here
            // causes a host SIGSEGV. Reloading the same `.so` reuses the existing mapping.
            if let Some(library) = self.library.take() {
                log::debug!("Keeping Linux shared object mapped across unload (skipping dlclose)");
                std::mem::forget(library);
            }

            log::debug!("=== Linux VST3 MODULE CLEANUP COMPLETE ===");
        }
    }
}

/// Linux module loader implementation
pub struct LinuxModuleLoader;

impl ModuleLoader for LinuxModuleLoader {
    fn load(path: &Path) -> Result<Box<dyn VstModule>> {
        let module = LinuxModule::load_internal(path)?;
        Ok(Box::new(module))
    }
}
