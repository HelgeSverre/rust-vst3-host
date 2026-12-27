//! VST3 Host Helper Process
//!
//! Runs a single VST3 plugin in isolation from the main process. The helper runtime lives in
//! [`vst3_host::process_isolation::run_helper_process`] so both this standalone sidecar binary
//! and packaged hosts using self-hosted re-exec mode share the exact same protocol loop.

use vst3_host::process_isolation::{run_helper_process, DEFAULT_SELF_HOSTED_HELPER_ARG};

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty()
        || (args.len() == 1 && args[0] == std::ffi::OsStr::new(DEFAULT_SELF_HOSTED_HELPER_ARG))
    {
        run_helper_process();
    } else {
        eprintln!(
            "vst3-host-helper: unsupported arguments (expected none or '{DEFAULT_SELF_HOSTED_HELPER_ARG}')"
        );
        std::process::exit(2);
    }
}
