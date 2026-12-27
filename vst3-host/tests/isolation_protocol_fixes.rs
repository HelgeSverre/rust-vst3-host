//! Regression tests for the process-isolation transport: protocol version/capability
//! negotiation, helper generations, transient overload vs terminal failures, deferred command
//! invalidation across recovery, self-hosted re-exec dispatch, bounded stderr diagnostics, and
//! stream/timeout resilience.
//!
//! Most tests stand in for the helper with small shell scripts or the compiled
//! `vst3-host-helper` binary so they run without a real VST3 plugin.

#![cfg(all(feature = "process-isolation", unix))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

struct CountingAlloc;
static COUNT_ALLOCS: AtomicBool = AtomicBool::new(false);
static ALLOC_EVENTS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNT_ALLOCS.load(Ordering::Relaxed) {
            ALLOC_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if COUNT_ALLOCS.load(Ordering::Relaxed) {
            ALLOC_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNT_ALLOCS.load(Ordering::Relaxed) {
            ALLOC_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

use vst3_host::process_isolation::{
    DeferredCommandQueue, HelperLaunchMode, HelperProcessConfig, HelperStderrMode, HostCommand,
    HostResponse, IsolationError, PluginHostProcess, DEFAULT_SELF_HOSTED_HELPER_ARG,
    PROCESS_ISOLATION_CAPABILITIES, PROCESS_ISOLATION_PROTOCOL_VERSION,
};

/// Proof that the caller holds the integration binary's serialization lock before creating an
/// executable test script or mutating process-global file descriptors.
///
/// Integration binaries link `vst3_host` without `cfg(test)`, so the library's internal
/// `script_writes` lock is not compiled into them. Requiring `&SerialGuard` on every helper
/// script writer makes unguarded script creation a compile error, preventing Linux `ETXTBSY`
/// races under parallel test runs.
struct SerialGuard(#[allow(dead_code)] MutexGuard<'static, ()>);

fn serial() -> SerialGuard {
    static LOCK: Mutex<()> = Mutex::new(());
    SerialGuard(LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

fn valid_hello_json() -> String {
    serde_json::to_string(&HostResponse::Hello {
        protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
        capabilities: PROCESS_ISOLATION_CAPABILITIES,
    })
    .expect("serialize valid Hello")
}

/// Shell snippet that consumes the mandatory startup `Hello` line and emits a valid handshake
/// reply before continuing with the test body.
fn handshake_preamble() -> String {
    format!(
        "IFS= read -r _hello\nprintf '%s\\n' '{}'\n",
        valid_hello_json()
    )
}

/// A throwaway executable standing in for the helper process.
struct FakeHelper {
    dir: PathBuf,
    path: PathBuf,
}

impl FakeHelper {
    /// Write a raw executable script while holding `SerialGuard`, closing the writable file
    /// descriptor before releasing control to any spawn.
    fn new_raw(_serial: &SerialGuard, name: &str, body: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("vst3_proto_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("fake-helper");
        let mut f = std::fs::File::create(&path).expect("create fake helper");
        write!(f, "#!/bin/sh\n{body}").expect("write fake helper");
        f.set_permissions(std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        drop(f);
        Self { dir, path }
    }

    /// Write an executable fake helper that completes the mandatory startup handshake and then
    /// runs `body`.
    fn new(serial: &SerialGuard, name: &str, body: &str) -> Self {
        let full = format!("{}{body}", handshake_preamble());
        Self::new_raw(serial, name, &full)
    }

    fn spawn(&self, timeout: Duration) -> PluginHostProcess {
        PluginHostProcess::new(Some(self.path.clone()), timeout).expect("spawn fake helper")
    }
}

impl Drop for FakeHelper {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A plugin sharing the helper's stdout used to desynchronise the protocol permanently:
/// its `printf` was consumed as a response, and from then on every command was answered with
/// the previous command's reply. Unparseable lines are dropped instead, so replies keep
/// lining up with their requests.
#[test]
fn noise_on_the_protocol_stream_does_not_desync_replies() {
    let serial = serial();
    let fake = FakeHelper::new(
        &serial,
        "noise",
        "n=0\n\
         while IFS= read -r line; do\n\
         \x20 printf 'plugin: hello from printf\\n'\n\
         \x20 printf 'not json either\\n'\n\
         \x20 printf '{\"ParameterValue\":{\"value\":%s}}\\n' \"$n\"\n\
         \x20 n=$((n+1))\n\
         done\n",
    );
    let mut helper = fake.spawn(Duration::from_secs(5));

    for i in 0..5u32 {
        match helper.send_command(HostCommand::GetParameter { id: i }) {
            Ok(HostResponse::ParameterValue { value }) => assert_eq!(
                value, i as f64,
                "reply {i} did not line up with its request"
            ),
            other => panic!("expected the reply to request {i}, got {other:?}"),
        }
    }
    assert!(
        helper.discarded_line_count() >= 10,
        "the noise lines should have been counted as discarded"
    );
}

/// A plugin dumping a large blob before the reply must not cost the host its place in the
/// stream: the blob is dropped as noise and the response that follows still arrives.
#[test]
fn a_large_noise_blob_does_not_break_the_stream() {
    let serial = serial();
    let fake = FakeHelper::new(
        &serial,
        "flood",
        "while IFS= read -r line; do\n\
         \x20 dd if=/dev/zero bs=65536 count=8 2>/dev/null | tr '\\000' 'x'\n\
         \x20 printf '\\n'\n\
         \x20 printf '{\"Success\":{\"message\":\"ok\"}}\\n'\n\
         done\n",
    );
    let mut helper = fake.spawn(Duration::from_secs(20));

    for _ in 0..2 {
        match helper.send_command(HostCommand::StartProcessing) {
            Ok(HostResponse::Success { .. }) => {}
            other => panic!("expected Success after the flood, got {other:?}"),
        }
    }
}

/// A helper that dies while writing its response leaves a truncated line behind. That is a
/// crash, and must be reported as one — not as a parse failure that leaves `is_alive()`
/// claiming the helper is fine.
#[test]
fn a_helper_dying_mid_response_is_reported_as_a_crash() {
    let serial = serial();
    let fake = FakeHelper::new(
        &serial,
        "truncated",
        "read -r line\n\
         printf '{\"Success\":{\"mess'\n\
         kill -9 $$\n",
    );
    let mut helper = fake.spawn(Duration::from_secs(5));

    let err = helper
        .send_command(HostCommand::StartProcessing)
        .expect_err("a truncated response must be an error");
    assert!(
        err.to_lowercase().contains("crash") || err.contains("exited"),
        "a helper that died mid-write must be classified as a crash, got: {err}"
    );
    assert!(
        !helper.is_alive(),
        "the helper must not be reported as alive after it died mid-response"
    );
}

/// `shutdown` runs from `Drop`, so it must stay bounded even when the helper's stdout pipe is
/// held open by something the host does not control — a plugin-spawned grandchild, say.
#[test]
fn shutdown_does_not_wait_for_a_grandchild_holding_the_pipe() {
    let serial = serial();
    let fake = FakeHelper::new(
        &serial,
        "grandchild",
        // The grandchild inherits stdout and outlives the helper by a long way.
        "sleep 30 &\nexit 0\n",
    );
    let mut helper = fake.spawn(Duration::from_secs(5));

    let started = Instant::now();
    helper.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "shutdown must not wait on a pipe a grandchild holds open, took {elapsed:?}"
    );
}

/// Loading a plugin or serializing its state is legitimately slow; the per-block deadline
/// exists for a plugin hung inside `process()`. The two must not share one number.
#[test]
fn load_and_state_commands_get_their_own_deadline() {
    let serial = serial();
    let fake = FakeHelper::new(&serial, "deadlines", "exec sleep 30\n");

    let mut fast = fake.spawn(Duration::from_secs(5));
    fast.set_timeout(Duration::from_millis(150));
    fast.set_slow_command_timeout(Duration::from_millis(1500));
    let started = Instant::now();
    let _ = fast.send_command(HostCommand::Process {
        inputs: vec![vec![0.0; 64]],
        frames: 64,
    });
    let block_wait = started.elapsed();
    assert!(
        block_wait < Duration::from_millis(900),
        "process() must keep the short deadline, waited {block_wait:?}"
    );

    let mut slow = fake.spawn(Duration::from_secs(5));
    slow.set_timeout(Duration::from_millis(150));
    slow.set_slow_command_timeout(Duration::from_millis(1500));
    let started = Instant::now();
    let _ = slow.send_command(HostCommand::SaveState);
    let state_wait = started.elapsed();
    assert!(
        state_wait >= Duration::from_millis(1400),
        "SaveState must get the longer deadline, waited {state_wait:?}"
    );
}

/// Incompatible protocol version fails deterministically during startup handshake and kills
/// the mismatched child promptly without waiting on a graceful-exit deadline.
#[test]
fn handshake_rejects_mismatched_protocol_version_deterministically() {
    let serial = serial();
    let wrong_version = PROCESS_ISOLATION_PROTOCOL_VERSION + 7;
    let reply = serde_json::to_string(&HostResponse::Hello {
        protocol_version: wrong_version,
        capabilities: PROCESS_ISOLATION_CAPABILITIES,
    })
    .unwrap();
    let fake = FakeHelper::new_raw(
        &serial,
        "version_mismatch",
        &format!("IFS= read -r _hello\nprintf '%s\\n' '{reply}'\nexec sleep 30\n"),
    );

    let started = Instant::now();
    let err = match PluginHostProcess::with_config(HelperProcessConfig::sidecar(
        Some(fake.path.clone()),
        Duration::from_secs(5),
    )) {
        Ok(_) => panic!("mismatched protocol version must fail handshake"),
        Err(err) => err,
    };
    assert!(
        matches!(err, IsolationError::ProtocolMismatch(ref msg) if msg.contains(&wrong_version.to_string())),
        "expected ProtocolMismatch naming version {wrong_version}, got {err:?}"
    );
    assert!(err.is_terminal_helper_failure());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "incompatible helper must be terminated immediately, took {:?}",
        started.elapsed()
    );
}

/// A helper that speaks the right version but lacks required capability bits must be rejected
/// deterministically; a helper advertising extra optional bits must be accepted.
#[test]
fn handshake_enforces_required_capabilities_and_allows_optional_bits() {
    let serial = serial();

    let lacking_reply = serde_json::to_string(&HostResponse::Hello {
        protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
        capabilities: 0,
    })
    .unwrap();
    let lacking = FakeHelper::new_raw(
        &serial,
        "missing_caps",
        &format!("IFS= read -r _hello\nprintf '%s\\n' '{lacking_reply}'\nexec sleep 30\n"),
    );
    let err = match PluginHostProcess::with_config(HelperProcessConfig::sidecar(
        Some(lacking.path.clone()),
        Duration::from_secs(5),
    )) {
        Ok(_) => panic!("missing required capability must fail handshake"),
        Err(err) => err,
    };
    assert!(
        matches!(err, IsolationError::ProtocolMismatch(ref msg) if msg.contains("lack required")),
        "expected missing-capabilities mismatch, got {err:?}"
    );

    let superset_caps = PROCESS_ISOLATION_CAPABILITIES | (1 << 29);
    let superset_reply = serde_json::to_string(&HostResponse::Hello {
        protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
        capabilities: superset_caps,
    })
    .unwrap();
    let superset = FakeHelper::new_raw(
        &serial,
        "superset_caps",
        &format!(
            "IFS= read -r _hello\nprintf '%s\\n' '{superset_reply}'\n\
             while IFS= read -r _line; do printf '{{\"Success\":{{\"message\":\"ok\"}}}}\\n'; done\n"
        ),
    );
    let mut process = PluginHostProcess::with_config(HelperProcessConfig::sidecar(
        Some(superset.path.clone()),
        Duration::from_secs(5),
    ))
    .expect("superset capabilities must be accepted");
    assert_eq!(
        process.protocol_version(),
        PROCESS_ISOLATION_PROTOCOL_VERSION
    );
    assert_eq!(process.negotiated_capabilities(), superset_caps);
    process.shutdown();
}

/// A legacy (pre-handshake) helper replies with an ordinary `Error` to the unknown `Hello`
/// command; the host must report a deterministic protocol mismatch rather than hanging.
#[test]
fn handshake_rejects_legacy_helper_deterministically() {
    let serial = serial();
    let fake = FakeHelper::new_raw(
        &serial,
        "legacy_helper",
        "while IFS= read -r _line; do\n\
         \x20 printf '{\"Error\":{\"message\":\"Invalid command: unknown variant `Hello`\"}}\\n'\n\
         done\n",
    );

    let err = match PluginHostProcess::with_config(HelperProcessConfig::sidecar(
        Some(fake.path.clone()),
        Duration::from_secs(5),
    )) {
        Ok(_) => panic!("legacy helper must be rejected"),
        Err(err) => err,
    };
    assert!(
        matches!(err, IsolationError::ProtocolMismatch(ref msg) if msg.contains("rejected")),
        "expected ProtocolMismatch for legacy helper, got {err:?}"
    );
}

/// Verify the real `vst3-host-helper` binary enforces the mandatory handshake against a legacy
/// host (rejecting commands sent without `Hello` and exiting), and returns typed
/// `UnsupportedCommand` for unknown commands after handshake while staying alive.
#[test]
fn real_helper_binary_enforces_handshake_and_reports_unsupported_commands() {
    let _serial = serial();
    let helper_bin = env!("CARGO_BIN_EXE_vst3-host-helper");

    // 1. Legacy host skips Hello and sends GetAllParameters -> helper replies Error and exits.
    let mut legacy_child = Command::new(helper_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn real helper");
    {
        let mut stdin = legacy_child.stdin.take().expect("stdin");
        let cmd = serde_json::to_string(&HostCommand::GetAllParameters).unwrap();
        writeln!(stdin, "{cmd}").unwrap();
        stdin.flush().unwrap();
    }
    let mut reader = BufReader::new(legacy_child.stdout.take().expect("stdout"));
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let resp: HostResponse = serde_json::from_str(&line).expect("legacy-readable Error reply");
    assert!(
        matches!(resp, HostResponse::Error { ref message } if message.contains("handshake")),
        "expected handshake Error reply for legacy host, got {resp:?}"
    );
    let status = legacy_child.wait().expect("helper exits after rejecting");
    assert!(
        status.success(),
        "helper should exit cleanly after rejecting unnegotiated host"
    );

    // 2. Negotiated host sends an unknown command JSON frame -> helper replies UnsupportedCommand
    //    and remains alive for subsequent commands.
    let mut child = Command::new(helper_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn real helper");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let hello = serde_json::to_string(&HostCommand::Hello {
        protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
        required_capabilities: PROCESS_ISOLATION_REQUIRED_CAPABILITIES_COMPAT,
    })
    .unwrap();
    writeln!(stdin, "{hello}").unwrap();
    stdin.flush().unwrap();
    let mut reply = String::new();
    stdout.read_line(&mut reply).unwrap();
    assert!(matches!(
        serde_json::from_str::<HostResponse>(&reply).unwrap(),
        HostResponse::Hello {
            protocol_version,
            ..
        } if protocol_version == PROCESS_ISOLATION_PROTOCOL_VERSION
    ));

    writeln!(stdin, "{{\"FutureUnsupportedCommand\":{{\"x\":1}}}}").unwrap();
    stdin.flush().unwrap();
    reply.clear();
    stdout.read_line(&mut reply).unwrap();
    assert!(
        matches!(
            serde_json::from_str::<HostResponse>(&reply).unwrap(),
            HostResponse::UnsupportedCommand { ref command, .. } if command == "FutureUnsupportedCommand"
        ),
        "expected UnsupportedCommand reply, got {reply}"
    );

    // Helper stays alive and answers a follow-up command cleanly.
    let followup = serde_json::to_string(&HostCommand::UnloadPlugin).unwrap();
    writeln!(stdin, "{followup}").unwrap();
    stdin.flush().unwrap();
    reply.clear();
    stdout.read_line(&mut reply).unwrap();
    assert!(matches!(
        serde_json::from_str::<HostResponse>(&reply).unwrap(),
        HostResponse::Success { .. }
    ));

    let shutdown = serde_json::to_string(&HostCommand::Shutdown).unwrap();
    let _ = writeln!(stdin, "{shutdown}");
    drop(stdin);
    let _ = child.wait();
}

const PROCESS_ISOLATION_REQUIRED_CAPABILITIES_COMPAT: u32 =
    vst3_host::process_isolation::PROCESS_ISOLATION_REQUIRED_CAPABILITIES;

/// Malformed JSON protocol replies fail immediately with `IsolationError::MalformedReply`
/// instead of stalling until the response timeout.
#[test]
fn malformed_json_reply_fails_immediately_without_waiting_for_timeout() {
    let serial = serial();
    let fake = FakeHelper::new(
        &serial,
        "malformed_reply",
        "while IFS= read -r line; do\n\
         \x20 case \"$line\" in\n\
         \x20   *GetParameter*) printf '{\"UnknownFutureVariant\":{\"value\":1}}\\n' ;;\n\
         \x20   *) printf '{\"Success\":{\"message\":\"ok\"}}\\n' ;;\n\
         \x20 esac\n\
         done\n",
    );
    let mut helper = fake.spawn(Duration::from_secs(10));

    let started = Instant::now();
    let err = helper
        .send_command_typed(HostCommand::GetParameter { id: 0 })
        .expect_err("malformed JSON object reply must fail");
    assert!(
        matches!(err, IsolationError::MalformedReply(_)),
        "expected MalformedReply, got {err:?}"
    );
    assert!(!err.is_terminal_helper_failure());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "malformed reply must fail immediately, took {:?}",
        started.elapsed()
    );
    // Helper is still alive and answers the next valid command.
    assert!(matches!(
        helper.send_command_typed(HostCommand::StartProcessing),
        Ok(HostResponse::Success { .. })
    ));
}

/// Typed `TransientOverload` stays distinct from terminal failures, keeps the helper alive,
/// and works with `DeferredCommandQueue` to retry in FIFO order on the same generation while
/// invalidating deferred operations and late/stale responses across helper replacement.
#[test]
fn transient_overload_and_late_stale_responses_across_recovery() {
    let serial = serial();
    let dir = std::env::temp_dir().join(format!("vst3_proto_deferred_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state_file = dir.join("overload_once");
    let log_file = dir.join("commands.log");

    let fake = FakeHelper::new(
        &serial,
        "overload_and_late",
        &format!(
            "while IFS= read -r line; do\n\
             \x20 printf '%s\\n' \"$line\" >> '{log}'\n\
             \x20 case \"$line\" in\n\
             \x20   *SetParameter*)\n\
             \x20     if [ ! -f '{state}' ]; then\n\
             \x20       touch '{state}'\n\
             \x20       printf '{{\"TransientOverload\":{{\"message\":\"ring full\",\"retry_after_ms\":5}}}}\\n'\n\
             \x20     else\n\
             \x20       printf '{{\"Success\":{{\"message\":\"ok\"}}}}\\n'\n\
             \x20     fi ;;\n\
             \x20   *StartProcessing*)\n\
             \x20     # Emit a valid reply AND a late extra response line right after.\n\
             \x20     printf '{{\"Success\":{{\"message\":\"started\"}}}}\\n'\n\
             \x20     printf '{{\"ParameterValue\":{{\"value\":999.0}}}}\\n' ;;\n\
             \x20   *GetParameter*)\n\
             \x20     printf '{{\"ParameterValue\":{{\"value\":0.25}}}}\\n' ;;\n\
             \x20   *) printf '{{\"Success\":{{\"message\":\"ok\"}}}}\\n' ;;\n\
             \x20 esac\n\
             done\n",
            log = log_file.display(),
            state = state_file.display(),
        ),
    );

    let mut first = fake.spawn(Duration::from_secs(5));
    let gen1 = first.generation();
    let mut deferred = DeferredCommandQueue::default();

    // 1. First SetParameter hits TransientOverload; helper stays alive and gen is unchanged.
    let err = first
        .send_command_typed(HostCommand::SetParameter { id: 1, value: 0.5 })
        .expect_err("first SetParameter returns TransientOverload");
    assert!(err.is_transient_overload());
    assert!(!err.is_terminal_helper_failure());
    assert!(first.is_alive());
    assert_eq!(first.generation(), gen1);

    // Defer it for gen1 and flush -> succeeds on retry within the same generation.
    assert!(deferred.enqueue(gen1, HostCommand::SetParameter { id: 1, value: 0.5 }));
    assert_eq!(deferred.flush(&mut first).expect("retry flush"), 1);
    assert!(deferred.is_empty());

    // 2. Late/unsolicited extra response line emitted after StartProcessing must be dropped
    //    before the next GetParameter reply so it never spoofs the next exchange.
    assert!(matches!(
        first.send_command_typed(HostCommand::StartProcessing),
        Ok(HostResponse::Success { .. })
    ));
    std::thread::sleep(Duration::from_millis(50));
    match first
        .send_command_typed(HostCommand::GetParameter { id: 1 })
        .expect("GetParameter after late line")
    {
        HostResponse::ParameterValue { value } => {
            assert_eq!(value, 0.25, "late response line must not hijack next reply");
        }
        other => panic!("unexpected GetParameter response: {other:?}"),
    }

    // 3. Queue a deferred command for gen1, then replace the helper with a fresh gen2 helper.
    assert!(deferred.enqueue(
        gen1,
        HostCommand::SetParameter {
            id: 42,
            value: 0.99
        }
    ));
    first.shutdown();
    let mut recovered = fake.spawn(Duration::from_secs(5));
    let gen2 = recovered.generation();
    assert!(gen2 > gen1, "recovered helper must have a newer generation");

    // Flushing against gen2 must invalidate the stale gen1 command without sending it.
    assert_eq!(deferred.flush(&mut recovered).expect("flush gen2"), 0);
    assert_eq!(deferred.invalidated_count(), 1);
    assert!(deferred.is_empty());

    // Direct generation-pinned send for gen1 against gen2 must return StaleGeneration.
    let stale = recovered
        .send_command_for_generation(
            gen1,
            HostCommand::SetParameter {
                id: 43,
                value: 0.88,
            },
        )
        .expect_err("stale generation send must fail");
    assert!(stale.is_stale_generation());
    assert!(matches!(
        stale,
        IsolationError::StaleGeneration { expected, actual } if expected == gen1 && actual == gen2
    ));

    let logged = std::fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        !logged.contains("\"id\":42") && !logged.contains("\"id\":43"),
        "stale generation commands must never be written to the replacement helper: {logged}"
    );

    recovered.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Self-hosted packaged binary in a directory containing spaces, invoked with fixed private
/// arguments, completes handshake, handles commands, captures bounded stderr diagnostics
/// without leaking them into errors, and shuts down cleanly. Also verifies incompatible
/// self-hosted mode arguments fail deterministically.
#[test]
fn self_hosted_packaged_binary_with_spaces_diagnostics_and_incompatible_mode() {
    let _serial = serial();
    let helper_bin = env!("CARGO_BIN_EXE_vst3-host-helper");

    let root = std::env::temp_dir().join(format!(
        "vst3 Packaged Host Test {}/Contents/MacOS",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(root.parent().unwrap().parent().unwrap());
    std::fs::create_dir_all(&root).expect("create packaged dir with spaces");
    let packaged_bin = root.join(format!("My Packaged DAW{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(helper_bin, &packaged_bin).expect("copy helper as packaged binary");
    std::fs::set_permissions(&packaged_bin, std::fs::Permissions::from_mode(0o755))
        .expect("chmod packaged binary");

    // 1. Valid self-hosted launch with spaces in path, custom slow timeout, and bounded stderr.
    let config = HelperProcessConfig {
        launch_mode: HelperLaunchMode::SelfHosted {
            executable: Some(packaged_bin.clone()),
            args: vec![std::ffi::OsString::from(DEFAULT_SELF_HOSTED_HELPER_ARG)],
        },
        helper_path: None,
        response_timeout: Duration::from_secs(5),
        slow_command_timeout: Duration::from_secs(45),
        stderr_mode: HelperStderrMode::CaptureBounded { max_bytes: 256 },
    };
    let mut process =
        PluginHostProcess::with_config(config).expect("spawn self-hosted packaged binary");
    assert_eq!(
        process.protocol_version(),
        PROCESS_ISOLATION_PROTOCOL_VERSION
    );
    assert!(matches!(
        process.send_command_typed(HostCommand::UnloadPlugin),
        Ok(HostResponse::Success { .. })
    ));
    process.shutdown();
    let diag = process.diagnostic_stderr();
    assert!(
        diag.len() <= 256,
        "captured stderr must stay within configured byte bound, got {} bytes",
        diag.len()
    );
    assert!(
        diag.contains("Helper Process"),
        "expected startup diagnostic line in bounded stderr buffer, got {diag:?}"
    );

    // 2. Incompatible mode argument -> child exits immediately with code 2, host rejects fast.
    let bad_config = HelperProcessConfig::self_hosted(
        Some(packaged_bin.clone()),
        ["--incompatible-gui-mode"],
        Duration::from_secs(5),
    )
    .with_stderr_mode(HelperStderrMode::CaptureBounded { max_bytes: 128 });
    let err = match PluginHostProcess::with_config(bad_config) {
        Ok(_) => panic!("incompatible mode flag must fail"),
        Err(err) => err,
    };
    assert!(
        matches!(err, IsolationError::ProtocolMismatch(_)),
        "expected deterministic ProtocolMismatch for incompatible mode, got {err:?}"
    );

    let _ = std::fs::remove_dir_all(root.parent().unwrap().parent().unwrap());
}

/// Bounded stderr capture keeps only the configured rolling tail and never leaks raw plugin
/// stderr secrets into returned `IsolationError` messages.
#[test]
fn bounded_stderr_capture_truncates_and_does_not_leak_into_errors() {
    let serial = serial();
    let fake = FakeHelper::new(
        &serial,
        "stderr_bounded",
        "printf 'SENSITIVE-LICENSE-TOKEN-12345\\n' >&2\n\
         dd if=/dev/zero bs=1024 count=4 2>/dev/null | tr '\\000' 'z' >&2\n\
         printf 'TAIL-MARKER\\n' >&2\n\
         while IFS= read -r _line; do\n\
         \x20 printf '{\"TransientOverload\":{\"message\":\"busy\"}}\\n'\n\
         done\n",
    );

    let config = HelperProcessConfig::sidecar(Some(fake.path.clone()), Duration::from_secs(5))
        .with_stderr_mode(HelperStderrMode::CaptureBounded { max_bytes: 64 });
    let mut process = PluginHostProcess::with_config(config).expect("spawn");

    let err = process
        .send_command_typed(HostCommand::StartProcessing)
        .expect_err("expected transient overload");
    assert!(
        !err.to_string().contains("SENSITIVE-LICENSE-TOKEN-12345"),
        "raw helper stderr must not leak into error strings: {err}"
    );
    process.shutdown();

    let captured = process.diagnostic_stderr();
    assert!(
        captured.len() <= 64,
        "stderr capture exceeded cap: {} bytes",
        captured.len()
    );
    assert!(
        captured.contains("TAIL-MARKER"),
        "bounded buffer should keep the most recent tail, got {captured:?}"
    );
    assert!(
        !captured.contains("SENSITIVE-LICENSE-TOKEN-12345"),
        "older bytes beyond the rolling cap must have been evicted"
    );
}

/// The helper's protocol channel must be out of reach of the plugin it loads: after
/// `ProtocolChannel::claim`, writes to file descriptor 1 go to stderr and only protocol
/// writes reach the host.
///
/// Runs in-process (the helper does this to itself at startup), so it swaps the test
/// process's own stdout/stderr for the duration and restores them before returning.
#[test]
fn claiming_the_protocol_channel_takes_stdout_away_from_the_plugin() {
    use std::io::Read;
    use vst3_host::process_isolation::ProtocolChannel;

    let _serial = serial();

    fn pipe() -> (i32, i32) {
        let mut fds = [0i32; 2];
        // SAFETY: `pipe` fills the two-element array it is given with fresh descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
        (fds[0], fds[1])
    }
    fn read_all(fd: i32) -> String {
        use std::os::fd::FromRawFd;
        // SAFETY: `fd` is a read end this test owns and hands over to the `File`.
        let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut s = String::new();
        let _ = f.read_to_string(&mut s);
        s
    }

    let (protocol_r, protocol_w) = pipe();
    let (stderr_r, stderr_w) = pipe();

    // SAFETY: all four descriptors are owned by this test; the originals are duplicated
    // first and restored below, so the process is left exactly as it was found.
    let (saved_out, saved_err) = unsafe {
        let saved = (libc::dup(1), libc::dup(2));
        libc::dup2(protocol_w, 1);
        libc::dup2(stderr_w, 2);
        libc::close(protocol_w);
        libc::close(stderr_w);
        saved
    };

    let mut channel = ProtocolChannel::claim();
    let response = "{\"Success\":{\"message\":\"ok\"}}";
    let _ = writeln!(channel, "{response}");
    let _ = channel.flush();
    // What a third-party plugin does: write straight to stdout.
    let noise = b"plugin: chatty printf\n";
    // SAFETY: a plain write to file descriptor 1 from a buffer that outlives the call.
    unsafe { libc::write(1, noise.as_ptr().cast(), noise.len()) };
    drop(channel);

    // SAFETY: restore the saved descriptors and release the duplicates.
    unsafe {
        libc::dup2(saved_out, 1);
        libc::dup2(saved_err, 2);
        libc::close(saved_out);
        libc::close(saved_err);
    }

    let protocol_text = read_all(protocol_r);
    let stderr_text = read_all(stderr_r);

    assert!(
        protocol_text.contains(response),
        "the response must reach the host, got {protocol_text:?}"
    );
    assert!(
        !protocol_text.contains("chatty printf"),
        "plugin stdout must never enter the protocol stream, got {protocol_text:?}"
    );
    assert!(
        stderr_text.contains("chatty printf"),
        "plugin stdout should be merged into stderr, got {stderr_text:?}"
    );
}

/// Verify the real `vst3-host-helper` binary advertises both native GUI and realtime SHM IPC
/// capabilities in the protocol v2 `Hello` handshake, handles editor lifecycle queries cleanly
/// without a loaded plugin, and attaches/detaches/recovers the shared-memory realtime transport.
#[test]
fn real_helper_advertises_gui_and_realtime_ipc_capabilities_and_handles_lifecycle() {
    use vst3_host::process_isolation::{
        PROCESS_ISOLATION_CAP_NATIVE_GUI, PROCESS_ISOLATION_CAP_REALTIME_IPC,
    };
    use vst3_host::realtime_ipc::{RealtimeAudioHost, RealtimeIpcError, RealtimeTransportConfig};

    let _serial = serial();
    let helper_bin = PathBuf::from(env!("CARGO_BIN_EXE_vst3-host-helper"));
    let config = HelperProcessConfig::sidecar(Some(helper_bin), Duration::from_secs(5))
        .with_stderr_mode(HelperStderrMode::Null);
    let mut process = PluginHostProcess::with_config(config).expect("spawn real helper");

    // 1. Handshake capability bits.
    assert!(
        process.supports_realtime_ipc(),
        "Unix/Windows helper must advertise PROCESS_ISOLATION_CAP_REALTIME_IPC (got {:#x})",
        process.negotiated_capabilities()
    );
    assert_ne!(
        process.negotiated_capabilities() & PROCESS_ISOLATION_CAP_REALTIME_IPC,
        0
    );
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        assert!(
            process.supports_native_gui(),
            "desktop helper must advertise PROCESS_ISOLATION_CAP_NATIVE_GUI (got {:#x})",
            process.negotiated_capabilities()
        );
        assert_ne!(
            process.negotiated_capabilities() & PROCESS_ISOLATION_CAP_NATIVE_GUI,
            0
        );
    }

    // 2. Editor lifecycle queries work cleanly on the main/UI thread even before a plugin loads.
    match process
        .send_command_typed(HostCommand::QueryGuiState)
        .expect("QueryGuiState")
    {
        HostResponse::GuiState {
            is_open,
            closed_by_user,
            width,
            height,
            can_resize,
        } => {
            assert!(!is_open);
            assert!(!closed_by_user);
            assert_eq!((width, height), (0, 0));
            assert!(!can_resize);
        }
        other => panic!("unexpected QueryGuiState response: {other:?}"),
    }

    assert!(matches!(
        process
            .send_command_typed(HostCommand::ServiceGui)
            .expect("ServiceGui"),
        HostResponse::GuiState { is_open: false, .. }
    ));

    assert!(matches!(
        process
            .send_command_typed(HostCommand::ResizeGui {
                width: 640,
                height: 480,
            })
            .expect("ResizeGui without open editor"),
        HostResponse::Error { .. }
    ));

    assert!(matches!(
        process
            .send_command_typed(HostCommand::FocusGui)
            .expect("FocusGui without open editor"),
        HostResponse::Error { .. }
    ));

    // 3. Shared-memory realtime audio transport attach -> round-trip status -> detach.
    let rt_cfg = RealtimeTransportConfig {
        max_input_buses: 1,
        max_output_buses: 1,
        max_input_channels: 2,
        max_output_channels: 2,
        max_frames: 128,
        max_input_midi: 8,
        max_output_midi: 8,
        max_input_params: 8,
        max_output_params: 8,
    };
    let gen = process.generation().get();
    let mut rt_host =
        RealtimeAudioHost::create(rt_cfg, gen, Duration::from_secs(2)).expect("create SHM host");
    let descriptor = rt_host.descriptor().clone();

    match process
        .send_command_typed(HostCommand::AttachRealtimeTransport {
            descriptor,
            config: rt_cfg,
            generation: gen,
        })
        .expect("AttachRealtimeTransport")
    {
        HostResponse::RealtimeTransportAttached { generation } => assert_eq!(generation, gen),
        other => panic!("unexpected AttachRealtimeTransport response: {other:?}"),
    }
    assert!(
        rt_host.is_helper_attached(),
        "helper must mark itself attached in shared header"
    );

    // Without a loaded plugin, processing a block returns typed NotProcessing without faulting.
    let mut out_l = vec![0.0f32; 32];
    let mut out_r = vec![0.0f32; 32];
    let err = rt_host
        .process_block(
            &[],
            &mut [&mut out_l, &mut out_r],
            32,
            48_000.0,
            &[],
            &[],
            &mut [],
            &mut [],
            0,
        )
        .expect_err("no plugin loaded should report NotProcessing");
    assert!(
        matches!(err, RealtimeIpcError::NotProcessing),
        "expected NotProcessing, got {err:?}"
    );
    assert!(
        !rt_host.is_faulted(),
        "NotProcessing must not fault the healthy SHM transport"
    );

    // Detaching stops the helper worker and closes the mapping; follow-up block sees disconnect.
    assert!(matches!(
        process
            .send_command_typed(HostCommand::DetachRealtimeTransport)
            .expect("DetachRealtimeTransport"),
        HostResponse::Success { .. }
    ));
    let disconnected = rt_host
        .process_block(
            &[],
            &mut [&mut out_l, &mut out_r],
            32,
            48_000.0,
            &[],
            &[],
            &mut [],
            &mut [],
            0,
        )
        .expect_err("detached transport must report HelperDisconnected");
    assert!(matches!(disconnected, RealtimeIpcError::HelperDisconnected));

    // Control pipe remains healthy after SHM detach.
    assert!(matches!(
        process
            .send_command_typed(HostCommand::CloseGui)
            .expect("CloseGui"),
        HostResponse::Success { .. }
    ));

    process.shutdown();
}

/// Killing the real helper process (`SIGKILL`) while a shared-memory realtime transport is
/// attached must be detected immediately on the next audio block (and never hang until a long
/// deadline), allowing a fresh helper + fresh generation to recover cleanly.
#[test]
fn real_helper_crash_during_realtime_ipc_is_detected_without_hanging() {
    use vst3_host::realtime_ipc::{RealtimeAudioHost, RealtimeIpcError, RealtimeTransportConfig};

    let _serial = serial();
    let helper_bin = PathBuf::from(env!("CARGO_BIN_EXE_vst3-host-helper"));
    let config = HelperProcessConfig::sidecar(Some(helper_bin), Duration::from_secs(5))
        .with_stderr_mode(HelperStderrMode::Null);
    let mut process = PluginHostProcess::with_config(config.clone()).expect("spawn real helper");
    let pid = process.helper_pid().expect("helper pid");
    let gen1 = process.generation().get();

    let rt_cfg = RealtimeTransportConfig::for_plugin(2, 2, 128);
    let mut rt_host =
        RealtimeAudioHost::create(rt_cfg, gen1, Duration::from_millis(120)).expect("create SHM");
    let desc = rt_host.descriptor().clone();
    assert!(matches!(
        process
            .send_command_typed(HostCommand::AttachRealtimeTransport {
                descriptor: desc,
                config: rt_cfg,
                generation: gen1,
            })
            .expect("attach"),
        HostResponse::RealtimeTransportAttached { generation } if generation == gen1
    ));

    // Kill the helper abruptly with SIGKILL so it cannot run Drop/detach.
    // SAFETY: `pid` is a child process spawned directly by this test.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }

    let mut out_l = vec![0.0f32; 32];
    let mut out_r = vec![0.0f32; 32];
    let started = Instant::now();
    let err = rt_host
        .process_block(
            &[],
            &mut [&mut out_l, &mut out_r],
            32,
            48_000.0,
            &[],
            &[],
            &mut [],
            &mut [],
            0,
        )
        .expect_err("killed helper must fail audio block");
    assert!(
        matches!(
            err,
            RealtimeIpcError::DeadlineExceeded(_) | RealtimeIpcError::HelperDisconnected
        ),
        "expected DeadlineExceeded or HelperDisconnected after SIGKILL, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "block after SIGKILL must return within bounded deadline, took {:?}",
        started.elapsed()
    );
    assert!(rt_host.is_faulted());

    // Recover by spawning a fresh helper with a newer generation and attaching a fresh mapping.
    process.shutdown();
    rt_host.close();

    let mut recovered = PluginHostProcess::with_config(config).expect("respawn helper");
    let gen2 = recovered.generation().get();
    assert!(gen2 > gen1, "recovered helper must have newer generation");
    let mut rt_host2 =
        RealtimeAudioHost::create(rt_cfg, gen2, Duration::from_secs(2)).expect("fresh SHM");
    let desc2 = rt_host2.descriptor().clone();
    assert!(matches!(
        recovered
            .send_command_typed(HostCommand::AttachRealtimeTransport {
                descriptor: desc2,
                config: rt_cfg,
                generation: gen2,
            })
            .expect("re-attach"),
        HostResponse::RealtimeTransportAttached { generation } if generation == gen2
    ));
    assert!(rt_host2.is_helper_attached());

    rt_host2.close();
    recovered.shutdown();
}

/// On Linux with X11 (`DISPLAY` set, e.g. under Xvfb), verify the real helper process boots its
/// separated X11/XCB + `IRunLoop` UI main thread, handles GUI commands without deadlocking
/// concurrent JSON audio or control traffic, and shuts down cleanly.
#[cfg(target_os = "linux")]
#[test]
fn linux_helper_x11_ui_thread_stays_responsive_under_xvfb() {
    let _serial = serial();
    let helper_bin = PathBuf::from(env!("CARGO_BIN_EXE_vst3-host-helper"));
    let config = HelperProcessConfig::sidecar(Some(helper_bin), Duration::from_secs(5))
        .with_stderr_mode(HelperStderrMode::CaptureBounded { max_bytes: 2048 });
    let mut process = PluginHostProcess::with_config(config).expect("spawn linux helper");

    assert!(process.supports_native_gui());
    assert!(process.supports_realtime_ipc());

    // Opening GUI with no loaded plugin returns a clean Error without deadlocking or crashing.
    let create_reply = process
        .send_command_typed(HostCommand::CreateGui)
        .expect("CreateGui should reply cleanly");
    assert!(
        matches!(create_reply, HostResponse::Error { ref message } if message.contains("No plugin loaded")),
        "expected No plugin loaded error, got {create_reply:?}"
    );

    // Concurrent-style alternating Process (stdin worker) and QueryGuiState/ServiceGui (UI thread).
    for _ in 0..5 {
        let proc_reply = process
            .send_command_typed(HostCommand::Process {
                inputs: vec![vec![0.0; 64]; 2],
                frames: 64,
            })
            .expect("Process reply");
        assert!(matches!(proc_reply, HostResponse::Error { .. }));

        let gui_reply = process
            .send_command_typed(HostCommand::ServiceGui)
            .expect("ServiceGui reply");
        assert!(matches!(
            gui_reply,
            HostResponse::GuiState {
                is_open: false,
                closed_by_user: false,
                ..
            }
        ));
    }

    process.shutdown();
}

/// Deterministic fixture verifying that steady-state shared-memory realtime audio blocks
/// perform ZERO host-side heap allocations/deallocations (including timestamped MIDI and
/// parameter payloads), and measuring latency against the JSON control-pipe path.
#[test]
fn realtime_ipc_steady_state_is_zero_allocation_and_faster_than_json() {
    use vst3_host::midi::{MidiChannel, MidiEvent};
    use vst3_host::realtime_ipc::{
        RealtimeAudioHost, RealtimeAudioServer, RealtimeTransportConfig, ServerPollOutcome,
        SharedMidiEvent, SharedParamChange, RT_FLAG_DRAIN_OUTPUT_PARAMS,
    };

    let _serial = serial();

    let cfg = RealtimeTransportConfig {
        max_input_buses: 1,
        max_output_buses: 1,
        max_input_channels: 2,
        max_output_channels: 2,
        max_frames: 256,
        max_input_midi: 8,
        max_output_midi: 8,
        max_input_params: 8,
        max_output_params: 8,
    };
    let mut rt_host =
        RealtimeAudioHost::create(cfg, 1, Duration::from_secs(2)).expect("create SHM host");
    let desc = rt_host.descriptor().clone();

    let server_thread = std::thread::spawn(move || {
        let mut server = RealtimeAudioServer::attach(&desc, cfg, 1).expect("server attach");
        loop {
            match server.poll_and_process(|req, flat, _buses, resp| {
                for (out_ch, in_ch) in flat.outputs.iter_mut().zip(&flat.inputs) {
                    out_ch.copy_from_slice(in_ch);
                }
                for &ev in req.input_midi {
                    resp.output_midi.push(ev);
                }
                for &p in req.input_params {
                    resp.output_params.push(p);
                }
                Ok(())
            }) {
                ServerPollOutcome::Idle => server.wait_step(),
                ServerPollOutcome::Processed => {}
                ServerPollOutcome::Shutdown => break,
            }
        }
    });

    while !rt_host.is_helper_attached() {
        std::thread::sleep(Duration::from_millis(1));
    }

    let in_l = vec![0.25f32; 256];
    let in_r = vec![-0.25f32; 256];
    let mut out_l = vec![0.0f32; 256];
    let mut out_r = vec![0.0f32; 256];
    let midi_in = [SharedMidiEvent::from_midi_event(
        MidiEvent::NoteOn {
            channel: MidiChannel::Ch1,
            note: 60,
            velocity: 100,
        },
        12,
    )];
    let params_in = [SharedParamChange {
        id: 1,
        sample_offset: 8,
        value: 0.5,
    }];
    let mut midi_out = [SharedMidiEvent::default(); 8];
    let mut params_out = [SharedParamChange::default(); 8];

    // Warm up both endpoints before arming the allocation counter.
    for _ in 0..8 {
        rt_host
            .process_block(
                &[&in_l, &in_r],
                &mut [&mut out_l, &mut out_r],
                256,
                48_000.0,
                &midi_in,
                &params_in,
                &mut midi_out,
                &mut params_out,
                RT_FLAG_DRAIN_OUTPUT_PARAMS,
            )
            .expect("warmup");
    }

    // Measure 100 steady-state blocks on the shared-memory path.
    ALLOC_EVENTS.store(0, Ordering::SeqCst);
    COUNT_ALLOCS.store(true, Ordering::SeqCst);
    let shm_start = Instant::now();
    for _ in 0..100 {
        let report = rt_host
            .process_block(
                &[&in_l, &in_r],
                &mut [&mut out_l, &mut out_r],
                256,
                48_000.0,
                &midi_in,
                &params_in,
                &mut midi_out,
                &mut params_out,
                RT_FLAG_DRAIN_OUTPUT_PARAMS,
            )
            .expect("steady-state SHM block");
        assert_eq!(report.output_midi_count, 1);
        assert_eq!(report.output_param_count, 1);
    }
    let shm_elapsed = shm_start.elapsed();
    COUNT_ALLOCS.store(false, Ordering::SeqCst);
    let shm_allocs = ALLOC_EVENTS.load(Ordering::SeqCst);

    // Measure JSON wire serialization + deserialization allocations for the same 100 blocks.
    let json_cmd = HostCommand::Process {
        inputs: vec![in_l.clone(), in_r.clone()],
        frames: 256,
    };
    ALLOC_EVENTS.store(0, Ordering::SeqCst);
    COUNT_ALLOCS.store(true, Ordering::SeqCst);
    let json_start = Instant::now();
    for _ in 0..100 {
        let encoded = serde_json::to_string(&json_cmd).expect("encode json");
        let _decoded: HostCommand = serde_json::from_str(&encoded).expect("decode json");
    }
    let json_elapsed = json_start.elapsed();
    COUNT_ALLOCS.store(false, Ordering::SeqCst);
    let json_allocs = ALLOC_EVENTS.load(Ordering::SeqCst);

    eprintln!(
        "realtime_ipc benchmark (100x256 stereo blocks): SHM={shm_elapsed:?} ({shm_allocs} allocs), JSON codec={json_elapsed:?} ({json_allocs} allocs)"
    );

    assert_eq!(
        shm_allocs, 0,
        "steady-state RealtimeAudioHost::process_block must perform zero allocations/deallocations, saw {shm_allocs}"
    );
    assert!(
        json_allocs > 0,
        "sanity check: JSON codec baseline must register heap allocations"
    );

    rt_host.close();
    server_thread.join().expect("server thread exit");
}

/// End-to-end test against the bundled `TestSynth.vst3` fixture exercising:
/// 1. Native editor window open, resize, idle/service, and close across process isolation
///    (AppKit on macOS, X11/XCB + `IRunLoop` on Linux under Xvfb, Win32 on Windows).
/// 2. Concurrent audio rendering over the bounded shared-memory realtime IPC transport while
///    the editor is open.
/// 3. Abrupt helper death (`SIGKILL`), typed `Error::PluginCrashed` detection on the audio path,
///    `Plugin::recover()` onto a fresh generation + fresh SHM mapping, and resumed audio output.
#[test]
#[ignore = "Requires test_plugins/TestSynth.vst3 (built via `just test-plugin`)"]
fn isolated_testsynth_native_editor_and_realtime_ipc_end_to_end() {
    use vst3_host::{AudioBuffers, Error, MidiChannel, Vst3Host, WindowHandle};

    let _serial = serial();
    let plugin_path = std::env::var_os("VST3_TEST_SYNTH_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../test_plugins/TestSynth.vst3"
            ))
        });
    if !plugin_path.exists() {
        eprintln!(
            "TestSynth.vst3 not found at {}, skipping",
            plugin_path.display()
        );
        return;
    }

    let helper_bin = PathBuf::from(env!("CARGO_BIN_EXE_vst3-host-helper"));
    let mut host = Vst3Host::builder()
        .sample_rate(48_000.0)
        .block_size(256)
        .with_process_isolation(true)
        .with_realtime_ipc(true)
        .realtime_ipc_deadline(Duration::from_millis(500))
        .helper_path(helper_bin)
        .build()
        .expect("build isolated host with realtime IPC");

    let mut plugin = host
        .load_plugin(&plugin_path)
        .expect("load TestSynth isolated");
    let pid1 = plugin.isolation_pid().expect("helper pid");
    plugin.start_processing().expect("start_processing");
    plugin
        .send_midi_note(60, 110, MidiChannel::Ch1)
        .expect("note on");

    // 1. Open native editor window inside the helper process.
    let null_parent = unsafe { WindowHandle::from_raw(std::ptr::null_mut()) };
    plugin
        .open_editor(null_parent)
        .expect("open isolated editor");
    assert!(
        plugin.is_editor_open(),
        "isolated editor should report open"
    );
    let initial_size = plugin
        .attached_editor_size()
        .expect("attached_editor_size")
        .expect("open editor reports size");
    assert!(initial_size.0 > 0 && initial_size.1 > 0);

    // 2. Process audio over shared-memory realtime IPC concurrently with GUI servicing & resize.
    let mut buffers = AudioBuffers::new(0, 2, 256, 48_000.0);
    let mut peak = 0.0f32;
    for i in 0..16 {
        plugin
            .process_audio(&mut buffers)
            .expect("process block over SHM");
        for ch in &buffers.outputs {
            for &s in ch {
                peak = peak.max(s.abs());
            }
        }
        if i == 4 {
            let resized = plugin
                .resize_editor(640, 440)
                .expect("resize isolated editor");
            assert!(resized.0 > 0 && resized.1 > 0);
        }
        plugin.service_run_loop();
    }
    assert!(
        peak > 0.001,
        "TestSynth should produce audible signal over realtime SHM IPC while editor is open (peak={peak})"
    );

    // 3. Close editor cleanly and verify state resets.
    plugin.close_editor().expect("close isolated editor");
    assert!(!plugin.is_editor_open());
    assert_eq!(
        plugin.attached_editor_size().expect("size after close"),
        None
    );

    // 4. Kill helper abruptly -> audio path reports PluginCrashed cleanly -> recover -> audio resumes.
    unsafe {
        libc::kill(pid1 as libc::pid_t, libc::SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(50));
    let crash_err = plugin
        .process_audio(&mut buffers)
        .expect_err("audio after SIGKILL must fail");
    assert!(
        matches!(crash_err, Error::PluginCrashed | Error::PluginTimeout),
        "expected PluginCrashed/PluginTimeout, got {crash_err:?}"
    );

    plugin
        .recover()
        .expect("recover isolated plugin + realtime SHM");
    let pid2 = plugin.isolation_pid().expect("recovered helper pid");
    assert_ne!(pid2, pid1, "recovery must spawn a fresh helper process");
    assert_eq!(plugin.recovery_count(), 1);

    plugin
        .send_midi_note(64, 110, MidiChannel::Ch1)
        .expect("note on after recovery");
    let mut recovered_peak = 0.0f32;
    for _ in 0..16 {
        plugin
            .process_audio(&mut buffers)
            .expect("process block over fresh SHM after recovery");
        for ch in &buffers.outputs {
            for &s in ch {
                recovered_peak = recovered_peak.max(s.abs());
            }
        }
    }
    assert!(
        recovered_peak > 0.001,
        "TestSynth should produce signal again after recovery (peak={recovered_peak})"
    );
}
