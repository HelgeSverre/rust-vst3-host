//! Process isolation for VST3 plugin hosting
//!
//! This module provides functionality to run VST3 plugins in separate processes
//! for improved stability and crash protection.
//!
//! ## Protocol compatibility policy
//!
//! Releases up to `0.12.0` spoke an unversioned JSON line protocol (implicitly version 1)
//! without a startup handshake. Starting with [`PROCESS_ISOLATION_PROTOCOL_VERSION`] (`2`),
//! every freshly spawned helper must complete a mandatory [`HostCommand::Hello`] /
//! [`HostResponse::Hello`] handshake before any plugin command is accepted:
//!
//! - Host and helper must agree on the exact [`PROCESS_ISOLATION_PROTOCOL_VERSION`].
//! - The helper must advertise every bit in [`PROCESS_ISOLATION_REQUIRED_CAPABILITIES`].
//!   Additional optional capability bits advertised by a helper are accepted.
//! - A legacy (pre-v2) helper that does not recognize `Hello` replies with an ordinary
//!   `Error` (or exits); the host rejects it deterministically with
//!   [`IsolationError::ProtocolMismatch`] and terminates the child immediately.
//! - A legacy host that skips `Hello` receives a standard `HostResponse::Error` from the
//!   v2 helper and the helper exits immediately without loading any plugin.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Version of the JSON request/response protocol spoken by the isolation helper.
///
/// Releases through `0.12.0` used an unversioned wire protocol (implicitly version 1).
/// Version `2` requires a mandatory [`HostCommand::Hello`] / [`HostResponse::Hello`]
/// startup handshake and introduces typed [`HostResponse::TransientOverload`] and
/// [`HostResponse::UnsupportedCommand`] replies.
pub const PROCESS_ISOLATION_PROTOCOL_VERSION: u32 = 2;

/// Helper supports the mandatory startup `Hello` version/capability handshake.
pub const PROCESS_ISOLATION_CAP_HANDSHAKE: u32 = 1 << 0;

/// Helper emits typed `TransientOverload` and `UnsupportedCommand` replies separately from
/// generic `Error` and terminal helper failures.
pub const PROCESS_ISOLATION_CAP_TYPED_ERRORS: u32 = 1 << 1;

/// Helper supports bounded shared-memory realtime audio transport
/// (`AttachRealtimeTransport` / `DetachRealtimeTransport`).
pub const PROCESS_ISOLATION_CAP_REALTIME_IPC: u32 = 1 << 2;

/// Helper supports native plugin editor window management on this platform
/// (macOS AppKit, Windows Win32, or Linux X11/XCB).
pub const PROCESS_ISOLATION_CAP_NATIVE_GUI: u32 = 1 << 3;

/// Minimum capability mask this host requires from any helper speaking
/// [`PROCESS_ISOLATION_PROTOCOL_VERSION`].
pub const PROCESS_ISOLATION_REQUIRED_CAPABILITIES: u32 =
    PROCESS_ISOLATION_CAP_HANDSHAKE | PROCESS_ISOLATION_CAP_TYPED_ERRORS;

/// Capability mask advertised by the built-in helper runtime in this release.
pub const PROCESS_ISOLATION_CAPABILITIES: u32 = PROCESS_ISOLATION_REQUIRED_CAPABILITIES
    | if cfg!(all(feature = "process-isolation", any(unix, windows))) {
        PROCESS_ISOLATION_CAP_REALTIME_IPC
    } else {
        0
    }
    | if cfg!(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    )) {
        PROCESS_ISOLATION_CAP_NATIVE_GUI
    } else {
        0
    };

/// Default fixed private CLI argument used when a packaged host re-executes its own signed
/// binary as an isolated VST3 helper process.
pub const DEFAULT_SELF_HOSTED_HELPER_ARG: &str = "--vst3-host-helper";

/// Default byte cap when capturing helper `stderr` diagnostics with
/// [`HelperStderrMode::CaptureBounded`].
pub const DEFAULT_DIAGNOSTIC_STDERR_BYTES: usize = 8 * 1024;

/// Hard upper limit on captured helper `stderr` bytes so even an oversized configuration
/// cannot cause unbounded host memory growth.
const MAX_DIAGNOSTIC_STDERR_BYTES: usize = 256 * 1024;

/// Default capacity of [`DeferredCommandQueue`].
const DEFAULT_DEFERRED_COMMAND_CAPACITY: usize = 256;

/// Default time to wait for a helper response before treating the plugin as hung.
pub(crate) const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default deadline for the slow class of commands (plugin loading, state save/restore, and
/// program/unit data transfers).
///
/// Loading a plugin binary or serializing a large state blob legitimately takes far longer
/// than a process block, so those commands get their own (longer) deadline: the short
/// per-block deadline exists to catch a plugin hung inside `process()`, and applying it to a
/// cold-cache module load would SIGKILL a helper that is merely slow.
pub const DEFAULT_SLOW_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Monotonic identifier assigned to each spawned helper process instance (and incremented on
/// terminal helper faults and replacements).
///
/// Deferred operations captured against an earlier generation must never be replayed into a
/// newly recovered helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HelperGeneration(u64);

impl HelperGeneration {
    /// Create a generation token from a raw monotonic counter.
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Return the underlying monotonic generation number.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Allocate the next globally unique helper generation.
    pub(crate) fn allocate() -> Self {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for HelperGeneration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "gen#{}", self.0)
    }
}

/// How the host locates and launches the isolated plugin helper process.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HelperLaunchMode {
    /// Launch the standalone `vst3-host-helper` sidecar binary (default).
    ///
    /// Uses an explicit helper path if configured, otherwise `VST3_HOST_HELPER_PATH`,
    /// otherwise searches beside the current executable and standard Cargo target locations.
    #[default]
    Sidecar,
    /// Re-execute a packaged host binary (by default `std::env::current_exe()`) with fixed
    /// private arguments so signed/sandboxed apps avoid shipping or locating a separate
    /// sidecar binary.
    ///
    /// The host's `main()` must check [`maybe_run_helper_from_args`] (or
    /// [`maybe_run_helper_with_args`]) before starting any GUI or normal app services.
    SelfHosted {
        /// Executable to re-execute. `None` resolves `std::env::current_exe()` at spawn time.
        executable: Option<PathBuf>,
        /// Fixed private arguments passed to the child process (must be non-empty).
        args: Vec<OsString>,
    },
}

/// How helper process `stderr` diagnostic output is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HelperStderrMode {
    /// Inherit the host process's `stderr` directly (default).
    #[default]
    Inherit,
    /// Discard helper `stderr` output.
    Null,
    /// Pipe helper `stderr` into an in-memory rolling buffer capped at `max_bytes`
    /// (clamped to an internal ceiling).
    ///
    /// Captured bytes are available via [`PluginHostProcess::diagnostic_stderr`] and are
    /// never injected verbatim into protocol replies or error strings by default, avoiding
    /// accidental leakage of sensitive plugin diagnostics (user paths, license details, etc.).
    CaptureBounded {
        /// Maximum number of recent bytes retained in memory.
        max_bytes: usize,
    },
}

/// Configuration for spawning an isolated VST3 helper process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperProcessConfig {
    /// How the helper binary is chosen and invoked.
    pub launch_mode: HelperLaunchMode,
    /// Explicit sidecar binary path override (ignored in [`HelperLaunchMode::SelfHosted`]).
    pub helper_path: Option<PathBuf>,
    /// Per-command response deadline for ordinary and audio-processing commands.
    pub response_timeout: Duration,
    /// Deadline for slow commands (plugin load, state save/restore, program/unit data).
    pub slow_command_timeout: Duration,
    /// How helper `stderr` diagnostic output is handled.
    pub stderr_mode: HelperStderrMode,
}

impl Default for HelperProcessConfig {
    fn default() -> Self {
        Self {
            launch_mode: HelperLaunchMode::Sidecar,
            helper_path: None,
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
            slow_command_timeout: DEFAULT_SLOW_COMMAND_TIMEOUT,
            stderr_mode: HelperStderrMode::Inherit,
        }
    }
}

impl HelperProcessConfig {
    /// Configure a sidecar helper launch using an optional explicit path override.
    pub fn sidecar(helper_path: Option<PathBuf>, response_timeout: Duration) -> Self {
        Self {
            launch_mode: HelperLaunchMode::Sidecar,
            helper_path,
            response_timeout,
            slow_command_timeout: DEFAULT_SLOW_COMMAND_TIMEOUT.max(response_timeout),
            stderr_mode: HelperStderrMode::Inherit,
        }
    }

    /// Configure a self-hosted helper launch that re-executes `executable` (or
    /// `std::env::current_exe()` when `None`) with fixed private `args`.
    pub fn self_hosted<I, S>(
        executable: Option<PathBuf>,
        args: I,
        response_timeout: Duration,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            launch_mode: HelperLaunchMode::SelfHosted {
                executable,
                args: args.into_iter().map(Into::into).collect(),
            },
            helper_path: None,
            response_timeout,
            slow_command_timeout: DEFAULT_SLOW_COMMAND_TIMEOUT.max(response_timeout),
            stderr_mode: HelperStderrMode::Inherit,
        }
    }

    /// Set the deadline for slow commands (load/state/program/unit data).
    pub fn with_slow_command_timeout(mut self, timeout: Duration) -> Self {
        self.slow_command_timeout = timeout;
        self
    }

    /// Configure how helper `stderr` diagnostics are handled.
    pub fn with_stderr_mode(mut self, mode: HelperStderrMode) -> Self {
        self.stderr_mode = mode;
        self
    }
}

/// Maximum bytes accepted for a single line on the protocol stream. Longer lines are
/// discarded rather than buffered, so a helper (or a plugin sharing its stdout) that never
/// terminates a line cannot grow the host's memory without bound.
const MAX_STATE_BASE64_BYTES: usize = crate::plugin::MAX_STATE_SNAPSHOT_BYTES.div_ceil(3) * 4;
const MAX_RESPONSE_LINE_BYTES: usize = MAX_STATE_BASE64_BYTES + 1024 * 1024;

/// Maximum unread lines buffered from the helper. Beyond this the reader drops new lines
/// (counting them) instead of queueing them forever.
const MAX_QUEUED_RESPONSES: usize = 64;

/// Upper bound on an audio channel count taken from the wire.
const MAX_WIRE_CHANNELS: usize = 256;

/// Upper bound on frames-per-channel taken from the wire.
const MAX_WIRE_FRAMES: usize = 1 << 20;

/// Upper bound on a bus count taken from the wire.
const MAX_WIRE_BUSES: i32 = 256;

/// The in-process host has two independently bounded feedback sources: processor output
/// parameters and controller/editor changes. One response drains both, so its wire cap is the
/// sum of their 4096-entry limits.
const MAX_WIRE_PARAMETER_CHANGES: usize = 8192;
const MAX_WIRE_PARAMETER_BATCH: usize = crate::parameters::MAX_PARAMETER_BATCH_SIZE;

/// Whether a command belongs to the slow class — module load and state I/O — which gets
/// [`DEFAULT_SLOW_COMMAND_TIMEOUT`] instead of the per-block response deadline.
pub(crate) fn is_slow_command(command: &HostCommand) -> bool {
    matches!(
        command,
        HostCommand::LoadPlugin { .. }
            | HostCommand::SaveState
            | HostCommand::LoadState { .. }
            | HostCommand::GetProgramData { .. }
            | HostCommand::SetProgramData { .. }
            | HostCommand::GetUnitData { .. }
            | HostCommand::SetUnitData { .. }
    )
}

