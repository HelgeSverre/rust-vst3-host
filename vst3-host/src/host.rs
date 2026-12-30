//! VST3 host implementation

use crate::{
    audio::AudioConfig,
    discovery::DiscoveryOptions,
    error::{Error, Result},
    plugin::{EditorProbePolicy, Plugin, PluginInfo, PluginInternal},
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Ceiling on the output channel count this host will size meters and buffers from.
///
/// Matches the isolation layer's own wire limit. The channel count of an isolated plugin is
/// whatever the helper says it is, and this boundary sizes an allocation from it directly, so
/// it defends itself rather than trusting the peer to have clamped first.
const MAX_OUTPUT_CHANNELS: usize = 256;

/// Turn a reported output channel count into one this host can size buffers from: fall back
/// to stereo when the plugin reports none, and never exceed [`MAX_OUTPUT_CHANNELS`].
fn clamp_output_channels(reported: i32) -> usize {
    match reported {
        n if n <= 0 => 2,
        n => (n as usize).min(MAX_OUTPUT_CHANNELS),
    }
}

/// How the host connects a dual-component plugin's processor (`IComponent`) and edit
/// controller (`IEditController`) over `IConnectionPoint`.
///
/// Single-component plugins (where one COM object implements both interfaces) do not use
/// `IConnectionPoint` and are unaffected by this setting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPolicy {
    /// Place host-owned `IConnectionPoint` proxies between component and controller (default).
    ///
    /// Control-thread `notify` calls forward synchronously; off-thread calls are snapshotted
    /// into a bounded, non-waiting queue and delivered on the control thread by
    /// [`Plugin::service_host_requests`](crate::Plugin::service_host_requests). This keeps
    /// edit controllers off realtime/worker threads and bounds callback work.
    #[default]
    Proxy,
    /// Connect the plugin's component and controller `IConnectionPoint` endpoints directly,
    /// without a host proxy in between.
    ///
    /// This is an opt-in compatibility escape hatch for bridges or plugins whose
    /// `IConnectionPoint::connect` assumes the peer pointer is a C++ object with valid RTTI.
    /// For example, `yabridge`'s `Vst3PluginProxyImpl::connect` runs
    /// `dynamic_cast<Vst3PluginProxy*>(other)` before falling back to proxy probing; a
    /// Rust-implemented COM vtable carries no C++ RTTI, so that `dynamic_cast` crashes on
    /// dual-component bridged plugins. Connecting the plugin's own endpoints directly gives
    /// `yabridge` its own C++ proxy objects on both sides.
    ///
    /// **Trade-off**: direct connections bypass the host's thread gate, snapshot bounds, and
    /// drop counters — off-thread `notify` calls reach the peer endpoint immediately (the same
    /// trade-off made by hosts such as JUCE). Not every `yabridge` plugin needs this:
    /// single-component plugins never establish an `IConnectionPoint` pair.
    Direct,
}

/// Unload every plugin module that is loaded in this process but no longer in use.
///
/// On Linux and macOS a module stays initialized after its last [`Plugin`](crate::Plugin) or
/// in-process discovery scan drops it, because some plugins crash when their module is
/// exited and entered again. This releases those modules: the factory first, then
/// `ModuleExit` / `bundleExit`, then the module's host context. Modules that a live plugin
/// still uses are left alone. Returns the number of modules unloaded.
///
/// Call it once at shutdown, after dropping every plugin and before `main` returns, so each
/// module gets its exit call ahead of process teardown. Loading a plugin again after this
/// call enters its module a second time, which is the sequence that crashes plugins such as
/// TICK 0.6.0.
///
/// Process-isolated plugins live in the helper process and are not affected.
///
/// ```no_run
/// # fn main() -> vst3_host::Result<()> {
/// let plugin = vst3_host::simple::load_plugin("/path/to/plugin.vst3")?;
/// // ... use the plugin ...
/// drop(plugin);
/// vst3_host::unload_idle_modules();
/// # Ok(())
/// # }
/// ```
pub fn unload_idle_modules() -> usize {
    crate::internal::module_loader::unload_idle_modules()
}

/// VST3 host instance
pub struct Vst3Host {
    /// Audio configuration
    pub(crate) config: AudioConfig,
    /// Custom plugin scan paths
    pub(crate) custom_paths: Vec<PathBuf>,
    /// Whether to use process isolation for plugin loading
    pub(crate) use_process_isolation: bool,
    /// Whether to scan default system paths for plugins
    pub(crate) scan_default_paths: bool,
    /// Explicit path to the isolation helper binary (overrides the heuristic search).
    pub(crate) helper_path: Option<PathBuf>,
    /// How the isolated helper process is launched (sidecar binary by default, or opt-in
    /// self-hosted re-exec with fixed private arguments).
    pub(crate) helper_launch_mode: crate::process_isolation::HelperLaunchMode,
    /// How long to wait for an isolated helper response before declaring a timeout.
    pub(crate) response_timeout: std::time::Duration,
    /// How long to wait for slow isolated commands (plugin load, state save/restore, program/unit data).
    pub(crate) slow_command_timeout: std::time::Duration,
    /// How helper process `stderr` diagnostics are handled.
    pub(crate) helper_stderr_mode: crate::process_isolation::HelperStderrMode,
    /// Whether an isolated plugin auto-respawns + retries on a crash/hang (control plane only).
    pub(crate) auto_recover_plugins: bool,
    /// Max respawn+retry cycles per command when auto-recover is on.
    pub(crate) auto_recover_max_retries: u32,
    /// Per-plugin timeout for the crash-resistant discovery probe ([`Self::discover_plugins_safe`]).
    pub(crate) probe_timeout: std::time::Duration,
    /// Whether [`Self::discover_plugins`] introspects in this process even when the probe exists.
    pub(crate) in_process_discovery: bool,
    /// How dual-component plugins connect their processor and controller over `IConnectionPoint`.
    pub(crate) connection_policy: ConnectionPolicy,
    /// Policy controlling whether speculative `createView` editor probing runs during load/discovery.
    pub(crate) editor_probe_policy: EditorProbePolicy,
    /// Opt-in bounded shared-memory realtime audio transport for isolated plugins.
    #[cfg(feature = "process-isolation")]
    pub(crate) use_realtime_ipc: bool,
    /// Optional explicit shared-memory realtime transport capacity configuration.
    #[cfg(feature = "process-isolation")]
    pub(crate) realtime_ipc_config: Option<crate::realtime_ipc::RealtimeTransportConfig>,
    /// Per-block deadline for shared-memory realtime audio transport.
    #[cfg(feature = "process-isolation")]
    pub(crate) realtime_ipc_deadline: std::time::Duration,
}

