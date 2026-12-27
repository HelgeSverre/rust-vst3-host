use vst3_host::host::DiscoveryProgress;
use vst3_host::plugin::PluginInfo;

/// `VST3_HOST_PROBE_PATH` is process-global, and libtest runs these tests in parallel inside one
/// binary. Without serializing, one test's `remove_var` lands mid-flight in another's scan, which
/// then spawns the wrong probe (or none) and reports a bogus outcome — the observed symptom was
/// the aborting-probe test seeing `TimedOut` instead of `Crashed`. Every test that touches the
/// variable holds this for its whole body. Same pattern as `SERIAL` in `alloc_tests.rs`.
static PROBE_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take the probe-env lock, recovering it if a previous test panicked while holding it (a
/// poisoned lock would otherwise cascade one failure into every sibling test).
fn probe_env_guard() -> std::sync::MutexGuard<'static, ()> {
    PROBE_ENV.lock().unwrap_or_else(|p| p.into_inner())
}

#[test]
fn test_plugin_info() {
    let info = PluginInfo {
        path: std::path::PathBuf::from("/path/to/plugin.vst3"),
        name: "Test Plugin".to_string(),
        vendor: "Test Vendor".to_string(),
        version: "1.0.0".to_string(),
        category: "Fx".to_string(),
        uid: "123456789ABCDEF0".to_string(),
        audio_inputs: 2,
        audio_outputs: 2,
        has_midi_input: false,
        has_midi_output: false,
        has_gui: true,
    };

    assert_eq!(info.name, "Test Plugin");
    assert_eq!(info.vendor, "Test Vendor");
    assert_eq!(info.version, "1.0.0");
    assert_eq!(info.path, std::path::PathBuf::from("/path/to/plugin.vst3"));
    assert_eq!(info.audio_inputs, 2);
    assert_eq!(info.audio_outputs, 2);
    assert!(!info.has_midi_input);
    assert!(info.has_gui);
}

#[test]
fn test_discovery_progress() {
    // Test Started variant
    let progress = DiscoveryProgress::Started { total_plugins: 10 };
    match progress {
        DiscoveryProgress::Started { total_plugins } => {
            assert_eq!(total_plugins, 10);
        }
        _ => panic!("Wrong variant"),
    }

    // Test Found variant
    let info = PluginInfo {
        path: std::path::PathBuf::from("/test/path.vst3"),
        name: "Found Plugin".to_string(),
        vendor: "Vendor".to_string(),
        version: "1.0".to_string(),
        category: "Instrument".to_string(),
        uid: "0000000000000000".to_string(),
        audio_inputs: 0,
        audio_outputs: 2,
        has_midi_input: true,
        has_midi_output: false,
        has_gui: false,
    };

    let progress = DiscoveryProgress::Found {
        plugin: info.clone(),
        current: 5,
        total: 10,
    };

    match progress {
        DiscoveryProgress::Found {
            plugin,
            current,
            total,
        } => {
            assert_eq!(plugin.name, "Found Plugin");
            assert_eq!(current, 5);
            assert_eq!(total, 10);
        }
        _ => panic!("Wrong variant"),
    }

    // Test Error variant
    let progress = DiscoveryProgress::Error {
        path: "/bad/plugin.vst3".to_string(),
        error: "Failed to load".to_string(),
    };

    match progress {
        DiscoveryProgress::Error { path, error } => {
            assert_eq!(path, "/bad/plugin.vst3");
            assert_eq!(error, "Failed to load");
        }
        _ => panic!("Wrong variant"),
    }

    // Test Completed variant
    let progress = DiscoveryProgress::Completed { total_found: 8 };
    match progress {
        DiscoveryProgress::Completed { total_found } => {
            assert_eq!(total_found, 8);
        }
        _ => panic!("Wrong variant"),
    }
}

#[test]
fn test_plugin_info_uid() {
    let uid = "0123456789ABCDEFFEDCBA9876543210".to_string();

    let info = PluginInfo {
        path: std::path::PathBuf::from("/test.vst3"),
        name: "UID Test".to_string(),
        vendor: "Test".to_string(),
        version: "1.0".to_string(),
        category: "Fx".to_string(),
        uid: uid.clone(),
        audio_inputs: 0,
        audio_outputs: 0,
        has_midi_input: false,
        has_midi_output: false,
        has_gui: false,
    };

    // Verify UID is stored correctly
    assert_eq!(info.uid, uid);
}

