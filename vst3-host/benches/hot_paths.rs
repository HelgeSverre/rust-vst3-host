//! Zero-dependency micro-benchmarks and profiling workload for `vst3-host` hot paths.
//!
//! Run with:
//!   cargo bench -p vst3-host --bench hot_paths
//! Or profile a specific scenario with `samply`:
//!   cargo build --release --bench hot_paths -p vst3-host
//!   samply record --save-only -o profile.json -- target/release/deps/hot_paths-* planar

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use vst3_host::audio::{
    AudioBuffers, AudioLevels, PlanarAudioBuffers, PlanarInPlaceBuffers, PlanarInPlaceBus,
    PlanarOutputBus,
};
use vst3_host::midi::{MidiChannel, MidiEvent};
use vst3_host::parameters::ParameterAutomation;
use vst3_host::transport::{AutomationLane, MidiClip, Timeline};
use vst3_host::Vst3Host;

fn bench<F: FnMut()>(name: &str, iters: usize, mut f: F) -> Duration {
    // Warm up
    for _ in 0..iters.clamp(16, 200) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per_iter = elapsed.as_nanos() as f64 / iters as f64;
    println!("{name:<48} {ns_per_iter:>10.1} ns/iter  ({iters} iters, {elapsed:?})");
    elapsed
}

fn bench_pure_dsp_helpers(filter: Option<&str>) {
    let run = |name: &str| filter.is_none_or(|f| name.contains(f));

    if run("audio_levels") {
        let mut buf = AudioBuffers::new(0, 2, 512, 48_000.0);
        for (ch_idx, ch) in buf.outputs.iter_mut().enumerate() {
            for (i, s) in ch.iter_mut().enumerate() {
                *s = ((i as f32 * 0.017 + ch_idx as f32).sin()) * 0.5;
            }
        }
        let mut levels = AudioLevels::new(2);
        bench("audio_levels/update_from_buffers_512x2", 50_000, || {
            levels.update_from_buffers(&buf.outputs);
            black_box(levels.channels[0].peak);
        });
    }

    if run("automation") {
        let mut lane = ParameterAutomation::new();
        for i in 0..256 {
            lane = lane.add_point(i as f64 * 0.05, (i % 10) as f64 / 10.0);
        }
        let mut t = 0.0f64;
        bench("parameters/value_at_time_256pts", 200_000, || {
            t += 0.001;
            if t > 12.5 {
                t = 0.0;
            }
            black_box(lane.value_at_time(t));
        });
    }

    if run("timeline") {
        let mut timeline = Timeline::new(48_000.0, 120.0);
        let mut clip = MidiClip::new();
        for step in 0..256 {
            let beat = step as f64 * 0.125;
            let note = 60 + (step % 12) as u8;
            clip.add(
                beat,
                MidiEvent::NoteOn {
                    channel: MidiChannel::Ch1,
                    note,
                    velocity: 100,
                },
            );
            clip.add(
                beat + 0.1,
                MidiEvent::NoteOff {
                    channel: MidiChannel::Ch1,
                    note,
                    velocity: 0,
                },
            );
        }
        timeline.add_clip(clip);
        let mut auto = ParameterAutomation::new();
        for i in 0..128 {
            auto = auto.add_point(i as f64 * 0.125, (i % 8) as f64 / 8.0);
        }
        timeline.add_lane(AutomationLane::new(0, auto, 4));
        bench("timeline/advance_block_512_256notes", 5_000, || {
            let ev = timeline.advance_block(512);
            black_box(ev.midi.len() + ev.params.len());
            if timeline.frame_to_beat(timeline.sample_clock()) > 30.0 {
                timeline.seek_frame(0);
            }
        });
    }
}