impl Vst3Host {
    /// Create a new VST3 host with default settings.
    ///
    /// Discovery scans the standard system VST3 directories (consistent with
    /// [`Vst3Host::default`]). For explicit control use [`Vst3Host::builder`]; the builder
    /// does **not** scan system paths unless you opt in with
    /// [`Vst3HostBuilder::scan_default_paths`].
    pub fn new() -> Result<Self> {
        Self::builder().scan_default_paths().build()
    }

    /// Create a new VST3 host builder
    pub fn builder() -> Vst3HostBuilder {
        Vst3HostBuilder::default()
    }

    /// Add a custom path to scan for VST3 plugins
    pub fn add_scan_path<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(Error::Other(format!(
                "Path does not exist: {}",
                path.display()
            )));
        }
        self.custom_paths.push(path.to_path_buf());
        Ok(())
    }

    /// Discover VST3 plugins in configured scan paths.
    ///
    /// When the `vst3-host-probe` binary can be located (beside the executable, or through
    /// `VST3_HOST_PROBE_PATH`), each candidate is introspected in a short-lived child process:
    /// a plugin that crashes or hangs is skipped with a warning, and no scanned module stays
    /// loaded in this process. [`Self::discover_plugins_safe`] does the same and also reports
    /// which plugins were skipped and why.
    ///
    /// # Without the probe this can take your process down
    ///
    /// When the probe is missing, or [`Vst3HostBuilder::in_process_discovery`] is set, every
    /// candidate is instantiated **in this process** to read its metadata, so a plugin that
    /// aborts, segfaults, or throws a C++ exception through the Rust frames during its own
    /// initialisation kills the host — there is nothing this function can catch. That is not
    /// hypothetical: a licensed Waves plugin in a normal `/Library/Audio/Plug-Ins/VST3` aborts
    /// with "Rust cannot catch foreign exceptions" during its license check. On Linux and macOS
    /// each module scanned this way also stays loaded until [`unload_idle_modules`] or process
    /// exit.
    pub fn discover_plugins(&mut self) -> Result<Vec<PluginInfo>> {
        let mut all_paths = self.custom_paths.clone();

        // Add system paths if enabled
        if self.scan_default_paths {
            all_paths.extend(crate::discovery::scan_standard_paths());
        }

        // Scan directories for VST3 plugins
        let plugin_paths = crate::discovery::scan_directories(&all_paths)?;

        // Get plugin info for each found plugin
        let probe = self.discovery_probe();
        let mut plugins = Vec::new();
        for path in plugin_paths {
            match self.scan_plugin_info(probe.as_deref(), &path) {
                Ok(info) => plugins.push(info),
                Err(e) => {
                    log::warn!("Failed to get info for plugin {}: {}", path.display(), e);
                    // Continue with other plugins
                }
            }
        }

        Ok(plugins)
    }

    /// List VST3 bundle paths in the configured scan locations **without loading them**.
    ///
    /// Fast and safe: unlike [`Self::discover_plugins`] (which loads and initializes
    /// every plugin to read its metadata, and can be slow or crash-prone in-process),
    /// this only walks the filesystem. Use it when you just need the list of available
    /// `.vst3` paths (e.g. to populate a picker) and will load on demand.
    pub fn scan_plugin_paths(&self) -> Vec<std::path::PathBuf> {
        let mut all_paths = self.custom_paths.clone();
        if self.scan_default_paths {
            all_paths.extend(crate::discovery::scan_standard_paths());
        }
        crate::discovery::scan_directories(&all_paths).unwrap_or_default()
    }

    /// Discover VST3 plugins, reporting progress through a callback.
    ///
    /// The callback receives [`DiscoveryProgress`] events: one `Started` at the
    /// beginning, a `Found` or `Error` per candidate, and a final `Completed`.
    /// Returns the successfully-inspected plugins, same as [`Self::discover_plugins`], and
    /// chooses between the probe and in-process introspection the same way.
    pub fn discover_plugins_with_callback<F>(
        &mut self,
        mut on_progress: F,
    ) -> Result<Vec<PluginInfo>>
    where
        F: FnMut(DiscoveryProgress),
    {
        let mut all_paths = self.custom_paths.clone();

        if self.scan_default_paths {
            all_paths.extend(crate::discovery::scan_standard_paths());
        }

        let plugin_paths = crate::discovery::scan_directories(&all_paths)?;
        let total = plugin_paths.len();

        on_progress(DiscoveryProgress::Started {
            total_plugins: total,
        });

        let probe = self.discovery_probe();
        let mut plugins = Vec::new();
        for (index, path) in plugin_paths.into_iter().enumerate() {
            match self.scan_plugin_info(probe.as_deref(), &path) {
                Ok(info) => {
                    on_progress(DiscoveryProgress::Found {
                        plugin: info.clone(),
                        current: index + 1,
                        total,
                    });
                    plugins.push(info);
                }
                Err(e) => {
                    log::warn!("Failed to get info for plugin {}: {}", path.display(), e);
                    on_progress(DiscoveryProgress::Error {
                        path: path.display().to_string(),
                        error: e.to_string(),
                    });
                }
            }
        }

        on_progress(DiscoveryProgress::Completed {
            total_found: plugins.len(),
        });

        Ok(plugins)
    }

    /// The probe binary scans should use, or `None` to introspect in this process.
    fn discovery_probe(&self) -> Option<std::path::PathBuf> {
        if self.in_process_discovery {
            return None;
        }
        let probe = crate::discovery::locate_probe_binary();
        if probe.is_none() {
            log::debug!("vst3-host-probe not found; discovering plugins in-process");
        }
        probe
    }

    /// Introspect one scan candidate through `probe`, or in this process without one.
    fn scan_plugin_info(
        &self,
        probe: Option<&std::path::Path>,
        path: &std::path::Path,
    ) -> Result<PluginInfo> {
        let Some(probe) = probe else {
            let options =
                DiscoveryOptions::default().with_editor_probe_policy(self.editor_probe_policy);
            return crate::discovery::get_plugin_info_with_options(path, options);
        };
        let mut info =
            crate::discovery::probe_plugin_info_with(probe, path, self.probe_timeout)?.info;
        // The probe reports controller presence; `Lazy` never treats that as proof of a GUI.
        if self.editor_probe_policy == EditorProbePolicy::Lazy {
            info.has_gui = false;
        }
        Ok(info)
    }

    /// Crash-resistantly discover plugins in the configured scan paths.
    ///
    /// Introspects every plugin in a throwaway child process (`vst3-host-probe`). A plugin
    /// that `abort()`s or makes a pure-virtual call during init kills only that child; the
    /// scan completes and returns the plugins it could introspect, recording the skipped ones
    /// (and why) in the returned [`SafeDiscoveryReport`](crate::discovery::SafeDiscoveryReport).
    ///
    /// Unlike [`Self::discover_plugins`], this never falls back to in-process introspection
    /// and it records every skipped plugin with the reason.
    ///
    /// The probe timeout per plugin defaults to
    /// [`DEFAULT_PROBE_TIMEOUT`](crate::discovery::DEFAULT_PROBE_TIMEOUT); override it with
    /// [`Vst3HostBuilder::probe_timeout`].
    ///
    /// If the `vst3-host-probe` binary cannot be located the scan never runs; the report is
    /// empty and says why in [`SafeDiscoveryReport::error`](crate::discovery::SafeDiscoveryReport::error).
    pub fn discover_plugins_safe(&self) -> crate::discovery::SafeDiscoveryReport {
        let mut all_paths = self.custom_paths.clone();
        if self.scan_default_paths {
            all_paths.extend(crate::discovery::scan_standard_paths());
        }
        crate::discovery::discover_plugins_safe(&all_paths, self.probe_timeout)
    }

    /// Load a VST3 plugin
    pub fn load_plugin<P: AsRef<Path>>(&mut self, path: P) -> Result<Plugin> {
        let path = path.as_ref();

        if !path.exists() {
            return Err(Error::PluginNotFound(path.display().to_string()));
        }

        if self.use_process_isolation {
            self.load_plugin_isolated(path, None)
        } else {
            self.load_plugin_internal(path, None)
        }
    }

    /// Load a particular audio class from a VST3 bundle.
    ///
    /// `class_id` may be either a current class id exported by the factory or a retired id
    /// mapped to its replacement by the bundle's validated `moduleinfo.json`. This is useful
    /// when restoring a session whose plugin id predates a vendor's UID migration.
    pub fn load_plugin_class<P: AsRef<Path>>(&mut self, path: P, class_id: &str) -> Result<Plugin> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(Error::PluginNotFound(path.display().to_string()));
        }
        crate::internal::utils::parse_class_uid(class_id).ok_or_else(|| {
            Error::PluginLoadFailed(
                "class id must be exactly 32 hexadecimal characters".to_string(),
            )
        })?;

        if self.use_process_isolation {
            self.load_plugin_isolated(path, Some(class_id))
        } else {
            self.load_plugin_internal(path, Some(class_id))
        }
    }

    /// Build the helper process configuration reflecting this host's isolation settings.
    fn helper_process_config(&self) -> crate::process_isolation::HelperProcessConfig {
        crate::process_isolation::HelperProcessConfig {
            launch_mode: self.helper_launch_mode.clone(),
            helper_path: self.helper_path.clone(),
            response_timeout: self.response_timeout,
            slow_command_timeout: self.slow_command_timeout,
            stderr_mode: self.helper_stderr_mode,
        }
    }

    /// Probe whether a plugin loads safely, **without risking the host process** — it is
    /// loaded in an isolated helper, so a crash is contained. This is the "validate
    /// plugins" operation a scanner uses to blacklist bad plugins.
    ///
    /// Requires the `process-isolation` feature.
    #[cfg(feature = "process-isolation")]
    pub fn probe_plugin<P: AsRef<Path>>(&self, path: P) -> ProbeResult {
        use crate::process_isolation::{
            HostCommand, HostResponse, IsolationError, PluginHostProcess,
        };

        let path = path.as_ref();
        if !path.exists() {
            return ProbeResult::Failed("plugin path does not exist".to_string());
        }
        let mut process = match PluginHostProcess::with_config(self.helper_process_config()) {
            Ok(p) => p,
            Err(e) => return ProbeResult::Failed(format!("helper unavailable: {e}")),
        };
        match process.send_command_typed(HostCommand::LoadPlugin {
            path: path.display().to_string(),
            sample_rate: self.config.sample_rate,
            block_size: self.config.block_size as u32,
            tempo: self.config.tempo,
            time_sig_numerator: self.config.time_sig_numerator,
            time_sig_denominator: self.config.time_sig_denominator,
            class_id: None,
        }) {
            Ok(HostResponse::PluginInfo { .. }) => ProbeResult::Ok,
            Ok(HostResponse::Error { message }) => ProbeResult::Failed(message),
            Ok(_) => ProbeResult::Failed("unexpected response from helper".to_string()),
            Err(IsolationError::Crashed(_) | IsolationError::NotRunning) => ProbeResult::Crashed,
            Err(IsolationError::Timeout(_)) => ProbeResult::TimedOut,
            Err(e) => ProbeResult::Failed(e.to_string()),
        }
    }

    /// Load a plugin in-process
    fn load_plugin_internal(&mut self, path: &Path, class_id: Option<&str>) -> Result<Plugin> {
        // Load the plugin implementation directly - it will handle path resolution
        let mut plugin_impl = crate::internal::plugin_impl::PluginImpl::load_with_options(
            path,
            class_id,
            self.connection_policy,
            self.editor_probe_policy,
        )?;

        // Apply the builder's audio config (sample rate / block size) so the plugin actually
        // processes at the requested settings, not the internal defaults.
        plugin_impl.set_audio_config(self.config.sample_rate, self.config.block_size);

        // Thread the configured transport into the plugin's host ProcessContext so
        // tempo-synced DSP sees the host tempo / time signature.
        plugin_impl.set_transport(
            self.config.tempo,
            self.config.time_sig_numerator,
            self.config.time_sig_denominator,
        );

        // Get the updated info from the plugin implementation (has_gui might have been updated)
        let updated_info = plugin_impl.info.clone();
        let compatibility = plugin_impl.compatibility.clone();

        // Size meters to the plugin's real output channel count (bus-aware), not a stereo
        // assumption; fall back to 2 only when the plugin reports no output channels.
        let output_channels = match plugin_impl.output_channel_count() {
            0 => 2,
            n => n,
        };

        let plugin = Plugin {
            info: updated_info,
            compatibility,
            is_processing: false,
            sample_rate: self.config.sample_rate,
            block_size: self.config.block_size,
            audio_levels: Arc::new(Mutex::new(crate::audio::AudioLevels::new(output_channels))),
            parameter_change_callback: None,
            audio_callback: None,
            internal: Some(Box::new(plugin_impl)),
        };

        Ok(plugin)
    }

    /// Load a plugin in an isolated process
    fn load_plugin_isolated(&mut self, path: &Path, class_id: Option<&str>) -> Result<Plugin> {
        use crate::process_isolation::{HostCommand, HostResponse, PluginHostProcess};

        let helper_config = self.helper_process_config();

        // Create and start the isolated plugin process
        let mut process = PluginHostProcess::with_config(helper_config.clone()).map_err(|e| {
            Error::ProcessError(format!("Failed to create isolated process: {}", e))
        })?;

        // Load the plugin in the isolated process
        let response = process
            .send_command_typed(HostCommand::LoadPlugin {
                path: path.display().to_string(),
                sample_rate: self.config.sample_rate,
                block_size: self.config.block_size as u32,
                tempo: self.config.tempo,
                time_sig_numerator: self.config.time_sig_numerator,
                time_sig_denominator: self.config.time_sig_denominator,
                class_id: class_id.map(str::to_owned),
            })
            .map_err(|e| {
                Error::ProcessError(format!("Failed to load plugin in isolation: {}", e))
            })?;

        // Verify the plugin loaded successfully. Metadata comes straight from the helper's
        // accurate introspection, so the isolated path matches the in-process one.
        let (loaded_info, compatibility, output_channels) = match response {
            HostResponse::PluginInfo {
                vendor,
                name,
                version,
                category,
                uid,
                has_gui,
                audio_inputs,
                audio_outputs,
                output_channels,
                has_midi_input,
                has_midi_output,
                compatibility,
            } => {
                let info = PluginInfo {
                    path: path.to_path_buf(),
                    name,
                    vendor,
                    version,
                    category,
                    uid,
                    has_gui,
                    audio_inputs: audio_inputs as u32,
                    audio_outputs: audio_outputs as u32,
                    has_midi_input,
                    has_midi_output,
                };
                let channels = clamp_output_channels(output_channels);
                (info, compatibility, channels)
            }
            HostResponse::Error { message } => {
                return Err(Error::Other(format!("Failed to load plugin: {}", message)));
            }
            _ => {
                return Err(Error::Other(
                    "Unexpected response from helper process".to_string(),
                ));
            }
        };

        // Create the isolated plugin implementation
        #[allow(unused_mut)]
        let mut plugin_impl = crate::internal::isolated_plugin_impl::IsolatedPluginImpl::new(
            process,
            loaded_info.clone(),
            self.config.sample_rate,
            self.config.block_size,
            self.config.tempo,
            self.config.time_sig_numerator,
            self.config.time_sig_denominator,
            output_channels,
            helper_config,
            self.auto_recover_plugins,
            self.auto_recover_max_retries,
        );

        #[cfg(feature = "process-isolation")]
        if self.use_realtime_ipc {
            let rt_config = self.realtime_ipc_config.unwrap_or_else(|| {
                crate::realtime_ipc::RealtimeTransportConfig::for_plugin(
                    self.config.input_channels,
                    output_channels,
                    self.config.block_size,
                )
            });
            let _ = plugin_impl.enable_realtime_ipc(rt_config, self.realtime_ipc_deadline)?;
        }

        let plugin = Plugin {
            info: loaded_info,
            compatibility,
            is_processing: false,
            sample_rate: self.config.sample_rate,
            block_size: self.config.block_size,
            audio_levels: Arc::new(Mutex::new(crate::audio::AudioLevels::new(output_channels))),
            parameter_change_callback: None,
            audio_callback: None,
            internal: Some(Box::new(plugin_impl)),
        };

        Ok(plugin)
    }

    /// Get audio configuration
    pub fn config(&self) -> &AudioConfig {
        &self.config
    }

    /// Get the `IConnectionPoint` policy used for in-process dual-component plugins.
    pub fn connection_policy(&self) -> ConnectionPolicy {
        self.connection_policy
    }

    /// Get the editor probe policy used for discovery and in-process plugin loads.
    pub fn editor_probe_policy(&self) -> EditorProbePolicy {
        self.editor_probe_policy
    }

    /// Whether speculative editor probing (`createView`) is enabled at load time.
    pub fn probe_editor_on_load(&self) -> bool {
        self.editor_probe_policy == EditorProbePolicy::ProbeOnLoad
    }
}

