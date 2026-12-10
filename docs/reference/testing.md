# Testing

Run the suite with `just test` (`cargo test --workspace --all-features`). `just check` adds
`cargo fmt --check` and clippy.

## What touches hardware

The test suite renders audio into memory or uses mock backends. `just selftest` renders offline
and does not open an audio device.

Two playback tests open the default output device. They run only when both conditions hold:

- the test is selected with `--ignored`, and
- `VST3_HOST_TEST_AUDIO_OUTPUT=1` is set.

Without the variable they return before loading a plugin or opening a device, including in broad
`--ignored` runs. To run them (`just test-audio` wraps both):

```sh
VST3_HOST_TEST_AUDIO_OUTPUT=1 cargo test -p vst3-host --all-features --test integration_tests test_audio_processing -- --ignored --exact
```

These checks play notes, can change the device sample rate, and can click when the stream
starts or stops. Use a muted or disconnected output.

## Tests that load real plugins

Ignored tests such as the real-plugin and isolation suites load plugins from `test_plugins/`
and your system plugin folders. A native plugin can have side effects of its own (licence
checks, preset scans, window creation). `test_plugins/` is untracked; `just test-plugin` builds
and bundles the repository's `TestSynth.vst3` fixture.

## Isolation tests

`just test-isolation` builds the helper binary and runs the ignored isolation tests with
`--test-threads=1`.