fn bench_plugin_paths(filter: Option<&str>) {
    let run = |name: &str| filter.is_none_or(|f| name.contains(f));
    let synth_path = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../test_plugins/TestSynth.vst3"
    ));
    if !synth_path.exists() {
        println!(
            "Skipping TestSynth benchmarks ({} not found)",
            synth_path.display()
        );
        return;
    }

    let mut host = Vst3Host::builder()
        .sample_rate(48_000.0)
        .block_size(256)
        .build()
        .expect("build host");
    let mut plugin = host.load_plugin(synth_path).expect("load TestSynth");
    plugin.start_processing().expect("start_processing");

    if run("flat") {
        let mut buf = AudioBuffers::new(0, 2, 256, 48_000.0);
        bench("plugin/process_audio_256_idle", 20_000, || {
            plugin.process_audio(&mut buf).unwrap();
            black_box(buf.outputs[0][0]);
        });
    }

    if run("flat_active") {
        let mut buf = AudioBuffers::new(0, 2, 256, 48_000.0);
        let mut iter = 0usize;
        bench("plugin/process_audio_256_midi_param", 20_000, || {
            iter += 1;
            let note = 48 + (iter % 24) as u8;
            if iter % 4 == 0 {
                plugin
                    .send_midi_event(MidiEvent::NoteOn {
                        channel: MidiChannel::Ch1,
                        note,
                        velocity: 100,
                    })
                    .unwrap();
            } else if iter % 4 == 2 {
                plugin
                    .send_midi_event(MidiEvent::NoteOff {
                        channel: MidiChannel::Ch1,
                        note: 48 + ((iter - 2) % 24) as u8,
                        velocity: 0,
                    })
                    .unwrap();
            }
            let _ = plugin.set_parameter(0, (iter % 100) as f64 / 100.0);
            plugin.process_audio(&mut buf).unwrap();
            black_box(buf.outputs[0][0]);
        });
        let _ = plugin.midi_panic();
        for _ in 0..64 {
            let _ = plugin.process_audio(&mut buf);
        }
    }

    if run("planar") {
        let mut out_l = vec![0.0f32; 256];
        let mut out_r = vec![0.0f32; 256];
        bench("plugin/process_planar_256_idle", 20_000, || {
            let mut chans: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
            let mut out_buses = [PlanarOutputBus::new(true, &mut chans)];
            let mut planar = PlanarAudioBuffers::new(&[], &mut out_buses, 256);
            plugin.process_planar(&mut planar).unwrap();
            black_box(out_l[0]);
        });
    }

    if run("in_place") && plugin.supports_in_place_processing() {
        let mut ch_l = vec![0.0f32; 256];
        let mut ch_r = vec![0.0f32; 256];
        bench("plugin/process_planar_in_place_256", 20_000, || {
            let mut chans: [&mut [f32]; 2] = [&mut ch_l, &mut ch_r];
            let mut buses = [PlanarInPlaceBus::new(true, &mut chans)];
            let mut planar = PlanarInPlaceBuffers::new(&mut buses, 256);
            plugin.process_planar_in_place(&mut planar).unwrap();
            black_box(ch_l[0]);
        });
    }

    #[cfg(feature = "process-isolation")]
    if run("realtime_ipc") {
        use vst3_host::realtime_ipc::{
            RealtimeAudioHost, RealtimeAudioServer, RealtimeTransportConfig, ServerPollOutcome,
        };
        let cfg = RealtimeTransportConfig {
            max_frames: 256,
            max_input_channels: 2,
            max_output_channels: 2,
            max_input_buses: 1,
            max_output_buses: 1,
            max_input_midi: 16,
            max_output_midi: 16,
            max_input_params: 16,
            max_output_params: 16,
        };
        let mut rt_host =
            RealtimeAudioHost::create(cfg, 1, Duration::from_millis(50)).expect("create rt host");
        let desc = rt_host.descriptor().clone();
        let mut rt_server = RealtimeAudioServer::attach(&desc, cfg, 1).expect("attach rt server");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = std::sync::Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                match rt_server.poll_and_process(|_req, flat, _bus, _resp| {
                    for (dst, src) in flat.outputs.iter_mut().zip(flat.inputs.iter()) {
                        dst.copy_from_slice(src);
                    }
                    Ok(())
                }) {
                    ServerPollOutcome::Idle => rt_server.wait_step(),
                    ServerPollOutcome::Processed => {}
                    ServerPollOutcome::Shutdown => break,
                }
            }
        });

        let mut buf = AudioBuffers::new(2, 2, 256, 48_000.0);
        bench("realtime_ipc/shm_roundtrip_256x2", 2_000, || {
            rt_host
                .process_audio_buffers(&mut buf, &[], &[], &mut [], &mut [], 0)
                .unwrap();
            black_box(buf.outputs[0][0]);
        });

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        rt_host.close();
        let _ = handle.join();
    }
}

fn main() {
    let filter = std::env::args().skip(1).find(|arg| !arg.starts_with('-'));
    let filter_ref = filter.as_deref();
    println!("=== vst3-host hot-path benchmark ===");
    bench_pure_dsp_helpers(filter_ref);
    bench_plugin_paths(filter_ref);
}