impl Default for Vst3Host {
    fn default() -> Self {
        Self {
            config: AudioConfig::default(),
            custom_paths: Vec::new(),
            use_process_isolation: false,
            scan_default_paths: true,
            helper_path: None,
            helper_launch_mode: crate::process_isolation::HelperLaunchMode::Sidecar,
            response_timeout: crate::process_isolation::DEFAULT_RESPONSE_TIMEOUT,
            slow_command_timeout: crate::process_isolation::DEFAULT_SLOW_COMMAND_TIMEOUT,
            helper_stderr_mode: crate::process_isolation::HelperStderrMode::Inherit,
            auto_recover_plugins: false,
            auto_recover_max_retries: 1,
            probe_timeout: crate::discovery::DEFAULT_PROBE_TIMEOUT,
            in_process_discovery: false,
            connection_policy: ConnectionPolicy::Proxy,
            editor_probe_policy: EditorProbePolicy::ProbeOnLoad,
            #[cfg(feature = "process-isolation")]
            use_realtime_ipc: false,
            #[cfg(feature = "process-isolation")]
            realtime_ipc_config: None,
            #[cfg(feature = "process-isolation")]
            realtime_ipc_deadline: crate::realtime_ipc::DEFAULT_RT_BLOCK_DEADLINE,
        }
    }
}