/// Lossless wire encoding for audio sample buffers.
///
/// JSON cannot represent a non-finite number: `serde_json` writes NaN and ±∞ as `null`, and
/// `null` will not deserialize back into an `f32`. A single non-finite sample from a plugin
/// would therefore break every block on the boundary. Samples cross as base64 of their
/// little-endian IEEE-754 bit patterns instead, which is exact for every `f32` — and about
/// three times smaller than the decimal number array it replaces.
pub(crate) mod audio_codec {
    use super::{Deserialize, Deserializer, Serializer, MAX_WIRE_CHANNELS, MAX_WIRE_FRAMES};

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    /// Encode one channel's samples as base64 of their little-endian bit patterns.
    pub(super) fn encode_channel(samples: &[f32]) -> String {
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for s in samples {
            bytes.extend_from_slice(&s.to_bits().to_le_bytes());
        }
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            let n = (u32::from(chunk[0]) << 16) | (u32::from(b1) << 8) | u32::from(b2);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                ALPHABET[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                ALPHABET[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    fn sextet(c: u8) -> Option<u32> {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        Some(u32::from(v))
    }

    /// Decode one channel, rejecting anything that isn't well-formed base64 of whole samples.
    pub(super) fn decode_channel(encoded: &str) -> Option<Vec<f32>> {
        let bytes = encoded.as_bytes();
        if bytes.len() % 4 != 0 {
            return None;
        }
        let mut raw = Vec::with_capacity(bytes.len() / 4 * 3);
        for chunk in bytes.chunks(4) {
            let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
            if pad > 2 {
                return None;
            }
            let mut n = 0u32;
            for (i, &c) in chunk.iter().enumerate() {
                if c == b'=' {
                    if i < 4 - pad {
                        return None; // padding is only legal at the end of the group
                    }
                    continue;
                }
                n |= sextet(c)? << (18 - 6 * i);
            }
            raw.push((n >> 16) as u8);
            if pad < 2 {
                raw.push((n >> 8) as u8);
            }
            if pad < 1 {
                raw.push(n as u8);
            }
        }
        if raw.len() % 4 != 0 {
            return None;
        }
        Some(
            raw.chunks_exact(4)
                .map(|b| f32::from_bits(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
                .collect(),
        )
    }

    pub(crate) fn serialize<S: Serializer>(
        channels: &[Vec<f32>],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(channels.iter().map(|c| encode_channel(c)))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Vec<f32>>, D::Error> {
        let encoded = Vec::<String>::deserialize(deserializer)?;
        if encoded.len() > MAX_WIRE_CHANNELS {
            log::warn!(
                "isolation: clamping {} wire channels to {MAX_WIRE_CHANNELS}",
                encoded.len()
            );
        }
        encoded
            .iter()
            .take(MAX_WIRE_CHANNELS)
            .map(|c| {
                let mut samples = decode_channel(c).ok_or_else(|| {
                    serde::de::Error::custom("malformed base64 audio channel payload")
                })?;
                if samples.len() > MAX_WIRE_FRAMES {
                    log::warn!(
                        "isolation: clamping {} wire frames to {MAX_WIRE_FRAMES}",
                        samples.len()
                    );
                    samples.truncate(MAX_WIRE_FRAMES);
                }
                Ok(samples)
            })
            .collect()
    }
}

/// Compact, bounded wire encoding for opaque plugin state.
///
/// `Vec<u8>`'s default JSON representation is a decimal integer array and can expand a valid
/// 64 MiB state by roughly four times. Base64 keeps the expansion to 4/3. The deserializer also
/// accepts the old array representation so a new host/helper can finish an in-flight exchange
/// with a peer from an earlier release.
pub(crate) mod state_codec {
    use super::{Deserialize, Deserializer, Serializer, MAX_STATE_BASE64_BYTES};

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const MAX_STATE_BYTES: usize = crate::plugin::MAX_STATE_SNAPSHOT_BYTES;

    pub(crate) fn serialize<S: Serializer>(state: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if state.len() > MAX_STATE_BYTES {
            return Err(serde::ser::Error::custom("plugin state exceeds wire limit"));
        }
        let mut out = String::with_capacity(state.len().div_ceil(3) * 4);
        for chunk in state.chunks(3) {
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            let n = (u32::from(chunk[0]) << 16) | (u32::from(b1) << 8) | u32::from(b2);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                ALPHABET[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                ALPHABET[n as usize & 63] as char
            } else {
                '='
            });
        }
        serializer.serialize_str(&out)
    }

    fn sextet(byte: u8) -> Option<u32> {
        Some(u32::from(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    }

    fn decode(encoded: &str) -> Option<Vec<u8>> {
        let bytes = encoded.as_bytes();
        if bytes.len() > MAX_STATE_BASE64_BYTES || bytes.len() % 4 != 0 {
            return None;
        }
        let mut raw = Vec::with_capacity(bytes.len() / 4 * 3);
        let chunk_count = bytes.len() / 4;
        for (chunk_index, chunk) in bytes.chunks(4).enumerate() {
            let pad = chunk.iter().rev().take_while(|&&byte| byte == b'=').count();
            if pad > 2 || (pad != 0 && chunk_index + 1 != chunk_count) {
                return None;
            }
            let mut n = 0u32;
            for (index, &byte) in chunk.iter().enumerate() {
                if byte == b'=' {
                    if index < 4 - pad {
                        return None;
                    }
                } else {
                    n |= sextet(byte)? << (18 - 6 * index);
                }
            }
            raw.push((n >> 16) as u8);
            if pad < 2 {
                raw.push((n >> 8) as u8);
            }
            if pad == 0 {
                raw.push(n as u8);
            }
        }
        (raw.len() <= MAX_STATE_BYTES).then_some(raw)
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StateWire {
        Base64(String),
        Legacy(Vec<u8>),
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        match StateWire::deserialize(deserializer)? {
            StateWire::Base64(encoded) => decode(&encoded)
                .ok_or_else(|| serde::de::Error::custom("malformed or oversized plugin state")),
            StateWire::Legacy(state) if state.len() <= MAX_STATE_BYTES => Ok(state),
            StateWire::Legacy(_) => {
                Err(serde::de::Error::custom("plugin state exceeds wire limit"))
            }
        }
    }
}

/// Wire encoding for `f64`s that may legitimately be non-finite.
///
/// Same problem as the audio payload: `serde_json` turns NaN/±∞ into `null`, which then fails
/// to deserialize. Finite values stay plain JSON numbers; non-finite ones cross as their
/// standard textual spelling, which `f64::from_str` parses back exactly.
mod lossless_f64 {
    use super::{Deserializer, Serializer};
    use std::fmt;

    pub(super) fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if value.is_finite() {
            serializer.serialize_f64(*value)
        } else if value.is_nan() {
            serializer.serialize_str("NaN")
        } else if *value > 0.0 {
            serializer.serialize_str("inf")
        } else {
            serializer.serialize_str("-inf")
        }
    }

    struct AnyF64;

    impl serde::de::Visitor<'_> for AnyF64 {
        type Value = f64;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a number or a non-finite float spelled as a string")
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<f64, E> {
            Ok(v)
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<f64, E> {
            Ok(v as f64)
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<f64, E> {
            Ok(v as f64)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<f64, E> {
            v.parse::<f64>()
                .map_err(|_| E::custom(format!("not a float: {v}")))
        }

        // `null` is what an older peer would have written for a non-finite value; treat it as
        // NaN rather than failing the whole exchange.
        fn visit_unit<E: serde::de::Error>(self) -> Result<f64, E> {
            Ok(f64::NAN)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        deserializer.deserialize_any(AnyF64)
    }
}

/// Compact, lossless, bounded encoding for processor/controller parameter feedback.
///
/// Values travel as IEEE-754 bits so a misbehaving plugin returning NaN or infinity cannot make
/// serde_json turn the whole helper response into an undecodable `null`.
mod parameter_changes_codec {
    use super::{Deserializer, Serializer, MAX_WIRE_PARAMETER_CHANGES};
    use serde::de::{SeqAccess, Visitor};
    use serde::ser::SerializeSeq;
    use std::fmt;

    pub(super) fn serialize<S: Serializer>(
        changes: &[(u32, f64)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if changes.len() > MAX_WIRE_PARAMETER_CHANGES {
            return Err(serde::ser::Error::custom(
                "parameter feedback exceeds wire limit",
            ));
        }
        let mut sequence = serializer.serialize_seq(Some(changes.len()))?;
        for &(id, value) in changes {
            sequence.serialize_element(&(id, value.to_bits()))?;
        }
        sequence.end()
    }

    struct ParameterChangesVisitor;

    impl<'de> Visitor<'de> for ParameterChangesVisitor {
        type Value = Vec<(u32, f64)>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_WIRE_PARAMETER_CHANGES} parameter-id/value-bit pairs"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let capacity = sequence
                .size_hint()
                .unwrap_or(0)
                .min(MAX_WIRE_PARAMETER_CHANGES);
            let mut changes = Vec::with_capacity(capacity);
            while let Some((id, bits)) = sequence.next_element::<(u32, u64)>()? {
                if changes.len() >= MAX_WIRE_PARAMETER_CHANGES {
                    return Err(serde::de::Error::custom(
                        "parameter feedback exceeds wire limit",
                    ));
                }
                changes.push((id, f64::from_bits(bits)));
            }
            Ok(changes)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<(u32, f64)>, D::Error> {
        deserializer.deserialize_seq(ParameterChangesVisitor)
    }
}

/// Compact, lossless, bounded encoding for host-to-helper parameter batches (#55).
mod parameter_batch_codec {
    use super::{Deserializer, Serializer, MAX_WIRE_PARAMETER_BATCH};
    use crate::parameters::ParameterChange;
    use serde::de::{SeqAccess, Visitor};
    use serde::ser::SerializeSeq;
    use std::fmt;

    pub(super) fn serialize<S: Serializer>(
        changes: &[ParameterChange],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if changes.len() > MAX_WIRE_PARAMETER_BATCH {
            return Err(serde::ser::Error::custom(
                "parameter batch exceeds wire limit",
            ));
        }
        let mut sequence = serializer.serialize_seq(Some(changes.len()))?;
        for change in changes {
            sequence.serialize_element(&(
                change.id,
                change.value.to_bits(),
                change.sample_offset,
            ))?;
        }
        sequence.end()
    }

    struct ParameterBatchVisitor;

    impl<'de> Visitor<'de> for ParameterBatchVisitor {
        type Value = Vec<ParameterChange>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_WIRE_PARAMETER_BATCH} (id, value_bits, sample_offset) tuples"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let capacity = sequence
                .size_hint()
                .unwrap_or(0)
                .min(MAX_WIRE_PARAMETER_BATCH);
            let mut changes = Vec::with_capacity(capacity);
            while let Some((id, bits, sample_offset)) =
                sequence.next_element::<(u32, u64, i32)>()?
            {
                if changes.len() >= MAX_WIRE_PARAMETER_BATCH {
                    return Err(serde::de::Error::custom(
                        "parameter batch exceeds wire limit",
                    ));
                }
                changes.push(ParameterChange {
                    id,
                    value: f64::from_bits(bits),
                    sample_offset,
                });
            }
            Ok(changes)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ParameterChange>, D::Error> {
        deserializer.deserialize_seq(ParameterBatchVisitor)
    }
}

/// Clamp a wire-provided channel count into `0..=MAX_WIRE_CHANNELS`.
fn clamped_channel_count<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    let raw = i32::deserialize(deserializer)?;
    Ok(raw.clamp(0, MAX_WIRE_CHANNELS as i32))
}

/// Clamp a wire-provided bus count into `0..=MAX_WIRE_BUSES`.
fn clamped_bus_count<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    let raw = i32::deserialize(deserializer)?;
    Ok(raw.clamp(0, MAX_WIRE_BUSES))
}

/// Commands that can be sent to the isolated plugin process.
///
/// This enum is the single source of truth for the isolation IPC protocol — the
/// helper binary imports it from here rather than redefining it, so the two halves
/// can never drift apart. Marked `#[non_exhaustive]` so new protocol commands can be
/// added without breaking downstream match arms.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum HostCommand {
    /// Negotiate the helper protocol version and capabilities before any plugin command.
    ///
    /// This must be the first command sent to a freshly spawned helper. A helper rejects
    /// legacy hosts that skip it with an ordinary [`HostResponse::Error`] (which older hosts
    /// can decode) and exits without executing any plugin command.
    Hello {
        /// Host protocol version ([`PROCESS_ISOLATION_PROTOCOL_VERSION`]).
        protocol_version: u32,
        /// Capability bits required by the host ([`PROCESS_ISOLATION_REQUIRED_CAPABILITIES`]).
        required_capabilities: u32,
    },
    /// Query cached MIDI controller assignments.
    MidiControllerAssignments {
        /// Input or output mapping direction.
        direction: crate::audio::BusDirection,
    },
    /// Queue a normalized value for all parameters mapped to a controller.
    SendMidiControllerAt {
        /// Zero-based event bus index.
        bus: i32,
        /// MIDI channel.
        channel: crate::midi::MidiChannel,
        /// MIDI controller address.
        controller: crate::midi::MidiController,
        /// Normalized value in 0..=1.
        value: f64,
        /// Offset within the next audio block.
        sample_offset: i32,
    },
    /// Deliver a live controller notification for MIDI learn.
    NotifyLiveMidiController {
        /// Zero-based event bus index.
        bus: i32,
        /// MIDI channel.
        channel: crate::midi::MidiChannel,
        /// MIDI controller address.
        controller: crate::midi::MidiController,
    },
    /// Queue a live MIDI event and deferred learning.
    SendLiveMidiEvent {
        /// Live input event.
        event: crate::midi::MidiEvent,
    },
    /// Query keyswitch metadata.
    Keyswitches {
        /// Zero-based event bus index.
        bus: i32,
        /// MIDI channel.
        channel: crate::midi::MidiChannel,
    },

    /// Seek the project transport.
    SetTransportPosition {
        /// Position for the next block.
        position: crate::plugin::TransportPosition,
    },
    /// Query the next block's project position.
    TransportPosition,
    /// Set the full host-owned `ProcessContext` transport state for the next block.
    SetTransportState {
        /// Complete transport state.
        state: crate::transport::TransportState,
    },
    /// Query the full host-owned transport state for the next block.
    TransportState,
    /// Query the monotonic `continousTimeSamples` counter.
    ContinuousTimeSamples,
    /// Toggle `kRecording` in the host `ProcessContext`.
    SetRecording {
        /// Whether the transport is recording.
        recording: bool,
    },
    /// Configure `kCycleActive` and optional cycle/loop bounds in quarter notes.
    SetCycle {
        /// Whether cycle/loop playback is active.
        active: bool,
        /// Optional loop range in quarter notes.
        cycle: Option<crate::transport::TransportCycle>,
    },
    /// Set or clear host-supplied `barPositionMusic` in quarter notes.
    SetBarPosition {
        /// Bar start position in quarter notes, or `None` to clear.
        bar_position_music: Option<f64>,
    },
    /// Load a plugin from the specified path, configured for the given audio settings.
    LoadPlugin {
        /// Path to the `.vst3` bundle.
        path: String,
        /// Sample rate to configure the plugin for.
        #[serde(with = "lossless_f64")]
        sample_rate: f64,
        /// Block size to configure the plugin for.
        block_size: u32,
        /// Transport tempo (BPM) to advertise in the plugin's host `ProcessContext`.
        #[serde(with = "lossless_f64")]
        tempo: f64,
        /// Time signature numerator to advertise in the host `ProcessContext`.
        time_sig_numerator: i32,
        /// Time signature denominator to advertise in the host `ProcessContext`.
        time_sig_denominator: i32,
        /// Specific current or moduleinfo-retired audio class id to instantiate.
        #[serde(default)]
        class_id: Option<String>,
    },
    /// Unload the current plugin
    UnloadPlugin,
    /// Create plugin GUI
    CreateGui,
    /// Close plugin GUI
    CloseGui,
    /// Ask the open isolated editor window to resize to `(width, height)`.
    ResizeGui {
        /// Desired client width in pixels.
        width: i32,
        /// Desired client height in pixels.
        height: i32,
    },
    /// Bring the open isolated editor window to the foreground and focus it.
    FocusGui,
    /// Query the helper's editor window state (open, user-closed, size, resizability).
    QueryGuiState,
    /// Trigger an immediate helper GUI/run-loop service pass and return the updated GUI state.
    ServiceGui,
    /// Attach the helper's dedicated realtime audio worker to a host-created bounded
    /// shared-memory audio mapping bound to `generation`.
    #[cfg(feature = "process-isolation")]
    AttachRealtimeTransport {
        /// Platform shared-memory mapping descriptor.
        descriptor: crate::realtime_ipc::RealtimeTransportDescriptor,
        /// Fixed-shape capacity configuration validated by both peers.
        config: crate::realtime_ipc::RealtimeTransportConfig,
        /// Monotonic helper generation bound to this transport.
        generation: u64,
    },
    /// Detach and stop the helper's shared-memory realtime audio worker cleanly.
    #[cfg(feature = "process-isolation")]
    DetachRealtimeTransport,
    /// Start the plugin's audio processing.
    StartProcessing,
    /// Stop the plugin's audio processing.
    StopProcessing,
    /// Reset DSP processing (`setProcessing(0)` then `setProcessing(1)`) without `setActive`.
    ResetProcessing,
    /// Re-run the plugin's `setupProcessing` at a new sample rate / block size.
    Reconfigure {
        /// New sample rate in Hz.
        #[serde(with = "lossless_f64")]
        sample_rate: f64,
        /// New block size in frames.
        block_size: u32,
    },
    /// Switch the plugin between real-time and offline (`kOffline`) processing.
    SetProcessMode {
        /// Desired process mode.
        mode: crate::plugin::ProcessMode,
    },
    /// Set a parameter (normalized 0.0..=1.0).
    SetParameter {
        /// Parameter id.
        id: u32,
        /// Normalized value.
        #[serde(with = "lossless_f64")]
        value: f64,
    },
    /// Schedule a parameter change at a sample offset within the next process block.
    SetParameterAt {
        /// Parameter id.
        id: u32,
        /// Normalized value.
        #[serde(with = "lossless_f64")]
        value: f64,
        /// Sample offset within the next processed block.
        offset: i32,
    },
    /// Queue a bounded, validated batch of sample-accurate parameter changes in one IPC roundtrip.
    SetParameterBatch {
        /// Ordered parameter changes for the next block.
        #[serde(with = "parameter_batch_codec")]
        changes: Vec<crate::parameters::ParameterChange>,
    },
    /// Set the transport tempo (BPM) advertised in the plugin's host `ProcessContext`, taking
    /// effect on the next processed block.
    SetTempo {
        /// Transport tempo in beats per minute (validated `> 0` on the host side).
        #[serde(with = "lossless_f64")]
        bpm: f64,
    },
    /// Set the transport time signature advertised in the plugin's host `ProcessContext`,
    /// taking effect on the next processed block.
    SetTimeSignature {
        /// Time signature numerator (validated `> 0` on the host side).
        numerator: i32,
        /// Time signature denominator (validated `1|2|4|8|16` on the host side).
        denominator: i32,
    },
    /// Toggle the transport playing state (`kPlaying`) in the plugin's host `ProcessContext`,
    /// taking effect on the next processed block.
    SetPlaying {
        /// Whether the transport is playing.
        playing: bool,
    },
    /// Read a parameter's current normalized value.
    GetParameter {
        /// Parameter id.
        id: u32,
    },
    /// Read all parameters.
    GetAllParameters,
    /// Ask the plugin to format a normalized value as a display string.
    FormatParameter {
        /// Parameter id.
        id: u32,
        /// Normalized value to format.
        #[serde(with = "lossless_f64")]
        normalized: f64,
    },
    /// Send a MIDI event to the plugin.
    SendMidi {
        /// The event to deliver.
        event: crate::midi::MidiEvent,
    },
    /// Schedule a MIDI event at a sample offset within the next process block.
    SendMidiAt {
        /// The event to deliver.
        event: crate::midi::MidiEvent,
        /// Sample offset within the next processed block.
        sample_offset: i32,
    },
    /// Schedule a key-based VST3 note-on with an explicit tuning offset in cents.
    SendMidiNoteTunedAt {
        /// MIDI channel, 0-based index (`MidiChannel::as_index`).
        channel: u8,
        /// Note number (0-127).
        note: u8,
        /// Velocity (0-127).
        velocity: u8,
        /// Per-note tuning offset in cents.
        tuning_cents: f32,
        /// Sample offset within the next processed block.
        sample_offset: i32,
    },
    /// Send a fully owned VST3 event, including pointer-backed SysEx/text payloads.
    SendPluginEvent {
        /// The event to deliver.
        event: crate::midi::PluginEvent,
    },
    /// Release all notes currently tracked by the plugin.
    MidiPanic,
    /// Process one block of audio. `inputs` is per-channel; `frames` is the block length.
    Process {
        /// Per-channel input samples (`[channel][frame]`), carried as base64 bit patterns.
        #[serde(with = "audio_codec")]
        inputs: Vec<Vec<f32>>,
        /// Number of frames in this block.
        frames: u32,
    },
    /// Process one block while preserving every VST3 audio bus.
    ProcessBuses {
        /// Input buses in bus-index order, including inactive buses.
        inputs: Vec<crate::audio::AudioBusBuffer>,
        /// Output bus shapes and activation flags.
        outputs: Vec<crate::audio::AudioBusConfig>,
        /// Number of frames in this block.
        frames: u32,
    },
    /// Query per-bus channel counts and activation state.
    AudioBusLayout,
    /// Serialize the plugin's current state to an opaque byte blob.
    SaveState,
    /// Restore the plugin's state from a blob previously returned by `SaveState`.
    LoadState {
        /// The opaque state bytes.
        #[serde(with = "state_codec")]
        data: Vec<u8>,
        /// Where the bytes came from, so the helper's `setState` stream carries the same
        /// `IStreamAttributes` an in-process restore would.
        ///
        /// Absent on the wire means [`crate::plugin::StateContext::Project`], which is what
        /// every release before this field sent — so a new helper reads an old host's
        /// `LoadState`, and an old helper simply ignores a field it does not know.
        #[serde(default)]
        context: crate::plugin::StateContext,
    },
    /// Start a note (MPE). The helper's plugin allocates the per-voice note id and returns
    /// it in [`HostResponse::NoteStarted`] (in isolation the helper owns the real plugin).
    NoteOn {
        /// MIDI channel, 0-based index (`MidiChannel::as_index`).
        channel: u8,
        /// Note number (0-127).
        note: u8,
        /// Velocity (0-127).
        velocity: u8,
        /// Sample offset within the next processed block.
        sample_offset: i32,
        /// Optional VST3 `NoteOnEvent::tuning` offset in cents (defaults to `0.0` for legacy peers).
        #[serde(default)]
        tuning_cents: f32,
    },
    /// Release a note previously started with [`HostCommand::NoteOn`].
    NoteOff {
        /// Raw note id returned by `NoteOn`.
        note_id: i32,
        /// Sample offset within the next processed block.
        sample_offset: i32,
    },
    /// Send a per-note expression value (normalized 0..1) for a voice. The expression
    /// dimension crosses the boundary as the serializable `NoteExpressionType` enum.
    SendNoteExpression {
        /// Raw note id returned by `NoteOn`.
        note_id: i32,
        /// Which note-expression dimension to set.
        kind: crate::midi::NoteExpressionType,
        /// Normalized expression value (0..1).
        #[serde(with = "lossless_f64")]
        value: f64,
        /// Sample offset within the next processed block.
        sample_offset: i32,
    },
    /// Enumerate the per-note expressions the plugin advertises (`INoteExpressionController`).
    NoteExpressions {
        /// Event bus index.
        bus: i32,
        /// Channel index.
        channel: i16,
    },
    /// Select a program in a unit's program list (`IUnitInfo`).
    SelectProgram {
        /// Unit id (the root unit is `0`).
        unit_id: i32,
        /// 0-based index into the unit's program list.
        program_index: i32,
    },
    /// Activate or deactivate a single bus (`IComponent::activateBus`).
    SetBusActive {
        /// Whether the bus carries audio or events.
        media_type: crate::audio::MediaType,
        /// Whether the bus is an input or an output.
        direction: crate::audio::BusDirection,
        /// 0-based bus index within its `(media_type, direction)` group.
        bus_index: i32,
        /// `true` to activate, `false` to deactivate.
        active: bool,
    },
    /// Query each audio bus's current speaker arrangement (`IAudioProcessor::getBusArrangement`).
    BusArrangements,
    /// Request specific speaker arrangements for the audio buses (re-runs `setupProcessing`).
    SetBusArrangements {
        /// Desired arrangement per input bus, in bus-index order.
        inputs: Vec<crate::audio::SpeakerArrangement>,
        /// Desired arrangement per output bus, in bus-index order.
        outputs: Vec<crate::audio::SpeakerArrangement>,
    },
    /// Enumerate the plugin's units and their program lists (`IUnitInfo`).
    GetUnits,
    /// Query the currently selected unit.
    GetSelectedUnit,
    /// Select a unit.
    SelectUnit {
        /// Unit id.
        unit_id: i32,
    },
    /// Query pitch names for a program.
    ProgramPitchNames {
        /// Program-list id.
        program_list_id: i32,
        /// Program index.
        program_index: i32,
    },
    /// Read opaque data for a program.
    GetProgramData {
        /// Program-list id.
        program_list_id: i32,
        /// Program index.
        program_index: i32,
    },
    /// Restore opaque data for a program.
    SetProgramData {
        /// Program-list id.
        program_list_id: i32,
        /// Program index.
        program_index: i32,
        /// Opaque plugin data.
        #[serde(with = "state_codec")]
        data: Vec<u8>,
    },
    /// Read opaque data for a unit.
    GetUnitData {
        /// Unit id.
        unit_id: i32,
    },
    /// Restore opaque data for a unit.
    SetUnitData {
        /// Unit id.
        unit_id: i32,
        /// Opaque plugin data.
        #[serde(with = "state_codec")]
        data: Vec<u8>,
    },
    /// Begin a host-edit session.
    BeginHostEdit {
        /// Parameter id.
        parameter_id: u32,
    },
    /// End a host-edit session.
    EndHostEdit {
        /// Parameter id.
        parameter_id: u32,
    },
    /// Forward live MIDI controller input to `IMidiLearn`.
    SendMidiLearn {
        /// Event bus.
        bus: i32,
        /// MIDI channel.
        channel: i16,
        /// MIDI controller number.
        controller: u16,
    },
    /// Report the current automation state.
    SetAutomationState {
        /// Automation state.
        state: crate::plugin::AutomationState,
    },
    /// Map a parameter id from a plugin class this controller replaces (`IRemapParamID`).
    RemapParameterId {
        /// Canonical separator-free 32-hex-character VST3 class id.
        old_plugin_uid: String,
        /// Parameter id used by the replaced plugin class.
        old_param_id: u32,
    },
    /// Query the plugin's reported processing latency in samples
    /// (`IAudioProcessor::getLatencySamples`).
    LatencySamples,
    /// Query the plugin's reported tail length in samples (`IAudioProcessor::getTailSamples`).
    TailSamples,
    /// Resolve a MIDI controller to the parameter it's mapped to (`IMidiMapping`).
    MidiCcToParameter {
        /// Event input bus index.
        bus: i32,
        /// 0-based MIDI channel.
        channel: i16,
        /// MIDI controller number (0-127, or a VST3 special such as aftertouch/pitch-bend).
        cc: u16,
    },
    /// Drain the ordered parameter-edit gesture log (begin/change/end) the helper's plugin has
    /// accumulated from its editor since the last poll.
    TakeParameterEdits,
    /// Drain processor- and controller-originated parameter value feedback.
    TakeParameterChanges,
    /// Drain ordered `IComponentHandler2` requests from the helper.
    TakeHostNotifications,
    /// Dispatch and drain owned VST3 data-exchange blocks from the helper.
    TakeDataExchangeBlocks,
    /// Execute an item from a pending plugin-provided context menu.
    ExecuteContextMenuItem {
        /// Host-assigned popup id.
        menu_id: u64,
        /// Host-assigned item id within the popup.
        item_id: u32,
    },
    /// Dismiss a pending plugin-provided context menu.
    DismissContextMenu {
        /// Host-assigned popup id.
        menu_id: u64,
    },
    /// Drain accumulated `restartComponent` flags without applying lifecycle changes.
    TakeRestartFlags,
    /// Drain restart flags and apply required lifecycle changes in the helper.
    ServiceHostRequests,
    /// Shutdown the helper process
    Shutdown,
}

/// Responses from the isolated plugin process.
///
/// Marked `#[non_exhaustive]` so new protocol responses can be added without breaking
/// downstream match arms.
#[derive(Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub enum HostResponse {
    /// Successful reply to [`HostCommand::Hello`].
    Hello {
        /// Protocol version spoken by the helper.
        protocol_version: u32,
        /// Capability bitmask advertised by the helper.
        capabilities: u32,
    },
    /// Typed transient overload or backpressure error.
    ///
    /// Distinct from terminal helper failures ([`Self::Crashed`], timeout, disconnect): the
    /// helper process is still alive and healthy, and callers may retry or defer without
    /// replacing the helper.
    TransientOverload {
        /// Human-readable reason for the transient rejection.
        message: String,
        /// Optional advisory retry delay in milliseconds.
        #[serde(default)]
        retry_after_ms: Option<u32>,
    },
    /// Explicit refusal for a command that this helper does not recognize or support on the
    /// current platform/configuration.
    UnsupportedCommand {
        /// Name of the unsupported command variant.
        command: String,
        /// Human-readable explanation.
        message: String,
    },
    /// Reply to MidiControllerAssignments.
    MidiControllerAssignments {
        /// Returned assignments.
        assignments: Vec<crate::midi::MidiControllerAssignment>,
    },
    /// Reply to NotifyLiveMidiController.
    NotifyLiveMidiController {
        /// Whether the plugin accepted the learn notification.
        accepted: bool,
    },
    /// Reply to Keyswitches.
    Keyswitches {
        /// Returned keyswitches.
        keyswitches: Vec<crate::midi::KeyswitchInfo>,
    },

    /// Current transport position.
    TransportPosition {
        /// Position for the next block.
        position: crate::plugin::TransportPosition,
    },
    /// Current full host-owned transport state.
    TransportState {
        /// Transport state for the next block.
        state: crate::transport::TransportState,
    },
    /// Monotonic `continousTimeSamples` counter.
    ContinuousTimeSamples {
        /// Sample count.
        samples: i64,
    },
    /// A bounded MIDI event or note-release tracking queue in the helper was full; rejected
    /// cleanly without partial mutation (maps back to [`crate::Error::MidiQueueFull`]).
    MidiQueueFull,
    /// Operation succeeded with message
    Success {
        /// Human-readable success detail.
        message: String,
    },
    /// Operation failed with error
    Error {
        /// Error detail.
        message: String,
    },
    /// Plugin crashed
    Crashed {
        /// Crash detail.
        message: String,
    },
    /// Per-channel audio output data (`[channel][frame]`), plus any MIDI the plugin
    /// emitted during the block (arpeggiators, MPE, etc.).
    AudioOutput {
        /// Output samples per channel, carried as base64 bit patterns.
        #[serde(with = "audio_codec")]
        outputs: Vec<Vec<f32>>,
        /// Owned VST3 events the plugin emitted this block, in order.
        output_events: Vec<crate::midi::PluginEvent>,
    },
    /// Bus-preserving audio output from a `ProcessBuses` request.
    BusAudioOutput {
        /// Output buses in VST3 bus-index order.
        outputs: Vec<crate::audio::AudioBusBuffer>,
        /// Owned VST3 events emitted during the block.
        output_events: Vec<crate::midi::PluginEvent>,
    },
    /// Current audio-bus layout and activation state.
    AudioBusLayout {
        /// Complete input/output layout.
        layout: crate::audio::AudioBusLayout,
    },
    /// A single parameter value (normalized).
    ParameterValue {
        /// Normalized value.
        #[serde(with = "lossless_f64")]
        value: f64,
    },
    /// A formatted parameter display string.
    ParameterString {
        /// The plugin-rendered display string.
        value: String,
    },
    /// A list of parameters.
    Parameters {
        /// All parameters reported by the plugin.
        params: Vec<crate::parameters::Parameter>,
    },
    /// Opaque plugin state bytes (reply to `SaveState`).
    State {
        /// The serialized state.
        #[serde(with = "state_codec")]
        data: Vec<u8>,
    },
    /// The isolated editor window was created (reply to `CreateGui`); carries the
    /// plugin-reported editor size so the host can report it without a second round-trip.
    GuiCreated {
        /// Editor width in pixels.
        width: i32,
        /// Editor height in pixels.
        height: i32,
    },
    /// The isolated editor accepted a resize request (reply to `ResizeGui`).
    GuiResized {
        /// Resulting client width in pixels after plugin constraint adjustment.
        width: i32,
        /// Resulting client height in pixels after plugin constraint adjustment.
        height: i32,
    },
    /// Current state of the helper-owned editor window (reply to `QueryGuiState` / `ServiceGui`).
    GuiState {
        /// Whether the editor window is currently open in the helper.
        is_open: bool,
        /// Whether the user closed the editor window via the OS title-bar close affordance
        /// (`WM_CLOSE` on Windows, `WM_DELETE_WINDOW` on Linux/X11, close button on macOS).
        closed_by_user: bool,
        /// Current editor client width in pixels (`0` when closed).
        width: i32,
        /// Current editor client height in pixels (`0` when closed).
        height: i32,
        /// Whether the attached editor supports host-driven resizing.
        can_resize: bool,
    },
    /// Helper attached its realtime audio worker to the host-created shared-memory mapping.
    #[cfg(feature = "process-isolation")]
    RealtimeTransportAttached {
        /// Generation bound to the attached transport.
        generation: u64,
    },
    /// Plugin information
    PluginInfo {
        /// Vendor / manufacturer.
        vendor: String,
        /// Plugin name.
        name: String,
        /// Version string (may be empty if the plugin doesn't report one).
        version: String,
        /// Plugin sub-categories (e.g. "Fx", "Instrument|Synth"); may be empty.
        category: String,
        /// Unique plugin class id (hex).
        uid: String,
        /// Whether the plugin has an editor.
        has_gui: bool,
        /// Audio input bus count (clamped to a sane maximum on receipt).
        #[serde(deserialize_with = "clamped_bus_count")]
        audio_inputs: i32,
        /// Audio output bus count (clamped to a sane maximum on receipt).
        #[serde(deserialize_with = "clamped_bus_count")]
        audio_outputs: i32,
        /// Total output audio channels across all output buses (clamped on receipt: the host
        /// sizes buffers from this number, so it is not trusted verbatim).
        #[serde(deserialize_with = "clamped_channel_count")]
        output_channels: i32,
        /// Whether the plugin has a MIDI/event input bus.
        has_midi_input: bool,
        /// Whether the plugin has a MIDI/event output bus.
        has_midi_output: bool,
        /// Current/retired class-id mappings discovered by the helper.
        #[serde(default)]
        compatibility: Vec<crate::discovery::ClassCompatibility>,
    },
    /// A note was started (reply to `NoteOn`); carries the helper-allocated raw note id.
    NoteStarted {
        /// Raw note id the host wraps back into a `NoteId`.
        note_id: i32,
    },
    /// The per-note expressions the plugin advertises (reply to `NoteExpressions`).
    NoteExpressions {
        /// The advertised note-expression dimensions.
        expressions: Vec<crate::midi::NoteExpressionInfo>,
    },
    /// The ordered parameter-edit gestures drained from the helper (reply to
    /// `TakeParameterEdits`).
    ParameterEdits {
        /// The gesture events, in the order the plugin's editor reported them.
        edits: Vec<crate::plugin::ParameterEdit>,
    },
    /// Processor- and controller-originated parameter feedback drained from the helper.
    ParameterChanges {
        /// Parameter id and normalized value pairs, in drain order.
        #[serde(with = "parameter_changes_codec")]
        changes: Vec<(u32, f64)>,
    },
    /// Ordered `IComponentHandler2` requests drained from the helper.
    HostNotifications {
        /// The queued host requests.
        notifications: Vec<crate::plugin::HostNotification>,
    },
    /// Owned VST3 data-exchange blocks drained from the helper.
    DataExchangeBlocks {
        /// Block snapshots, in delivery order.
        blocks: Vec<crate::plugin::DataExchangeBlock>,
    },
    /// Accumulated `restartComponent` flags.
    RestartFlags {
        /// Raw VST3 restart flag bits.
        bits: i32,
    },
    /// Each audio bus's current speaker arrangement (reply to `BusArrangements`).
    BusArrangements {
        /// The input/output arrangements.
        arrangements: crate::audio::BusArrangements,
    },
    /// The plugin's units and program lists (reply to `GetUnits`).
    Units {
        /// The advertised units.
        units: Vec<crate::plugin::PluginUnit>,
    },
    /// Currently selected unit.
    SelectedUnit {
        /// Unit id, or `None` when units are unsupported/unselected.
        unit_id: Option<i32>,
    },
    /// Program pitch names.
    ProgramPitchNames {
        /// Advertised pitch names.
        names: Vec<crate::plugin::ProgramPitchName>,
    },
    /// Opaque program/unit data.
    OpaqueData {
        /// Whether the corresponding interface/data kind is supported.
        supported: bool,
        /// Opaque bytes; empty is a valid supported payload.
        #[serde(with = "state_codec")]
        data: Vec<u8>,
    },
    /// The plugin's reported processing latency in samples (reply to `LatencySamples`).
    LatencySamples {
        /// Latency in samples.
        samples: u32,
    },
    /// The plugin's reported tail length in samples (reply to `TailSamples`).
    TailSamples {
        /// Tail length in samples.
        samples: u32,
    },
    /// The parameter a MIDI controller is mapped to, if any (reply to `MidiCcToParameter`).
    MidiParameterMapping {
        /// The mapped parameter id, or `None` if unmapped / not implemented.
        id: Option<u32>,
    },
    /// A parameter-id compatibility mapping returned by `IRemapParamID`.
    RemappedParameter {
        /// The replacement parameter id, or `None` if unsupported/unmapped.
        id: Option<u32>,
    },
}

/// The helper process's write half of the request/response protocol.
///
/// A loaded VST3 plugin shares the helper's file descriptors, and third-party plugins do
/// print to stdout. Since the protocol is a line stream over the helper's stdout, one stray
/// `printf` would be read by the host as a response and desynchronise every later exchange.
///
/// [`ProtocolChannel::claim`] therefore takes stdout away from the plugin: on Unix it
/// duplicates the inherited stdout onto a private, close-on-exec descriptor and repoints file
/// descriptor 1 at stderr, so plugin output is merged into the helper's stderr instead. Call
/// it once, before any plugin code can run.
///
/// On non-Unix platforms the protocol still runs over the process stdout; a plugin writing
/// there corrupts the stream (the host drops lines it cannot parse, which limits the damage
/// to noise, but a well-formed line would still be taken for a response).
pub struct ProtocolChannel {
    inner: ProtocolChannelInner,
}

#[cfg(unix)]
type ProtocolChannelInner = std::fs::File;
#[cfg(not(unix))]
type ProtocolChannelInner = std::io::Stdout;

impl ProtocolChannel {
    /// Claim the protocol channel for this process. See the type documentation.
    #[cfg(unix)]
    pub fn claim() -> Self {
        use std::os::fd::FromRawFd;

        // SAFETY: `F_DUPFD_CLOEXEC`/`dup` return a fresh descriptor owned by this process, and
        // `dup2` rebinds STDOUT_FILENO, which this process also owns. Both are the documented
        // POSIX contracts; no descriptor Rust already owns as a `File` is aliased or closed.
        let fd = unsafe {
            let private = match libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) {
                fd if fd >= 0 => Some(fd),
                _ => match libc::dup(libc::STDOUT_FILENO) {
                    fd if fd >= 0 => Some(fd),
                    _ => None,
                },
            };
            match private {
                Some(fd) => {
                    // Plugin (and helper) writes to stdout now land on stderr.
                    libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
                    fd
                }
                None => {
                    // Nothing to fall back to: keep speaking on fd 1 as-is, so the protocol
                    // still works even though plugin writes can pollute it.
                    eprintln!("helper: could not privatise the protocol channel; plugin writes to stdout may corrupt it");
                    libc::STDOUT_FILENO
                }
            }
        };
        // SAFETY: `fd` is a descriptor this process owns — a fresh duplicate, or stdout
        // itself when duplication failed — and this channel becomes its sole owner.
        Self {
            inner: unsafe { std::fs::File::from_raw_fd(fd) },
        }
    }

    /// Claim the protocol channel for this process. See the type documentation.
    #[cfg(not(unix))]
    pub fn claim() -> Self {
        Self {
            inner: std::io::stdout(),
        }
    }
}

impl Write for ProtocolChannel {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Manages a plugin running in an isolated process.
///
/// Responses are read on a background thread and delivered over a channel, so
/// [`Self::send_command`] / [`Self::send_command_typed`] can wait with a deadline: a hung
/// plugin yields a timeout error (and the child is killed) instead of blocking the host
/// forever, and a crashed helper surfaces as a disconnect error rather than a silent wedge.
///
/// Every fresh helper completes a mandatory [`HostCommand::Hello`] handshake before any
/// plugin command is accepted, and receives a unique monotonic [`HelperGeneration`].
pub struct PluginHostProcess {
    process: Option<Child>,
    stdin: Option<ChildStdin>,
    /// Lines received from the helper's stdout (one JSON response each).
    responses: Receiver<String>,
    /// Background reader thread handle (joined, with a bound, on shutdown).
    reader: Option<JoinHandle<()>>,
    /// Set by the reader thread when it is about to exit, so shutdown can join it only when
    /// the join is known to be instant.
    reader_finished: Arc<AtomicBool>,
    /// Optional background reader for bounded `stderr` capture.
    stderr_reader: Option<JoinHandle<()>>,
    /// Set by the `stderr` reader thread when it is about to exit.
    stderr_finished: Arc<AtomicBool>,
    /// Rolling diagnostic buffer when [`HelperStderrMode::CaptureBounded`] is configured.
    stderr_buffer: Arc<Mutex<VecDeque<u8>>>,
    /// Lines queued but not yet taken by [`Self::send_command`]; bounds the reader's buffer.
    queued: Arc<AtomicUsize>,
    /// Lines the reader refused because the queue was full or the line was oversized.
    discarded_by_reader: Arc<AtomicU64>,
    /// Lines received that did not parse as a response (helper noise), for diagnostics.
    unparsed_lines: u64,
    /// How long to wait for a single response before declaring a timeout.
    timeout: Duration,
    /// Deadline for the slow command class ([`is_slow_command`]).
    slow_timeout: Duration,
    /// Set once the child has been killed/exited so we stop trying to talk to it.
    dead: bool,
    /// Monotonic generation assigned to this helper instance.
    generation: HelperGeneration,
    /// Protocol version negotiated during startup handshake.
    negotiated_version: u32,
    /// Capability bitmask negotiated during startup handshake.
    negotiated_capabilities: u32,
    /// The helper binary this child was spawned from, kept so [`Self::send_command`] can put a
    /// fresh one in its place when a load kills it. Resolved once at spawn time, so a respawn
    /// cannot pick a different binary than the original search did.
    helper_path: PathBuf,
    /// Fixed arguments passed to the helper executable (empty for sidecar mode; private
    /// dispatch arguments for self-hosted re-exec mode).
    helper_args: Vec<OsString>,
    /// Stderr handling policy preserved across respawns.
    stderr_mode: HelperStderrMode,
}

/// How many times a `LoadPlugin` that killed the helper is replayed against a freshly spawned
/// one.
///
/// Loading a plugin runs the plugin's own module and instance initialization, and some real
/// plugins lose a race in there: Dexed (JUCE) segfaults or aborts inside
/// `juce::MessageQueue::runLoopSourceCallback` on roughly 6% of cold loads, dispatching an
/// async update into an object whose construction has not finished. Nothing the host does
/// provokes it and nothing it does prevents it — but a *fresh* helper is an independent roll,
/// and the crashed one had no state worth preserving (its load never completed), so replaying
/// the load is exactly what a human would do.
///
/// One retry, not a loop: it takes a 6% failure to 0.4%, while a plugin that genuinely cannot
/// load still reports that after two attempts instead of grinding.
const LOAD_CRASH_RETRIES: u32 = 1;

/// Pause before replaying a crashed load, so the retry is not a tight respawn loop and the
/// dying child's teardown (crash reporter, atexit handlers) has a moment to finish.
const LOAD_CRASH_RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// Why one host↔helper exchange failed.
///
/// Distinguishes terminal helper death (`AlreadyDead`, `DiedDuringCommand`, `TimedOut`) from
/// local serialization failures and malformed protocol replies.
enum ExchangeError {
    /// The helper was already known dead; nothing was sent.
    AlreadyDead(String),
    /// The helper crashed or exited while this command was in flight.
    DiedDuringCommand(String),
    /// No answer within the deadline; the child has been killed.
    TimedOut { timeout: Duration, message: String },
    /// The helper emitted a syntactically valid JSON object that could not be decoded as a
    /// [`HostResponse`].
    MalformedReply(String),
    /// The command could not be encoded (never reached the helper).
    Encoding(serde_json::Error),
}

impl From<ExchangeError> for String {
    fn from(error: ExchangeError) -> String {
        match error {
            ExchangeError::AlreadyDead(message)
            | ExchangeError::DiedDuringCommand(message)
            | ExchangeError::TimedOut { message, .. }
            | ExchangeError::MalformedReply(message) => message,
            ExchangeError::Encoding(err) => format!("Failed to serialize command: {err}"),
        }
    }
}

impl From<ExchangeError> for IsolationError {
    fn from(error: ExchangeError) -> Self {
        match error {
            ExchangeError::AlreadyDead(_) => IsolationError::NotRunning,
            ExchangeError::DiedDuringCommand(message) => IsolationError::Crashed(message),
            ExchangeError::TimedOut { timeout, .. } => IsolationError::Timeout(timeout),
            ExchangeError::MalformedReply(message) => IsolationError::MalformedReply(message),
            ExchangeError::Encoding(err) => IsolationError::Serialization(err),
        }
    }
}

/// One read from the helper's stdout.
enum ReadLine {
    /// A complete line (newline included), within the size cap.
    Line(Vec<u8>),
    /// A line longer than the cap; its bytes were discarded rather than buffered.
    Oversized,
    /// The stream ended (helper exited) or errored.
    Eof,
}

/// Read one newline-terminated line, discarding (rather than buffering) anything longer than
/// `max` bytes so a helper that never terminates a line cannot exhaust host memory.
fn read_bounded_line(reader: &mut impl BufRead, max: usize) -> ReadLine {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let budget = (max + 1 - line.len()) as u64;
        let mut chunk = Vec::new();
        let read = match reader.by_ref().take(budget).read_until(b'\n', &mut chunk) {
            Ok(n) => n,
            Err(_) => return ReadLine::Eof,
        };
        let complete = chunk.last() == Some(&b'\n');
        if !oversized {
            line.extend_from_slice(&chunk);
            if line.len() > max {
                oversized = true;
                line = Vec::new();
            }
        }
        if read == 0 {
            // EOF: a trailing partial line is still worth delivering, an oversized one is not.
            return if oversized {
                ReadLine::Oversized
            } else if line.is_empty() {
                ReadLine::Eof
            } else {
                ReadLine::Line(line)
            };
        }
        if complete {
            return if oversized {
                ReadLine::Oversized
            } else {
                ReadLine::Line(line)
            };
        }
    }
}

/// Drain helper `stderr` into a bounded ring buffer so the child never blocks on a full pipe
/// and host memory stays strictly capped.
fn drain_bounded_stderr(
    mut stderr: ChildStderr,
    buffer: Arc<Mutex<VecDeque<u8>>>,
    max_bytes: usize,
    finished: Arc<AtomicBool>,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if max_bytes == 0 {
                    continue;
                }
                if let Ok(mut guard) = buffer.lock() {
                    let slice = if read >= max_bytes {
                        guard.clear();
                        &chunk[read - max_bytes..read]
                    } else {
                        let excess = (guard.len() + read).saturating_sub(max_bytes);
                        if excess > 0 {
                            guard.drain(..excess);
                        }
                        &chunk[..read]
                    };
                    guard.extend(slice.iter().copied());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    finished.store(true, Ordering::Release);
}

/// Find the helper for the executable in `exe_dir`, under either of its native filenames.
fn find_helper_binary(exe_dir: &Path) -> Option<PathBuf> {
    let helper_names = ["vst3-host-helper", "vst3-inspector-helper"]
        .map(|name| format!("{name}{}", std::env::consts::EXE_SUFFIX));
    crate::discovery::find_sibling_binary(exe_dir, &helper_names)
}

/// Resolve the executable path and fixed arguments for `config`.
fn resolve_launch_target(
    config: &HelperProcessConfig,
) -> IsolationResult<(PathBuf, Vec<OsString>)> {
    match &config.launch_mode {
        HelperLaunchMode::Sidecar => {
            // An explicit helper path (builder option or the VST3_HOST_HELPER_PATH env var) wins
            // over the heuristic search below — and a missing one is reported clearly here.
            let override_path = config
                .helper_path
                .clone()
                .or_else(|| std::env::var_os("VST3_HOST_HELPER_PATH").map(PathBuf::from));
            if let Some(p) = override_path {
                if !p.exists() {
                    return Err(IsolationError::Plugin(format!(
                        "Configured helper path does not exist: {}",
                        p.display()
                    )));
                }
                return Ok((p, Vec::new()));
            }

            let exe_path = std::env::current_exe().map_err(IsolationError::Io)?;
            let exe_dir = exe_path
                .parent()
                .ok_or_else(|| IsolationError::Plugin("Failed to get exe directory".to_string()))?;

            let helper_path = find_helper_binary(exe_dir).ok_or_else(|| {
                IsolationError::Plugin(format!(
                    "Helper executable not found. Searched in {:?} and parent directories. Make sure to build with --bins flag.",
                    exe_dir
                ))
            })?;

            Ok((helper_path, Vec::new()))
        }
        HelperLaunchMode::SelfHosted { executable, args } => {
            if args.is_empty() || args.iter().any(|arg| arg.is_empty()) {
                return Err(IsolationError::Plugin(
                    "Self-hosted helper mode requires at least one non-empty private argument"
                        .to_string(),
                ));
            }
            let exe_path = match executable {
                Some(path) => {
                    if !path.exists() {
                        return Err(IsolationError::Plugin(format!(
                            "Self-hosted helper executable does not exist: {}",
                            path.display()
                        )));
                    }
                    path.clone()
                }
                None => std::env::current_exe().map_err(IsolationError::Io)?,
            };
            Ok((exe_path, args.clone()))
        }
    }
}

impl PluginHostProcess {
    /// Create a new isolated plugin host process using the default sidecar launch mode.
    pub fn new(helper_override: Option<PathBuf>, timeout: Duration) -> Result<Self, String> {
        Self::with_config(HelperProcessConfig::sidecar(helper_override, timeout))
            .map_err(|e| e.to_string())
    }

    /// Spawn a packaged host executable (or `std::env::current_exe()` when `executable` is
    /// `None`) in its private self-hosted helper mode.
    ///
    /// `args` must contain at least one non-empty argument so the child enters helper mode
    /// instead of starting a second GUI instance.
    pub fn new_self_hosted<I, S>(
        executable: Option<PathBuf>,
        args: I,
        timeout: Duration,
    ) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self::with_config(HelperProcessConfig::self_hosted(executable, args, timeout))
            .map_err(|e| e.to_string())
    }

    /// Create and negotiate a new isolated plugin host process with full configuration
    /// (launch mode, timeouts, and stderr diagnostics).
    pub fn with_config(config: HelperProcessConfig) -> IsolationResult<Self> {
        let (helper_path, helper_args) = resolve_launch_target(&config)?;
        Self::spawn(
            helper_path,
            helper_args,
            config.response_timeout,
            config.slow_command_timeout,
            config.stderr_mode,
        )
    }

    /// Spawn the helper at `helper_path` with `helper_args`, wire up I/O threads, and run the
    /// mandatory protocol version/capability handshake.
    fn spawn(
        helper_path: PathBuf,
        helper_args: Vec<OsString>,
        timeout: Duration,
        slow_timeout: Duration,
        stderr_mode: HelperStderrMode,
    ) -> IsolationResult<Self> {
        let mut command = Command::new(&helper_path);
        command.args(&helper_args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        match stderr_mode {
            HelperStderrMode::Inherit => {
                command.stderr(Stdio::inherit());
            }
            HelperStderrMode::Null => {
                command.stderr(Stdio::null());
            }
            HelperStderrMode::CaptureBounded { .. } => {
                command.stderr(Stdio::piped());
            }
        }

        // Under unit tests, hold the shared read guard across `Command::spawn` so no test
        // thread forks a child while another thread still holds a writable fd to a fake helper
        // script (preventing Linux ETXTBSY races). Production retry behavior stays intact.
        #[cfg(test)]
        let spawn_guard = script_writes::before_spawn();
        let spawn_result = crate::discovery::spawn_retrying_busy(&mut command);
        #[cfg(test)]
        drop(spawn_guard);

        let mut child = spawn_result
            .map_err(|e| IsolationError::Plugin(format!("Failed to spawn helper process: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| IsolationError::Plugin("Failed to get stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| IsolationError::Plugin("Failed to get stdout".to_string()))?;

        let stderr_buffer = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_finished = Arc::new(AtomicBool::new(true));
        let stderr_reader = match stderr_mode {
            HelperStderrMode::CaptureBounded { max_bytes } => {
                let capped = max_bytes.min(MAX_DIAGNOSTIC_STDERR_BYTES);
                if let Some(stderr) = child.stderr.take() {
                    stderr_finished.store(false, Ordering::Release);
                    let buffer = Arc::clone(&stderr_buffer);
                    let finished = Arc::clone(&stderr_finished);
                    Some(std::thread::spawn(move || {
                        drain_bounded_stderr(stderr, buffer, capped, finished);
                    }))
                } else {
                    None
                }
            }
            HelperStderrMode::Inherit | HelperStderrMode::Null => None,
        };

        // Read responses on a background thread so the caller can apply a deadline.
        // The thread ends (dropping the sender) when stdout hits EOF — i.e. when the
        // helper process exits or crashes — which the receiver sees as Disconnected.
        //
        // Nothing the helper sends is trusted for size: lines are read with a byte cap and
        // the queue of not-yet-consumed lines is bounded, so neither an unterminated line nor
        // a helper that spews between commands can grow the host's memory without bound.
        let (tx, rx) = mpsc::channel::<String>();
        let queued = Arc::new(AtomicUsize::new(0));
        let discarded = Arc::new(AtomicU64::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let reader = std::thread::spawn({
            let queued = Arc::clone(&queued);
            let discarded = Arc::clone(&discarded);
            let finished = Arc::clone(&finished);
            move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_bounded_line(&mut reader, MAX_RESPONSE_LINE_BYTES) {
                        ReadLine::Eof => break,
                        ReadLine::Oversized => {
                            discarded.fetch_add(1, Ordering::Relaxed);
                        }
                        ReadLine::Line(bytes) => {
                            if queued.load(Ordering::Relaxed) >= MAX_QUEUED_RESPONSES {
                                discarded.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            queued.fetch_add(1, Ordering::Relaxed);
                            // Lossy: a plugin can put arbitrary bytes on the stream, and
                            // mangled noise must not end the reader thread.
                            let line = String::from_utf8_lossy(&bytes).into_owned();
                            if tx.send(line).is_err() {
                                break; // receiver dropped
                            }
                        }
                    }
                }
                finished.store(true, Ordering::Release);
            }
        });

        let mut host_process = Self {
            process: Some(child),
            stdin: Some(stdin),
            responses: rx,
            reader: Some(reader),
            reader_finished: finished,
            stderr_reader,
            stderr_finished,
            stderr_buffer,
            queued,
            discarded_by_reader: discarded,
            unparsed_lines: 0,
            timeout,
            slow_timeout: slow_timeout.max(timeout),
            dead: false,
            generation: HelperGeneration::allocate(),
            negotiated_version: 0,
            negotiated_capabilities: 0,
            helper_path,
            helper_args,
            stderr_mode,
        };

        if let Err(err) = host_process.negotiate() {
            host_process.terminate_now();
            return Err(err);
        }

        Ok(host_process)
    }

    /// Negotiate the helper JSON protocol version and capabilities before any plugin command.
    ///
    /// Legacy helpers that do not recognize [`HostCommand::Hello`] reply with an ordinary
    /// [`HostResponse::Error`] (or exit); mismatched helpers report an incompatible version or
    /// missing capabilities. All of these fail deterministically with
    /// [`IsolationError::ProtocolMismatch`].
    fn negotiate(&mut self) -> IsolationResult<()> {
        let response = self
            .exchange(HostCommand::Hello {
                protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
                required_capabilities: PROCESS_ISOLATION_REQUIRED_CAPABILITIES,
            })
            .map_err(|error| {
                IsolationError::ProtocolMismatch(format!(
                    "vst3-host helper protocol handshake failed: {}",
                    String::from(error)
                ))
            })?;

        match response {
            HostResponse::Hello {
                protocol_version,
                capabilities,
            } => {
                if protocol_version != PROCESS_ISOLATION_PROTOCOL_VERSION {
                    return Err(IsolationError::ProtocolMismatch(format!(
                        "vst3-host helper protocol mismatch: host expects version {PROCESS_ISOLATION_PROTOCOL_VERSION}, helper reports version {protocol_version}"
                    )));
                }
                let missing = PROCESS_ISOLATION_REQUIRED_CAPABILITIES & !capabilities;
                if missing != 0 {
                    return Err(IsolationError::ProtocolMismatch(format!(
                        "vst3-host helper protocol mismatch: helper capabilities {capabilities:#x} lack required {missing:#x}"
                    )));
                }
                self.negotiated_version = protocol_version;
                self.negotiated_capabilities = capabilities;
                Ok(())
            }
            HostResponse::Error { message } => Err(IsolationError::ProtocolMismatch(format!(
                "vst3-host helper protocol mismatch: helper rejected version {PROCESS_ISOLATION_PROTOCOL_VERSION} handshake ({message})"
            ))),
            HostResponse::UnsupportedCommand { command, message } => {
                Err(IsolationError::ProtocolMismatch(format!(
                    "vst3-host helper protocol mismatch: helper does not support handshake command {command} ({message})"
                )))
            }
            other => Err(IsolationError::ProtocolMismatch(format!(
                "vst3-host helper protocol mismatch: unexpected handshake response {other:?}"
            ))),
        }
    }

    /// Kill the child immediately without sending `Shutdown` or waiting on a graceful-exit
    /// deadline. Used when startup negotiation fails so an incompatible or legacy helper is
    /// rejected promptly.
    fn terminate_now(&mut self) {
        self.stdin = None;
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
        self.join_readers_bounded();
        self.dead = true;
    }

    /// Join background stdout/stderr reader threads with a short bounded grace period,
    /// detaching if a grandchild still holds the pipe open.
    fn join_readers_bounded(&mut self) {
        for (reader_slot, finished_flag, label) in [
            (&mut self.reader, &self.reader_finished, "stdout"),
            (&mut self.stderr_reader, &self.stderr_finished, "stderr"),
        ] {
            if let Some(handle) = reader_slot.take() {
                let deadline = Instant::now() + Duration::from_millis(250);
                while !finished_flag.load(Ordering::Acquire) {
                    if Instant::now() >= deadline {
                        log::debug!(
                            "isolation: helper {label} still open, detaching reader thread"
                        );
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if finished_flag.load(Ordering::Acquire) {
                    let _ = handle.join();
                }
            }
        }
    }

    /// Put a freshly spawned helper in place of the current (dead) child, keeping the
    /// deadlines, launch arguments, stderr policy, and diagnostic counters this handle has
    /// accumulated. Assigns a new monotonic [`HelperGeneration`].
    fn respawn(&mut self) -> IsolationResult<()> {
        self.shutdown();
        let slow_timeout = self.slow_timeout;
        let unparsed_lines = self.unparsed_lines;
        let discarded = self.discarded_by_reader.load(Ordering::Relaxed);

        *self = Self::spawn(
            self.helper_path.clone(),
            self.helper_args.clone(),
            self.timeout,
            slow_timeout,
            self.stderr_mode,
        )?;

        self.slow_timeout = slow_timeout;
        self.unparsed_lines = unparsed_lines;
        self.discarded_by_reader
            .fetch_add(discarded, Ordering::Relaxed);
        Ok(())
    }

    /// Return the monotonic generation identifying this live helper instance.
    pub fn generation(&self) -> HelperGeneration {
        self.generation
    }

    /// Return the protocol version negotiated during startup handshake.
    pub fn protocol_version(&self) -> u32 {
        self.negotiated_version
    }

    /// Return the capability bitmask negotiated during startup handshake.
    pub fn negotiated_capabilities(&self) -> u32 {
        self.negotiated_capabilities
    }

    /// Returns `true` when the helper advertised bounded shared-memory realtime audio transport
    /// support during the `Hello` handshake.
    pub fn supports_realtime_ipc(&self) -> bool {
        self.negotiated_capabilities & PROCESS_ISOLATION_CAP_REALTIME_IPC != 0
    }

    /// Returns `true` when the helper advertised native plugin editor window support on this
    /// platform during the `Hello` handshake.
    pub fn supports_native_gui(&self) -> bool {
        self.negotiated_capabilities & PROCESS_ISOLATION_CAP_NATIVE_GUI != 0
    }

    /// Lock-free indicator that flips to `true` as soon as the helper's stdout pipe hits EOF
    /// (i.e. helper exited or crashed). Used by the realtime shared-memory transport to abort
    /// in-flight blocks immediately without waiting on the full deadline.
    #[cfg(feature = "process-isolation")]
    pub(crate) fn liveness_eof_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.reader_finished)
    }

    /// Return the bounded `stderr` diagnostic tail captured from the helper when
    /// [`HelperStderrMode::CaptureBounded`] is enabled (empty otherwise).
    pub fn diagnostic_stderr(&self) -> String {
        let Ok(guard) = self.stderr_buffer.lock() else {
            return String::new();
        };
        let (head, tail) = guard.as_slices();
        let mut bytes = Vec::with_capacity(guard.len());
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Set how long to wait for a helper response before declaring a timeout.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Set the deadline used for the slow command class — loading a plugin and saving or
    /// restoring its state. Never shorter than the per-command timeout.
    pub fn set_slow_command_timeout(&mut self, timeout: Duration) {
        self.slow_timeout = timeout;
    }

    /// The deadline to apply to `command`.
    fn timeout_for(&self, command: &HostCommand) -> Duration {
        if is_slow_command(command) {
            self.slow_timeout.max(self.timeout)
        } else {
            self.timeout
        }
    }

    /// Drop lines that arrived before this command was sent: they are stale replies or
    /// unsolicited output, never the answer to what we are about to ask.
    fn drop_stale_lines(&mut self) {
        let mut stale = 0u64;
        while self.responses.try_recv().is_ok() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            stale += 1;
        }
        if stale > 0 {
            self.unparsed_lines += stale;
            log::warn!("isolation: dropped {stale} unsolicited line(s) from the helper");
        }
    }

    /// The child's exit status if it has already exited, `None` while it is still running.
    fn exit_status(&mut self) -> Option<std::process::ExitStatus> {
        self.process
            .as_mut()
            .and_then(|p| p.try_wait().ok().flatten())
    }

    /// How many lines from the helper were discarded (oversized, over-queued, unparseable or
    /// unsolicited). A non-zero count means the helper is putting non-protocol data on the
    /// stream — typically a plugin writing to stdout on a platform where the protocol channel
    /// cannot be made private.
    pub fn discarded_line_count(&self) -> u64 {
        self.unparsed_lines + self.discarded_by_reader.load(Ordering::Relaxed)
    }

    /// Send a command to the helper process and wait (with a deadline) for a response.
    ///
    /// Returns an error without blocking indefinitely if the plugin hangs (the child
    /// is killed) or the helper has crashed/exited.
    ///
    /// A line that does not parse as a response is either a helper that died mid-write —
    /// reported as a crash — a malformed JSON protocol object — reported immediately as a
    /// malformed reply — or plain-text stdout noise, which is dropped so the exchange stays
    /// in sync instead of answering every later command with the previous one's reply. The
    /// deadline covers the whole exchange, not each individual line.
    ///
    /// One command heals itself: a [`HostCommand::LoadPlugin`] that *kills* the helper is
    /// replayed once against a freshly spawned one. A helper
    /// that died mid-load holds nothing worth preserving — its load never completed — so the
    /// replay is observationally identical to the caller having spawned the helper a moment
    /// later, and it absorbs the cold-load crashes some real plugins lose a race to. A
    /// timeout is not retried (it already cost a full deadline, and a plugin that hangs while
    /// loading will hang again), and no other command is: those run against a helper holding
    /// live plugin state that a fresh process would not have.
    pub fn send_command(&mut self, command: HostCommand) -> Result<HostResponse, String> {
        self.send_command_raw(command).map_err(String::from)
    }

    /// Send a command and return a structured [`IsolationError`] on failure.
    ///
    /// Unlike [`Self::send_command`], protocol-level typed failure replies
    /// ([`HostResponse::TransientOverload`], [`HostResponse::UnsupportedCommand`], and
    /// [`HostResponse::Crashed`]) are promoted into their corresponding typed
    /// [`IsolationError`] variants so callers can distinguish retryable overload from
    /// terminal helper failures without string parsing.
    pub fn send_command_typed(&mut self, command: HostCommand) -> IsolationResult<HostResponse> {
        let response = self
            .send_command_raw(command)
            .map_err(IsolationError::from)?;
        self.promote_protocol_errors(response)
    }

    /// Send a command only if the helper is still running at `expected` generation.
    ///
    /// If the helper was replaced or recovered to a newer generation, this returns
    /// [`IsolationError::StaleGeneration`] without writing anything to the new helper and
    /// never silently respawns into a different generation.
    pub fn send_command_for_generation(
        &mut self,
        expected: HelperGeneration,
        command: HostCommand,
    ) -> IsolationResult<HostResponse> {
        if self.generation != expected {
            return Err(IsolationError::StaleGeneration {
                expected,
                actual: self.generation,
            });
        }
        let response = self.exchange(command).map_err(IsolationError::from)?;
        self.promote_protocol_errors(response)
    }

    /// Promote wire-level typed error responses into [`IsolationError`] variants.
    fn promote_protocol_errors(&mut self, response: HostResponse) -> IsolationResult<HostResponse> {
        match response {
            HostResponse::TransientOverload {
                message,
                retry_after_ms,
            } => Err(IsolationError::TransientOverload {
                message,
                retry_after: retry_after_ms.map(|ms| Duration::from_millis(u64::from(ms))),
            }),
            HostResponse::UnsupportedCommand { command, message } => {
                Err(IsolationError::UnsupportedCommand { command, message })
            }
            HostResponse::Crashed { message } => {
                self.dead = true;
                Err(IsolationError::Crashed(message))
            }
            other => Ok(other),
        }
    }

    /// Internal exchange wrapper with single cold-load crash retry for `LoadPlugin`.
    fn send_command_raw(&mut self, command: HostCommand) -> Result<HostResponse, ExchangeError> {
        if !matches!(command, HostCommand::LoadPlugin { .. }) {
            return self.exchange(command);
        }

        let mut retries_left = LOAD_CRASH_RETRIES;
        loop {
            match self.exchange(command.clone()) {
                Ok(response) => return Ok(response),
                Err(ExchangeError::DiedDuringCommand(detail)) if retries_left > 0 => {
                    retries_left -= 1;
                    log::warn!(
                        "isolation: the helper died while loading the plugin ({detail}); \
                         retrying once with a fresh helper"
                    );
                    std::thread::sleep(LOAD_CRASH_RETRY_BACKOFF);
                    if let Err(spawn_error) = self.respawn() {
                        // No fresh helper to retry against — report the crash, not the spawn.
                        log::warn!("isolation: could not respawn the helper: {spawn_error}");
                        return Err(ExchangeError::DiedDuringCommand(detail));
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// One request/response exchange with the current child, with no recovery.
    fn exchange(&mut self, command: HostCommand) -> Result<HostResponse, ExchangeError> {
        if self.dead {
            return Err(ExchangeError::AlreadyDead(
                "Helper process is no longer running".to_string(),
            ));
        }

        let command_json = serde_json::to_string(&command).map_err(ExchangeError::Encoding)?;

        // Anything already queued predates this command.
        self.drop_stale_lines();

        {
            let Some(stdin) = self.stdin.as_mut() else {
                return Err(ExchangeError::AlreadyDead("No stdin available".to_string()));
            };
            if let Err(e) = writeln!(stdin, "{}", command_json).and_then(|()| stdin.flush()) {
                self.dead = true;
                return Err(ExchangeError::DiedDuringCommand(format!(
                    "Failed to write command (helper gone?): {}",
                    e
                )));
            }
        }

        let timeout = self.timeout_for(&command);
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.responses.recv_timeout(remaining) {
                Ok(line) => {
                    self.queued.fetch_sub(1, Ordering::Relaxed);
                    match serde_json::from_str::<HostResponse>(&line) {
                        Ok(response) => return Ok(response),
                        Err(parse_error) => {
                            // A helper that died mid-write leaves a truncated line behind:
                            // that is a crash, not noise, and must be reported as one.
                            if let Some(status) = self.exit_status() {
                                self.dead = true;
                                return Err(ExchangeError::DiedDuringCommand(format!(
                                    "Helper process crashed: exited with {status} while writing a response ({parse_error})"
                                )));
                            }
                            // A complete JSON object that fails to decode as `HostResponse`
                            // indicates an incompatible or malformed protocol frame rather
                            // than plain-text plugin stdout noise; fail deterministically.
                            if matches!(
                                serde_json::from_str::<serde_json::Value>(&line),
                                Ok(serde_json::Value::Object(_))
                            ) {
                                return Err(ExchangeError::MalformedReply(format!(
                                    "Malformed helper protocol reply: {parse_error}"
                                )));
                            }
                            self.unparsed_lines += 1;
                            log::warn!(
                                "isolation: dropping unparseable line from the helper ({parse_error})"
                            );
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    // The plugin is hung. Kill the child so it can't wedge us further.
                    self.dead = true;
                    if let Some(ref mut process) = self.process {
                        let _ = process.kill();
                    }
                    return Err(ExchangeError::TimedOut {
                        timeout,
                        message: format!(
                            "Timed out after {:?} waiting for helper response (plugin may have hung)",
                            timeout
                        ),
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // Reader thread ended => stdout closed => helper exited/crashed.
                    self.dead = true;
                    let detail = match self.check_process_status() {
                        Err(status) => format!("Helper process crashed: {}", status),
                        Ok(()) => "Helper process exited unexpectedly".to_string(),
                    };
                    return Err(ExchangeError::DiedDuringCommand(detail));
                }
            }
        }
    }

    /// Whether the helper process is still considered alive.
    pub fn is_alive(&self) -> bool {
        !self.dead
    }

    /// OS process id of the running helper, if any. Useful for monitoring — and for tests
    /// that need to simulate a crash by killing the helper.
    pub fn helper_pid(&self) -> Option<u32> {
        self.process.as_ref().map(|c| c.id())
    }

    /// Check if the helper process is still running
    pub fn check_process_status(&mut self) -> Result<(), String> {
        if let Some(ref mut process) = self.process {
            match process.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return Err(format!("Helper process exited with status: {}", status));
                    }
                }
                Ok(None) => {
                    // Still running
                    return Ok(());
                }
                Err(e) => {
                    return Err(format!("Failed to check process status: {}", e));
                }
            }
        }
        Ok(())
    }

    /// Shutdown the helper process
    pub fn shutdown(&mut self) {
        // Best-effort Shutdown command (no response expected — the helper just exits).
        // We do NOT use send_command here: it waits for a reply, and Shutdown has none.
        if !self.dead {
            if let (Some(stdin), Ok(json)) = (
                self.stdin.as_mut(),
                serde_json::to_string(&HostCommand::Shutdown),
            ) {
                let _ = writeln!(stdin, "{}", json);
                let _ = stdin.flush();
            }
        }

        // Dropping stdin gives the helper's read loop EOF, guaranteeing it exits even
        // if it ignored the Shutdown command; that in turn ends the reader thread.
        self.stdin = None;

        if let Some(mut process) = self.process.take() {
            // Bounded wait, then SIGKILL: this runs from Drop, so a wedged helper must not
            // be able to hang the host on exit. Poll for a clean exit up to a deadline, then
            // force-kill (mirrors the kill-on-timeout pattern in send_command).
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match process.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = process.kill();
                        let _ = process.wait();
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => {
                        let _ = process.kill();
                        break;
                    }
                }
            }
        }
        self.join_readers_bounded();
        self.dead = true;
    }

    /// Immediately terminate a wedged or faulted helper (for example after a shared-memory
    /// realtime audio deadline fault) without waiting for a graceful `Shutdown` reply, marking
    /// this process dead so `auto_recover` can respawn a fresh helper.
    pub(crate) fn kill_for_fault(&mut self) {
        self.stdin = None;
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
        self.join_readers_bounded();
        self.dead = true;
    }
}

impl Drop for PluginHostProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A deferred helper command bound to the [`HelperGeneration`] in which it was captured.
#[derive(Debug, Clone)]
pub struct DeferredCommand {
    /// Generation that owns this deferred operation.
    pub generation: HelperGeneration,
    /// Command to replay only while the helper remains at `generation`.
    pub command: HostCommand,
}

/// Bounded FIFO queue of generation-stamped deferred helper commands.
///
/// When a helper returns [`IsolationError::TransientOverload`], a caller can defer the
/// command here and retry it later against the same helper generation. If the helper crashes,
/// times out, or is replaced by recovery, [`Self::invalidate_older_than`] (and
/// [`Self::flush`]) discards every entry from older generations so stale controls never
/// replay into a freshly recovered plugin instance.
#[derive(Debug)]
pub struct DeferredCommandQueue {
    entries: VecDeque<DeferredCommand>,
    capacity: usize,
    invalidated_count: u64,
}

impl Default for DeferredCommandQueue {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_DEFERRED_COMMAND_CAPACITY)
    }
}

impl DeferredCommandQueue {
    /// Create a deferred command queue holding at most `capacity` entries.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity.min(DEFAULT_DEFERRED_COMMAND_CAPACITY)),
            capacity,
            invalidated_count: 0,
        }
    }

    /// Enqueue a deferred command bound to `generation`. Returns `false` if the queue is full.
    pub fn enqueue(&mut self, generation: HelperGeneration, command: HostCommand) -> bool {
        if self.entries.len() >= self.capacity {
            return false;
        }
        self.entries.push_back(DeferredCommand {
            generation,
            command,
        });
        true
    }

    /// Number of currently queued deferred commands.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the queue has no pending deferred commands.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total number of deferred commands invalidated across helper faults/replacements.
    pub fn invalidated_count(&self) -> u64 {
        self.invalidated_count
    }

    /// Discard all deferred commands captured in generations strictly older than `current`.
    /// Returns how many entries were discarded.
    pub fn invalidate_older_than(&mut self, current: HelperGeneration) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.generation >= current);
        let dropped = before - self.entries.len();
        self.invalidated_count += dropped as u64;
        dropped
    }

    /// Discard every queued command regardless of generation. Returns how many were dropped.
    pub fn invalidate_all(&mut self) -> usize {
        let dropped = self.entries.len();
        self.entries.clear();
        self.invalidated_count += dropped as u64;
        dropped
    }

    /// Replay queued deferred commands for `process`'s current generation in FIFO order.
    ///
    /// - Any entry from an older generation is invalidated and discarded before replay.
    /// - On [`IsolationError::TransientOverload`], the front entry stays queued (preserving
    ///   order) and the error is returned without invalidating the queue.
    /// - On a terminal helper failure (crash/timeout/not-running), the remaining entries for
    ///   that failed generation are invalidated and the error is returned.
    /// - Returns the number of commands successfully flushed before returning.
    pub fn flush(&mut self, process: &mut PluginHostProcess) -> IsolationResult<usize> {
        let current = process.generation();
        self.invalidate_older_than(current);

        let mut flushed = 0usize;
        while let Some(front) = self.entries.front().cloned() {
            if front.generation != current {
                self.entries.pop_front();
                self.invalidated_count += 1;
                continue;
            }

            match process.send_command_for_generation(front.generation, front.command) {
                Ok(HostResponse::Error { message }) => {
                    self.entries.pop_front();
                    return Err(IsolationError::Plugin(message));
                }
                Ok(_) => {
                    self.entries.pop_front();
                    flushed += 1;
                }
                Err(err) if err.is_transient_overload() => {
                    // Keep the entry at the front so retry preserves FIFO ordering.
                    return Err(err);
                }
                Err(err) if err.is_terminal_helper_failure() || err.is_stale_generation() => {
                    self.invalidate_all();
                    return Err(err);
                }
                Err(err) => {
                    self.entries.pop_front();
                    return Err(err);
                }
            }
        }
        Ok(flushed)
    }
}

/// Result type for process isolation operations
pub type IsolationResult<T> = std::result::Result<T, IsolationError>;

/// Errors that can occur during process isolation.
///
/// Marked `#[non_exhaustive]` so new error variants can be added without breaking
/// downstream match arms.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IsolationError {
    /// IO error
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// Serialization error
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Protocol version or capability handshake failure (incompatible or legacy peer).
    #[error("Protocol mismatch: {0}")]
    ProtocolMismatch(String),

    /// Transient overload or backpressure; the helper is still alive and the operation may
    /// be retried or deferred without replacing the helper.
    #[error("Transient helper overload: {message}")]
    TransientOverload {
        /// Human-readable overload reason.
        message: String,
        /// Optional advisory delay before retrying.
        retry_after: Option<Duration>,
    },

    /// The helper explicitly does not support the requested command.
    #[error("Unsupported helper command {command}: {message}")]
    UnsupportedCommand {
        /// Name of the unsupported command.
        command: String,
        /// Human-readable explanation.
        message: String,
    },

    /// The helper did not respond before the deadline and was terminated.
    #[error("Timed out after {0:?} waiting for helper response")]
    Timeout(Duration),

    /// The helper sent a malformed or schema-incompatible protocol reply.
    #[error("Malformed helper reply: {0}")]
    MalformedReply(String),

    /// A generation-bound or deferred operation targeted an invalidated helper instance.
    #[error("Stale helper generation: expected {expected}, active helper is {actual}")]
    StaleGeneration {
        /// Generation the operation was captured for.
        expected: HelperGeneration,
        /// Currently active helper generation.
        actual: HelperGeneration,
    },

    /// Plugin error
    #[error("Plugin error: {0}")]
    Plugin(String),

    /// Plugin crashed
    #[error("Plugin crashed: {0}")]
    Crashed(String),

    /// Helper process not running
    #[error("Helper process not running")]
    NotRunning,

    /// Unexpected response
    #[error("Unexpected response from helper")]
    UnexpectedResponse,
}

impl IsolationError {
    /// Returns `true` when this error represents a retryable transient overload rather than
    /// a terminal helper failure.
    pub fn is_transient_overload(&self) -> bool {
        matches!(self, Self::TransientOverload { .. })
    }

    /// Returns `true` when the helper process is terminally unusable (crashed, exited,
    /// timed out, or failed protocol negotiation) and must be replaced before further use.
    pub fn is_terminal_helper_failure(&self) -> bool {
        matches!(
            self,
            Self::Crashed(_) | Self::NotRunning | Self::Timeout(_) | Self::ProtocolMismatch(_)
        )
    }

    /// Returns `true` when this error rejected an operation belonging to a stale helper
    /// generation.
    pub fn is_stale_generation(&self) -> bool {
        matches!(self, Self::StaleGeneration { .. })
    }
}

/// Check whether `args` (a full process argument iterator starting with `argv[0]`) matches
/// `expected_args` exactly after `argv[0]`.
///
/// Returns `false` if `expected_args` is empty or contains an empty argument, preventing
/// accidental self-reexec recursion.
pub fn should_run_helper_for_args<I, S>(args: I, expected_args: &[&str]) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if expected_args.is_empty() || expected_args.iter().any(|arg| arg.is_empty()) {
        return false;
    }
    let actual: Vec<OsString> = args
        .into_iter()
        .skip(1)
        .map(|arg| arg.as_ref().to_os_string())
        .collect();
    if actual.len() != expected_args.len() {
        return false;
    }
    actual
        .iter()
        .zip(expected_args.iter())
        .all(|(arg, expected)| arg == OsStr::new(expected))
}

/// Inspect `std::env::args_os()` and, if the arguments after `argv[0]` match `expected_args`
/// exactly, execute [`run_helper_process`] and return `true`.
///
/// Packaged hosts should call this (or [`maybe_run_helper_from_args`]) at the very top of
/// `main()` before initializing any GUI or normal application subsystems:
///
/// ```no_run
/// if vst3_host::maybe_run_helper_with_args(&["--internal-vst3-helper"]) {
///     return;
/// }
/// // Normal application startup...
/// ```
pub fn maybe_run_helper_with_args(expected_args: &[&str]) -> bool {
    if should_run_helper_for_args(std::env::args_os(), expected_args) {
        run_helper_process();
        true
    } else {
        false
    }
}

/// Inspect `std::env::args_os()` for [`DEFAULT_SELF_HOSTED_HELPER_ARG`] and, if matched,
/// execute [`run_helper_process`] and return `true`.
///
/// ```no_run
/// if vst3_host::maybe_run_helper_from_args() {
///     return;
/// }
/// // Normal application startup...
/// ```
pub fn maybe_run_helper_from_args() -> bool {
    maybe_run_helper_with_args(&[DEFAULT_SELF_HOSTED_HELPER_ARG])
}

/// Run the isolated VST3 helper protocol loop in the current process until
/// [`HostCommand::Shutdown`], `stdin` EOF, or a failed startup handshake.
///
/// Both the standalone `vst3-host-helper` sidecar binary and packaged hosts using
/// self-hosted re-exec mode delegate to this entry point so both paths share one identical
/// protocol implementation.
pub fn run_helper_process() {
    helper_runtime::run();
}

/// Reusable helper process runtime shared by `vst3-host-helper` and self-hosted binaries.
mod helper_runtime {
    use super::{
        HostCommand, HostResponse, ProtocolChannel, PROCESS_ISOLATION_CAPABILITIES,
        PROCESS_ISOLATION_PROTOCOL_VERSION,
    };
    use crate::{audio::AudioBuffers, Plugin, Vst3Host};
    use std::io::{self, BufRead, Write};
    use std::sync::{Arc, Mutex};

    /// Active loaded plugin handle shared with [`crate::PluginWindow`] and audio workers.
    type ActivePlugin = Arc<Mutex<Plugin>>;

    /// Loaded plugin slot shared between the control/GUI main thread, stdin worker, and
    /// optional shared-memory realtime audio worker.
    type SharedPlugin = Arc<Mutex<Option<ActivePlugin>>>;

    /// Opt out of Windows 11 EcoQoS background power throttling for the helper process.
    ///
    /// A windowless helper running DSP in isolation can otherwise be parked on efficiency cores
    /// by the Windows scheduler, causing audio dropouts. Best-effort and safe on older Windows
    /// versions where `SetProcessInformation` is absent.
    #[cfg(target_os = "windows")]
    fn disable_windows_eco_qos() {
        use std::ffi::c_void;
        use winapi::shared::minwindef::{BOOL, DWORD, FARPROC};
        use winapi::um::libloaderapi::{GetModuleHandleW, GetProcAddress};
        use winapi::um::processthreadsapi::GetCurrentProcess;
        use winapi::um::winnt::HANDLE;

        const PROCESS_POWER_THROTTLING: u32 = 4;
        const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
        const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 1;

        #[repr(C)]
        struct ProcessPowerThrottlingState {
            version: u32,
            control_mask: u32,
            state_mask: u32,
        }

        type SetProcessInformationFn =
            unsafe extern "system" fn(HANDLE, u32, *mut c_void, DWORD) -> BOOL;

        // SAFETY: Dynamically resolves the standard kernel32 export with matching ABI and passes
        // a valid `ProcessPowerThrottlingState` pointer for the current process pseudo-handle.
        unsafe {
            let kernel32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
            let module = GetModuleHandleW(kernel32.as_ptr());
            if module.is_null() {
                return;
            }
            let sym = GetProcAddress(module, c"SetProcessInformation".as_ptr());
            if sym.is_null() {
                return;
            }
            let set_process_info: SetProcessInformationFn =
                std::mem::transmute::<FARPROC, SetProcessInformationFn>(sym);
            let mut state = ProcessPowerThrottlingState {
                version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                state_mask: 0,
            };
            let _ = set_process_info(
                GetCurrentProcess(),
                PROCESS_POWER_THROTTLING,
                &mut state as *mut _ as *mut c_void,
                std::mem::size_of::<ProcessPowerThrottlingState>() as DWORD,
            );
        }
    }

    pub(super) fn run() {
        #[cfg(target_os = "windows")]
        disable_windows_eco_qos();

        // Before anything else — certainly before a plugin binary is loaded and can run its own
        // code — take the protocol channel away from stdout. A hosted plugin shares this
        // process's descriptors and third-party plugins do print; on the shared stdout a single
        // `printf` line would be read by the host as a response and desynchronise every later
        // command from its reply.
        let protocol = ProtocolChannel::claim();

        eprintln!("VST3 Host Helper Process Started");

        let plugin: SharedPlugin = Arc::new(Mutex::new(None));

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            desktop::run(plugin, protocol);
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            // No desktop UI run loop available: process commands on this thread directly.
            let mut protocol = protocol;
            let stdin = io::stdin();
            let mut sample_rate = 44100.0;
            let mut negotiated = false;
            #[cfg(feature = "process-isolation")]
            let mut rt_worker: Option<RealtimeWorkerHandle> = None;

            for line in stdin.lock().lines() {
                let command = match parse_line(line, negotiated, &mut protocol) {
                    ParseLineOutcome::Command(cmd) => cmd,
                    ParseLineOutcome::Skip => continue,
                    ParseLineOutcome::Exit => break,
                };
                let command = match gate_command(command, &mut negotiated, &mut protocol) {
                    GateAction::Proceed(cmd) => cmd,
                    GateAction::Handled => continue,
                    GateAction::Exit => break,
                };
                if matches!(command, HostCommand::Shutdown) {
                    eprintln!("Shutting down helper process");
                    break;
                }
                #[cfg(feature = "process-isolation")]
                let response = match command {
                    HostCommand::AttachRealtimeTransport {
                        descriptor,
                        config,
                        generation,
                    } => {
                        rt_worker = None;
                        match RealtimeWorkerHandle::attach(
                            Arc::clone(&plugin),
                            descriptor,
                            config,
                            generation,
                        ) {
                            Ok(worker) => {
                                rt_worker = Some(worker);
                                HostResponse::RealtimeTransportAttached { generation }
                            }
                            Err(message) => HostResponse::Error { message },
                        }
                    }
                    HostCommand::DetachRealtimeTransport => {
                        rt_worker = None;
                        HostResponse::Success {
                            message: "realtime transport detached".to_string(),
                        }
                    }
                    other => {
                        if matches!(
                            other,
                            HostCommand::LoadPlugin { .. } | HostCommand::UnloadPlugin
                        ) {
                            rt_worker = None;
                        }
                        handle(other, &plugin, &mut sample_rate)
                    }
                };
                #[cfg(not(feature = "process-isolation"))]
                let response = handle(command, &plugin, &mut sample_rate);
                respond(&mut protocol, &response);
            }
            #[cfg(feature = "process-isolation")]
            drop(rt_worker);
        }
    }

    enum ParseLineOutcome {
        Command(HostCommand),
        Skip,
        Exit,
    }

    enum GateAction {
        Proceed(HostCommand),
        Handled,
        Exit,
    }

    fn validate_hello(
        protocol_version: u32,
        required_capabilities: u32,
    ) -> Result<HostResponse, String> {
        if protocol_version != PROCESS_ISOLATION_PROTOCOL_VERSION {
            return Err(format!(
                "VST3 helper protocol mismatch: host requested version {protocol_version}, helper speaks version {PROCESS_ISOLATION_PROTOCOL_VERSION}"
            ));
        }
        let missing = required_capabilities & !PROCESS_ISOLATION_CAPABILITIES;
        if missing != 0 {
            return Err(format!(
                "VST3 helper protocol mismatch: host requires unsupported capabilities {missing:#x}"
            ));
        }
        Ok(HostResponse::Hello {
            protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
            capabilities: PROCESS_ISOLATION_CAPABILITIES,
        })
    }

    /// Enforce the mandatory startup handshake before any plugin command executes.
    fn gate_command(
        command: HostCommand,
        negotiated: &mut bool,
        protocol: &mut ProtocolChannel,
    ) -> GateAction {
        match command {
            HostCommand::Hello {
                protocol_version,
                required_capabilities,
            } => match validate_hello(protocol_version, required_capabilities) {
                Ok(response) => {
                    *negotiated = true;
                    respond(protocol, &response);
                    GateAction::Handled
                }
                Err(message) => {
                    respond(protocol, &HostResponse::Error { message });
                    GateAction::Exit
                }
            },
            HostCommand::Shutdown if !*negotiated => GateAction::Exit,
            _ if !*negotiated => {
                respond(
                    protocol,
                    &HostResponse::Error {
                        message: format!(
                            "VST3 helper protocol mismatch: missing version {PROCESS_ISOLATION_PROTOCOL_VERSION} handshake from legacy or incompatible host"
                        ),
                    },
                );
                GateAction::Exit
            }
            other => GateAction::Proceed(other),
        }
    }

    fn extract_unknown_command_name(trimmed: &str, err: &serde_json::Error) -> Option<String> {
        if !err.to_string().contains("unknown variant") {
            return None;
        }
        match serde_json::from_str::<serde_json::Value>(trimmed).ok()? {
            serde_json::Value::String(name) => Some(name),
            serde_json::Value::Object(map) if map.len() == 1 => map.keys().next().cloned(),
            _ => None,
        }
    }

    /// Parse one stdin line into a command, reporting unsupported commands and invalid lines.
    fn parse_line(
        line: io::Result<String>,
        negotiated: bool,
        protocol: &mut ProtocolChannel,
    ) -> ParseLineOutcome {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                eprintln!("Failed to read line: {e}");
                return ParseLineOutcome::Skip;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return ParseLineOutcome::Skip;
        }
        match serde_json::from_str::<HostCommand>(trimmed) {
            Ok(cmd) => ParseLineOutcome::Command(cmd),
            Err(e) => {
                if !negotiated {
                    respond(
                        protocol,
                        &HostResponse::Error {
                            message: format!(
                                "VST3 helper protocol mismatch: invalid command before version {PROCESS_ISOLATION_PROTOCOL_VERSION} handshake: {e}"
                            ),
                        },
                    );
                    return ParseLineOutcome::Exit;
                }
                if let Some(command) = extract_unknown_command_name(trimmed, &e) {
                    respond(
                        protocol,
                        &HostResponse::UnsupportedCommand {
                            command,
                            message: format!("Unsupported helper command: {e}"),
                        },
                    );
                } else {
                    respond(
                        protocol,
                        &HostResponse::Error {
                            message: format!("Invalid command: {e}"),
                        },
                    );
                }
                ParseLineOutcome::Skip
            }
        }
    }

    fn respond(protocol: &mut ProtocolChannel, response: &HostResponse) {
        if let Ok(json) = serde_json::to_string(response) {
            let _ = writeln!(protocol, "{json}");
            let _ = protocol.flush();
        }
    }

    fn err<E: std::fmt::Display>(prefix: &str, e: E) -> HostResponse {
        HostResponse::Error {
            message: format!("{prefix}: {e}"),
        }
    }

    fn midi_err(prefix: &str, e: crate::Error) -> HostResponse {
        match e {
            crate::Error::MidiQueueFull => HostResponse::MidiQueueFull,
            other => err(prefix, other),
        }
    }

    /// A controller/lifecycle request to execute on the main/UI thread.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    struct MainRequest {
        command: HostCommand,
        reply: std::sync::mpsc::Sender<HostResponse>,
    }

    fn active_plugin(p: &SharedPlugin) -> Result<ActivePlugin, String> {
        let guard = p.lock().map_err(|_| "plugin lock poisoned".to_string())?;
        guard
            .as_ref()
            .cloned()
            .ok_or_else(|| "No plugin loaded".to_string())
    }

    /// Handle non-GUI commands against the shared plugin. Desktop main loops handle GUI and
    /// realtime-transport lifecycle commands.
    fn handle(command: HostCommand, plugin: &SharedPlugin, sample_rate: &mut f64) -> HostResponse {
        // Convenience: run a closure against the loaded plugin or report "no plugin".
        fn with<F: FnOnce(&mut Plugin) -> HostResponse>(p: &SharedPlugin, f: F) -> HostResponse {
            let active = match active_plugin(p) {
                Ok(a) => a,
                Err(message) => return HostResponse::Error { message },
            };
            let mut guard = match active.lock() {
                Ok(g) => g,
                Err(_) => {
                    return HostResponse::Error {
                        message: "plugin lock poisoned".to_string(),
                    }
                }
            };
            f(&mut guard)
        }

        match command {
            HostCommand::Hello {
                protocol_version,
                required_capabilities,
            } => match validate_hello(protocol_version, required_capabilities) {
                Ok(response) => response,
                Err(message) => HostResponse::Error { message },
            },
            HostCommand::MidiControllerAssignments { direction } => {
                with(plugin, |p| match p.midi_controller_assignments(direction) {
                    Ok(assignments) => HostResponse::MidiControllerAssignments { assignments },
                    Err(e) => err("MidiControllerAssignments", e),
                })
            }
            HostCommand::SendMidiControllerAt {
                bus,
                channel,
                controller,
                value,
                sample_offset,
            } => with(plugin, |p| {
                match p.send_midi_controller_at(bus, channel, controller, value, sample_offset) {
                    Ok(()) => HostResponse::Success {
                        message: "send_midi_controller_at".into(),
                    },
                    Err(e) => err("SendMidiControllerAt", e),
                }
            }),
            HostCommand::NotifyLiveMidiController {
                bus,
                channel,
                controller,
            } => with(plugin, |p| {
                match p.notify_live_midi_controller(bus, channel, controller) {
                    Ok(accepted) => HostResponse::NotifyLiveMidiController { accepted },
                    Err(e) => err("NotifyLiveMidiController", e),
                }
            }),
            HostCommand::SendLiveMidiEvent { event } => {
                with(plugin, |p| match p.send_live_midi_event(event) {
                    Ok(()) => HostResponse::Success {
                        message: "send_live_midi_event".into(),
                    },
                    Err(e) => err("SendLiveMidiEvent", e),
                })
            }
            HostCommand::Keyswitches { bus, channel } => {
                with(plugin, |p| match p.keyswitches(bus, channel) {
                    Ok(keyswitches) => HostResponse::Keyswitches { keyswitches },
                    Err(e) => err("Keyswitches", e),
                })
            }
            HostCommand::SetTransportPosition { position } => {
                with(plugin, |p| match p.set_transport_position(position) {
                    Ok(()) => HostResponse::Success {
                        message: "transport positioned".into(),
                    },
                    Err(e) => err("SetTransportPosition", e),
                })
            }
            HostCommand::TransportPosition => with(plugin, |p| match p.transport_position() {
                Ok(position) => HostResponse::TransportPosition { position },
                Err(e) => err("TransportPosition", e),
            }),
            HostCommand::SetTransportState { state } => {
                with(plugin, |p| match p.set_transport_state(state) {
                    Ok(()) => HostResponse::Success {
                        message: "transport state set".into(),
                    },
                    Err(e) => err("SetTransportState", e),
                })
            }
            HostCommand::TransportState => with(plugin, |p| match p.transport_state() {
                Ok(state) => HostResponse::TransportState { state },
                Err(e) => err("TransportState", e),
            }),
            HostCommand::ContinuousTimeSamples => {
                with(plugin, |p| match p.continuous_time_samples() {
                    Ok(samples) => HostResponse::ContinuousTimeSamples { samples },
                    Err(e) => err("ContinuousTimeSamples", e),
                })
            }
            HostCommand::SetRecording { recording } => {
                with(plugin, |p| match p.set_recording(recording) {
                    Ok(()) => HostResponse::Success {
                        message: "recording state set".into(),
                    },
                    Err(e) => err("SetRecording", e),
                })
            }
            HostCommand::SetCycle { active, cycle } => {
                with(plugin, |p| match p.set_cycle(active, cycle) {
                    Ok(()) => HostResponse::Success {
                        message: "cycle state set".into(),
                    },
                    Err(e) => err("SetCycle", e),
                })
            }
            HostCommand::SetBarPosition { bar_position_music } => {
                with(plugin, |p| match p.set_bar_position(bar_position_music) {
                    Ok(()) => HostResponse::Success {
                        message: "bar position set".into(),
                    },
                    Err(e) => err("SetBarPosition", e),
                })
            }
            HostCommand::LoadPlugin {
                path,
                sample_rate: sr,
                block_size,
                tempo,
                time_sig_numerator,
                time_sig_denominator,
                class_id,
            } => {
                *sample_rate = sr;
                let mut host = match Vst3Host::builder()
                    .sample_rate(sr)
                    .block_size(block_size as usize)
                    .tempo(tempo)
                    .time_signature(time_sig_numerator, time_sig_denominator)
                    .build()
                {
                    Ok(h) => h,
                    Err(e) => return err("Failed to build host", e),
                };
                let loaded = match class_id {
                    Some(class_id) => host.load_plugin_class(&path, &class_id),
                    None => host.load_plugin(&path),
                };
                match loaded {
                    Ok(p) => {
                        let info = p.info().clone();
                        let compatibility = p.class_compatibility().to_vec();
                        let output_channels = p.output_channel_count() as i32;
                        let mut guard = match plugin.lock() {
                            Ok(g) => g,
                            Err(_) => {
                                return HostResponse::Error {
                                    message: "plugin lock poisoned".to_string(),
                                }
                            }
                        };
                        *guard = Some(Arc::new(Mutex::new(p)));
                        HostResponse::PluginInfo {
                            vendor: info.vendor,
                            name: info.name,
                            version: info.version,
                            category: info.category,
                            uid: info.uid,
                            has_gui: info.has_gui,
                            audio_inputs: info.audio_inputs as i32,
                            audio_outputs: info.audio_outputs as i32,
                            output_channels,
                            has_midi_input: info.has_midi_input,
                            has_midi_output: info.has_midi_output,
                            compatibility,
                        }
                    }
                    Err(e) => err("Failed to load plugin", e),
                }
            }
            HostCommand::UnloadPlugin => match plugin.lock() {
                Ok(mut guard) => {
                    *guard = None;
                    HostResponse::Success {
                        message: "Plugin unloaded".to_string(),
                    }
                }
                Err(_) => HostResponse::Error {
                    message: "plugin lock poisoned".to_string(),
                },
            },
            HostCommand::StartProcessing => with(plugin, |p| match p.start_processing() {
                Ok(()) => HostResponse::Success {
                    message: "processing started".to_string(),
                },
                Err(e) => err("StartProcessing", e),
            }),
            HostCommand::StopProcessing => with(plugin, |p| match p.stop_processing() {
                Ok(()) => HostResponse::Success {
                    message: "processing stopped".to_string(),
                },
                Err(e) => err("StopProcessing", e),
            }),
            HostCommand::ResetProcessing => with(plugin, |p| match p.reset_processing() {
                Ok(()) => HostResponse::Success {
                    message: "processing reset".to_string(),
                },
                Err(e) => err("ResetProcessing", e),
            }),
            HostCommand::Reconfigure {
                sample_rate: sr,
                block_size,
            } => with(plugin, |p| match p.reconfigure(sr, block_size as usize) {
                Ok(()) => {
                    *sample_rate = sr;
                    HostResponse::Success {
                        message: "reconfigured".to_string(),
                    }
                }
                Err(e) => err("Reconfigure", e),
            }),
            HostCommand::SetProcessMode { mode } => {
                with(plugin, |p| match p.set_process_mode(mode) {
                    Ok(()) => HostResponse::Success {
                        message: "process mode set".to_string(),
                    },
                    Err(e) => err("SetProcessMode", e),
                })
            }
            HostCommand::SetParameter { id, value } => {
                with(plugin, |p| match p.set_parameter(id, value) {
                    Ok(()) => HostResponse::Success {
                        message: "parameter set".to_string(),
                    },
                    Err(e) => err("SetParameter", e),
                })
            }
            HostCommand::SetParameterAt { id, value, offset } => {
                with(plugin, |p| match p.set_parameter_at(id, value, offset) {
                    Ok(()) => HostResponse::Success {
                        message: "parameter scheduled".to_string(),
                    },
                    Err(e) => err("SetParameterAt", e),
                })
            }
            HostCommand::SetParameterBatch { changes } => {
                with(plugin, |p| match p.set_parameter_batch(&changes) {
                    Ok(()) => HostResponse::Success {
                        message: "parameter batch scheduled".to_string(),
                    },
                    Err(e) => err("SetParameterBatch", e),
                })
            }
            HostCommand::SetTempo { bpm } => with(plugin, |p| match p.set_tempo(bpm) {
                Ok(()) => HostResponse::Success {
                    message: "tempo set".to_string(),
                },
                Err(e) => err("SetTempo", e),
            }),
            HostCommand::SetTimeSignature {
                numerator,
                denominator,
            } => with(plugin, |p| {
                match p.set_time_signature(numerator, denominator) {
                    Ok(()) => HostResponse::Success {
                        message: "time signature set".to_string(),
                    },
                    Err(e) => err("SetTimeSignature", e),
                }
            }),
            HostCommand::SetPlaying { playing } => with(plugin, |p| match p.set_playing(playing) {
                Ok(()) => HostResponse::Success {
                    message: "playing state set".to_string(),
                },
                Err(e) => err("SetPlaying", e),
            }),
            HostCommand::GetParameter { id } => with(plugin, |p| match p.get_parameter(id) {
                Ok(value) => HostResponse::ParameterValue { value },
                Err(e) => err("GetParameter", e),
            }),
            HostCommand::GetAllParameters => with(plugin, |p| match p.get_parameters() {
                Ok(params) => HostResponse::Parameters { params },
                Err(e) => err("GetAllParameters", e),
            }),
            HostCommand::FormatParameter { id, normalized } => {
                with(plugin, |p| match p.format_parameter(id, normalized) {
                    Ok(value) => HostResponse::ParameterString { value },
                    Err(e) => err("FormatParameter", e),
                })
            }
            HostCommand::SendMidi { event } => with(plugin, |p| match p.send_midi_event(event) {
                Ok(()) => HostResponse::Success {
                    message: "midi sent".to_string(),
                },
                Err(e) => midi_err("SendMidi", e),
            }),
            HostCommand::SendMidiAt {
                event,
                sample_offset,
            } => with(plugin, |p| {
                match p.send_midi_event_at(event, sample_offset) {
                    Ok(()) => HostResponse::Success {
                        message: "midi sent".to_string(),
                    },
                    Err(e) => midi_err("SendMidiAt", e),
                }
            }),
            HostCommand::SendMidiNoteTunedAt {
                channel,
                note,
                velocity,
                tuning_cents,
                sample_offset,
            } => with(plugin, |p| {
                let Some(ch) = crate::MidiChannel::from_index(channel) else {
                    return HostResponse::Error {
                        message: format!("SendMidiNoteTunedAt: invalid channel index {channel}"),
                    };
                };
                match p.send_midi_note_tuned_at(note, velocity, ch, tuning_cents, sample_offset) {
                    Ok(()) => HostResponse::Success {
                        message: "tuned midi note sent".to_string(),
                    },
                    Err(e) => midi_err("SendMidiNoteTunedAt", e),
                }
            }),
            HostCommand::SendPluginEvent { event } => {
                with(plugin, |p| match p.send_plugin_event(event) {
                    Ok(()) => HostResponse::Success {
                        message: "plugin event sent".to_string(),
                    },
                    Err(e) => midi_err("SendPluginEvent", e),
                })
            }
            HostCommand::MidiPanic => with(plugin, |p| match p.midi_panic() {
                Ok(()) => HostResponse::Success {
                    message: "MIDI panic queued".to_string(),
                },
                Err(e) => midi_err("MidiPanic", e),
            }),
            HostCommand::SetBusActive {
                media_type,
                direction,
                bus_index,
                active,
            } => with(plugin, |p| {
                match p.set_bus_active(media_type, direction, bus_index, active) {
                    Ok(()) => HostResponse::Success {
                        message: "bus activation set".to_string(),
                    },
                    Err(e) => err("SetBusActive", e),
                }
            }),
            HostCommand::BusArrangements => with(plugin, |p| match p.bus_arrangements() {
                Ok(arrangements) => HostResponse::BusArrangements { arrangements },
                Err(e) => err("BusArrangements", e),
            }),
            HostCommand::SetBusArrangements { inputs, outputs } => with(plugin, |p| {
                match p.set_bus_arrangements(&inputs, &outputs) {
                    Ok(()) => HostResponse::Success {
                        message: "bus arrangements set".to_string(),
                    },
                    Err(e) => err("SetBusArrangements", e),
                }
            }),
            HostCommand::GetUnits => with(plugin, |p| match p.get_units() {
                Ok(units) => HostResponse::Units { units },
                Err(e) => err("GetUnits", e),
            }),
            HostCommand::GetSelectedUnit => with(plugin, |p| match p.selected_unit() {
                Ok(unit_id) => HostResponse::SelectedUnit { unit_id },
                Err(e) => err("GetSelectedUnit", e),
            }),
            HostCommand::SelectUnit { unit_id } => with(plugin, |p| match p.select_unit(unit_id) {
                Ok(()) => HostResponse::Success {
                    message: "unit selected".to_string(),
                },
                Err(e) => err("SelectUnit", e),
            }),
            HostCommand::ProgramPitchNames {
                program_list_id,
                program_index,
            } => with(plugin, |p| {
                match p.program_pitch_names(program_list_id, program_index) {
                    Ok(names) => HostResponse::ProgramPitchNames { names },
                    Err(e) => err("ProgramPitchNames", e),
                }
            }),
            HostCommand::GetProgramData {
                program_list_id,
                program_index,
            } => with(plugin, |p| {
                match p.get_program_data(program_list_id, program_index) {
                    Ok(data) => HostResponse::OpaqueData {
                        supported: data.is_some(),
                        data: data.unwrap_or_default(),
                    },
                    Err(e) => err("GetProgramData", e),
                }
            }),
            HostCommand::SetProgramData {
                program_list_id,
                program_index,
                data,
            } => with(plugin, |p| {
                match p.set_program_data(program_list_id, program_index, &data) {
                    Ok(()) => HostResponse::Success {
                        message: "program data restored".to_string(),
                    },
                    Err(e) => err("SetProgramData", e),
                }
            }),
            HostCommand::GetUnitData { unit_id } => {
                with(plugin, |p| match p.get_unit_data(unit_id) {
                    Ok(data) => HostResponse::OpaqueData {
                        supported: data.is_some(),
                        data: data.unwrap_or_default(),
                    },
                    Err(e) => err("GetUnitData", e),
                })
            }
            HostCommand::SetUnitData { unit_id, data } => {
                with(plugin, |p| match p.set_unit_data(unit_id, &data) {
                    Ok(()) => HostResponse::Success {
                        message: "unit data restored".to_string(),
                    },
                    Err(e) => err("SetUnitData", e),
                })
            }
            HostCommand::BeginHostEdit { parameter_id } => {
                with(plugin, |p| match p.begin_host_edit(parameter_id) {
                    Ok(()) => HostResponse::Success {
                        message: "host edit begun".to_string(),
                    },
                    Err(e) => err("BeginHostEdit", e),
                })
            }
            HostCommand::EndHostEdit { parameter_id } => {
                with(plugin, |p| match p.end_host_edit(parameter_id) {
                    Ok(()) => HostResponse::Success {
                        message: "host edit ended".to_string(),
                    },
                    Err(e) => err("EndHostEdit", e),
                })
            }
            HostCommand::SendMidiLearn {
                bus,
                channel,
                controller,
            } => with(plugin, |p| {
                match p.send_midi_learn(bus, channel, controller) {
                    Ok(()) => HostResponse::Success {
                        message: "MIDI learn notified".to_string(),
                    },
                    Err(e) => err("SendMidiLearn", e),
                }
            }),
            HostCommand::SetAutomationState { state } => {
                with(plugin, |p| match p.set_automation_state(state) {
                    Ok(()) => HostResponse::Success {
                        message: "automation state set".to_string(),
                    },
                    Err(e) => err("SetAutomationState", e),
                })
            }
            HostCommand::RemapParameterId {
                old_plugin_uid,
                old_param_id,
            } => with(plugin, |p| {
                match p.remap_parameter_id(&old_plugin_uid, old_param_id) {
                    Ok(id) => HostResponse::RemappedParameter { id },
                    Err(e) => err("RemapParameterId", e),
                }
            }),
            HostCommand::LatencySamples => with(plugin, |p| HostResponse::LatencySamples {
                samples: p.latency_samples(),
            }),
            HostCommand::TailSamples => with(plugin, |p| HostResponse::TailSamples {
                samples: p.tail_samples(),
            }),
            HostCommand::MidiCcToParameter { bus, channel, cc } => {
                with(plugin, |p| HostResponse::MidiParameterMapping {
                    id: p.midi_cc_to_parameter(bus, channel, cc),
                })
            }
            HostCommand::Process { inputs, frames } => {
                let sr = *sample_rate;
                with(plugin, |p| {
                    let out_channels = p.output_channel_count().max(1);
                    let mut buffers = AudioBuffers {
                        inputs,
                        outputs: vec![vec![0.0; frames as usize]; out_channels],
                        sample_rate: sr,
                        block_size: frames as usize,
                    };
                    match p.process_audio(&mut buffers) {
                        Ok(()) => HostResponse::AudioOutput {
                            outputs: buffers.outputs,
                            output_events: p.take_output_events(),
                        },
                        Err(e) => err("Process", e),
                    }
                })
            }
            HostCommand::ProcessBuses {
                inputs,
                outputs,
                frames,
            } => {
                if inputs.len() > 256
                    || outputs.len() > 256
                    || frames as usize > (1 << 20)
                    || outputs.iter().any(|bus| bus.channel_count > 256)
                {
                    return HostResponse::Error {
                        message: "ProcessBuses: bus shape exceeds wire limits".to_string(),
                    };
                }
                let sr = *sample_rate;
                with(plugin, |p| {
                    let mut buffers = crate::BusAudioBuffers {
                        inputs,
                        outputs: outputs
                            .iter()
                            .map(|config| {
                                crate::AudioBusBuffer::new(
                                    config.channel_count,
                                    frames as usize,
                                    config.active,
                                )
                            })
                            .collect(),
                        sample_rate: sr,
                        block_size: frames as usize,
                    };
                    match p.process_bus_audio(&mut buffers) {
                        Ok(()) => HostResponse::BusAudioOutput {
                            outputs: buffers.outputs,
                            output_events: p.take_output_events(),
                        },
                        Err(e) => err("ProcessBuses", e),
                    }
                })
            }
            HostCommand::AudioBusLayout => with(plugin, |p| match p.audio_bus_layout() {
                Ok(layout) => HostResponse::AudioBusLayout { layout },
                Err(e) => err("AudioBusLayout", e),
            }),
            HostCommand::SaveState => with(plugin, |p| match p.save_state() {
                Ok(data) => HostResponse::State { data },
                Err(e) => err("SaveState", e),
            }),
            HostCommand::LoadState { data, context } => with(plugin, |p| {
                match p.load_state_with_context(&data, &context) {
                    Ok(()) => HostResponse::Success {
                        message: "state restored".to_string(),
                    },
                    Err(e) => err("LoadState", e),
                }
            }),
            HostCommand::NoteOn {
                channel,
                note,
                velocity,
                sample_offset,
                tuning_cents,
            } => with(plugin, |p| {
                let Some(ch) = crate::MidiChannel::from_index(channel) else {
                    return HostResponse::Error {
                        message: format!("NoteOn: invalid channel index {channel}"),
                    };
                };
                match p.note_on_tuned_at(ch, note, velocity, tuning_cents, sample_offset) {
                    Ok(id) => HostResponse::NoteStarted { note_id: id.raw() },
                    Err(e) => midi_err("NoteOn", e),
                }
            }),
            HostCommand::NoteOff {
                note_id,
                sample_offset,
            } => with(plugin, |p| {
                match p.note_off_at(crate::NoteId::from_raw(note_id), sample_offset) {
                    Ok(()) => HostResponse::Success {
                        message: "note off".to_string(),
                    },
                    Err(e) => midi_err("NoteOff", e),
                }
            }),
            HostCommand::SendNoteExpression {
                note_id,
                kind,
                value,
                sample_offset,
            } => with(plugin, |p| {
                match p.send_note_expression_at(
                    crate::NoteId::from_raw(note_id),
                    kind,
                    value,
                    sample_offset,
                ) {
                    Ok(()) => HostResponse::Success {
                        message: "note expression sent".to_string(),
                    },
                    Err(e) => midi_err("SendNoteExpression", e),
                }
            }),
            HostCommand::NoteExpressions { bus: _, channel: _ } => {
                with(plugin, |p| match p.note_expressions() {
                    Ok(expressions) => HostResponse::NoteExpressions { expressions },
                    Err(e) => err("NoteExpressions", e),
                })
            }
            HostCommand::SelectProgram {
                unit_id,
                program_index,
            } => with(plugin, |p| match p.select_program(unit_id, program_index) {
                Ok(()) => HostResponse::Success {
                    message: "program selected".to_string(),
                },
                Err(e) => err("SelectProgram", e),
            }),
            HostCommand::TakeParameterEdits => with(plugin, |p| HostResponse::ParameterEdits {
                edits: p.take_parameter_edits(),
            }),
            HostCommand::TakeParameterChanges => with(plugin, |p| HostResponse::ParameterChanges {
                changes: p.get_parameter_changes(),
            }),
            HostCommand::TakeHostNotifications => {
                with(plugin, |p| HostResponse::HostNotifications {
                    notifications: p.take_host_notifications(),
                })
            }
            HostCommand::TakeDataExchangeBlocks => {
                with(plugin, |p| HostResponse::DataExchangeBlocks {
                    blocks: p.take_data_exchange_blocks(),
                })
            }
            HostCommand::ExecuteContextMenuItem { menu_id, item_id } => with(plugin, |p| {
                match p.execute_context_menu_item(menu_id, item_id) {
                    Ok(()) => HostResponse::Success {
                        message: "context-menu item executed".to_string(),
                    },
                    Err(error) => err("ExecuteContextMenuItem", error),
                }
            }),
            HostCommand::DismissContextMenu { menu_id } => {
                with(plugin, |p| match p.dismiss_context_menu(menu_id) {
                    Ok(()) => HostResponse::Success {
                        message: "context menu dismissed".to_string(),
                    },
                    Err(error) => err("DismissContextMenu", error),
                })
            }
            HostCommand::TakeRestartFlags => with(plugin, |p| HostResponse::RestartFlags {
                bits: p.take_restart_flags().bits(),
            }),
            HostCommand::ServiceHostRequests => with(plugin, |p| match p.service_host_requests() {
                Ok(flags) => HostResponse::RestartFlags { bits: flags.bits() },
                Err(error) => err("ServiceHostRequests", error),
            }),
            HostCommand::CreateGui => HostResponse::UnsupportedCommand {
                command: "CreateGui".to_string(),
                message: "GUI commands are not supported on this platform".to_string(),
            },
            HostCommand::CloseGui => HostResponse::UnsupportedCommand {
                command: "CloseGui".to_string(),
                message: "GUI commands are not supported on this platform".to_string(),
            },
            HostCommand::ResizeGui { .. } => HostResponse::UnsupportedCommand {
                command: "ResizeGui".to_string(),
                message: "GUI commands are not supported on this platform".to_string(),
            },
            HostCommand::FocusGui => HostResponse::UnsupportedCommand {
                command: "FocusGui".to_string(),
                message: "GUI commands are not supported on this platform".to_string(),
            },
            HostCommand::QueryGuiState => HostResponse::UnsupportedCommand {
                command: "QueryGuiState".to_string(),
                message: "GUI commands are not supported on this platform".to_string(),
            },
            HostCommand::ServiceGui => HostResponse::UnsupportedCommand {
                command: "ServiceGui".to_string(),
                message: "GUI commands are not supported on this platform".to_string(),
            },
            #[cfg(feature = "process-isolation")]
            HostCommand::AttachRealtimeTransport { .. } => HostResponse::UnsupportedCommand {
                command: "AttachRealtimeTransport".to_string(),
                message: "Realtime shared-memory transport requires helper dispatcher".to_string(),
            },
            #[cfg(feature = "process-isolation")]
            HostCommand::DetachRealtimeTransport => HostResponse::UnsupportedCommand {
                command: "DetachRealtimeTransport".to_string(),
                message: "Realtime shared-memory transport requires helper dispatcher".to_string(),
            },
            HostCommand::Shutdown => HostResponse::Success {
                message: "shutting down".to_string(),
            },
        }
    }

    /// Dedicated helper audio worker driving the bounded shared-memory realtime transport.
    #[cfg(feature = "process-isolation")]
    struct RealtimeWorkerHandle {
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(feature = "process-isolation")]
    impl RealtimeWorkerHandle {
        fn attach(
            plugin: SharedPlugin,
            descriptor: crate::realtime_ipc::RealtimeTransportDescriptor,
            config: crate::realtime_ipc::RealtimeTransportConfig,
            generation: u64,
        ) -> Result<Self, String> {
            use crate::realtime_ipc::{
                RealtimeAudioServer, RealtimeIpcError, ServerPollOutcome, SharedMidiEvent,
                SharedParamChange, RT_FLAG_DRAIN_OUTPUT_PARAMS,
            };
            use std::sync::atomic::{AtomicBool, Ordering};

            let mut server = RealtimeAudioServer::attach(&descriptor, config, generation)
                .map_err(|e| e.to_string())?;
            let max_out_midi = server.layout().config.max_output_midi as usize;
            let max_out_params = server.layout().config.max_output_params as usize;
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);

            let thread = std::thread::Builder::new()
                .name("vst3-helper-rt-ipc".to_string())
                .spawn(move || {
                    while !worker_stop.load(Ordering::Acquire) {
                        match server.poll_and_process(|req, flat, buses, resp| {
                            let active = {
                                let guard = plugin
                                    .lock()
                                    .map_err(|_| RealtimeIpcError::HelperInternalError(-2))?;
                                guard.as_ref().cloned()
                            };
                            let Some(active) = active else {
                                return Err(RealtimeIpcError::NotProcessing);
                            };
                            let mut pl = active
                                .lock()
                                .map_err(|_| RealtimeIpcError::HelperInternalError(-3))?;

                            // Deliver timestamped input MIDI events for this block.
                            for ev in req.input_midi {
                                if ev.is_tuned_note_on() {
                                    if let Some(ch) = crate::MidiChannel::from_index(ev.channel) {
                                        let _ = pl.send_midi_note_tuned_at(
                                            ev.data1,
                                            ev.data2,
                                            ch,
                                            ev.tuning_cents,
                                            ev.sample_offset,
                                        );
                                    }
                                } else if let Some(midi) = ev.to_midi_event() {
                                    let _ = pl.send_midi_event_at(midi, ev.sample_offset);
                                }
                            }

                            // Deliver sample-accurate input parameter changes for this block.
                            for param in req.input_params {
                                let _ =
                                    pl.set_parameter_at(param.id, param.value, param.sample_offset);
                            }

                            // Execute audio processing in-place on pre-allocated buffers.
                            let process_res = if req.is_bus_mode {
                                pl.process_bus_audio(buses)
                            } else {
                                pl.process_audio(flat)
                            };
                            if let Err(error) = process_res {
                                return Err(match error {
                                    crate::Error::NotProcessing => RealtimeIpcError::NotProcessing,
                                    crate::Error::ProcessFailed(code) => {
                                        RealtimeIpcError::ProcessFailed(code)
                                    }
                                    _ => RealtimeIpcError::HelperInternalError(-1),
                                });
                            }

                            // Collect emitted MIDI events without unbounded growth.
                            for ev in pl.take_output_events() {
                                if let Some(encoded) = SharedMidiEvent::from_plugin_event(&ev) {
                                    if resp.output_midi.len() < max_out_midi {
                                        resp.output_midi.push(encoded);
                                    } else {
                                        resp.dropped_output_midi =
                                            resp.dropped_output_midi.saturating_add(1);
                                    }
                                } else {
                                    resp.dropped_output_midi =
                                        resp.dropped_output_midi.saturating_add(1);
                                }
                            }

                            // Optionally drain output parameter changes when requested.
                            if req.flags & RT_FLAG_DRAIN_OUTPUT_PARAMS != 0 {
                                for (id, value) in pl.get_parameter_changes() {
                                    if resp.output_params.len() < max_out_params {
                                        resp.output_params.push(SharedParamChange {
                                            id,
                                            sample_offset: 0,
                                            value,
                                        });
                                    } else {
                                        resp.dropped_output_params =
                                            resp.dropped_output_params.saturating_add(1);
                                    }
                                }
                            }

                            Ok(())
                        }) {
                            ServerPollOutcome::Idle => server.wait_step(),
                            ServerPollOutcome::Processed => {}
                            ServerPollOutcome::Shutdown => break,
                        }
                    }
                    server.detach();
                })
                .map_err(|e| format!("failed to spawn realtime IPC worker: {e}"))?;

            Ok(Self {
                stop,
                thread: Some(thread),
            })
        }
    }

