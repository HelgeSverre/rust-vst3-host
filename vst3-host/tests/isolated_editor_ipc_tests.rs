//! End-to-end cross-platform test for process-isolated native editor windows + bounded
//! shared-memory realtime audio IPC + abrupt helper crash recovery against `TestSynth.vst3`.
//!
//! Runs on macOS, Linux (under Xvfb), and Windows.

#![cfg(feature = "process-isolation")]

use std::path::PathBuf;
use std::time::Duration;

fn kill_pid_abruptly(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }

    #[cfg(windows)]
    {
        let status = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .status()
            .expect("invoke taskkill");
        assert!(status.success(), "taskkill failed for pid {pid}: {status}");
    }
}

/// Real-plugin end-to-end verification of issues #37 + #41 on macOS, Linux (under Xvfb), and
/// Windows against `TestSynth.vst3`:
/// 1. Native editor window opens inside the isolated helper (`CreateGui`), reports attached size,
///    resizes (`ResizeGui`), services idle/run-loop, and closes cleanly (`DestroyGui`).
/// 2. Audio blocks process concurrently over the bounded shared-memory realtime IPC transport while
///    the editor is open.
/// 3. Abrupt helper death (`SIGKILL` / `taskkill /F`), typed `Error::PluginCrashed` detection on
///    the audio path, `Plugin::recover()` onto a fresh generation + fresh SHM mapping, and resumed
///    audio output.
#[test]
#[ignore = "Requires test_plugins/TestSynth.vst3 (built via `just test-plugin`)"]
fn isolated_testsynth_native_editor_and_realtime_ipc_end_to_end() {
    use vst3_host::{AudioBuffers, Error, MidiChannel, Vst3Host, WindowHandle};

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
    kill_pid_abruptly(pid1);
    std::thread::sleep(Duration::from_millis(100));
    let crash_err = plugin
        .process_audio(&mut buffers)
        .expect_err("audio after abrupt helper kill must fail");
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
