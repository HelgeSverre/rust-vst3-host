//! Real-plugin coverage for issue #70. CI builds TestSynth before running this test.
//! Set VST3_HOST_RELOAD_PLUGIN to exercise another bundle or module, such as TICK 0.6.0.

use std::path::PathBuf;
use vst3_host::Vst3Host;

#[test]
#[ignore = "Requires TestSynth or a plugin selected with VST3_HOST_RELOAD_PLUGIN"]
fn concurrent_instances_survive_last_drop_and_reload() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var_os("VST3_HOST_RELOAD_PLUGIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../test_plugins/TestSynth.vst3")
        });
    assert!(path.exists(), "missing test plugin at {}", path.display());
    let load = || {
        Vst3Host::builder()
            .sample_rate(48000.0)
            .block_size(512)
            // Exercise factory/component lifetime independently of speculative GUI creation.
            .probe_editor_on_load(false)
            .build()?
            .load_plugin(&path)
    };
    let mut expected_info = None;
    let mut expected_parameter_count = None;
    for cycle in 0..3 {
        let first = load()?;
        let second = load()?;
        let info = expected_info.get_or_insert_with(|| first.info().clone());
        assert_eq!(first.info(), info);
        assert_eq!(second.info(), info);
        let count = first.get_parameters()?.len();
        assert_eq!(*expected_parameter_count.get_or_insert(count), count);
        assert_eq!(second.get_parameters()?.len(), count);
        // Drop the older instance first, then the last active instance. The next iteration
        // reloads the module after every instance and its temporary host have been destroyed.
        drop(first);
        drop(second);
        eprintln!("load/drop cycle {} completed", cycle + 1);
    }
    Ok(())
}