    #[cfg(feature = "process-isolation")]
    impl Drop for RealtimeWorkerHandle {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    /// Unified desktop helper control/GUI loop shared by macOS (AppKit), Windows (Win32),
    /// and Linux (X11/XCB).
    ///
    /// Thread ownership invariants:
    /// - **Main thread** owns platform UI initialization/event pumping, `Plugin` load/unload,
    ///   `ControlLink`, `PluginWindow`, and realtime-transport worker lifecycle.
    /// - **Stdin worker thread** reads JSON commands and owns `ProtocolChannel`. JSON audio
    ///   commands (`Process`, `ProcessBuses`) execute directly on the stdin worker without
    ///   waiting on the UI thread; all other commands forward to the main thread.
    /// - **Realtime IPC worker thread** (optional, when attached) serves shared-memory audio
    ///   blocks concurrently with the UI thread.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    mod desktop {
        use super::*;
        use crate::{ControlLink, PluginWindow};
        use std::sync::mpsc;

        /// Editor window and control-link state owned exclusively by the helper's main/UI thread.
        pub(super) struct HelperGuiState {
            window: Option<PluginWindow>,
            control_link: Option<ControlLink>,
            plugin_name: String,
            closed_by_user: bool,
            last_size: (i32, i32),
            can_resize: bool,
        }

