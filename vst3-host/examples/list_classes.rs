//! List what a VST3 module declares, without constructing any of it.
//!
//! This is the shape a plugin scanner wants: for every file, "what is in it and is each
//! entry an instrument or an effect", answered as cheaply as the file allows.
//!
//! ```text
//! cargo run -p vst3-host --example list_classes -- <plugin.vst3> [more.vst3 ...]
//! ```
//!
//! For each file it prints the classes three ways and times each:
//!
//! | Source | Loads the module? | Constructs the plugin? |
//! |---|---|---|
//! | `read_module_info` | no | no |
//! | `list_plugin_classes` | yes | **no** |
//! | `get_detailed_plugin_info` | yes | **yes** |
//!
//! The third exists to read bus counts. A scanner that only needs the class list should
//! never pay for it — a synth typically loads wavetables, scans preset folders, and runs
//! its licence check while being constructed.

use std::path::Path;
use std::time::Instant;
use vst3_host::discovery;

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage: list_classes <plugin.vst3> [more.vst3 ...]");
        return Ok(());
    }

    for path in paths.iter().map(Path::new) {
        println!("== {} ==", path.display());

        // 1. moduleinfo.json — nothing is loaded. SDK 3.7.5 bundles only.
        let at = Instant::now();
        match discovery::read_module_info(path) {
            Ok(Some(module)) => {
                let took = at.elapsed();
                println!("moduleinfo.json ({took:?})");
                for class in &module.classes {
                    println!(
                        "  {:<40} {:<22} {:?}",
                        class.name, class.category, class.sub_categories
                    );
                }
            }
            Ok(None) => println!("moduleinfo.json: absent ({:?})", at.elapsed()),
            Err(error) => println!("moduleinfo.json: {error}"),
        }

        // 2. The factory — the module is loaded, nothing is constructed.
        let at = Instant::now();
        match discovery::list_plugin_classes(path) {
            Ok(listed) => {
                let took = at.elapsed();
                println!(
                    "list_plugin_classes ({took:?}) vendor={}",
                    listed.factory.vendor
                );
                for class in &listed.classes {
                    println!(
                        "  {:<40} {:<22} {:?}",
                        class.name, class.category, class.sub_categories
                    );
                }
            }
            Err(error) => println!("list_plugin_classes: {error}"),
        }

        // 3. The heavy path, for comparison — this one builds the plugin.
        let at = Instant::now();
        match discovery::get_detailed_plugin_info(path) {
            Ok(detailed) => {
                let took = at.elapsed();
                println!(
                    "get_detailed_plugin_info ({took:?}) {} classes, {} audio-out buses",
                    detailed.classes.len(),
                    detailed.buses.audio_outputs.len()
                );
            }
            Err(error) => println!("get_detailed_plugin_info: {error}"),
        }
        println!();
    }

    Ok(())
}