/// Builder for VST3 host configuration
///
/// All fields default to their type defaults; notably `scan_default_paths` defaults to
/// `false`, requiring explicit opt-in (unlike `Vst3Host`, which defaults it to `true`).
#[derive(Default)]
pub struct Vst3HostBuilder {
    config: AudioConfig,
    custom_paths: Vec<PathBuf>,
    use_process_isolation: bool,
    scan_default_paths: bool,
    helper_path: Option<PathBuf>,
    helper_launch_mode: crate::process_isolation::HelperLaunchMode,
    response_timeout: Option<std::time::Duration>,
    slow_command_timeout: Option<std::time::Duration>,
    helper_stderr_mode: crate::process_isolation::HelperStderrMode,
    auto_recover_plugins: bool,
    auto_recover_max_retries: Option<u32>,
    probe_timeout: Option<std::time::Duration>,
    in_process_discovery: bool,
    connection_policy: ConnectionPolicy,
    editor_probe_policy: EditorProbePolicy,
    #[cfg(feature = "process-isolation")]
    use_realtime_ipc: bool,
    #[cfg(feature = "process-isolation")]
    realtime_ipc_config: Option<crate::realtime_ipc::RealtimeTransportConfig>,
    #[cfg(feature = "process-isolation")]
    realtime_ipc_deadline: Option<std::time::Duration>,
}