#[test]
fn test_instrument_vs_effect() {
    // Test instrument
    let instrument = PluginInfo {
        path: std::path::PathBuf::from("/synth.vst3"),
        name: "Synth".to_string(),
        vendor: "Vendor".to_string(),
        version: "1.0".to_string(),
        category: "Instrument".to_string(),
        uid: "0000000000000000".to_string(),
        audio_inputs: 0,
        audio_outputs: 2,
        has_midi_input: true,
        has_midi_output: false,
        has_gui: true,
    };

    assert_eq!(instrument.category, "Instrument");
    assert_eq!(instrument.audio_inputs, 0); // Instruments often have no audio input
    assert!(instrument.has_midi_input); // But they do have MIDI input

    // Test effect
    let effect = PluginInfo {
        path: std::path::PathBuf::from("/reverb.vst3"),
        name: "Reverb".to_string(),
        vendor: "Vendor".to_string(),
        version: "1.0".to_string(),
        category: "Fx".to_string(),
        uid: "1111111111111111".to_string(),
        audio_inputs: 2,
        audio_outputs: 2,
        has_midi_input: false,
        has_midi_output: false,
        has_gui: true,
    };

    assert_eq!(effect.category, "Fx");
    assert_eq!(effect.audio_inputs, 2); // Effects typically process input
    assert_eq!(effect.audio_outputs, 2);
}

#[test]
fn test_scan_plugin_paths_is_lightweight_and_finds_bundles() {
    use vst3_host::Vst3Host;

    // Point at the bundled test plugins dir (no standard paths) and confirm
    // scan_plugin_paths lists the .vst3 bundle without loading it.
    let test_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../test_plugins");
    let host = Vst3Host::builder()
        .add_scan_path(test_dir)
        .build()
        .expect("build host");

    let paths = host.scan_plugin_paths();
    if std::path::Path::new(test_dir).join("Dexed.vst3").exists() {
        assert!(
            paths.iter().any(|p| p.ends_with("Dexed.vst3")),
            "expected to find Dexed.vst3 in {paths:?}"
        );
    }
    // Every result must be a .vst3 path.
    assert!(paths
        .iter()
        .all(|p| p.extension().map(|e| e == "vst3").unwrap_or(false)));
}

#[test]
#[ignore = "requires the bundled Dexed test plugin"]
fn test_detailed_plugin_info_dexed() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../test_plugins/Dexed.vst3");
    if !std::path::Path::new(path).exists() {
        println!("Dexed not present, skipping");
        return;
    }
    let d = vst3_host::get_detailed_plugin_info(std::path::Path::new(path)).expect("detailed info");
    println!(
        "name={} vendor={} url={} classes={} audio_out_buses={} event_in_buses={}",
        d.info.name,
        d.factory.vendor,
        d.factory.url,
        d.classes.len(),
        d.buses.audio_outputs.len(),
        d.buses.event_inputs.len(),
    );
    assert!(
        !d.factory.vendor.is_empty(),
        "factory vendor should be populated"
    );
    assert!(!d.classes.is_empty(), "should enumerate at least one class");
    assert!(
        !d.buses.audio_outputs.is_empty(),
        "Dexed (a synth) should have an audio output bus"
    );
}

/// `list_plugin_classes` must agree with the heavy path on what the factory exports.
///
/// It reads the same interfaces; the only difference is that it never calls
/// `createInstance`. If the two ever disagree on class ids, one of them is reading the
/// factory wrong.
#[test]
#[ignore = "requires the bundled Dexed test plugin"]
fn test_list_plugin_classes_matches_detailed_dexed() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../test_plugins/Dexed.vst3");
    if !std::path::Path::new(path).exists() {
        println!("Dexed not present, skipping");
        return;
    }
    let path = std::path::Path::new(path);

    let listed = vst3_host::list_plugin_classes(path).expect("list classes");
    let detailed = vst3_host::get_detailed_plugin_info(path).expect("detailed info");

    assert_eq!(
        listed.factory.vendor, detailed.factory.vendor,
        "both paths read the same factory"
    );

    let ids = |classes: &[vst3_host::ClassInfo]| -> Vec<String> {
        classes.iter().map(|c| c.class_id.clone()).collect()
    };
    assert_eq!(ids(&listed.classes), ids(&detailed.classes));
    assert!(!listed.classes.is_empty(), "Dexed exports classes");

    // The point of the exercise: the audio class says what it is without being built.
    let audio = listed
        .classes
        .iter()
        .find(|c| c.category.contains("Audio Module Class"))
        .expect("Dexed has an audio class");
    assert!(
        audio
            .sub_categories
            .iter()
            .any(|part| part.eq_ignore_ascii_case("Instrument")),
        "Dexed is a synth, so its class should declare Instrument: {:?}",
        audio.sub_categories
    );
}

