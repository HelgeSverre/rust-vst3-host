//! A loaded plugin's `ControlLink` against a real plugin: the chores it does for a host that
//! holds the `Plugin` behind a lock its audio thread takes.
//!
//! The link's pieces have unit tests beside the code; these check that they agree with the
//! `Plugin` end to end. `#[ignore]`d like the rest of the plugin-backed suite:
//! `cargo test -p vst3-host --test control_link_tests -- --ignored`.

use vst3_host::prelude::*;
use vst3_host::{BusDirection, MediaType, MidiController};

const PLUGIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../test_plugins/Dexed.vst3");
const TEST_SYNTH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../test_plugins/TestSynth.vst3"
);

fn load() -> Option<Plugin> {
    load_at(PLUGIN)
}

fn load_at(path: &str) -> Option<Plugin> {
    if !std::path::Path::new(path).exists() {
        println!("Test plugin not found at {path}, skipping");
        return None;
    }
    let mut host = Vst3Host::builder()
        .sample_rate(48_000.0)
        .block_size(512)
        .build()
        .expect("build host");
    Some(host.load_plugin(path).expect("load plugin"))
}

fn main_output_active(plugin: &Plugin) -> bool {
    plugin
        .create_bus_audio_buffers(512)
        .expect("bus buffers")
        .outputs[0]
        .active
}

fn scratch_file(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vst3_control_link_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir.join(name)
}

/// A preset saved through the link is the preset the `Plugin` saves: the same container, class
/// id and state chunks. Breaks by a link that reads the state differently, or tags it with
/// another class id.
#[test]
#[ignore = "needs test_plugins/Dexed.vst3"]
fn a_preset_saved_through_the_link_is_the_one_the_plugin_saves() {
    let Some(plugin) = load() else { return };
    let link = plugin
        .control_link()
        .expect("an in-process plugin has a link");
    let through_plugin = scratch_file("plugin.vstpreset");
    let through_link = scratch_file("link.vstpreset");

    plugin
        .save_vstpreset(&through_plugin)
        .expect("save via plugin");
    link.save_vstpreset(&through_link).expect("save via link");

    assert_eq!(
        std::fs::read(&through_plugin).unwrap(),
        std::fs::read(&through_link).unwrap()
    );
}

/// After `defer_cache_rebuilds` a state restore only marks the controller-derived tables stale;
/// the link takes the rebuild, builds it without the `Plugin`, and the `Plugin` installs it, once.
/// Without the deferral the restore rebuilds in place and leaves nothing to take. Breaks by a
/// restore that rebuilds under the lock after the deferral, or a take that leaves its marks.
#[test]
#[ignore = "needs test_plugins/Dexed.vst3"]
fn a_deferred_restore_leaves_its_tables_for_the_link_to_rebuild() {
    let Some(mut plugin) = load() else { return };
    let link = plugin
        .control_link()
        .expect("an in-process plugin has a link");
    let state = plugin.save_state().expect("save state");

    plugin.load_state(&state).expect("restore in place");
    assert!(
        link.take_cache_rebuild().is_none(),
        "a restore before the deferral rebuilt in place"
    );

    plugin.defer_cache_rebuilds();
    plugin.load_state(&state).expect("restore deferred");
    let rebuild = link
        .take_cache_rebuild()
        .expect("the deferred restore left the tables stale");
    assert!(
        link.take_cache_rebuild().is_none(),
        "the take left its marks behind"
    );
    drop(plugin.install_caches(rebuild.build()));
    assert!(
        plugin.take_cache_rebuild().is_none(),
        "the install marked the tables stale again"
    );
}

/// The link and the `Plugin` take the same restart word, so a flag the plugin raised is taken by
/// one or the other, once. Dexed raises a restart while it loads. Breaks by a link that leaves
/// the flags for the `Plugin` too, or one that keeps its own copy.
#[test]
#[ignore = "needs test_plugins/Dexed.vst3"]
fn the_link_and_the_plugin_take_each_restart_flag_once() {
    let Some(mut plugin) = load() else { return };
    let link = plugin
        .control_link()
        .expect("an in-process plugin has a link");

    let from_link = link.take_restart_flags();
    assert_ne!(from_link.bits(), 0, "Dexed raises a restart as it loads");
    assert_eq!(plugin.take_restart_flags().bits(), 0);
    assert_eq!(link.take_restart_flags().bits(), 0);
    assert!(link.take_host_notifications().is_empty());
    assert!(!link.take_dirty());
}

/// A latency and IO restart the link takes is applied by the `Plugin`'s next
/// `service_host_requests`, which does not report it again: the IO restart re-activates the
/// default buses, so the main output the host deactivated is active once more. TestSynth raises
/// both restarts when it hears CC 98. Breaks by a service that applies only the restarts it
/// takes itself, or one that reports the link's flags a second time.
#[test]
#[ignore = "needs test_plugins/TestSynth.vst3 (just test-plugin)"]
fn a_lifecycle_restart_the_link_takes_is_applied_by_the_next_service() {
    let Some(mut plugin) = load_at(TEST_SYNTH) else {
        return;
    };
    let link = plugin
        .control_link()
        .expect("an in-process plugin has a link");
    plugin
        .service_host_requests()
        .expect("service the load's requests");
    plugin
        .set_bus_active(MediaType::Audio, BusDirection::Output, 0, false)
        .expect("deactivate the main output");
    assert!(!main_output_active(&plugin));

    assert!(plugin
        .notify_live_midi_controller(0, MidiChannel::Ch1, MidiController::Midi1(98))
        .expect("notify CC 98"));
    let flags = link.take_restart_flags();
    assert!(
        flags.latency_changed() && flags.io_changed(),
        "TestSynth raises latency and IO restarts for CC 98, got {:#x}",
        flags.bits()
    );

    let serviced = plugin.service_host_requests().expect("apply the restarts");
    assert!(
        serviced.is_empty(),
        "the link already reported {:#x}",
        serviced.bits()
    );
    assert!(
        main_output_active(&plugin),
        "the IO restart the link took was not applied"
    );
    assert_eq!(
        plugin
            .service_host_requests()
            .expect("service again")
            .bits(),
        0
    );
}