impl Vst3HostBuilder {
    /// Set the sample rate
    pub fn sample_rate(mut self, rate: f64) -> Self {
        self.config.sample_rate = rate;
        self
    }

    /// Set the block size
    pub fn block_size(mut self, size: usize) -> Self {
        self.config.block_size = size;
        self
    }

    /// Set the number of input channels
    pub fn input_channels(mut self, channels: usize) -> Self {
        self.config.input_channels = channels;
        self
    }

    /// Set the number of output channels
    pub fn output_channels(mut self, channels: usize) -> Self {
        self.config.output_channels = channels;
        self
    }

    /// Set the transport tempo (beats per minute) advertised to plugins in the host
    /// `ProcessContext`. Drives tempo-synced DSP (LFOs, synced delays, arpeggiators).
    /// Defaults to `120.0`. Non-finite or non-positive values are ignored (a tempo of 0 or
    /// less would freeze/reverse the derived musical playhead), keeping the previous tempo.
    pub fn tempo(mut self, bpm: f64) -> Self {
        if bpm.is_finite() && bpm > 0.0 {
            self.config.tempo = bpm;
        }
        self
    }

    /// Set the transport time signature advertised to plugins in the host
    /// `ProcessContext` (`num`/`den`, e.g. `4, 4`). Defaults to `4/4`.
    ///
    /// Validated by [`Self::build`] against the same rule every runtime entry point applies
    /// (see [`Plugin::set_time_signature`](crate::Plugin::set_time_signature)): `num` positive
    /// and `den` one of `1, 2, 4, 8, 16, 32`.
    pub fn time_signature(mut self, num: i32, den: i32) -> Self {
        self.config.time_sig_numerator = num;
        self.config.time_sig_denominator = den;
        self
    }

    /// Enable or disable process isolation for plugin loading
    pub fn with_process_isolation(mut self, enabled: bool) -> Self {
        self.use_process_isolation = enabled;
        self
    }

    /// Opt into the bounded shared-memory realtime audio transport for process-isolated
    /// plugins (Unix and Windows; unsupported platforms or helpers automatically retain the
    /// JSON control-pipe audio fallback).
    ///
    /// Requires the `process-isolation` feature.
    #[cfg(feature = "process-isolation")]
    pub fn with_realtime_ipc(mut self, enabled: bool) -> Self {
        self.use_realtime_ipc = enabled;
        self
    }

    /// Configure explicit fixed-shape capacity limits for the shared-memory realtime audio
    /// transport and enable it for process-isolated plugin loads.
    ///
    /// Validated against the crate's hard ceilings in [`Self::build`].
    #[cfg(feature = "process-isolation")]
    pub fn realtime_ipc_config(
        mut self,
        config: crate::realtime_ipc::RealtimeTransportConfig,
    ) -> Self {
        self.use_realtime_ipc = true;
        self.realtime_ipc_config = Some(config);
        self
    }

    /// Override the per-block deadline for shared-memory realtime audio transport (defaults to
    /// [`DEFAULT_RT_BLOCK_DEADLINE`](crate::DEFAULT_RT_BLOCK_DEADLINE)).
    #[cfg(feature = "process-isolation")]
    pub fn realtime_ipc_deadline(mut self, deadline: std::time::Duration) -> Self {
        self.realtime_ipc_deadline = Some(deadline);
        self
    }