/// A path that is not a plugin fails rather than returning an empty list, so a scanner
/// can tell "nothing in it" apart from "could not read it".
#[test]
fn test_list_plugin_classes_rejects_a_non_plugin() {
    let dir = std::env::temp_dir().join("vst3-host-list-classes-not-a-plugin");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mk dir");
    let path = dir.join("Bogus.vst3");
    std::fs::write(&path, b"not a module").expect("write");

    assert!(vst3_host::list_plugin_classes(&path).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Crash-resistant ("safe") discovery via the vst3-host-probe subprocess.
// ---------------------------------------------------------------------------

/// The `vst3-host-probe` binary cargo builds for this test target. Cargo supplies the path, so it
/// holds for any target-directory layout.
fn probe_binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_vst3-host-probe"))
}

#[test]
fn safe_discovery_skips_garbage_and_does_not_panic() {
    // A folder containing a bogus ".vst3" entry must NOT take down the scan: the probe
    // fails to introspect it, and the safe path skips it and returns normally.
    let _env = probe_env_guard();
    let probe = probe_binary();
    std::env::set_var("VST3_HOST_PROBE_PATH", &probe);

    let tmp = std::env::temp_dir().join(format!("vst3-safe-disc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("mk tmp");
    // A fake bundle: a directory named *.vst3 that is not a real plugin.
    let garbage = tmp.join("garbage.vst3");
    std::fs::create_dir_all(garbage.join("Contents").join("MacOS")).expect("mk garbage");
    std::fs::write(
        garbage.join("Contents").join("MacOS").join("garbage"),
        b"not a real plugin binary",
    )
    .expect("write garbage");

    let report = vst3_host::discover_plugins_safe(
        std::slice::from_ref(&tmp),
        std::time::Duration::from_secs(10),
    );

    // The bad plugin must be omitted from the successful results...
    assert!(
        !report
            .plugins
            .iter()
            .any(|p| p.info.path.ends_with("garbage.vst3")),
        "garbage plugin should not appear in successful results"
    );
    // ...and recorded as skipped (crashed/failed/timed out), not silently dropped.
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.path().ends_with("garbage.vst3")),
        "garbage plugin should be recorded as skipped, got: {:?}",
        report.skipped
    );

    let _ = std::fs::remove_dir_all(&tmp);
    std::env::remove_var("VST3_HOST_PROBE_PATH");
}

#[test]
fn probe_plugin_info_isolated_returns_err_for_garbage_not_panic() {
    // The single-plugin entry point returns a descriptive Err (never panics / aborts) for
    // a path that cannot be introspected.
    let _env = probe_env_guard();
    let probe = probe_binary();
    std::env::set_var("VST3_HOST_PROBE_PATH", &probe);

    let bogus = std::path::Path::new("/nonexistent/does-not-exist.vst3");
    let result = vst3_host::probe_plugin_info_isolated(bogus, std::time::Duration::from_secs(10));
    assert!(
        result.is_err(),
        "probing a nonexistent plugin should be an Err, got: {result:?}"
    );

    std::env::remove_var("VST3_HOST_PROBE_PATH");
}

#[cfg(unix)]
#[test]
fn safe_discovery_survives_a_probe_that_aborts() {
    // The whole point of out-of-process introspection: a probe that dies by SIGABRT (what a
    // licensed plugin calling abort() during init looks like) must be *survived* by the
    // parent and classified as a crash-skip, not take the scanner down. We stand in a fake
    // probe that aborts itself, so this exercises the parent's child-death handling without
    // needing a real crashing plugin.
    let _env = probe_env_guard();
    let dir = std::env::temp_dir().join(format!("vst3-abort-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mk dir");

    // A "probe" that kills itself with SIGABRT (signal 6) the moment it runs.
    let fake_probe = dir.join("vst3-host-probe");
    {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut f = std::fs::File::create(&fake_probe).expect("create fake probe");
        f.write_all(b"#!/bin/sh\nkill -ABRT $$\n")
            .expect("write fake probe");
        f.sync_all().expect("sync fake probe");
        drop(f);
        std::fs::set_permissions(&fake_probe, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake probe");
    }

    // A candidate plugin for the scan to feed to the (aborting) probe.
    let scan = dir.join("scan");
    std::fs::create_dir_all(scan.join("bad.vst3").join("Contents").join("MacOS"))
        .expect("mk fake bundle");
    std::fs::write(
        scan.join("bad.vst3")
            .join("Contents")
            .join("MacOS")
            .join("bad"),
        b"x",
    )
    .expect("write fake bin");

    struct ProbeEnvReset;
    impl Drop for ProbeEnvReset {
        fn drop(&mut self) {
            std::env::remove_var("VST3_HOST_PROBE_PATH");
        }
    }
    std::env::set_var("VST3_HOST_PROBE_PATH", &fake_probe);
    let _reset = ProbeEnvReset;
    // Generous timeout: this asserts how a child death is *classified*, not how fast it happens,
    // and reaping a SIGABRT child on macOS can take seconds under load (the crash reporter). The
    // old 5s budget made a slow reap look like a hang, flipping the outcome to `TimedOut`.
    let report = vst3_host::discover_plugins_safe(
        std::slice::from_ref(&scan),
        std::time::Duration::from_secs(30),
    );
    drop(_reset);

    // We are still alive (the abort killed the child, not us), no plugin was returned, and
    // the casualty is recorded as a crash skip.
    assert!(
        report.plugins.is_empty(),
        "no plugin should have introspected"
    );
    assert!(
        report.skipped.iter().any(|s| matches!(
            s,
            vst3_host::SafeDiscoverySkip::Crashed { path, .. } if path.ends_with("bad.vst3")
        )),
        "the aborting probe should be recorded as a Crashed skip, got: {:?}",
        report.skipped
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "requires the bundled Dexed test plugin"]
fn safe_discovery_finds_dexed_out_of_process() {
    let _env = probe_env_guard();
    let probe = probe_binary();
    std::env::set_var("VST3_HOST_PROBE_PATH", &probe);

    let test_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../test_plugins");
    if !std::path::Path::new(test_dir).join("Dexed.vst3").exists() {
        println!("Dexed not present, skipping");
        std::env::remove_var("VST3_HOST_PROBE_PATH");
        return;
    }

    let report = vst3_host::discover_plugins_safe(
        &[std::path::PathBuf::from(test_dir)],
        std::time::Duration::from_secs(20),
    );

    assert!(
        report
            .plugins
            .iter()
            .any(|p| p.info.path.ends_with("Dexed.vst3")),
        "Dexed should be introspected out-of-process, got plugins: {:?}, skipped: {:?}",
        report
            .plugins
            .iter()
            .map(|p| &p.info.name)
            .collect::<Vec<_>>(),
        report.skipped,
    );

    std::env::remove_var("VST3_HOST_PROBE_PATH");
}

// ---------------------------------------------------------------------------
// moduleinfo.json edge cases (#30, #52) through the public discovery API.
// ---------------------------------------------------------------------------

struct TempVst3Bundle(std::path::PathBuf);

impl TempVst3Bundle {
    fn new(label: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "vst3-discovery-test-{label}-{}-{id}.vst3",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("Contents/Resources")).expect("create bundle");
        Self(path)
    }
}

impl Drop for TempVst3Bundle {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn read_module_info_handles_absent_empty_whitespace_valid_and_malformed() {
    // Absent
    let absent = TempVst3Bundle::new("absent");
    assert_eq!(
        vst3_host::discovery::read_module_info(&absent.0).expect("absent is Ok(None)"),
        None
    );

    // Empty (0-byte) in standard and legacy locations
    for rel in [
        "Contents/Resources/moduleinfo.json",
        "Contents/moduleinfo.json",
    ] {
        let empty = TempVst3Bundle::new("empty");
        std::fs::write(empty.0.join(rel), b"").expect("write empty");
        assert_eq!(
            vst3_host::discovery::read_module_info(&empty.0).expect("empty is Ok(None)"),
            None,
            "path={rel}"
        );
    }

    // Whitespace-only
    let ws = TempVst3Bundle::new("whitespace");
    std::fs::write(ws.0.join("Contents/Resources/moduleinfo.json"), " \t\r\n  ")
        .expect("write whitespace");
    assert_eq!(
        vst3_host::discovery::read_module_info(&ws.0).expect("whitespace is Ok(None)"),
        None
    );

    // Valid
    let valid = TempVst3Bundle::new("valid");
    std::fs::write(
        valid.0.join("Contents/Resources/moduleinfo.json"),
        r#"{
            "Name": "Synth",
            "Version": "1.0.0",
            "Classes": [
                {
                    "CID": "00112233445566778899AABBCCDDEEFF",
                    "Category": "Audio Module Class",
                    "Name": "Synth"
                }
            ]
        }"#,
    )
    .expect("write valid");
    let info = vst3_host::discovery::read_module_info(&valid.0)
        .expect("valid moduleinfo")
        .expect("present");
    assert_eq!(info.name, "Synth");
    assert_eq!(info.classes.len(), 1);

    // Malformed non-empty
    let malformed = TempVst3Bundle::new("malformed");
    std::fs::write(
        malformed.0.join("Contents/Resources/moduleinfo.json"),
        b"{ invalid json",
    )
    .expect("write malformed");
    assert!(matches!(
        vst3_host::discovery::read_module_info(&malformed.0),
        Err(vst3_host::Error::PluginLoadFailed(_))
    ));

    // Size limit is still enforced even for whitespace-only files > 4 MiB.
    let oversized_ws = TempVst3Bundle::new("oversized-ws");
    std::fs::write(
        oversized_ws.0.join("Contents/Resources/moduleinfo.json"),
        vec![b' '; 4 * 1024 * 1024 + 1],
    )
    .expect("write oversized whitespace");
    assert!(matches!(
        vst3_host::discovery::read_module_info(&oversized_ws.0),
        Err(vst3_host::Error::PluginLoadFailed(_))
    ));
}

#[test]
fn read_module_info_drops_malformed_compatibility_but_keeps_core_strict() {
    let mixed = TempVst3Bundle::new("compat-mixed");
    std::fs::write(
        mixed.0.join("Contents/Resources/moduleinfo.json"),
        r#"{
            "Name": "CompatPlugin",
            "Version": "2.0.0",
            "Classes": [
                {
                    "CID": "00112233445566778899AABBCCDDEEFF",
                    "Category": "Audio Module Class",
                    "Name": "CompatPlugin"
                }
            ],
            "Compatibility": [
                { "New": "00112233445566778899AABBCCDDEEFF", "Old": ["bad-id"] },
                { "New": 42, "Old": "wrong-shape" },
                { "New": "00112233445566778899AABBCCDDEEFF", "Old": ["FFEEDDCCBBAA99887766554433221100"] }
            ]
        }"#,
    )
    .expect("write mixed compat");
    let info = vst3_host::discovery::read_module_info(&mixed.0)
        .expect("malformed compatibility entries should be dropped")
        .expect("present");
    assert_eq!(info.name, "CompatPlugin");
    assert_eq!(
        info.resolve_class_id("FFEEDDCCBBAA99887766554433221100"),
        Some("00112233445566778899AABBCCDDEEFF")
    );
    assert_eq!(info.compatibility.len(), 1);

    // Core class validation stays strict.
    let bad_core = TempVst3Bundle::new("bad-core");
    std::fs::write(
        bad_core.0.join("Contents/Resources/moduleinfo.json"),
        r#"{
            "Name": "BadCore",
            "Classes": [
                {
                    "CID": "short",
                    "Category": "Audio Module Class",
                    "Name": "BadCore"
                }
            ],
            "Compatibility": []
        }"#,
    )
    .expect("write bad core");
    assert!(matches!(
        vst3_host::discovery::read_module_info(&bad_core.0),
        Err(vst3_host::Error::PluginLoadFailed(_))
    ));
}

#[test]
fn read_module_info_skips_self_referencing_old_id_and_preserves_predecessors() {
    const CURRENT_UID: &str = "00112233445566778899AABBCCDDEEFF";
    const OLD_UID_1: &str = "FFEEDDCCBBAA99887766554433221100";
    const OLD_UID_2: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    let bundle = TempVst3Bundle::new("compat-self-ref");
    std::fs::write(
        bundle.0.join("Contents/Resources/moduleinfo.json"),
        format!(
            r#"{{
                "Name": "SelfRefPlugin",
                "Version": "2.0.0",
                "Classes": [
                    {{
                        "CID": "{CURRENT_UID}",
                        "Category": "Audio Module Class",
                        "Name": "SelfRefPlugin"
                    }}
                ],
                "Compatibility": [
                    {{
                        "New": "{CURRENT_UID}",
                        "Old": ["{CURRENT_UID}", "{OLD_UID_1}", "{OLD_UID_2}"]
                    }}
                ]
            }}"#
        ),
    )
    .expect("write self-ref compat");

    let info = vst3_host::discovery::read_module_info(&bundle.0)
        .expect("self-referencing old id should be skipped without failing")
        .expect("present");
    assert_eq!(info.compatibility.len(), 1);
    assert_eq!(info.resolve_class_id(CURRENT_UID), Some(CURRENT_UID));
    assert_eq!(info.resolve_class_id(OLD_UID_1), Some(CURRENT_UID));
    assert_eq!(info.resolve_class_id(OLD_UID_2), Some(CURRENT_UID));
    assert_eq!(info.replaced_class_ids(CURRENT_UID), [OLD_UID_1, OLD_UID_2]);
}