        impl HelperGuiState {
            pub(super) fn new() -> Self {
                Self {
                    window: None,
                    control_link: None,
                    plugin_name: String::new(),
                    closed_by_user: false,
                    last_size: (800, 600),
                    can_resize: false,
                }
            }

            pub(super) fn is_open(&self) -> bool {
                self.window.as_ref().is_some_and(PluginWindow::is_open)
            }

            pub(super) fn on_plugin_loaded(&mut self, plugin: &SharedPlugin) {
                self.close();
                self.control_link = None;
                self.plugin_name.clear();
                self.closed_by_user = false;
                self.last_size = (800, 600);
                self.can_resize = false;

                if let Ok(active) = active_plugin(plugin) {
                    if let Ok(guard) = active.lock() {
                        self.control_link = guard.control_link();
                        self.plugin_name = guard.info().name.clone();
                    }
                }
            }

            pub(super) fn on_plugin_unloaded(&mut self) {
                self.close();
                self.control_link = None;
                self.plugin_name.clear();
                self.closed_by_user = false;
                self.can_resize = false;
            }

            pub(super) fn open(
                &mut self,
                plugin: &SharedPlugin,
            ) -> std::result::Result<(i32, i32), String> {
                let active = active_plugin(plugin)?;

                // Close any existing window cleanly before opening a new one.
                self.close();
                self.closed_by_user = false;

                let link_pair = self
                    .control_link
                    .clone()
                    .map(|link| (link, self.plugin_name.clone()));
                let mut window = PluginWindow::with_link(Arc::clone(&active), link_pair);
                window.open().map_err(|e| e.to_string())?;

                // Query the attached view's actual size and resizability without constructing
                // a throwaway view.
                let size = self
                    .control_link
                    .as_ref()
                    .and_then(ControlLink::editor_size)
                    .and_then(std::result::Result::ok)
                    .or_else(|| {
                        active
                            .lock()
                            .ok()
                            .and_then(|p| p.attached_editor_size().ok().flatten())
                    })
                    .unwrap_or((800, 600));
                let can_resize = active
                    .lock()
                    .ok()
                    .and_then(|p| p.attached_editor_can_resize())
                    .unwrap_or(false);

                self.last_size = size;
                self.can_resize = can_resize;
                self.window = Some(window);
                Ok(size)
            }