    /// Add a custom plugin scan path
    pub fn add_scan_path<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.custom_paths.push(path.as_ref().to_path_buf());
        self
    }

    /// Enable scanning of default system VST3 paths
    pub fn scan_default_paths(mut self) -> Self {
        self.scan_default_paths = true;
        self
    }

    /// How long to wait for an isolated helper to respond before treating the plugin as hung
    /// (and killing the helper). Defaults to 5 seconds. Only affects process-isolated loads.
    pub fn response_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.response_timeout = Some(timeout);
        self
    }

    /// How long to wait for slow isolated helper operations — loading a plugin binary or
    /// saving/restoring plugin, program, or unit state — before killing the helper. Defaults
    /// to [`DEFAULT_SLOW_COMMAND_TIMEOUT`](crate::process_isolation::DEFAULT_SLOW_COMMAND_TIMEOUT)
    /// (30 seconds) and is never shorter than [`Self::response_timeout`].
    pub fn slow_command_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.slow_command_timeout = Some(timeout);
        self
    }

    /// Override the path to the `vst3-host-helper` binary used for process isolation, instead
    /// of the default heuristic search. The `VST3_HOST_HELPER_PATH` environment variable does
    /// the same. Useful when the helper ships in a non-standard location.
    ///
    /// Resets the helper launch mode back to [`HelperLaunchMode::Sidecar`](crate::HelperLaunchMode::Sidecar).
    pub fn helper_path<P: Into<PathBuf>>(mut self, path: P) -> Self {
        self.helper_launch_mode = crate::process_isolation::HelperLaunchMode::Sidecar;
        self.helper_path = Some(path.into());
        self
    }

    /// Opt into re-executing the host's own executable (`std::env::current_exe()`) as the
    /// isolated helper using [`DEFAULT_SELF_HOSTED_HELPER_ARG`](crate::DEFAULT_SELF_HOSTED_HELPER_ARG).
    ///
    /// Packaged and code-signed applications can call [`crate::maybe_run_helper_from_args`] at
    /// the start of `main()` before initializing any GUI so the child enters the helper loop
    /// directly without locating a separate sidecar binary.
    pub fn self_hosted_helper(mut self) -> Self {
        self.helper_launch_mode = crate::process_isolation::HelperLaunchMode::SelfHosted {
            executable: None,
            args: vec![std::ffi::OsString::from(
                crate::process_isolation::DEFAULT_SELF_HOSTED_HELPER_ARG,
            )],
        };
        self
    }

    /// Opt into re-executing the host's own executable (`std::env::current_exe()`) as the
    /// isolated helper with custom fixed private `args`.
    ///
    /// `args` must contain at least one non-empty argument (validated by [`Self::build`]).
    /// Pair this with [`crate::maybe_run_helper_with_args`] at the top of `main()`.
    pub fn self_hosted_helper_with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<std::ffi::OsString>,
    {
        self.helper_launch_mode = crate::process_isolation::HelperLaunchMode::SelfHosted {
            executable: None,
            args: args.into_iter().map(Into::into).collect(),
        };
        self
    }

    /// Opt into re-executing an explicit packaged executable path as the isolated helper with
    /// fixed private `args`.
    ///
    /// `args` must contain at least one non-empty argument (validated by [`Self::build`]).
    pub fn self_hosted_helper_executable<P, I, S>(mut self, executable: P, args: I) -> Self
    where
        P: Into<PathBuf>,
        I: IntoIterator<Item = S>,
        S: Into<std::ffi::OsString>,
    {
        self.helper_launch_mode = crate::process_isolation::HelperLaunchMode::SelfHosted {
            executable: Some(executable.into()),
            args: args.into_iter().map(Into::into).collect(),
        };
        self
    }

    /// Configure how helper process `stderr` diagnostics are handled (`Inherit` by default,
    /// `Null`, or `CaptureBounded { max_bytes }`).
    pub fn helper_stderr_mode(mut self, mode: crate::process_isolation::HelperStderrMode) -> Self {
        self.helper_stderr_mode = mode;
        self
    }

    /// Transparently respawn + reload a process-isolated plugin and retry the command when the
    /// helper crashes or hangs, instead of surfacing `Error::PluginCrashed`/`PluginTimeout` for
    /// the caller to handle via [`Plugin::recover`](crate::Plugin::recover).
    ///
    /// Only affects isolated loads and only the control plane — the audio-thread `process`
    /// path never recovers inline (a respawn would stall the callback). **Recovery reloads the
    /// plugin from defaults**: parameter values / state are NOT replayed, so snapshot with
    /// `save_state`/`load_state` if you need them preserved. Off by default.
    pub fn auto_recover_plugins(mut self, enabled: bool) -> Self {
        self.auto_recover_plugins = enabled;
        self
    }

    /// Max respawn+retry cycles per command when [`Self::auto_recover_plugins`] is on
    /// (default 1). `0` disables retries even if auto-recover is enabled.
    pub fn auto_recover_max_retries(mut self, retries: u32) -> Self {
        self.auto_recover_max_retries = Some(retries);
        self
    }

    /// Per-plugin timeout for the crash-resistant discovery probe used by
    /// [`Vst3Host::discover_plugins_safe`] (default
    /// [`DEFAULT_PROBE_TIMEOUT`](crate::discovery::DEFAULT_PROBE_TIMEOUT)). A plugin whose
    /// probe exceeds this is killed and skipped.
    pub fn probe_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.probe_timeout = Some(timeout);
        self
    }

    /// Make [`Vst3Host::discover_plugins`] and [`Vst3Host::discover_plugins_with_callback`]
    /// introspect every plugin in this process, even when the `vst3-host-probe` binary is
    /// available (default `false`).
    ///
    /// In-process scanning is faster, but a plugin that crashes during introspection takes the
    /// host down, and on Linux and macOS every scanned module stays loaded until
    /// [`unload_idle_modules`] or process exit.
    pub fn in_process_discovery(mut self, enabled: bool) -> Self {
        self.in_process_discovery = enabled;
        self
    }

    /// Configure how dual-component plugins connect their processor and edit controller over
    /// `IConnectionPoint` for in-process loads.
    ///
    /// Defaults to [`ConnectionPolicy::Proxy`]. Opt into [`ConnectionPolicy::Direct`] only
    /// when hosting a bridge or plugin (such as a dual-component plugin under `yabridge`)
    /// whose `IConnectionPoint::connect` performs C++ `dynamic_cast` on the peer pointer and
    /// crashes on a Rust-implemented proxy.
    pub fn connection_policy(mut self, policy: ConnectionPolicy) -> Self {
        self.connection_policy = policy;
        self
    }

    /// Enable or disable speculative `IEditController::createView` probing during plugin load
    /// and discovery.
    ///
    /// Defaults to `true` ([`EditorProbePolicy::ProbeOnLoad`]) for backwards compatibility. Set
    /// `false` ([`EditorProbePolicy::Lazy`]) to prevent throwaway editor views from being
    /// created and released during load or capability/size queries — useful for plugins whose
    /// views assume a single attached lifecycle or crash when an unattached probe view is
    /// destroyed. Under lazy mode, `createView` is invoked only when [`Plugin::open_editor`]
    /// (or [`crate::ControlLink::open_editor`]) attaches a real view, and editor sizing comes
    /// strictly from the attached view.
    pub fn probe_editor_on_load(mut self, enabled: bool) -> Self {
        self.editor_probe_policy = if enabled {
            EditorProbePolicy::ProbeOnLoad
        } else {
            EditorProbePolicy::Lazy
        };
        self
    }

    /// Configure the [`EditorProbePolicy`] for plugin discovery and in-process loads.
    ///
    /// Defaults to [`EditorProbePolicy::ProbeOnLoad`]. See [`Self::probe_editor_on_load`].
    pub fn editor_probe_policy(mut self, policy: EditorProbePolicy) -> Self {
        self.editor_probe_policy = policy;
        self
    }

    /// Build the configured host.
    ///
    /// Rejects a sample rate, block size or time signature the plugin setup can't honour, using
    /// the same rules as the corresponding runtime entry points
    /// ([`Plugin::reconfigure`](crate::Plugin::reconfigure),
    /// [`Plugin::set_time_signature`](crate::Plugin::set_time_signature)) — the configuration
    /// entry points previously disagreed, so a `block_size(0)` accepted here produced permanent
    /// silence, a `sample_rate(0.0)` reached `setupProcessing` where plugins computing
    /// `1.0 / sampleRate` generate NaN coefficients, and a `time_signature(4, 3)` built a host
    /// whose transport every runtime setter refuses.
    pub fn build(self) -> Result<Vst3Host> {
        if !self.config.sample_rate.is_finite() || self.config.sample_rate <= 0.0 {
            return Err(Error::InvalidParameter(format!(
                "sample rate must be finite and positive, got {}",
                self.config.sample_rate
            )));
        }
        if self.config.block_size == 0 || self.config.block_size > i32::MAX as usize {
            return Err(Error::InvalidParameter(format!(
                "block size must be in 1..={}, got {}",
                i32::MAX,
                self.config.block_size
            )));
        }
        if self.config.time_sig_numerator <= 0 {
            return Err(Error::InvalidParameter(format!(
                "time signature numerator must be positive, got {}",
                self.config.time_sig_numerator
            )));
        }
        if !crate::transport::TimeSignature::is_valid_denominator(self.config.time_sig_denominator)
        {
            return Err(Error::InvalidParameter(format!(
                "time signature denominator must be one of 1, 2, 4, 8, 16, 32, got {}",
                self.config.time_sig_denominator
            )));
        }
        if let crate::process_isolation::HelperLaunchMode::SelfHosted { ref args, .. } =
            self.helper_launch_mode
        {
            if args.is_empty() || args.iter().any(|arg| arg.is_empty()) {
                return Err(Error::InvalidParameter(
                    "self-hosted helper mode requires at least one non-empty private argument"
                        .to_string(),
                ));
            }
        }
        let response_timeout = self
            .response_timeout
            .unwrap_or(crate::process_isolation::DEFAULT_RESPONSE_TIMEOUT);
        let slow_command_timeout = self
            .slow_command_timeout
            .unwrap_or(crate::process_isolation::DEFAULT_SLOW_COMMAND_TIMEOUT);
        #[cfg(feature = "process-isolation")]
        if let Some(ref rt_cfg) = self.realtime_ipc_config {
            rt_cfg
                .validate()
                .map_err(|e| Error::InvalidParameter(e.to_string()))?;
        }
        Ok(Vst3Host {
            config: self.config,
            custom_paths: self.custom_paths,
            use_process_isolation: self.use_process_isolation,
            scan_default_paths: self.scan_default_paths,
            helper_path: self.helper_path,
            helper_launch_mode: self.helper_launch_mode,
            response_timeout,
            slow_command_timeout,
            helper_stderr_mode: self.helper_stderr_mode,
            auto_recover_plugins: self.auto_recover_plugins,
            auto_recover_max_retries: self.auto_recover_max_retries.unwrap_or(1),
            probe_timeout: self
                .probe_timeout
                .unwrap_or(crate::discovery::DEFAULT_PROBE_TIMEOUT),
            in_process_discovery: self.in_process_discovery,
            connection_policy: self.connection_policy,
            editor_probe_policy: self.editor_probe_policy,
            #[cfg(feature = "process-isolation")]
            use_realtime_ipc: self.use_realtime_ipc,
            #[cfg(feature = "process-isolation")]
            realtime_ipc_config: self.realtime_ipc_config,
            #[cfg(feature = "process-isolation")]
            realtime_ipc_deadline: self
                .realtime_ipc_deadline
                .unwrap_or(crate::realtime_ipc::DEFAULT_RT_BLOCK_DEADLINE),
        })
    }
}

