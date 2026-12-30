# Discover installed plugins

Find VST3 plugins on the system. There are two ways, depending on whether you need
metadata.

Reading metadata loads native plugin code. When the `vst3-host-probe` binary sits beside
your executable (or `VST3_HOST_PROBE_PATH` names it), that happens in a child process.
Without it the scan runs in-process, where it cannot contain a crash or bound a hang.

## List plugin paths (fast, no loading)

`scan_plugin_paths()` walks the standard VST3 directories (plus any you add) and returns
`.vst3` paths without loading anything. Use it to populate a picker.

```rust
use vst3_host::Vst3Host;

# fn main() -> vst3_host::Result<()> {
let host = Vst3Host::builder().scan_default_paths().build()?;
for path in host.scan_plugin_paths() {
    println!("{}", path.display());
}
# Ok(())
# }
```

## List plugins with metadata

`discover_plugins()` loads each plugin to read its name, vendor, category, bus counts, and
GUI/MIDI capabilities, returning [`PluginInfo`](https://docs.rs/vst3-host/latest/vst3_host/plugin/struct.PluginInfo.html).

```rust
use vst3_host::Vst3Host;

# fn main() -> vst3_host::Result<()> {
let mut host = Vst3Host::builder().scan_default_paths().build()?;
for info in host.discover_plugins()? {
    println!("{} by {} ({} out)", info.name, info.vendor, info.audio_outputs);
}
# Ok(())
# }
```

> `discover_plugins()` instantiates and initializes every plugin to read metadata, so it
> is slower than `scan_plugin_paths()`. For a startup picker, prefer `scan_plugin_paths()`
> and load on demand.

`discover_plugins()` uses the `vst3-host-probe` binary when it can find it: each plugin is
introspected in a child process, one that crashes or hangs is skipped with a warning, and
nothing stays loaded in your process. When the probe is missing it falls back to
introspecting in-process. To force the in-process path, which is faster, build the host
with `in_process_discovery(true)`:

```rust
use vst3_host::Vst3Host;

# fn main() -> vst3_host::Result<()> {
let mut host = Vst3Host::builder()
    .scan_default_paths()
    .in_process_discovery(true)
    .build()?;
let plugins = host.discover_plugins()?;
# let _ = plugins;
# Ok(())
# }
```

On Linux and macOS, every module scanned in-process stays loaded until you call
`vst3_host::unload_idle_modules()` or the process exits.

## Crash-resistant discovery

`discover_plugins_safe()` always introspects each plugin in a throwaway child process
(`vst3-host-probe`): a crashing plugin kills only its probe, and the scan completes anyway.
Unlike `discover_plugins()` it never falls back to in-process introspection, and it tells
you what it skipped. It returns a [`SafeDiscoveryReport`](https://docs.rs/vst3-host/latest/vst3_host/struct.SafeDiscoveryReport.html)
with the plugins that introspected cleanly (`plugins`) and a record of every one that was
skipped and why (`skipped`).

```rust
use vst3_host::{Vst3Host, SafeDiscoverySkip};

# fn main() -> vst3_host::Result<()> {
let host = Vst3Host::builder().scan_default_paths().build()?;
let report = host.discover_plugins_safe();

for detailed in &report.plugins {
    println!("{} by {}", detailed.info.name, detailed.factory.vendor);
}
for skip in &report.skipped {
    let reason = match skip {
        SafeDiscoverySkip::Crashed { detail, .. } => format!("crashed: {detail}"),
        SafeDiscoverySkip::TimedOut { .. } => "timed out".to_string(),
        SafeDiscoverySkip::Failed { detail, .. } => format!("failed: {detail}"),
    };
    eprintln!("skipped {}: {reason}", skip.path().display());
}
# Ok(())
# }
```

The trade-off is speed: one process spawn per plugin, so this is slower than the in-process
path.

Each probe has a timeout (default
[`DEFAULT_PROBE_TIMEOUT`](https://docs.rs/vst3-host/latest/vst3_host/constant.DEFAULT_PROBE_TIMEOUT.html),
10s). Override it with `Vst3HostBuilder::probe_timeout`:

```rust
use std::time::Duration;
use vst3_host::Vst3Host;

# fn main() -> vst3_host::Result<()> {
let host = Vst3Host::builder()
    .scan_default_paths()
    .probe_timeout(Duration::from_secs(3))
    .build()?;
let report = host.discover_plugins_safe();
# let _ = report;
# Ok(())
# }
```

To probe a single known path out-of-process, use
[`discovery::probe_plugin_info_isolated`](https://docs.rs/vst3-host/latest/vst3_host/discovery/fn.probe_plugin_info_isolated.html):

```rust
use std::time::Duration;

# fn main() -> vst3_host::Result<()> {
let detailed = vst3_host::discovery::probe_plugin_info_isolated(
    std::path::Path::new("/path/plugin.vst3"),
    Duration::from_secs(10),
)?;
# let _ = detailed;
# Ok(())
# }
```

## Add custom scan locations

```rust
let host = Vst3Host::builder()
    .scan_default_paths()                 // standard system directories
    .add_scan_path("/my/plugins")         // plus your own
    .build()?;
```

## Report progress during a scan

For a long scan with a progress bar, use the callback variant:

```rust
use vst3_host::{Vst3Host, DiscoveryProgress};

# fn main() -> vst3_host::Result<()> {
# let mut host = Vst3Host::builder().scan_default_paths().build()?;
let plugins = host.discover_plugins_with_callback(|progress| match progress {
    DiscoveryProgress::Started { total_plugins } => println!("scanning {total_plugins}..."),
    DiscoveryProgress::Found { plugin, current, total } => {
        println!("[{current}/{total}] {}", plugin.name)
    }
    DiscoveryProgress::Error { path, error } => eprintln!("skip {path}: {error}"),
    DiscoveryProgress::Completed { total_found } => println!("found {total_found}"),
})?;
# let _ = plugins;
# Ok(())
# }
```

## Deep introspection

To read a plugin's full factory, class list, and bus layout (for an inspector-style UI),
use [`get_detailed_plugin_info`](https://docs.rs/vst3-host/latest/vst3_host/fn.get_detailed_plugin_info.html):

```rust
let detailed = vst3_host::get_detailed_plugin_info(std::path::Path::new("/path/plugin.vst3"))?;
println!("{} by {}", detailed.info.name, detailed.factory.vendor);
println!("{} classes, {} audio output buses", detailed.classes.len(), detailed.buses.audio_outputs.len());
```

## Read a module's declared metadata without loading it

A VST3 module may ship a `moduleinfo.json` describing its factory, classes, snapshots, and
which retired class ids each class supersedes. Reading it means no plugin code runs at all:

```rust
# fn main() -> vst3_host::Result<()> {
# let path = std::path::Path::new("/path/plugin.vst3");
if let Some(module) = vst3_host::discovery::read_module_info(path)? {
    for class in &module.classes {
        println!("{} ({})", class.name, class.class_id);
    }
}
# Ok(())
# }
```

Everything in it is bounded and validated before it is handed back, so a malformed or
hostile file is rejected rather than parsed. When the file is absent,
`discovery::get_plugin_compatibility` falls back to loading the factory and asking its
`IPluginCompatibility` class instead. Some broken-but-shipping metadata is tolerated rather
than fatal, each with a warning:

- A compatibility entry whose `New` id names a class the module does not export is skipped
  (its old ids are still validated).
- An old id listed under two or more classes (LSP Plugins does this) is ambiguous: it is
  removed from every entry, so it resolves to no class. The other mappings still apply.
- An old id listed more than once for the same class is kept once.
- A factory whose `IPluginCompatibility::getCompatibilityJSON` fails loads without
  old-class-id mappings.

**Class ids move between plugin versions.** If a saved session's class id no longer exists,
`ModuleInfo::resolve_class_id` maps it to the class that replaced it, and
`Vst3Host::load_plugin_class` loads that specific class from a factory that exports several.

For a plugin's standard UI thumbnails, `discovery::discover_plugin_snapshots` lists the
snapshot PNGs by reading directory metadata — it never opens or decodes an image.

## Where it looks

| Platform | Default scan directories |
| --- | --- |
| macOS | `/Library/Audio/Plug-Ins/VST3`, `~/Library/Audio/Plug-Ins/VST3` |
| Windows | `C:\Program Files\Common Files\VST3`, `C:\Program Files (x86)\Common Files\VST3` |
| Linux | `/usr/lib/vst3`, `/usr/local/lib/vst3`, `~/.vst3` |