            pub(super) fn close(&mut self) {
                if let Some(mut window) = self.window.take() {
                    window.close();
                }
                self.closed_by_user = false;
                self.can_resize = false;
            }

            pub(super) fn resize(
                &mut self,
                plugin: &SharedPlugin,
                width: i32,
                height: i32,
            ) -> std::result::Result<(i32, i32), String> {
                if !self.is_open() {
                    return Err("Plugin editor is not open".to_string());
                }
                let active = active_plugin(plugin)?;
                let mut guard = active
                    .lock()
                    .map_err(|_| "plugin lock poisoned".to_string())?;
                let new_size = guard
                    .resize_editor(width, height)
                    .map_err(|e| e.to_string())?;
                drop(guard);
                self.last_size = new_size;
                self.service();
                Ok(new_size)
            }

            /// Service platform window events, Linux `IRunLoop` timers/fds, `ControlLink`
            /// controller updates, and user-initiated close signaling (`WM_CLOSE` /
            /// `WM_DELETE_WINDOW` / macOS close button) — all without holding the `Plugin`
            /// audio lock.
            pub(super) fn service(&mut self) {
                if let Some(window) = self.window.as_ref() {
                    let _ = window.service_platform_events();
                }
                if let Some(link) = self.control_link.as_ref() {
                    link.service_run_loop();
                    let _ = link.service();
                    if self.window.is_some() {
                        if let Some(Ok(size)) = link.editor_size() {
                            self.last_size = size;
                        }
                    }
                }
                if self
                    .window
                    .as_ref()
                    .is_some_and(PluginWindow::closed_by_user)
                {
                    if let Some(mut window) = self.window.take() {
                        window.close();
                    }
                    self.closed_by_user = true;
                    self.can_resize = false;
                }
            }