/// The outcome of [`Vst3Host::probe_plugin`] — whether a plugin can be loaded safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult {
    /// The plugin loaded successfully in an isolated process.
    Ok,
    /// The plugin crashed the isolated helper while loading (do not load in-process).
    Crashed,
    /// The plugin did not respond within the timeout.
    TimedOut,
    /// Loading failed with an error (not a crash) — message included.
    Failed(String),
}

/// Plugin discovery progress information
#[derive(Debug, Clone)]
pub enum DiscoveryProgress {
    /// Discovery has started
    Started {
        /// Total number of plugins to scan
        total_plugins: usize,
    },
    /// A plugin was found
    Found {
        /// The plugin information
        plugin: PluginInfo,
        /// Current plugin index
        current: usize,
        /// Total number of plugins
        total: usize,
    },
    /// An error occurred while scanning a plugin
    Error {
        /// Path that failed
        path: String,
        /// Error message
        error: String,
    },
    /// Discovery completed
    Completed {
        /// Total number of plugins found
        total_found: usize,
    },
}

#[cfg(feature = "cpal-backend")]
impl Vst3Host {
    /// Load a plugin and immediately start playing it through the default audio
    /// output device, using the host's configured sample rate and block size.
    ///
    /// This is the "batteries-included" path: it wires a [`CpalBackend`] to the
    /// plugin and pumps audio for you. The returned [`AudioHandle`] keeps the stream
    /// alive — drop it to stop — and lets you keep sending MIDI / changing parameters
    /// while it plays:
    ///
    /// ```no_run
    /// # use vst3_host::Vst3Host;
    /// # use vst3_host::midi::MidiChannel;
    /// # fn main() -> vst3_host::Result<()> {
    /// let mut host = Vst3Host::new()?;
    /// let plugin = host.load_plugin("/path/to/synth.vst3")?;
    /// let audio = host.play(plugin)?;
    /// audio.lock().send_midi_note(60, 100, MidiChannel::Ch1)?;
    /// std::thread::sleep(std::time::Duration::from_secs(1));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`CpalBackend`]: crate::backends::CpalBackend
    /// [`AudioHandle`]: crate::AudioHandle
    pub fn play(&self, plugin: Plugin) -> Result<crate::AudioHandle> {
        let backend = crate::backends::CpalBackend::new()?;
        let config = crate::audio::AudioConfig {
            output_channels: 2,
            input_channels: 0,
            ..self.config
        };
        crate::playback::play_with_backend(&backend, plugin, config)
    }

    /// Host a plugin on **live audio input** (effect hosting): capture from the default input
    /// device, process through the plugin, and play the result on the default output device.
    ///
    /// Use this for effect plugins (EQ, reverb, compressor); for instruments use
    /// [`Self::play`]. Control the plugin via the returned [`AudioHandle`].
    ///
    /// [`AudioHandle`]: crate::AudioHandle
    pub fn play_with_input(&self, plugin: Plugin) -> Result<crate::AudioHandle> {
        let backend = crate::backends::CpalBackend::new()?;
        let config = crate::audio::AudioConfig {
            input_channels: 2,
            output_channels: 2,
            ..self.config
        };
        crate::playback::play_with_input_backend(&backend, plugin, config)
    }

