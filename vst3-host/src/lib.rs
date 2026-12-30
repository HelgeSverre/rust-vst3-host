//! # vst3-host
//!
//! A safe, simple, and lightweight Rust library for hosting VST3 plugins with audio
//! playback, MIDI, and advanced plugin compatibility features.
//!
//! The audio path is correctness-first, not yet lock-free/real-time-tuned — see the
//! [audio processing](https://docs.rs/vst3-host) notes for the current model and limits.
//!
//! ## Quick Start (Simple API)
//!
//! ```no_run
//! use vst3_host::simple;
//! use vst3_host::midi::MidiChannel;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Load a plugin with sensible defaults
//! let mut plugin = simple::load_plugin("/path/to/synth.vst3")?;
//!
//! // Start processing audio
//! plugin.start_processing()?;
//!
//! // Send a MIDI note
//! plugin.send_midi_note(60, 127, MidiChannel::Ch1)?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Advanced Usage (Full Control)
//!
//! ```no_run
//! use vst3_host::prelude::*;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Create a host with custom settings
//! let mut host = Vst3Host::builder()
//!     .sample_rate(48000.0)
//!     .block_size(256)
//!     .with_process_isolation(true)  // Crash protection
//!     .add_scan_path("./my-plugins")
//!     .build()?;
//!
//! // Load and configure plugin
//! let mut plugin = host.load_plugin("/path/to/plugin.vst3")?;
//! plugin.start_processing()?;
//!
//! // Real-time parameter automation
//! plugin.update_parameters(|update| {
//!     update.set(1, 0.5).set(2, 0.8);
//!     Ok(())
//! })?;
//! # Ok(())
//! # }
//! ```

#![deny(missing_docs)]

pub mod audio;
pub mod error;
pub mod host;
pub mod midi;
pub mod parameters;
pub mod playback;
pub mod plugin;
pub mod realtime;
pub mod simple;
pub mod transport;
pub mod window;

pub mod discovery;

#[cfg(feature = "native-embed")]
pub mod embed;

#[cfg(feature = "cpal-backend")]
pub mod backends;

pub mod process_isolation;

#[cfg(feature = "process-isolation")]
pub mod realtime_ipc;

#[cfg(feature = "midi-input")]
pub mod midi_input;

mod internal;

pub use audio::{
    read_wav, AudioBackend, AudioBuffers, AudioBusBuffer, AudioBusConfig, AudioBusInfo,
    AudioBusLayout, AudioConfig, AudioLevels, AudioStream, BusArrangements, BusAudioBuffers,
    BusDirection, BusType, ChannelLevel, EventBusInfo, EventBusLayout, InputSource, MediaType,
    PeakMeter, PlanarAudioBuffers, PlanarInPlaceBuffers, PlanarInPlaceBus, PlanarInputBus,
    PlanarOutputBus, PluginBusTopology, RmsWindow, SignalSource, SpeakerArrangement,
};
pub use discovery::{
    discover_plugins_safe, get_detailed_plugin_info, get_detailed_plugin_info_with_options,
    get_plugin_info_with_options, list_plugin_classes, probe_plugin_info_isolated, BusInfo,
    BusLayout, ClassInfo, DetailedPluginInfo, DiscoveryOptions, FactoryClasses, FactoryInfo,
    PluginReport, SafeDiscoveryReport, SafeDiscoverySkip, DEFAULT_PROBE_TIMEOUT,
};
#[cfg(feature = "native-embed")]
pub use embed::{
    EditorFocusController, EditorFocusPolicy, EditorKeyEvent, EditorKeyModifiers, EditorRect,
    EmbeddedEditor, KeyRelease, KeyRoute, KeyboardOwner,
};
pub use error::{Error, Result};
pub use host::{unload_idle_modules, DiscoveryProgress, ProbeResult, Vst3Host, Vst3HostBuilder};
pub use midi::{
    cc, KeyswitchInfo, MidiChannel, MidiController, MidiControllerAssignment, MidiEvent,
    NoteExpressionInfo, NoteExpressionType, NoteId, OutputEvent, PluginEvent, PluginEventData,
};
#[cfg(feature = "midi-input")]
pub use midi_input::{
    bind_to_handle, connect, list_midi_input_ports, MidiInputConnection, MidiInputPort,
};
pub use parameters::{
    AutomationCurve, AutomationPoint, Parameter, ParameterAutomation, ParameterChange,
};
pub use playback::{
    play_realtime_with_backend, play_with_backend, play_with_input_backend, AudioHandle, MidiSink,
    RtAudioHandle,
};
pub use plugin::{
    AutomationState, BuiltCaches, CacheRebuild, ContextMenuItem, ControlLink,
    ControllerArchitecture, DataExchangeBlock, EditorCapability, EditorProbePolicy,
    HostNotification, HostingMode, OutputMidiConsumer, ParameterEdit, ParameterEditKind, Plugin,
    PluginCapabilities, PluginInfo, PluginMetadata, PluginPreset, PluginUnit, ProcessMode,
    ProgramPitchName, ProgressKind, ProgressValue, ReplacedCaches, RestartFlags, SamplePrecision,
    StateContext, TransportPosition, WindowHandle, PROGRAM_ATTRIBUTES,
};
pub use process_isolation::{
    maybe_run_helper_from_args, maybe_run_helper_with_args, run_helper_process,
    should_run_helper_for_args, HelperGeneration, HelperLaunchMode, HelperProcessConfig,
    HelperStderrMode, DEFAULT_DIAGNOSTIC_STDERR_BYTES, DEFAULT_SELF_HOSTED_HELPER_ARG,
    DEFAULT_SLOW_COMMAND_TIMEOUT, PROCESS_ISOLATION_CAP_NATIVE_GUI,
    PROCESS_ISOLATION_CAP_REALTIME_IPC,
};
pub use realtime::{RealtimePluginRunner, RtControl};
#[cfg(feature = "process-isolation")]
pub use realtime_ipc::{
    RealtimeBlockReport, RealtimeIpcError, RealtimeLayout, RealtimeTransportConfig,
    RealtimeTransportDescriptor, SharedBusDesc, SharedMidiEvent, SharedParamChange,
    DEFAULT_RT_BLOCK_DEADLINE,
};
pub use transport::{AutomationLane, BlockEvents, MidiClip, Timeline};
pub use window::PluginWindow;