            pub(super) fn query_state(&mut self) -> HostResponse {
                self.service();
                let is_open = self.is_open();
                let (width, height) = if is_open { self.last_size } else { (0, 0) };
                HostResponse::GuiState {
                    is_open,
                    closed_by_user: self.closed_by_user,
                    width,
                    height,
                    can_resize: is_open && self.can_resize,
                }
            }
        }

        /// Platform hook called by the shared control dispatcher when an editor opens or is
        /// focused on the main thread.
        pub(super) trait PlatformUiHooks {
            fn on_editor_opened(&mut self) {}
            fn on_editor_focused(&mut self) {}
        }

        /// Dispatch one control/GUI request on the main thread.
        pub(super) fn dispatch_control_request(
            command: HostCommand,
            plugin: &SharedPlugin,
            gui: &mut HelperGuiState,
            #[cfg(feature = "process-isolation")] rt_worker: &mut Option<RealtimeWorkerHandle>,
            sample_rate: &mut f64,
            hooks: &mut impl PlatformUiHooks,
        ) -> HostResponse {
            match command {
                HostCommand::CreateGui => match gui.open(plugin) {
                    Ok((width, height)) => {
                        hooks.on_editor_opened();
                        HostResponse::GuiCreated { width, height }
                    }
                    Err(message) => HostResponse::Error { message },
                },
                HostCommand::CloseGui => {
                    gui.close();
                    HostResponse::Success {
                        message: "editor closed".to_string(),
                    }
                }
                HostCommand::ResizeGui { width, height } => {
                    match gui.resize(plugin, width, height) {
                        Ok((width, height)) => HostResponse::GuiResized { width, height },
                        Err(message) => HostResponse::Error { message },
                    }
                }
                HostCommand::FocusGui => {
                    if !gui.is_open() {
                        HostResponse::Error {
                            message: "Plugin editor is not open".to_string(),
                        }
                    } else {
                        hooks.on_editor_focused();
                        gui.service();
                        HostResponse::Success {
                            message: "editor focused".to_string(),
                        }
                    }
                }
                HostCommand::QueryGuiState | HostCommand::ServiceGui => gui.query_state(),
                #[cfg(feature = "process-isolation")]
                HostCommand::AttachRealtimeTransport {
                    descriptor,
                    config,
                    generation,
                } => {
                    *rt_worker = None;
                    match RealtimeWorkerHandle::attach(
                        Arc::clone(plugin),
                        descriptor,
                        config,
                        generation,
                    ) {
                        Ok(worker) => {
                            *rt_worker = Some(worker);
                            HostResponse::RealtimeTransportAttached { generation }
                        }
                        Err(message) => HostResponse::Error { message },
                    }
                }
                #[cfg(feature = "process-isolation")]
                HostCommand::DetachRealtimeTransport => {
                    *rt_worker = None;
                    HostResponse::Success {
                        message: "realtime transport detached".to_string(),
                    }
                }
                other => {
                    let is_load = matches!(other, HostCommand::LoadPlugin { .. });
                    let is_unload = matches!(other, HostCommand::UnloadPlugin);
                    if is_load || is_unload {
                        #[cfg(feature = "process-isolation")]
                        {
                            *rt_worker = None;
                        }
                        gui.on_plugin_unloaded();
                    }
                    let response = handle(other, plugin, sample_rate);
                    if is_load && matches!(response, HostResponse::PluginInfo { .. }) {
                        gui.on_plugin_loaded(plugin);
                    }
                    response
                }
            }
        }

        /// Spawn the stdin/protocol worker thread. JSON audio commands execute directly on this
        /// thread; all other commands forward to `control_tx` on the main/UI thread.
        pub(super) fn spawn_stdin_worker<F>(
            plugin: SharedPlugin,
            mut protocol: ProtocolChannel,
            control_tx: mpsc::SyncSender<MainRequest>,
            shutdown_tx: mpsc::Sender<()>,
            wake_ui: F,
        ) -> std::thread::JoinHandle<()>
        where
            F: Fn() + Send + 'static,
        {
            std::thread::spawn(move || {
                let stdin = io::stdin();
                let mut sample_rate = 44100.0;
                let mut negotiated = false;
                for line in stdin.lock().lines() {
                    let command = match parse_line(line, negotiated, &mut protocol) {
                        ParseLineOutcome::Command(cmd) => cmd,
                        ParseLineOutcome::Skip => continue,
                        ParseLineOutcome::Exit => {
                            let _ = shutdown_tx.send(());
                            wake_ui();
                            break;
                        }
                    };
                    let command = match gate_command(command, &mut negotiated, &mut protocol) {
                        GateAction::Proceed(cmd) => cmd,
                        GateAction::Handled => continue,
                        GateAction::Exit => {
                            let _ = shutdown_tx.send(());
                            wake_ui();
                            break;
                        }
                    };
                    if matches!(command, HostCommand::Shutdown) {
                        eprintln!("Shutting down helper process");
                        let _ = shutdown_tx.send(());
                        wake_ui();
                        break;
                    }
                    let requested_sample_rate = match &command {
                        HostCommand::LoadPlugin { sample_rate, .. }
                        | HostCommand::Reconfigure { sample_rate, .. } => Some(*sample_rate),
                        _ => None,
                    };
                    let response = if matches!(
                        command,
                        HostCommand::Process { .. } | HostCommand::ProcessBuses { .. }
                    ) {
                        handle(command, &plugin, &mut sample_rate)
                    } else {
                        let (reply, response) = mpsc::channel();
                        if control_tx.send(MainRequest { command, reply }).is_err() {
                            break;
                        }
                        wake_ui();
                        match response.recv() {
                            Ok(response) => response,
                            Err(_) => break,
                        }
                    };
                    if !matches!(response, HostResponse::Error { .. }) {
                        if let Some(sr) = requested_sample_rate {
                            sample_rate = sr;
                        }
                    }
                    respond(&mut protocol, &response);
                }
                let _ = shutdown_tx.send(());
                wake_ui();
            })
        }

        pub(super) fn run(plugin: SharedPlugin, protocol: ProtocolChannel) {
            #[cfg(target_os = "macos")]
            macos::run(plugin, protocol);

            #[cfg(target_os = "windows")]
            windows::run(plugin, protocol);

            #[cfg(target_os = "linux")]
            linux::run(plugin, protocol);
        }

        #[cfg(target_os = "macos")]
        mod macos {
            use super::*;
            use objc2::MainThreadMarker;
            use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
            use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

            struct MacHooks<'a> {
                app: &'a NSApplication,
            }

            impl PlatformUiHooks for MacHooks<'_> {
                fn on_editor_opened(&mut self) {
                    self.app.activate();
                }

                fn on_editor_focused(&mut self) {
                    self.app.activate();
                }
            }