/// A deferred MIDI learn is rebuilt and routed through the link: the restart the link takes
/// marks the tables and the unit list stale, the rebuild the link takes is built without the
/// `Plugin` and installed, and the learned CC routes while the next unit read sees the plugin's
/// new names. TestSynth learns CC 99 on channel 1 and then names its root unit "Learned Root".
/// Breaks by a link take that marks nothing, a rebuild installed without its MIDI map, or a
/// unit read that keeps the old names.
#[test]
#[ignore = "needs test_plugins/TestSynth.vst3 (just test-plugin)"]
fn a_learn_the_link_takes_is_rebuilt_and_routed_without_the_plugin() {
    let Some(mut plugin) = load_at(TEST_SYNTH) else {
        return;
    };
    let link = plugin
        .control_link()
        .expect("an in-process plugin has a link");
    plugin
        .service_host_requests()
        .expect("service the load's requests");
    let _ = plugin.take_host_notifications();
    plugin.defer_cache_rebuilds();
    assert_eq!(plugin.midi_cc_to_parameter(0, 0, 99), None);
    assert_eq!(plugin.get_units().expect("units")[0].name, "Root");

    assert!(plugin
        .notify_live_midi_controller(0, MidiChannel::Ch1, MidiController::Midi1(99))
        .expect("notify CC 99"));
    let flags = link.take_restart_flags();
    assert!(
        flags.param_titles_changed() && flags.midi_cc_assignment_changed(),
        "TestSynth renames and remaps after a learn, got {:#x}",
        flags.bits()
    );

    let rebuild = link
        .take_cache_rebuild()
        .expect("the restart left the tables stale");
    drop(plugin.install_caches(rebuild.build()));
    assert!(
        plugin.midi_cc_to_parameter(0, 0, 99).is_some(),
        "the learned CC is not routed"
    );
    assert_eq!(plugin.get_units().expect("units")[0].name, "Learned Root");
}

/// Text formatting/parsing and state capture through `ControlLink` succeed on the control thread
/// while another thread holds the `Plugin` mutex, and state saved via the link round-trips back
/// through `Plugin::load_state`.
#[test]
#[ignore = "needs test_plugins/Dexed.vst3"]
fn control_link_reads_and_state_save_work_while_plugin_mutex_is_held() {
    use std::sync::{mpsc, Arc, Mutex};

    let Some(plugin) = load() else { return };
    let link = plugin
        .control_link()
        .expect("an in-process plugin has a link");
    let params = link.get_parameters().expect("get_parameters via link");
    assert!(!params.is_empty());
    let first = &params[0];

    let plugin = Arc::new(Mutex::new(plugin));
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let (formatted, saved_state) = std::thread::scope(|s| {
        let plugin_ref = Arc::clone(&plugin);
        s.spawn(move || {
            let _guard = plugin_ref.lock().expect("lock plugin");
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        let formatted = link
            .format_parameter(first.id, first.value)
            .expect("format_parameter via link while Plugin is locked");
        let saved_state = link
            .save_state()
            .expect("save_state via link while Plugin is stopped and locked");
        release_tx.send(()).unwrap();
        (formatted, saved_state)
    });

    assert!(!formatted.is_empty());
    assert!(!saved_state.is_empty());
    plugin
        .lock()
        .expect("re-lock plugin")
        .load_state(&saved_state)
        .expect("round-trip load_state from link snapshot");
}

/// Bounded batch parameter changes round-trip across the process-isolation helper boundary.
#[cfg(feature = "process-isolation")]
#[test]
#[ignore = "needs test_plugins/TestSynth.vst3 and helper binary"]
fn isolated_parameter_batch_round_trips_through_helper() {
    if !std::path::Path::new(TEST_SYNTH).exists() {
        println!("Test plugin not found at {TEST_SYNTH}, skipping");
        return;
    }
    let mut host = Vst3Host::builder()
        .sample_rate(48_000.0)
        .block_size(512)
        .with_process_isolation(true)
        .build()
        .expect("build isolated host");
    let mut plugin = host.load_plugin(TEST_SYNTH).expect("load isolated plugin");
    let params = plugin.get_parameters().expect("get_parameters");
    assert!(!params.is_empty());
    let id = params[0].id;

    plugin.start_processing().expect("start processing");
    plugin
        .set_parameter_batch(&[
            vst3_host::ParameterChange::new(id, 0.25, 0),
            vst3_host::ParameterChange::new(id, 0.75, 64),
        ])
        .expect("set_parameter_batch over IPC");
    let mut buffers = AudioBuffers::new(0, 2, 128, 48_000.0);
    plugin.process_audio(&mut buffers).expect("process");
    let got = plugin.get_parameter(id).expect("get_parameter");
    assert!(
        (got - 0.75).abs() < 1e-6,
        "expected final batch value 0.75, got {got}"
    );
}