/// Prelude module for convenient imports
pub mod prelude {
    pub use crate::{
        audio::{
            AudioBackend, AudioBuffers, AudioBusBuffer, AudioBusConfig, AudioBusInfo,
            AudioBusLayout, AudioConfig, AudioLevels, AudioStream, BusArrangements,
            BusAudioBuffers, BusDirection, BusType, ChannelLevel, EventBusInfo, EventBusLayout,
            InputSource, MediaType, PeakMeter, PlanarAudioBuffers, PlanarInPlaceBuffers,
            PlanarInPlaceBus, PlanarInputBus, PlanarOutputBus, PluginBusTopology, RmsWindow,
            SignalSource, SpeakerArrangement,
        },
        // NOTE: `Result` is intentionally NOT re-exported here. A single-type-param
        // `Result<T>` alias in a glob prelude shadows `std::result::Result` and breaks
        // any `Result<T, E>` written by consumers. Use `vst3_host::Result` explicitly.
        error::Error,
        host::{DiscoveryProgress, Vst3Host, Vst3HostBuilder},
        midi::{
            cc, MidiChannel, MidiEvent, NoteExpressionInfo, NoteExpressionType, NoteId,
            OutputEvent, PluginEvent, PluginEventData,
        },
        parameters::{AutomationCurve, AutomationPoint, Parameter, ParameterAutomation},
        playback::{play_with_backend, AudioHandle},
        plugin::{
            AutomationState, ContextMenuItem, ControllerArchitecture, DataExchangeBlock,
            EditorCapability, EditorProbePolicy, HostNotification, HostingMode,
            OutputEventConsumer, OutputMidiConsumer, ParameterEdit, ParameterEditKind, Plugin,
            PluginCapabilities, PluginInfo, PluginMetadata, ProcessMode, ProgramPitchName,
            ProgressKind, ProgressValue, SamplePrecision, StateContext, WindowHandle,
        },
        transport::{AutomationLane, MidiClip, Timeline},
        window::PluginWindow,
    };

    #[cfg(feature = "cpal-backend")]
    pub use crate::backends::CpalBackend;

    #[cfg(feature = "midi-input")]
    pub use crate::midi_input::{MidiInputConnection, MidiInputPort};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_host_creation() {
        let host = Vst3Host::new();
        assert!(host.is_ok());
    }

    #[test]
    fn new_scans_default_paths_like_default() {
        // new() and Vst3Host::default() must agree on scan_default_paths (both scan).
        let via_new = Vst3Host::new().unwrap();
        assert!(
            via_new.scan_default_paths,
            "Vst3Host::new() should scan standard system paths"
        );
        assert_eq!(
            via_new.scan_default_paths,
            Vst3Host::default().scan_default_paths
        );
    }

    #[test]
    fn test_host_builder() {
        let host = Vst3Host::builder()
            .sample_rate(48000.0)
            .block_size(1024)
            .build();
        assert!(host.is_ok());

        let host = host.unwrap();
        assert_eq!(host.config().sample_rate, 48000.0);
        assert_eq!(host.config().block_size, 1024);
    }
}