            pub(super) fn run(plugin: SharedPlugin, protocol: ProtocolChannel) {
                let (control_tx, control_rx) = mpsc::sync_channel::<MainRequest>(1);
                let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

                let worker = spawn_stdin_worker(
                    Arc::clone(&plugin),
                    protocol,
                    control_tx,
                    shutdown_tx,
                    || {},
                );

                let mtm =
                    MainThreadMarker::new().expect("helper UI loop must run on the main thread");
                let app = NSApplication::sharedApplication(mtm);
                app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
                app.finishLaunching();

                let mut gui = HelperGuiState::new();
                #[cfg(feature = "process-isolation")]
                let mut rt_worker: Option<RealtimeWorkerHandle> = None;
                let mut sample_rate = 44100.0;
                let mut hooks = MacHooks { app: &app };

                loop {
                    if shutdown_rx.try_recv().is_ok() {
                        break;
                    }

                    for _ in 0..32 {
                        let Ok(req) = control_rx.try_recv() else {
                            break;
                        };
                        let response = dispatch_control_request(
                            req.command,
                            &plugin,
                            &mut gui,
                            #[cfg(feature = "process-isolation")]
                            &mut rt_worker,
                            &mut sample_rate,
                            &mut hooks,
                        );
                        let _ = req.reply.send(response);
                    }

                    gui.service();

                    let until = NSDate::dateWithTimeIntervalSinceNow(0.012);
                    // SAFETY: called on the main thread (guaranteed by `MainThreadMarker`) against
                    // the initialized shared `NSApplication`.
                    while let Some(event) = unsafe {
                        app.nextEventMatchingMask_untilDate_inMode_dequeue(
                            NSEventMask::Any,
                            Some(&until),
                            NSDefaultRunLoopMode,
                            true,
                        )
                    } {
                        app.sendEvent(&event);
                    }
                }

                #[cfg(feature = "process-isolation")]
                drop(rt_worker);
                gui.on_plugin_unloaded();
                if let Ok(mut guard) = plugin.lock() {
                    *guard = None;
                }
                let _ = worker.join();
            }
        }

        #[cfg(target_os = "windows")]
        mod windows {
            use super::*;
            use winapi::shared::minwindef::{BOOL, LPARAM};
            use winapi::shared::windef::HWND;
            use winapi::shared::winerror::{S_FALSE, S_OK};
            use winapi::um::handleapi::CloseHandle;
            use winapi::um::ole2::OleInitialize;
            use winapi::um::processthreadsapi::GetCurrentThreadId;
            use winapi::um::synchapi::{CreateEventW, SetEvent};
            use winapi::um::winnt::HANDLE;
            use winapi::um::winuser::{
                DispatchMessageW, EnumThreadWindows, IsWindowVisible, MsgWaitForMultipleObjects,
                PeekMessageW, SetForegroundWindow, ShowWindow, TranslateMessage, MSG, PM_REMOVE,
                QS_ALLINPUT, SW_SHOW,
            };

            #[link(name = "ole32")]
            extern "system" {
                fn OleUninitialize();
            }

            struct OleGuard {
                initialized: bool,
            }

            impl OleGuard {
                fn init() -> Self {
                    // SAFETY: called once on the helper's main UI thread to initialize STA COM
                    // and OLE drag-and-drop required by Windows VST3 plugin editors.
                    let hr = unsafe { OleInitialize(std::ptr::null_mut()) };
                    Self {
                        initialized: hr == S_OK || hr == S_FALSE,
                    }
                }
            }

            impl Drop for OleGuard {
                fn drop(&mut self) {
                    if self.initialized {
                        // SAFETY: pairs with the successful `OleInitialize` on this same thread.
                        unsafe {
                            OleUninitialize();
                        }
                    }
                }
            }

            /// Wrapper around a Win32 auto-reset event handle used by the stdin worker to wake
            /// `MsgWaitForMultipleObjects` immediately when a control request or shutdown arrives.
            struct WinWakeEvent(HANDLE);

            // SAFETY: Win32 event handles can be signaled from any thread via `SetEvent`.
            unsafe impl Send for WinWakeEvent {}
            unsafe impl Sync for WinWakeEvent {}

            impl WinWakeEvent {
                fn create() -> Option<Self> {
                    // SAFETY: creates an unnamed auto-reset Win32 event owned by this process.
                    let handle =
                        unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
                    (!handle.is_null()).then_some(Self(handle))
                }

                fn signal(&self) {
                    // SAFETY: `self.0` is a live event handle kept alive until the worker joins.
                    unsafe {
                        let _ = SetEvent(self.0);
                    }
                }

                fn raw(&self) -> HANDLE {
                    self.0
                }
            }

            impl Drop for WinWakeEvent {
                fn drop(&mut self) {
                    // SAFETY: closes the Win32 event handle created in `create()`.
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }

            unsafe extern "system" fn focus_first_visible_window(
                hwnd: HWND,
                _lparam: LPARAM,
            ) -> BOOL {
                if IsWindowVisible(hwnd) != 0 {
                    ShowWindow(hwnd, SW_SHOW);
                    SetForegroundWindow(hwnd);
                    return 0; // Stop enumerating once focused.
                }
                1
            }

            struct WinHooks;

            impl PlatformUiHooks for WinHooks {
                fn on_editor_focused(&mut self) {
                    // SAFETY: enumerates only windows owned by the helper's own UI thread;
                    // holds no `Plugin` mutex across Win32 focus calls.
                    unsafe {
                        let tid = GetCurrentThreadId();
                        EnumThreadWindows(tid, Some(focus_first_visible_window), 0);
                    }
                }
            }

            /// Pump a bounded batch of Win32 messages on the UI thread without holding any
            /// `Plugin` lock, ensuring `TranslateMessage` routes keyboard input (`WM_CHAR`)
            /// properly to hosted VST3 editors.
            fn pump_win32_messages() {
                // SAFETY: called on the UI thread with no `Plugin` lock held.
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    for _ in 0..64 {
                        if PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
                            break;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }

            pub(super) fn run(plugin: SharedPlugin, protocol: ProtocolChannel) {
                let _ole = OleGuard::init();
                let wake_event = WinWakeEvent::create().map(Arc::new);

                let (control_tx, control_rx) = mpsc::sync_channel::<MainRequest>(1);
                let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

                let worker_wake = wake_event.clone();
                let worker = spawn_stdin_worker(
                    Arc::clone(&plugin),
                    protocol,
                    control_tx,
                    shutdown_tx,
                    move || {
                        if let Some(ref ev) = worker_wake {
                            ev.signal();
                        }
                    },
                );

                let mut gui = HelperGuiState::new();
                #[cfg(feature = "process-isolation")]
                let mut rt_worker: Option<RealtimeWorkerHandle> = None;
                let mut sample_rate = 44100.0;
                let mut hooks = WinHooks;

                loop {
                    if shutdown_rx.try_recv().is_ok() {
                        break;
                    }

                    for _ in 0..32 {
                        let Ok(req) = control_rx.try_recv() else {
                            break;
                        };
                        let response = dispatch_control_request(
                            req.command,
                            &plugin,
                            &mut gui,
                            #[cfg(feature = "process-isolation")]
                            &mut rt_worker,
                            &mut sample_rate,
                            &mut hooks,
                        );
                        let _ = req.reply.send(response);
                    }

                    pump_win32_messages();
                    gui.service();

                    let wait_ms = if gui.is_open() { 10 } else { 25 };
                    if let Some(ref ev) = wake_event {
                        let handles = [ev.raw()];
                        // SAFETY: `handles` holds one valid Win32 event handle owned by this thread.
                        unsafe {
                            MsgWaitForMultipleObjects(1, handles.as_ptr(), 0, wait_ms, QS_ALLINPUT);
                        }
                    } else {
                        // SAFETY: waiting with 0 handles for `QS_ALLINPUT` is documented Win32 API.
                        unsafe {
                            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, wait_ms, QS_ALLINPUT);
                        }
                    }
                }

                #[cfg(feature = "process-isolation")]
                drop(rt_worker);
                gui.on_plugin_unloaded();
                pump_win32_messages();
                if let Ok(mut guard) = plugin.lock() {
                    *guard = None;
                }
                let _ = worker.join();
            }
        }

        #[cfg(target_os = "linux")]
        mod linux {
            use super::*;
            use std::time::Duration;

            struct LinuxHooks;

            impl PlatformUiHooks for LinuxHooks {}

            pub(super) fn run(plugin: SharedPlugin, protocol: ProtocolChannel) {
                let (control_tx, control_rx) = mpsc::sync_channel::<MainRequest>(1);
                let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

                let worker = spawn_stdin_worker(
                    Arc::clone(&plugin),
                    protocol,
                    control_tx,
                    shutdown_tx,
                    || {},
                );

                let mut gui = HelperGuiState::new();
                #[cfg(feature = "process-isolation")]
                let mut rt_worker: Option<RealtimeWorkerHandle> = None;
                let mut sample_rate = 44100.0;
                let mut hooks = LinuxHooks;

                loop {
                    if shutdown_rx.try_recv().is_ok() {
                        break;
                    }

                    let tick = if gui.is_open() {
                        Duration::from_millis(8)
                    } else {
                        Duration::from_millis(25)
                    };

                    match control_rx.recv_timeout(tick) {
                        Ok(req) => {
                            let response = dispatch_control_request(
                                req.command,
                                &plugin,
                                &mut gui,
                                #[cfg(feature = "process-isolation")]
                                &mut rt_worker,
                                &mut sample_rate,
                                &mut hooks,
                            );
                            let _ = req.reply.send(response);

                            // Drain any additional immediately queued control requests.
                            for _ in 0..31 {
                                let Ok(next_req) = control_rx.try_recv() else {
                                    break;
                                };
                                let response = dispatch_control_request(
                                    next_req.command,
                                    &plugin,
                                    &mut gui,
                                    #[cfg(feature = "process-isolation")]
                                    &mut rt_worker,
                                    &mut sample_rate,
                                    &mut hooks,
                                );
                                let _ = next_req.reply.send(response);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    // Service X11/XCB events (WM_DELETE_WINDOW, XEmbed, resize), VST3 IRunLoop
                    // timers/fds, and ControlLink updates without holding the audio plugin lock.
                    gui.service();
                }

                #[cfg(feature = "process-isolation")]
                drop(rt_worker);
                gui.on_plugin_unloaded();
                if let Ok(mut guard) = plugin.lock() {
                    *guard = None;
                }
                let _ = worker.join();
            }
        }
    }
}

/// Crash protection utilities for in-process plugins
pub mod crash_protection {
    use std::panic::catch_unwind;
    use std::panic::UnwindSafe;
    use std::time::Duration;

    /// Status of a plugin after a protected call
    #[derive(Debug, Clone, PartialEq)]
    pub enum PluginStatus {
        /// Plugin executed successfully
        Ok,
        /// Plugin crashed with panic
        Crashed(String),
        /// Plugin took too long to execute
        Timeout(Duration),
    }

    /// Execute a function with panic protection
    pub fn protected_call<F, R>(f: F) -> Result<R, String>
    where
        F: FnOnce() -> R + UnwindSafe,
    {
        catch_unwind(f).map_err(|e| {
            if let Some(s) = e.downcast_ref::<&str>() {
                format!("Plugin panicked: {}", s)
            } else if let Some(s) = e.downcast_ref::<String>() {
                format!("Plugin panicked: {}", s)
            } else {
                "Plugin panicked with unknown error".to_string()
            }
        })
    }
}

/// Serializes unit-test executable script writers against helper process spawns so no forked
/// child inherits a writable file descriptor to another test's script (preventing Linux
/// `ETXTBSY` races under parallel test runs).
#[cfg(test)]
pub(crate) mod script_writes {
    #[cfg(unix)]
    use std::path::Path;
    use std::sync::{RwLock, RwLockReadGuard};

    static LOCK: RwLock<()> = RwLock::new(());

    /// Held by `PluginHostProcess::spawn` across `Command::spawn`, so no writer holds an open
    /// writable script descriptor while a child process is being forked.
    pub(crate) fn before_spawn() -> RwLockReadGuard<'static, ()> {
        LOCK.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `write` with the exclusive write lock held until the closure drops its descriptor.
    pub(crate) fn exclusive<R>(write: impl FnOnce() -> R) -> R {
        let _held = LOCK.write().unwrap_or_else(|e| e.into_inner());
        write()
    }

    /// Write `body` to `path`, mark it executable, and ensure the file descriptor is closed
    /// before releasing the write guard.
    #[cfg(unix)]
    pub(crate) fn write_executable(path: &Path, body: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        exclusive(|| {
            let mut file = std::fs::File::create(path).expect("create script");
            file.write_all(body.as_bytes()).expect("write script");
            file.set_permissions(std::fs::Permissions::from_mode(0o755))
                .expect("chmod script");
            drop(file);
        });
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::midi::{MidiChannel, MidiEvent};

    #[test]
    fn audio_output_carries_midi_across_the_wire() {
        // The Process response carries emitted MIDI alongside audio; check the variant
        // round-trips through the JSON transport host and helper share.
        let resp = HostResponse::AudioOutput {
            outputs: vec![vec![0.0, 0.5], vec![-0.5, 0.0]],
            output_events: vec![
                MidiEvent::NoteOn {
                    channel: MidiChannel::Ch1,
                    note: 60,
                    velocity: 100,
                }
                .into(),
                MidiEvent::NoteOff {
                    channel: MidiChannel::Ch1,
                    note: 60,
                    velocity: 0,
                }
                .into(),
            ],
        };
        let json = serde_json::to_string(&resp).expect("serialize");
        let back: HostResponse = serde_json::from_str(&json).expect("deserialize");
        match back {
            HostResponse::AudioOutput {
                outputs,
                output_events,
            } => {
                assert_eq!(outputs, vec![vec![0.0, 0.5], vec![-0.5, 0.0]]);
                assert_eq!(output_events.len(), 2);
                assert_eq!(
                    output_events[0].to_midi(),
                    Some(MidiEvent::NoteOn {
                        channel: MidiChannel::Ch1,
                        note: 60,
                        velocity: 100
                    })
                );
            }
            other => panic!("round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn state_commands_round_trip_across_the_wire() {
        // SaveState/LoadState/State carry the opaque plugin state blob across isolation.
        let blob: Vec<u8> = vec![0, 1, 2, 250, 255, 42];

        let save = serde_json::to_string(&HostCommand::SaveState).expect("serialize SaveState");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&save).expect("deserialize SaveState"),
            HostCommand::SaveState
        ));

        let load = HostCommand::LoadState {
            data: blob.clone(),
            context: crate::plugin::StateContext::Project,
        };
        let load_json = serde_json::to_string(&load).expect("serialize LoadState");
        assert!(
            load_json.contains("\"data\":\""),
            "state should use compact base64, not a JSON integer array"
        );
        match serde_json::from_str::<HostCommand>(&load_json).expect("deserialize LoadState") {
            HostCommand::LoadState { data, context } => {
                assert_eq!(data, blob);
                assert_eq!(context, crate::plugin::StateContext::Project);
            }
            other => panic!("LoadState round-trip changed the variant: {other:?}"),
        }

        let legacy = r#"{"LoadState":{"data":[0,1,2,250,255,42]}}"#;
        match serde_json::from_str::<HostCommand>(legacy).expect("deserialize legacy LoadState") {
            HostCommand::LoadState { data, context } => {
                assert_eq!(data, blob);
                assert_eq!(context, crate::plugin::StateContext::Project);
            }
            other => panic!("legacy LoadState changed the variant: {other:?}"),
        }

        let state = HostResponse::State { data: blob.clone() };
        let state_json = serde_json::to_string(&state).expect("serialize State");
        match serde_json::from_str::<HostResponse>(&state_json).expect("deserialize State") {
            HostResponse::State { data } => assert_eq!(data, blob),
            other => panic!("State round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn set_parameter_at_round_trips_across_the_wire() {
        // The sample-accurate automation command must survive the JSON transport intact
        // (the offset is carried across the isolation boundary).
        let cmd = HostCommand::SetParameterAt {
            id: 42,
            value: 0.75,
            offset: 256,
        };
        let json = serde_json::to_string(&cmd).expect("serialize SetParameterAt");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SetParameterAt") {
            HostCommand::SetParameterAt { id, value, offset } => {
                assert_eq!(id, 42);
                assert_eq!(value, 0.75);
                assert_eq!(offset, 256);
            }
            other => panic!("round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn scheduled_midi_offset_ipc_round_trips() {
        // Sample-accurate MIDI must carry its offset across the isolation boundary, so isolated
        // playback schedules the event in the same block position as the in-process path.
        use crate::midi::{MidiChannel, MidiEvent};
        let cmd = HostCommand::SendMidiAt {
            event: MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 100,
            },
            sample_offset: 256,
        };
        let json = serde_json::to_string(&cmd).expect("serialize SendMidiAt");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SendMidiAt") {
            HostCommand::SendMidiAt {
                event,
                sample_offset,
            } => {
                assert_eq!(
                    event,
                    MidiEvent::NoteOn {
                        channel: MidiChannel::Ch1,
                        note: 60,
                        velocity: 100
                    }
                );
                assert_eq!(sample_offset, 256);
            }
            other => panic!("round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn owned_sysex_round_trips_in_commands_and_process_output() {
        let event = crate::midi::PluginEvent::sysex(vec![0xf0, 0x7d, 1, 2, 0xf7]).at(37);
        let command = HostCommand::SendPluginEvent {
            event: event.clone(),
        };
        let json = serde_json::to_string(&command).expect("serialize owned event");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize owned event") {
            HostCommand::SendPluginEvent { event: decoded } => assert_eq!(decoded, event),
            other => panic!("owned event command changed variant: {other:?}"),
        }

        let response = HostResponse::AudioOutput {
            outputs: Vec::new(),
            output_events: vec![event.clone()],
        };
        let json = serde_json::to_string(&response).expect("serialize owned output");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize owned output") {
            HostResponse::AudioOutput { output_events, .. } => {
                assert_eq!(output_events, vec![event])
            }
            other => panic!("owned event response changed variant: {other:?}"),
        }
    }

    #[test]
    fn select_program_round_trips_across_the_wire() {
        // Program selection must survive the JSON transport host and helper share.
        let cmd = HostCommand::SelectProgram {
            unit_id: 0,
            program_index: 17,
        };
        let json = serde_json::to_string(&cmd).expect("serialize SelectProgram");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SelectProgram") {
            HostCommand::SelectProgram {
                unit_id,
                program_index,
            } => {
                assert_eq!(unit_id, 0);
                assert_eq!(program_index, 17);
            }
            other => panic!("round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn transport_commands_round_trip_across_the_wire() {
        // The runtime transport mutations must survive the JSON transport intact so the helper
        // applies the same change the host requested.
        let tempo = HostCommand::SetTempo { bpm: 137.5 };
        let json = serde_json::to_string(&tempo).expect("serialize SetTempo");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SetTempo") {
            HostCommand::SetTempo { bpm } => assert_eq!(bpm, 137.5),
            other => panic!("round-trip changed the variant: {other:?}"),
        }

        let ts = HostCommand::SetTimeSignature {
            numerator: 7,
            denominator: 8,
        };
        let json = serde_json::to_string(&ts).expect("serialize SetTimeSignature");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SetTimeSignature") {
            HostCommand::SetTimeSignature {
                numerator,
                denominator,
            } => assert_eq!((numerator, denominator), (7, 8)),
            other => panic!("round-trip changed the variant: {other:?}"),
        }

        let playing = HostCommand::SetPlaying { playing: false };
        let json = serde_json::to_string(&playing).expect("serialize SetPlaying");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SetPlaying") {
            HostCommand::SetPlaying { playing } => assert!(!playing),
            other => panic!("round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn set_bus_active_round_trips_across_the_wire() {
        use crate::audio::{BusDirection, MediaType};
        let cmd = HostCommand::SetBusActive {
            media_type: MediaType::Audio,
            direction: BusDirection::Input,
            bus_index: 1,
            active: true,
        };
        let json = serde_json::to_string(&cmd).expect("serialize SetBusActive");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SetBusActive") {
            HostCommand::SetBusActive {
                media_type,
                direction,
                bus_index,
                active,
            } => {
                assert_eq!(media_type, MediaType::Audio);
                assert_eq!(direction, BusDirection::Input);
                assert_eq!(bus_index, 1);
                assert!(active);
            }
            other => panic!("round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn bus_arrangements_round_trip_across_the_wire() {
        use crate::audio::{BusArrangements, SpeakerArrangement};

        let cmd = serde_json::to_string(&HostCommand::BusArrangements)
            .expect("serialize BusArrangements");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&cmd).expect("deserialize BusArrangements"),
            HostCommand::BusArrangements
        ));

        let set = HostCommand::SetBusArrangements {
            inputs: vec![],
            outputs: vec![SpeakerArrangement::STEREO],
        };
        let set_json = serde_json::to_string(&set).expect("serialize SetBusArrangements");
        match serde_json::from_str::<HostCommand>(&set_json).expect("deserialize") {
            HostCommand::SetBusArrangements { inputs, outputs } => {
                assert!(inputs.is_empty());
                assert_eq!(outputs, vec![SpeakerArrangement::STEREO]);
            }
            other => panic!("SetBusArrangements round-trip changed the variant: {other:?}"),
        }

        let arrangements = BusArrangements {
            inputs: vec![],
            outputs: vec![SpeakerArrangement::STEREO],
        };
        let resp = HostResponse::BusArrangements {
            arrangements: arrangements.clone(),
        };
        let resp_json = serde_json::to_string(&resp).expect("serialize BusArrangements response");
        match serde_json::from_str::<HostResponse>(&resp_json).expect("deserialize") {
            HostResponse::BusArrangements { arrangements: back } => {
                assert_eq!(back, arrangements);
            }
            other => panic!("BusArrangements response round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn get_units_round_trips_across_the_wire() {
        use crate::plugin::PluginUnit;

        let cmd = serde_json::to_string(&HostCommand::GetUnits).expect("serialize GetUnits");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&cmd).expect("deserialize GetUnits"),
            HostCommand::GetUnits
        ));

        let units = vec![PluginUnit {
            id: 0,
            parent_id: -1,
            name: "Root".to_string(),
            program_list_id: Some(12),
            programs: vec!["Init".to_string(), "Lead".to_string()],
            program_attributes: vec![
                Vec::new(),
                vec![("MusicalInstrument".to_string(), "Synth|Lead".to_string())],
            ],
        }];
        let resp = HostResponse::Units {
            units: units.clone(),
        };
        let resp_json = serde_json::to_string(&resp).expect("serialize Units");
        match serde_json::from_str::<HostResponse>(&resp_json).expect("deserialize Units") {
            HostResponse::Units { units: back } => assert_eq!(back, units),
            other => panic!("Units round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn latency_and_tail_round_trip_across_the_wire() {
        let latency_cmd = serde_json::to_string(&HostCommand::LatencySamples).expect("serialize");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&latency_cmd).expect("deserialize"),
            HostCommand::LatencySamples
        ));
        let tail_cmd = serde_json::to_string(&HostCommand::TailSamples).expect("serialize");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&tail_cmd).expect("deserialize"),
            HostCommand::TailSamples
        ));

        let latency_resp = HostResponse::LatencySamples { samples: 128 };
        let json = serde_json::to_string(&latency_resp).expect("serialize");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
            HostResponse::LatencySamples { samples } => assert_eq!(samples, 128),
            other => panic!("LatencySamples round-trip changed the variant: {other:?}"),
        }

        let tail_resp = HostResponse::TailSamples { samples: 44100 };
        let json = serde_json::to_string(&tail_resp).expect("serialize");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
            HostResponse::TailSamples { samples } => assert_eq!(samples, 44100),
            other => panic!("TailSamples round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn midi_cc_to_parameter_round_trips_across_the_wire() {
        let cmd = HostCommand::MidiCcToParameter {
            bus: 0,
            channel: 1,
            cc: 74,
        };
        let json = serde_json::to_string(&cmd).expect("serialize MidiCcToParameter");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize") {
            HostCommand::MidiCcToParameter { bus, channel, cc } => {
                assert_eq!((bus, channel, cc), (0, 1, 74));
            }
            other => panic!("MidiCcToParameter round-trip changed the variant: {other:?}"),
        }

        let resp = HostResponse::MidiParameterMapping { id: Some(42) };
        let json = serde_json::to_string(&resp).expect("serialize MidiParameterMapping");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
            HostResponse::MidiParameterMapping { id } => assert_eq!(id, Some(42)),
            other => panic!("MidiParameterMapping round-trip changed the variant: {other:?}"),
        }

        let none_resp = HostResponse::MidiParameterMapping { id: None };
        let json = serde_json::to_string(&none_resp).expect("serialize");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
            HostResponse::MidiParameterMapping { id } => assert_eq!(id, None),
            other => {
                panic!("MidiParameterMapping (None) round-trip changed the variant: {other:?}")
            }
        }
    }

    #[test]
    fn parameter_id_remapping_round_trips_uid_and_optional_result() {
        let uid = "123456789ABCDEF01122334455667788";
        let command = HostCommand::RemapParameterId {
            old_plugin_uid: uid.to_string(),
            old_param_id: 0xDEAD_BEEF,
        };
        let json = serde_json::to_string(&command).expect("serialize RemapParameterId");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize RemapParameterId") {
            HostCommand::RemapParameterId {
                old_plugin_uid,
                old_param_id,
            } => {
                assert_eq!(old_plugin_uid, uid);
                assert_eq!(old_param_id, 0xDEAD_BEEF);
                assert!(crate::internal::utils::parse_class_uid(&old_plugin_uid).is_some());
            }
            other => panic!("RemapParameterId round-trip changed the variant: {other:?}"),
        }

        for id in [Some(42), None] {
            let response = HostResponse::RemappedParameter { id };
            let json = serde_json::to_string(&response).expect("serialize RemappedParameter");
            match serde_json::from_str::<HostResponse>(&json)
                .expect("deserialize RemappedParameter")
            {
                HostResponse::RemappedParameter { id: decoded } => assert_eq!(decoded, id),
                other => panic!("RemappedParameter round-trip changed the variant: {other:?}"),
            }
        }

        let invalid = HostCommand::RemapParameterId {
            old_plugin_uid: "1234-not-a-uid".to_string(),
            old_param_id: 1,
        };
        let json = serde_json::to_string(&invalid).expect("serialize invalid UID");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize invalid UID") {
            HostCommand::RemapParameterId { old_plugin_uid, .. } => {
                assert!(crate::internal::utils::parse_class_uid(&old_plugin_uid).is_none());
            }
            other => panic!("invalid RemapParameterId changed the variant: {other:?}"),
        }
    }

    #[test]
    fn parameter_edits_round_trip_across_the_wire() {
        // The ordered gesture log must survive the JSON transport host and helper share, both
        // the empty command and the populated reply.
        use crate::plugin::{ParameterEdit, ParameterEditKind};

        let cmd = serde_json::to_string(&HostCommand::TakeParameterEdits)
            .expect("serialize TakeParameterEdits");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&cmd).expect("deserialize TakeParameterEdits"),
            HostCommand::TakeParameterEdits
        ));

        let edits = vec![
            ParameterEdit {
                id: 9,
                kind: ParameterEditKind::BeginGesture,
                value: None,
            },
            ParameterEdit {
                id: 9,
                kind: ParameterEditKind::ValueChange,
                value: Some(0.3),
            },
            ParameterEdit {
                id: 9,
                kind: ParameterEditKind::EndGesture,
                value: None,
            },
        ];
        let resp = HostResponse::ParameterEdits {
            edits: edits.clone(),
        };
        let resp_json = serde_json::to_string(&resp).expect("serialize ParameterEdits");
        match serde_json::from_str::<HostResponse>(&resp_json).expect("deserialize ParameterEdits")
        {
            HostResponse::ParameterEdits { edits: back } => assert_eq!(back, edits),
            other => panic!("ParameterEdits round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn parameter_feedback_round_trips_losslessly_and_is_bounded() {
        let command = serde_json::to_string(&HostCommand::TakeParameterChanges)
            .expect("serialize TakeParameterChanges");
        assert!(matches!(
            serde_json::from_str::<HostCommand>(&command)
                .expect("deserialize TakeParameterChanges"),
            HostCommand::TakeParameterChanges
        ));

        let changes = vec![
            (1, 0.25),
            (2, -0.0),
            (3, f64::NAN),
            (4, f64::INFINITY),
            (5, f64::NEG_INFINITY),
        ];
        let response = HostResponse::ParameterChanges {
            changes: changes.clone(),
        };
        let json = serde_json::to_string(&response).expect("serialize parameter feedback");
        let HostResponse::ParameterChanges { changes: decoded } =
            serde_json::from_str::<HostResponse>(&json).expect("deserialize parameter feedback")
        else {
            panic!("parameter feedback changed response variant");
        };
        assert_eq!(
            decoded
                .iter()
                .map(|&(id, value)| (id, value.to_bits()))
                .collect::<Vec<_>>(),
            changes
                .iter()
                .map(|&(id, value)| (id, value.to_bits()))
                .collect::<Vec<_>>()
        );

        let over_limit = HostResponse::ParameterChanges {
            changes: vec![(1, 0.5); MAX_WIRE_PARAMETER_CHANGES + 1],
        };
        assert!(
            serde_json::to_string(&over_limit).is_err(),
            "the helper must not emit an oversized feedback response"
        );

        let entries = (0..=MAX_WIRE_PARAMETER_CHANGES)
            .map(|_| "[1,0]")
            .collect::<Vec<_>>()
            .join(",");
        let oversized_json = format!("{{\"ParameterChanges\":{{\"changes\":[{entries}]}}}}");
        assert!(
            serde_json::from_str::<HostResponse>(&oversized_json).is_err(),
            "the host must reject oversized feedback before collecting it"
        );
    }

    #[test]
    fn host_notifications_and_restart_requests_round_trip_across_the_wire() {
        use crate::plugin::HostNotification;

        for command in [
            HostCommand::TakeHostNotifications,
            HostCommand::ExecuteContextMenuItem {
                menu_id: 19,
                item_id: 3,
            },
            HostCommand::DismissContextMenu { menu_id: 20 },
            HostCommand::TakeRestartFlags,
            HostCommand::ServiceHostRequests,
        ] {
            let json = serde_json::to_string(&command).expect("serialize host request");
            let decoded = serde_json::from_str::<HostCommand>(&json).expect("deserialize");
            assert_eq!(
                std::mem::discriminant(&decoded),
                std::mem::discriminant(&command)
            );
        }

        let notifications = vec![
            HostNotification::DirtyChanged(true),
            HostNotification::OpenEditorRequested {
                name: Some("editor".to_string()),
            },
            HostNotification::GroupEditStarted,
            HostNotification::GroupEditFinished,
            HostNotification::ContextMenuRequested {
                menu_id: 19,
                parameter_id: Some(44),
                x: 12,
                y: 24,
                items: vec![crate::plugin::ContextMenuItem {
                    item_id: 0,
                    name: "Reset".to_string(),
                    tag: 7,
                    flags: 0,
                }],
            },
        ];
        let response = HostResponse::HostNotifications {
            notifications: notifications.clone(),
        };
        let json = serde_json::to_string(&response).expect("serialize notifications");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize notifications") {
            HostResponse::HostNotifications {
                notifications: decoded,
            } => assert_eq!(decoded, notifications),
            other => panic!("HostNotifications changed variant: {other:?}"),
        }

        let response = HostResponse::RestartFlags { bits: 0x345 };
        let json = serde_json::to_string(&response).expect("serialize restart flags");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize restart flags") {
            HostResponse::RestartFlags { bits } => assert_eq!(bits, 0x345),
            other => panic!("RestartFlags changed variant: {other:?}"),
        }
    }

    #[test]
    fn note_expression_commands_round_trip_across_the_wire() {
        // The MPE commands/responses must survive the JSON transport host and helper share.
        use crate::midi::{NoteExpressionInfo, NoteExpressionType};

        let on = HostCommand::NoteOn {
            channel: 0,
            note: 60,
            velocity: 100,
            sample_offset: 0,
            tuning_cents: 31.25,
        };
        let on_json = serde_json::to_string(&on).expect("serialize NoteOn");
        match serde_json::from_str::<HostCommand>(&on_json).expect("deserialize NoteOn") {
            HostCommand::NoteOn {
                channel,
                note,
                velocity,
                sample_offset,
                tuning_cents,
            } => {
                assert_eq!((channel, note, velocity, sample_offset), (0, 60, 100, 0));
                assert_eq!(tuning_cents, 31.25);
            }
            other => panic!("NoteOn round-trip changed the variant: {other:?}"),
        }

        // Legacy NoteOn JSON without `tuning_cents` deserializes with 0.0 cents.
        let legacy_json = r#"{"NoteOn":{"channel":1,"note":64,"velocity":90,"sample_offset":12}}"#;
        match serde_json::from_str::<HostCommand>(legacy_json).expect("deserialize legacy NoteOn") {
            HostCommand::NoteOn {
                channel,
                note,
                velocity,
                sample_offset,
                tuning_cents,
            } => {
                assert_eq!((channel, note, velocity, sample_offset), (1, 64, 90, 12));
                assert_eq!(tuning_cents, 0.0);
            }
            other => panic!("legacy NoteOn changed variant: {other:?}"),
        }

        let expr = HostCommand::SendNoteExpression {
            note_id: 7,
            kind: NoteExpressionType::Tuning,
            value: 1.0,
            sample_offset: 0,
        };
        let expr_json = serde_json::to_string(&expr).expect("serialize SendNoteExpression");
        match serde_json::from_str::<HostCommand>(&expr_json).expect("deserialize") {
            HostCommand::SendNoteExpression {
                note_id,
                kind,
                value,
                ..
            } => {
                assert_eq!(note_id, 7);
                assert_eq!(kind, NoteExpressionType::Tuning);
                assert_eq!(value, 1.0);
            }
            other => panic!("SendNoteExpression round-trip changed the variant: {other:?}"),
        }

        let started = HostResponse::NoteStarted { note_id: 42 };
        let started_json = serde_json::to_string(&started).expect("serialize NoteStarted");
        match serde_json::from_str::<HostResponse>(&started_json).expect("deserialize") {
            HostResponse::NoteStarted { note_id } => assert_eq!(note_id, 42),
            other => panic!("NoteStarted round-trip changed the variant: {other:?}"),
        }

        let info = NoteExpressionInfo {
            kind: NoteExpressionType::Tuning,
            title: "Tuning".to_string(),
            short_title: "Tun".to_string(),
            units: String::new(),
            default_value: 0.5,
            min: 0.0,
            max: 1.0,
            step_count: 0,
            is_bipolar: true,
            is_one_shot: false,
            is_absolute: false,
        };
        let resp = HostResponse::NoteExpressions {
            expressions: vec![info.clone()],
        };
        let resp_json = serde_json::to_string(&resp).expect("serialize NoteExpressions");
        match serde_json::from_str::<HostResponse>(&resp_json).expect("deserialize") {
            HostResponse::NoteExpressions { expressions } => {
                assert_eq!(expressions, vec![info]);
            }
            other => panic!("NoteExpressions round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn helper_lookup_uses_native_names_and_stays_within_build_locations() {
        let root = std::env::temp_dir().join(format!("vst3-helper-lookup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let profile = root.join("target/debug");
        let deps = profile.join("deps");
        let examples = profile.join("examples");
        let deployed = root.join("app/bin");
        for directory in [&deps, &examples, &deployed] {
            std::fs::create_dir_all(directory).expect("create executable directory");
        }
        let helper_name = format!("vst3-host-helper{}", std::env::consts::EXE_SUFFIX);
        let helper = profile.join(&helper_name);
        std::fs::write(&helper, []).expect("write helper fixture");
        for directory in [&profile, &deps, &examples] {
            assert_eq!(find_helper_binary(directory), Some(helper.clone()));
        }
        // A deployed application must not find an unrelated helper in an ancestor's target/.
        assert_eq!(find_helper_binary(&deployed), None);
        let beside_app = deployed.join(&helper_name);
        std::fs::write(&beside_app, []).expect("write deployed helper fixture");
        assert_eq!(find_helper_binary(&deployed), Some(beside_app));
        std::fs::remove_dir_all(root).expect("remove helper fixtures");
    }

    #[test]
    fn explicit_helper_override_missing_path_reports_clearly() {
        // An explicit helper path that doesn't exist must fail with a clear, path-naming
        // error *before* spawning — not fall through to the heuristic search. This is the
        // observable contract for the builder's `helper_path()` override (roadmap 3.3).
        let bogus = std::path::PathBuf::from("/nonexistent/vst3-host-helper-xyz");
        let err = match PluginHostProcess::new(Some(bogus.clone()), DEFAULT_RESPONSE_TIMEOUT) {
            Ok(_) => panic!("a missing override path must error, not spawn"),
            Err(e) => e,
        };
        assert!(
            err.contains("does not exist"),
            "error should explain the missing path, got: {err}"
        );
        assert!(
            err.contains("vst3-host-helper-xyz"),
            "error should name the offending path, got: {err}"
        );
    }

    #[test]
    fn non_finite_samples_survive_the_audio_wire_format() {
        // JSON has no spelling for NaN/±∞ — serde_json writes `null`, which will not
        // deserialize back into an f32 — so one such sample used to fail every Process
        // exchange. The bit-pattern encoding carries them (and -0.0) exactly.
        let channel = vec![
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.0,
            0.5,
            f32::MIN_POSITIVE,
        ];
        let resp = HostResponse::AudioOutput {
            outputs: vec![channel.clone(), vec![]],
            output_events: Vec::new(),
        };
        let json = serde_json::to_string(&resp).expect("serialize");
        assert!(
            !json.contains("null"),
            "non-finite samples must not become null"
        );
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
            HostResponse::AudioOutput { outputs, .. } => {
                assert_eq!(outputs.len(), 2);
                assert!(outputs[1].is_empty());
                let bits: Vec<u32> = outputs[0].iter().map(|s| s.to_bits()).collect();
                let want: Vec<u32> = channel.iter().map(|s| s.to_bits()).collect();
                assert_eq!(bits, want, "samples must round-trip bit-exactly");
            }
            other => panic!("round-trip changed the variant: {other:?}"),
        }

        // The same for the host -> helper direction.
        let cmd = HostCommand::Process {
            inputs: vec![vec![f32::NAN, 1.0]],
            frames: 2,
        };
        let json = serde_json::to_string(&cmd).expect("serialize Process");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize Process") {
            HostCommand::Process { inputs, frames } => {
                assert_eq!(frames, 2);
                assert!(inputs[0][0].is_nan());
                assert_eq!(inputs[0][1], 1.0);
            }
            other => panic!("Process round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn bus_audio_wire_preserves_bus_boundaries_activation_and_sample_bits() {
        let command = HostCommand::ProcessBuses {
            inputs: vec![
                crate::audio::AudioBusBuffer {
                    active: true,
                    channels: vec![vec![f32::NAN, 1.0], vec![2.0, 3.0]],
                },
                crate::audio::AudioBusBuffer {
                    active: false,
                    channels: vec![vec![99.0, 99.0]],
                },
            ],
            outputs: vec![
                crate::audio::AudioBusConfig {
                    channel_count: 2,
                    active: true,
                },
                crate::audio::AudioBusConfig {
                    channel_count: 1,
                    active: false,
                },
            ],
            frames: 2,
        };
        let json = serde_json::to_string(&command).expect("serialize ProcessBuses");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize ProcessBuses") {
            HostCommand::ProcessBuses {
                inputs,
                outputs,
                frames,
            } => {
                assert_eq!(frames, 2);
                assert_eq!(inputs.len(), 2);
                assert!(inputs[0].active);
                assert!(!inputs[1].active);
                assert!(inputs[0].channels[0][0].is_nan());
                assert_eq!(inputs[1].channels[0], [99.0, 99.0]);
                assert_eq!(outputs[1].channel_count, 1);
                assert!(!outputs[1].active);
            }
            other => panic!("ProcessBuses round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn non_finite_parameter_values_survive_the_wire() {
        // A plugin can hand back a non-finite normalized value; it must not poison the
        // exchange. Finite values stay plain JSON numbers.
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let json = serde_json::to_string(&HostResponse::ParameterValue { value })
                .expect("serialize ParameterValue");
            match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
                HostResponse::ParameterValue { value: back } => {
                    if value.is_nan() {
                        assert!(back.is_nan(), "NaN must survive the wire");
                    } else {
                        assert_eq!(back, value);
                    }
                }
                other => panic!("round-trip changed the variant: {other:?}"),
            }
        }

        let json = serde_json::to_string(&HostResponse::ParameterValue { value: 0.25 })
            .expect("serialize");
        assert!(
            json.contains("0.25") && !json.contains("\"0.25\""),
            "finite values stay JSON numbers, got {json}"
        );
        let cmd = HostCommand::SetParameter {
            id: 3,
            value: f64::NAN,
        };
        let json = serde_json::to_string(&cmd).expect("serialize SetParameter");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize") {
            HostCommand::SetParameter { id, value } => {
                assert_eq!(id, 3);
                assert!(value.is_nan());
            }
            other => panic!("SetParameter round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn audio_codec_round_trips_and_shrinks_the_payload() {
        // Every length (including the two partial base64 groups) must round-trip.
        for len in 0..9usize {
            let samples: Vec<f32> = (0..len).map(|i| i as f32 * -0.3125).collect();
            let encoded = audio_codec::encode_channel(&samples);
            let decoded = audio_codec::decode_channel(&encoded).expect("decode");
            assert_eq!(decoded, samples, "round-trip failed at len {len}");
        }
        assert!(audio_codec::decode_channel("!!!!").is_none());
        assert!(audio_codec::decode_channel("AAA").is_none(), "bad length");
        assert!(
            audio_codec::decode_channel("AAAA").is_none(),
            "3 bytes is not a whole f32"
        );

        // The bit-pattern form is also a good deal smaller than a JSON number array.
        let block: Vec<Vec<f32>> = (0..2)
            .map(|c| {
                (0..512)
                    .map(|i| ((i * 7 + c) as f32 / 512.0).sin())
                    .collect()
            })
            .collect();
        let plain = serde_json::to_string(&block).expect("plain json").len();
        let encoded = serde_json::to_string(&HostResponse::AudioOutput {
            outputs: block,
            output_events: Vec::new(),
        })
        .expect("encoded json")
        .len();
        assert!(
            encoded < plain,
            "base64 payload ({encoded}) should be smaller than the number array ({plain})"
        );
    }

    #[test]
    fn wire_provided_counts_are_clamped_on_receipt() {
        // The host sizes buffers from these numbers, so a bogus helper reply must not be
        // taken at face value.
        let json = r#"{"PluginInfo":{"vendor":"v","name":"n","version":"1","category":"",
            "uid":"u","has_gui":false,"audio_inputs":-4,"audio_outputs":999999,
            "output_channels":2000000,"has_midi_input":true,"has_midi_output":false}}"#;
        match serde_json::from_str::<HostResponse>(json).expect("deserialize PluginInfo") {
            HostResponse::PluginInfo {
                audio_inputs,
                audio_outputs,
                output_channels,
                ..
            } => {
                assert_eq!(audio_inputs, 0);
                assert_eq!(audio_outputs, MAX_WIRE_BUSES);
                assert_eq!(output_channels, MAX_WIRE_CHANNELS as i32);
            }
            other => panic!("PluginInfo round-trip changed the variant: {other:?}"),
        }

        // Channel counts on the audio payload are clamped the same way.
        let channels: Vec<String> = (0..MAX_WIRE_CHANNELS + 5)
            .map(|_| audio_codec::encode_channel(&[0.0]))
            .collect();
        let json = serde_json::to_string(&serde_json::json!({
            "AudioOutput": { "outputs": channels, "output_events": [] }
        }))
        .expect("serialize");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize") {
            HostResponse::AudioOutput { outputs, .. } => {
                assert_eq!(outputs.len(), MAX_WIRE_CHANNELS)
            }
            other => panic!("AudioOutput round-trip changed the variant: {other:?}"),
        }
    }

    #[test]
    fn oversized_lines_are_discarded_rather_than_buffered() {
        // A helper that never terminates a line must not be able to grow host memory.
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(b"short\n");
        input.extend_from_slice(&[b'x'; 64]);
        input.push(b'\n');
        input.extend_from_slice(b"ok\n");
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(input));

        assert!(matches!(read_bounded_line(&mut reader, 8), ReadLine::Line(l) if l == b"short\n"));
        assert!(matches!(
            read_bounded_line(&mut reader, 8),
            ReadLine::Oversized
        ));
        assert!(matches!(read_bounded_line(&mut reader, 8), ReadLine::Line(l) if l == b"ok\n"));
        assert!(matches!(read_bounded_line(&mut reader, 8), ReadLine::Eof));
    }

    #[test]
    fn slow_commands_are_classified_apart_from_the_per_block_ones() {
        assert!(is_slow_command(&HostCommand::SaveState));
        assert!(is_slow_command(&HostCommand::LoadState {
            data: vec![],
            context: crate::plugin::StateContext::Project,
        }));
        assert!(is_slow_command(&HostCommand::LoadPlugin {
            path: "x".into(),
            sample_rate: 44100.0,
            block_size: 512,
            tempo: 120.0,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
            class_id: None,
        }));
        assert!(!is_slow_command(&HostCommand::Process {
            inputs: vec![],
            frames: 64
        }));
        assert!(!is_slow_command(&HostCommand::GetAllParameters));
    }

    /// A spawn waits while another thread holds the script write guard, ensuring no forked
    /// child inherits an open writable script descriptor (preventing Linux `ETXTBSY`).
    #[cfg(unix)]
    #[test]
    fn a_spawn_waits_while_another_script_is_open_for_writing() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("vst3_spawnlock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other-helper");
        let hello_json = serde_json::to_string(&HostResponse::Hello {
            protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
            capabilities: PROCESS_ISOLATION_CAPABILITIES,
        })
        .expect("serialize hello");
        script_writes::write_executable(
            &other,
            &format!(
                "#!/bin/sh\n\
                 while IFS= read -r line; do\n\
                 \x20 case \"$line\" in\n\
                 \x20   *Hello*) printf '%s\\n' '{hello_json}' ;;\n\
                 \x20   *Shutdown*) exit 0 ;;\n\
                 \x20   *) printf '%s\\n' '{{\"Success\":{{\"message\":\"ok\"}}}}' ;;\n\
                 \x20 esac\n\
                 done\n"
            ),
        );

        let (held_tx, held_rx) = mpsc::channel();
        let (let_go_tx, let_go_rx) = mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            script_writes::exclusive(|| {
                held_tx.send(()).unwrap();
                let_go_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            });
        });
        held_rx.recv_timeout(Duration::from_secs(30)).unwrap();

        let returned = Arc::new(AtomicBool::new(false));
        let spawner = {
            let returned = Arc::clone(&returned);
            let other = other.clone();
            std::thread::spawn(move || {
                let proc = PluginHostProcess::with_config(HelperProcessConfig::sidecar(
                    Some(other),
                    Duration::from_secs(5),
                ));
                returned.store(true, Ordering::SeqCst);
                proc
            })
        };

        std::thread::sleep(Duration::from_millis(300));
        let early = returned.load(Ordering::SeqCst);
        let_go_tx.send(()).unwrap();
        writer.join().unwrap();
        let mut proc = spawner
            .join()
            .unwrap()
            .expect("spawn after the writer let go");
        proc.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !early,
            "a helper was spawned while another script was open for writing"
        );
    }

    /// A helper that never responds after handshake (a hung plugin) must not hang the host:
    /// `send_command` returns an error within the timeout and kills the child.
    #[cfg(unix)]
    #[test]
    fn hung_helper_times_out_and_is_killed_not_blocking() {
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("vst3_hang_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("hung-helper");
        let hello_json = serde_json::to_string(&HostResponse::Hello {
            protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
            capabilities: PROCESS_ISOLATION_CAPABILITIES,
        })
        .expect("serialize hello");
        // Answer the startup handshake, then hang forever with `exec sleep 30` (so killing
        // the helper closes stdout immediately with no orphaned child).
        script_writes::write_executable(
            &fake,
            &format!(
                "#!/bin/sh\n\
                 IFS= read -r _hello\n\
                 printf '%s\\n' '{hello_json}'\n\
                 exec sleep 30\n"
            ),
        );

        let mut proc = PluginHostProcess::with_config(HelperProcessConfig::sidecar(
            Some(fake.clone()),
            Duration::from_secs(5),
        ))
        .expect("spawn");
        proc.set_timeout(Duration::from_millis(200));
        let started = Instant::now();
        let res = proc.send_command(HostCommand::Shutdown);
        let elapsed = started.elapsed();

        assert!(
            res.is_err(),
            "a hung helper must yield an error, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "send_command must return promptly on timeout, took {elapsed:?}"
        );
        // The child was killed; a follow-up command also errors rather than hanging.
        assert!(proc.send_command(HostCommand::Shutdown).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A helper that dies on its Nth load and answers otherwise, so a test can pin exactly how
    /// many load attempts the host makes. `crashing_loads` is how many of the first loads —
    /// counted across every process spawned from this script — end in a killed helper.
    #[cfg(unix)]
    struct FlakyLoadHelper {
        dir: std::path::PathBuf,
        script: std::path::PathBuf,
        attempts: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl FlakyLoadHelper {
        fn new(name: &str, crashing_loads: u32) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "vst3_flaky_{name}_{}_{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            let script = dir.join("flaky-helper");
            let attempts = dir.join("attempts");
            let hello_json = serde_json::to_string(&HostResponse::Hello {
                protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
                capabilities: PROCESS_ISOLATION_CAPABILITIES,
            })
            .expect("serialize hello");

            // Every LoadPlugin bumps a shared counter; the first `crashing_loads` of them make
            // the helper exit without answering, which is what a plugin crashing inside its own
            // initialization looks like from the host's side.
            let body = format!(
                "#!/bin/sh\n\
                 while IFS= read -r line; do\n\
                 \x20 case \"$line\" in\n\
                 \x20   *Hello*)\n\
                 \x20     printf '%s\\n' '{hello_json}' ;;\n\
                 \x20   *LoadPlugin*)\n\
                 \x20     n=$(cat '{attempts}' 2>/dev/null || echo 0)\n\
                 \x20     n=$((n+1))\n\
                 \x20     printf '%s' \"$n\" > '{attempts}'\n\
                 \x20     if [ \"$n\" -le {crashing_loads} ]; then exit 3; fi\n\
                 \x20     printf '%s\\n' '{{\"PluginInfo\":{{\"vendor\":\"v\",\"name\":\"n\",\"version\":\"1\",\"category\":\"\",\"uid\":\"u\",\"has_gui\":false,\"audio_inputs\":0,\"audio_outputs\":1,\"output_channels\":2,\"has_midi_input\":true,\"has_midi_output\":false}}}}' ;;\n\
                 \x20   *) exit 3 ;;\n\
                 \x20 esac\n\
                 done\n",
                hello_json = hello_json,
                attempts = attempts.display(),
                crashing_loads = crashing_loads,
            );
            script_writes::write_executable(&script, &body);
            Self {
                dir,
                script,
                attempts,
            }
        }

        fn load_attempts(&self) -> u32 {
            std::fs::read_to_string(&self.attempts)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)
        }

        fn load_command() -> HostCommand {
            HostCommand::LoadPlugin {
                path: "/tmp/flaky.vst3".to_string(),
                sample_rate: 44100.0,
                block_size: 512,
                tempo: 120.0,
                time_sig_numerator: 4,
                time_sig_denominator: 4,
                class_id: None,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for FlakyLoadHelper {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Real plugins lose races inside their own cold-start initialization and take the helper
    /// down with them. A fresh helper is an independent roll and the dead one held nothing, so
    /// the load is replayed rather than reported.
    #[cfg(unix)]
    #[test]
    fn a_load_that_kills_the_helper_is_replayed_against_a_fresh_one() {
        let fake = FlakyLoadHelper::new("recovers", 1);
        let mut proc = PluginHostProcess::with_config(HelperProcessConfig::sidecar(
            Some(fake.script.clone()),
            Duration::from_secs(5),
        ))
        .expect("spawn flaky helper");
        let first_pid = proc.helper_pid().expect("helper pid");
        let first_gen = proc.generation();

        let response = proc
            .send_command(FlakyLoadHelper::load_command())
            .expect("a crashed load must be retried, not reported");
        assert!(matches!(response, HostResponse::PluginInfo { .. }));
        assert_eq!(fake.load_attempts(), 2, "the load should be tried twice");
        assert_ne!(
            proc.helper_pid().expect("helper pid after retry"),
            first_pid,
            "the retry must run against a freshly spawned helper"
        );
        assert!(
            proc.generation() > first_gen,
            "respawning for a retry must allocate a newer helper generation"
        );
        assert!(proc.is_alive(), "the handle must be usable after the retry");
    }

    /// The retry is bounded: a plugin that genuinely cannot load reports that after one extra
    /// attempt rather than respawning forever.
    #[cfg(unix)]
    #[test]
    fn a_load_that_always_crashes_gives_up_after_one_retry() {
        let fake = FlakyLoadHelper::new("always", 99);
        let mut proc = PluginHostProcess::with_config(HelperProcessConfig::sidecar(
            Some(fake.script.clone()),
            Duration::from_secs(5),
        ))
        .expect("spawn flaky helper");

        let error = proc
            .send_command(FlakyLoadHelper::load_command())
            .expect_err("a load that always crashes must still fail");
        assert!(
            error.to_lowercase().contains("crash") || error.to_lowercase().contains("exited"),
            "the reported failure must still read as a crash, got {error}"
        );
        assert_eq!(
            fake.load_attempts(),
            1 + LOAD_CRASH_RETRIES,
            "exactly one retry, no more"
        );
    }

    /// Only the load is replayed. Every other command runs against a helper holding live
    /// plugin state, which a fresh process would not have — silently redoing those would hand
    /// the caller a default-initialized plugin dressed up as a success.
    #[cfg(unix)]
    #[test]
    fn a_crash_on_any_other_command_is_reported_not_retried() {
        let fake = FlakyLoadHelper::new("other", 0);
        let mut proc = PluginHostProcess::with_config(HelperProcessConfig::sidecar(
            Some(fake.script.clone()),
            Duration::from_secs(5),
        ))
        .expect("spawn flaky helper");
        let pid = proc.helper_pid().expect("helper pid");

        assert!(
            proc.send_command(HostCommand::GetAllParameters).is_err(),
            "a helper that dies mid-command must surface as an error"
        );
        assert_eq!(
            proc.helper_pid(),
            Some(pid),
            "no other command may respawn the helper"
        );
        assert!(!proc.is_alive());
    }

    #[test]
    fn handshake_and_typed_error_responses_round_trip() {
        let hello_cmd = HostCommand::Hello {
            protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
            required_capabilities: PROCESS_ISOLATION_REQUIRED_CAPABILITIES,
        };
        let json = serde_json::to_string(&hello_cmd).expect("serialize Hello command");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize Hello command") {
            HostCommand::Hello {
                protocol_version,
                required_capabilities,
            } => {
                assert_eq!(protocol_version, PROCESS_ISOLATION_PROTOCOL_VERSION);
                assert_eq!(
                    required_capabilities,
                    PROCESS_ISOLATION_REQUIRED_CAPABILITIES
                );
            }
            other => panic!("Hello command changed variant: {other:?}"),
        }

        let hello_resp = HostResponse::Hello {
            protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
            capabilities: PROCESS_ISOLATION_CAPABILITIES,
        };
        let json = serde_json::to_string(&hello_resp).expect("serialize Hello response");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize Hello response") {
            HostResponse::Hello {
                protocol_version,
                capabilities,
            } => {
                assert_eq!(protocol_version, PROCESS_ISOLATION_PROTOCOL_VERSION);
                assert_eq!(capabilities, PROCESS_ISOLATION_CAPABILITIES);
            }
            other => panic!("Hello response changed variant: {other:?}"),
        }

        let overload = HostResponse::TransientOverload {
            message: "input ring full".to_string(),
            retry_after_ms: Some(15),
        };
        let json = serde_json::to_string(&overload).expect("serialize TransientOverload");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize TransientOverload") {
            HostResponse::TransientOverload {
                message,
                retry_after_ms,
            } => {
                assert_eq!(message, "input ring full");
                assert_eq!(retry_after_ms, Some(15));
            }
            other => panic!("TransientOverload changed variant: {other:?}"),
        }

        let unsupported = HostResponse::UnsupportedCommand {
            command: "FutureCmd".to_string(),
            message: "not supported".to_string(),
        };
        let json = serde_json::to_string(&unsupported).expect("serialize UnsupportedCommand");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize UnsupportedCommand") {
            HostResponse::UnsupportedCommand { command, message } => {
                assert_eq!(command, "FutureCmd");
                assert_eq!(message, "not supported");
            }
            other => panic!("UnsupportedCommand changed variant: {other:?}"),
        }
    }

    #[test]
    fn self_reexec_arg_matching_requires_exact_non_empty_private_args() {
        assert!(should_run_helper_for_args(
            [
                "/Applications/My App.app/Contents/MacOS/My App",
                DEFAULT_SELF_HOSTED_HELPER_ARG
            ],
            &[DEFAULT_SELF_HOSTED_HELPER_ARG]
        ));
        assert!(should_run_helper_for_args(
            ["my-app", "--internal", "vst3-helper"],
            &["--internal", "vst3-helper"]
        ));
        // Normal GUI startup or extra arguments must never accidentally trigger helper mode.
        assert!(!should_run_helper_for_args(
            ["my-app"],
            &[DEFAULT_SELF_HOSTED_HELPER_ARG]
        ));
        assert!(!should_run_helper_for_args(
            ["my-app", "project.daw"],
            &[DEFAULT_SELF_HOSTED_HELPER_ARG]
        ));
        assert!(!should_run_helper_for_args(
            ["my-app", DEFAULT_SELF_HOSTED_HELPER_ARG, "--extra"],
            &[DEFAULT_SELF_HOSTED_HELPER_ARG]
        ));
        assert!(!should_run_helper_for_args(
            ["my-app", "--wrong-flag"],
            &[DEFAULT_SELF_HOSTED_HELPER_ARG]
        ));
        // Empty expected args must always return false.
        assert!(!should_run_helper_for_args(["my-app"], &[]));
        assert!(!should_run_helper_for_args(["my-app", ""], &[""]));
    }

    #[test]
    fn self_hosted_config_rejects_empty_arguments() {
        let err = match PluginHostProcess::with_config(HelperProcessConfig::self_hosted::<
            Vec<&str>,
            &str,
        >(
            None, Vec::new(), Duration::from_secs(1)
        )) {
            Ok(_) => panic!("empty self-hosted args must be rejected"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("non-empty"),
            "unexpected error: {err}"
        );

        let err = match PluginHostProcess::with_config(HelperProcessConfig::self_hosted(
            None,
            [""],
            Duration::from_secs(1),
        )) {
            Ok(_) => panic!("blank self-hosted arg must be rejected"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("non-empty"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn isolation_error_separates_transient_overload_from_terminal_failures() {
        let transient = IsolationError::TransientOverload {
            message: "busy".to_string(),
            retry_after: Some(Duration::from_millis(5)),
        };
        assert!(transient.is_transient_overload());
        assert!(!transient.is_terminal_helper_failure());
        assert!(!transient.is_stale_generation());

        for terminal in [
            IsolationError::Crashed("segfault".to_string()),
            IsolationError::NotRunning,
            IsolationError::Timeout(Duration::from_secs(5)),
            IsolationError::ProtocolMismatch("v1 vs v2".to_string()),
        ] {
            assert!(terminal.is_terminal_helper_failure(), "{terminal:?}");
            assert!(!terminal.is_transient_overload(), "{terminal:?}");
        }

        let stale = IsolationError::StaleGeneration {
            expected: HelperGeneration::from_raw(1),
            actual: HelperGeneration::from_raw(2),
        };
        assert!(stale.is_stale_generation());
        assert!(!stale.is_transient_overload());
        assert!(!stale.is_terminal_helper_failure());
    }

    #[test]
    fn set_parameter_batch_command_round_trips_and_enforces_wire_limit() {
        use crate::parameters::{Parameter, ParameterChange, MAX_PARAMETER_BATCH_SIZE};

        let batch = vec![
            ParameterChange::new(1, 0.25, 0),
            ParameterChange::new(2, 0.75, 16),
            ParameterChange::new(1, 1.0, 64),
        ];
        let cmd = HostCommand::SetParameterBatch {
            changes: batch.clone(),
        };
        let json = serde_json::to_string(&cmd).expect("serialize SetParameterBatch");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize SetParameterBatch") {
            HostCommand::SetParameterBatch { changes } => assert_eq!(changes, batch),
            other => panic!("unexpected command variant: {other:?}"),
        }

        // Oversized batch is rejected on both serialization and deserialization.
        let over_limit = HostCommand::SetParameterBatch {
            changes: vec![ParameterChange::new(1, 0.5, 0); MAX_PARAMETER_BATCH_SIZE + 1],
        };
        assert!(
            serde_json::to_string(&over_limit).is_err(),
            "oversized parameter batch must be rejected on serialization"
        );
        let entry = format!("[1,{},0]", 0.5_f64.to_bits());
        let entries = (0..=MAX_PARAMETER_BATCH_SIZE)
            .map(|_| entry.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let oversized_json = format!("{{\"SetParameterBatch\":{{\"changes\":[{entries}]}}}}");
        assert!(
            serde_json::from_str::<HostCommand>(&oversized_json).is_err(),
            "oversized parameter batch must be rejected on deserialization"
        );

        // Parameter::is_list survives HostResponse::Parameters wire roundtrip and defaults to
        // false for older wire payloads that omit the field.
        let list_param = Parameter {
            id: 7,
            name: "Mode".to_string(),
            step_count: 2,
            is_list: true,
            ..Default::default()
        };
        let resp = HostResponse::Parameters {
            params: vec![list_param],
        };
        let encoded = serde_json::to_string(&resp).expect("serialize Parameters");
        match serde_json::from_str::<HostResponse>(&encoded).expect("deserialize Parameters") {
            HostResponse::Parameters { params } => {
                assert_eq!(params.len(), 1);
                assert!(params[0].is_list);
                assert_eq!(params[0].step_count, 2);
            }
            other => panic!("unexpected response variant: {other:?}"),
        }
    }

    #[test]
    fn gui_lifecycle_and_realtime_ipc_commands_round_trip_across_the_wire() {
        let resize = HostCommand::ResizeGui {
            width: 1024,
            height: 768,
        };
        let json = serde_json::to_string(&resize).expect("serialize ResizeGui");
        match serde_json::from_str::<HostCommand>(&json).expect("deserialize ResizeGui") {
            HostCommand::ResizeGui { width, height } => assert_eq!((width, height), (1024, 768)),
            other => panic!("ResizeGui changed variant: {other:?}"),
        }

        for cmd in [
            HostCommand::FocusGui,
            HostCommand::QueryGuiState,
            HostCommand::ServiceGui,
        ] {
            let json = serde_json::to_string(&cmd).expect("serialize GUI cmd");
            let decoded: HostCommand = serde_json::from_str(&json).expect("deserialize GUI cmd");
            assert_eq!(
                std::mem::discriminant(&decoded),
                std::mem::discriminant(&cmd)
            );
        }

        let gui_state = HostResponse::GuiState {
            is_open: true,
            closed_by_user: false,
            width: 800,
            height: 600,
            can_resize: true,
        };
        let json = serde_json::to_string(&gui_state).expect("serialize GuiState");
        match serde_json::from_str::<HostResponse>(&json).expect("deserialize GuiState") {
            HostResponse::GuiState {
                is_open,
                closed_by_user,
                width,
                height,
                can_resize,
            } => {
                assert!(is_open);
                assert!(!closed_by_user);
                assert_eq!((width, height), (800, 600));
                assert!(can_resize);
            }
            other => panic!("GuiState changed variant: {other:?}"),
        }

        #[cfg(feature = "process-isolation")]
        {
            let attach = HostCommand::AttachRealtimeTransport {
                descriptor: crate::realtime_ipc::RealtimeTransportDescriptor {
                    mapping_name: "/tmp/vst3_rt_test.shm".to_string(),
                    request_event_name: None,
                    response_event_name: None,
                    total_bytes: 4096,
                },
                config: crate::realtime_ipc::RealtimeTransportConfig::default(),
                generation: 9,
            };
            let json = serde_json::to_string(&attach).expect("serialize AttachRealtimeTransport");
            match serde_json::from_str::<HostCommand>(&json)
                .expect("deserialize AttachRealtimeTransport")
            {
                HostCommand::AttachRealtimeTransport {
                    descriptor,
                    config,
                    generation,
                } => {
                    assert_eq!(descriptor.mapping_name, "/tmp/vst3_rt_test.shm");
                    assert_eq!(descriptor.total_bytes, 4096);
                    assert_eq!(
                        config,
                        crate::realtime_ipc::RealtimeTransportConfig::default()
                    );
                    assert_eq!(generation, 9);
                }
                other => panic!("AttachRealtimeTransport changed variant: {other:?}"),
            }

            let attached = HostResponse::RealtimeTransportAttached { generation: 9 };
            let json =
                serde_json::to_string(&attached).expect("serialize RealtimeTransportAttached");
            match serde_json::from_str::<HostResponse>(&json)
                .expect("deserialize RealtimeTransportAttached")
            {
                HostResponse::RealtimeTransportAttached { generation } => assert_eq!(generation, 9),
                other => panic!("RealtimeTransportAttached changed variant: {other:?}"),
            }
        }
    }
}
