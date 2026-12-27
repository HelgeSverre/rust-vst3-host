use std::sync::{Arc, Mutex};
use vst3_host::prelude::*;

#[test]
fn test_host_builder_configurations() {
    // Test various builder configurations
    let host = Vst3Host::builder()
        .sample_rate(96000.0)
        .block_size(256)
        .build();

    assert!(host.is_ok());
    let host = host.unwrap();
    assert_eq!(host.config().sample_rate, 96000.0);
    assert_eq!(host.config().block_size, 256);

    // Test with different settings
    let host2 = Vst3Host::builder()
        .sample_rate(22050.0)
        .block_size(2048)
        .build();

    assert!(host2.is_ok());
    let host2 = host2.unwrap();
    assert_eq!(host2.config().sample_rate, 22050.0);
    assert_eq!(host2.config().block_size, 2048);
}

#[test]
fn test_host_default_config() {
    let host = Vst3Host::new().unwrap();
    let config = host.config();

    // Check default values
    assert_eq!(config.sample_rate, 44100.0);
    assert_eq!(config.block_size, 512);
    assert_eq!(config.input_channels, 0);
    assert_eq!(config.output_channels, 2);
}

#[test]
fn test_discovery_callback() {
    let dir = std::env::temp_dir().join(format!(
        "vst3_host_discovery_cb_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp scan dir");

    let mut host = Vst3Host::builder().add_scan_path(&dir).build().unwrap();

    // Track discovery progress events through the real callback API.
    let progress_events = Arc::new(Mutex::new(Vec::new()));
    let events_clone = progress_events.clone();

    let plugins = host
        .discover_plugins_with_callback(move |progress| {
            events_clone.lock().unwrap().push(match progress {
                DiscoveryProgress::Started { total_plugins } => {
                    format!("Started: {total_plugins} plugins")
                }
                DiscoveryProgress::Found {
                    plugin,
                    current,
                    total,
                } => format!("Found: {} ({current}/{total})", plugin.name),
                DiscoveryProgress::Error { path, error } => {
                    format!("Error: {path} - {error}")
                }
                DiscoveryProgress::Completed { total_found } => {
                    format!("Completed: {total_found} found")
                }
            });
        })
        .expect("discover_plugins_with_callback should succeed on an empty dir");

    assert!(plugins.is_empty());

    let events = progress_events.lock().unwrap();
    assert!(events.len() >= 2, "expected Started and Completed events");
    assert_eq!(
        events.first().map(String::as_str),
        Some("Started: 0 plugins")
    );
    assert_eq!(
        events.last().map(String::as_str),
        Some("Completed: 0 found")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "cpal-backend")]
#[test]
fn test_cpal_backend_creation() {
    use vst3_host::audio::AudioBackend;
    use vst3_host::backends::CpalBackend;

    // Test that we can create a CPAL backend
    let backend = CpalBackend::new();
    assert!(backend.is_ok());

    let backend = backend.unwrap();

    // Test getting devices
    let output_devices = backend.enumerate_output_devices();
    // Should have at least one output device on most systems
    // but we can't guarantee this in CI
    assert!(output_devices.is_ok());

    let input_devices = backend.enumerate_input_devices();
    assert!(input_devices.is_ok());
}

#[test]
fn test_host_with_custom_backend() {
    // Create a mock backend for testing
    #[allow(dead_code)]
    struct MockBackend;

    impl vst3_host::audio::AudioBackend for MockBackend {
        type Stream = MockStream;
        type Device = String;
        type Error = std::io::Error;

        fn enumerate_output_devices(&self) -> std::result::Result<Vec<Self::Device>, Self::Error> {
            Ok(vec!["Mock Output".to_string()])
        }

        fn enumerate_input_devices(&self) -> std::result::Result<Vec<Self::Device>, Self::Error> {
            Ok(vec!["Mock Input".to_string()])
        }

        fn default_output_device(&self) -> Option<Self::Device> {
            Some("Mock Output".to_string())
        }

        fn default_input_device(&self) -> Option<Self::Device> {
            Some("Mock Input".to_string())
        }

        fn create_output_stream(
            &self,
            _device: &Self::Device,
            _config: AudioConfig,
            _data_callback: Box<dyn FnMut(&mut [f32]) + Send>,
            _error_callback: Box<dyn FnMut(Self::Error) + Send>,
        ) -> std::result::Result<Self::Stream, Self::Error> {
            Ok(MockStream)
        }

        fn create_input_stream(
            &self,
            _device: &Self::Device,
            _config: AudioConfig,
            _data_callback: Box<dyn FnMut(&[f32]) + Send>,
            _error_callback: Box<dyn FnMut(Self::Error) + Send>,
        ) -> std::result::Result<Self::Stream, Self::Error> {
            Ok(MockStream)
        }
    }

    #[allow(dead_code)]
    struct MockStream;

    impl vst3_host::audio::AudioStream for MockStream {
        fn play(&self) -> std::result::Result<(), Box<dyn std::error::Error>> {
            Ok(())
        }

        fn pause(&self) -> std::result::Result<(), Box<dyn std::error::Error>> {
            Ok(())
        }
    }

    // Test creating host with custom backend
    // Note: The builder doesn't actually support custom backends yet
    // This is a placeholder for future functionality
    let host = Vst3Host::new();
    assert!(host.is_ok());
}

/// The builder and `Plugin::reconfigure` used to disagree: `reconfigure` rejected a zero/negative
/// sample rate and a zero block size, but the builder accepted them. A `block_size(0)` host then
/// produced permanent silence (and, once oversized blocks were split into chunks, a loop that
/// never advanced), and `sample_rate(0.0)` reached `setupProcessing`, where a plugin computing
/// `1.0 / sampleRate` generates NaN coefficients.
#[test]
fn builder_rejects_configurations_reconfigure_would_reject() {
    use vst3_host::Vst3Host;

    for rate in [0.0, -48_000.0, f64::NAN, f64::INFINITY] {
        assert!(
            Vst3Host::builder().sample_rate(rate).build().is_err(),
            "sample_rate({rate}) should be rejected"
        );
    }
    for block in [0usize, i32::MAX as usize + 1, usize::MAX] {
        assert!(
            Vst3Host::builder().block_size(block).build().is_err(),
            "block_size({block}) should be rejected"
        );
    }

    // Sane values still build.
    assert!(Vst3Host::builder()
        .sample_rate(48_000.0)
        .block_size(512)
        .build()
        .is_ok());
}