    /// Play a plugin through the default device using the **lock-free** real-time path
    /// (a [`RealtimePluginRunner`]) instead of the mutex-based [`Self::play`].
    ///
    /// The audio callback takes no lock; queue MIDI and parameter changes through the
    /// returned handle's [`RtControl`](crate::RtControl):
    ///
    /// ```no_run
    /// # use vst3_host::{Vst3Host, midi::MidiEvent, midi::MidiChannel};
    /// # fn main() -> vst3_host::Result<()> {
    /// let mut host = Vst3Host::new()?;
    /// let plugin = host.load_plugin("/path/synth.vst3")?;
    /// let mut audio = host.play_realtime(plugin, 1024)?;
    /// audio.control().send_midi(MidiEvent::NoteOn { channel: MidiChannel::Ch1, note: 60, velocity: 100 });
    /// std::thread::sleep(std::time::Duration::from_secs(1));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`RealtimePluginRunner`]: crate::RealtimePluginRunner
    pub fn play_realtime(
        &self,
        plugin: Plugin,
        command_capacity: usize,
    ) -> Result<crate::playback::RtAudioHandle> {
        let backend = crate::backends::CpalBackend::new()?;
        let config = crate::audio::AudioConfig {
            output_channels: 2,
            input_channels: 0,
            ..self.config
        };
        crate::playback::play_realtime_with_backend(&backend, plugin, config, command_capacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_defaults_to_120_bpm_4_4() {
        let host = Vst3HostBuilder::default().build().unwrap();
        assert_eq!(host.config().tempo, 120.0);
        assert_eq!(host.config().time_sig_numerator, 4);
        assert_eq!(host.config().time_sig_denominator, 4);
    }

    /// The builder used to accept any positive denominator, so a `4/3` host built fine and then
    /// had a transport that `Plugin::set_time_signature` and `RtControl` both refuse.
    #[test]
    fn builder_rejects_time_signatures_the_runtime_rejects() {
        for (num, den) in [(4, 3), (4, 0), (0, 4), (-1, 4), (4, 5), (4, 64), (4, -4)] {
            let built = Vst3HostBuilder::default().time_signature(num, den).build();
            assert!(
                built.is_err(),
                "builder accepted {num}/{den}, which every runtime setter rejects"
            );
        }
        // The denominators VST3 transports actually express (1/1 down to 1/32) build.
        for den in [1, 2, 4, 8, 16, 32] {
            assert!(Vst3HostBuilder::default()
                .time_signature(3, den)
                .build()
                .is_ok());
        }
    }

    /// The isolated load path sizes an `AudioLevels` allocation from a count the helper reports,
    /// so this boundary clamps it instead of trusting the peer.
    #[test]
    fn output_channel_count_from_a_peer_is_clamped() {
        assert_eq!(clamp_output_channels(2), 2);
        assert_eq!(clamp_output_channels(0), 2);
        assert_eq!(clamp_output_channels(-5), 2);
        assert_eq!(clamp_output_channels(MAX_OUTPUT_CHANNELS as i32), 256);
        assert_eq!(clamp_output_channels(i32::MAX), MAX_OUTPUT_CHANNELS);
    }

    #[test]
    fn builder_threads_tempo_and_time_signature_into_config() {
        let host = Vst3HostBuilder::default()
            .tempo(140.0)
            .time_signature(7, 8)
            .build()
            .unwrap();
        assert_eq!(host.config().tempo, 140.0);
        assert_eq!(host.config().time_sig_numerator, 7);
        assert_eq!(host.config().time_sig_denominator, 8);
    }

    #[test]
    fn connection_policy_defaults_to_proxy_and_allows_direct_opt_in() {
        assert_eq!(
            Vst3Host::default().connection_policy(),
            ConnectionPolicy::Proxy
        );
        let default_built = Vst3HostBuilder::default().build().unwrap();
        assert_eq!(default_built.connection_policy(), ConnectionPolicy::Proxy);

        let direct = Vst3HostBuilder::default()
            .connection_policy(ConnectionPolicy::Direct)
            .build()
            .unwrap();
        assert_eq!(direct.connection_policy(), ConnectionPolicy::Direct);
    }

    #[test]
    fn helper_launch_defaults_to_sidecar_and_configures_self_hosted_and_timeouts() {
        use crate::process_isolation::{
            HelperLaunchMode, HelperStderrMode, DEFAULT_DIAGNOSTIC_STDERR_BYTES,
            DEFAULT_SELF_HOSTED_HELPER_ARG, DEFAULT_SLOW_COMMAND_TIMEOUT,
        };
        use std::time::Duration;

        let default_host = Vst3HostBuilder::default().build().unwrap();
        assert_eq!(default_host.helper_launch_mode, HelperLaunchMode::Sidecar);
        assert_eq!(
            default_host.slow_command_timeout,
            DEFAULT_SLOW_COMMAND_TIMEOUT
        );
        assert_eq!(default_host.helper_stderr_mode, HelperStderrMode::Inherit);

        let custom = Vst3HostBuilder::default()
            .self_hosted_helper()
            .slow_command_timeout(Duration::from_secs(45))
            .helper_stderr_mode(HelperStderrMode::CaptureBounded {
                max_bytes: DEFAULT_DIAGNOSTIC_STDERR_BYTES,
            })
            .build()
            .unwrap();
        assert_eq!(
            custom.helper_launch_mode,
            HelperLaunchMode::SelfHosted {
                executable: None,
                args: vec![std::ffi::OsString::from(DEFAULT_SELF_HOSTED_HELPER_ARG)],
            }
        );
        assert_eq!(custom.slow_command_timeout, Duration::from_secs(45));
        assert_eq!(
            custom.helper_stderr_mode,
            HelperStderrMode::CaptureBounded {
                max_bytes: DEFAULT_DIAGNOSTIC_STDERR_BYTES,
            }
        );
    }

    #[test]
    fn builder_rejects_empty_self_hosted_helper_args() {
        assert!(Vst3HostBuilder::default()
            .self_hosted_helper_with_args::<Vec<&str>, &str>(Vec::new())
            .build()
            .is_err());
        assert!(Vst3HostBuilder::default()
            .self_hosted_helper_with_args([""])
            .build()
            .is_err());
        assert!(Vst3HostBuilder::default()
            .self_hosted_helper_executable("/bin/true", Vec::<&str>::new())
            .build()
            .is_err());
    }

    #[test]
    fn editor_probe_policy_defaults_to_probe_on_load_and_allows_lazy_opt_in() {
        assert_eq!(
            Vst3Host::default().editor_probe_policy(),
            EditorProbePolicy::ProbeOnLoad
        );
        assert!(Vst3Host::default().probe_editor_on_load());

        let default_built = Vst3HostBuilder::default().build().unwrap();
        assert_eq!(
            default_built.editor_probe_policy(),
            EditorProbePolicy::ProbeOnLoad
        );
        assert!(default_built.probe_editor_on_load());

        let lazy_via_bool = Vst3HostBuilder::default()
            .probe_editor_on_load(false)
            .build()
            .unwrap();
        assert_eq!(lazy_via_bool.editor_probe_policy(), EditorProbePolicy::Lazy);
        assert!(!lazy_via_bool.probe_editor_on_load());

        let lazy_via_enum = Vst3HostBuilder::default()
            .editor_probe_policy(EditorProbePolicy::Lazy)
            .build()
            .unwrap();
        assert_eq!(lazy_via_enum.editor_probe_policy(), EditorProbePolicy::Lazy);
        assert!(!lazy_via_enum.probe_editor_on_load());
    }
}
