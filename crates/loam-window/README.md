# loam-window

A native window for a Spore web surface.

`loam-window` owns the window and an OS webview. It receives only a URL, title,
and size; it never receives a component handle, filesystem path, credential, or
capability. The Spore serves HTML over the URL the host gives it.

```sh
cargo build --manifest-path crates/loam-window/Cargo.toml
crates/loam-window/target/debug/loam-window \
  --url http://127.0.0.1:8799/ \
  --title "probe.dev"
```

Options:

```text
--url URL       page to load
--title TITLE   window title
--size WxH      logical window size, default 1000x700
--devtools      enable webview devtools
--probe         evaluate the fixed read-only host probe after load
--probe-out FILE  write the probe result to FILE instead of stdout
```

## Shared host layer

Before the page runs, the host adds a small presentation/interaction layer. It
does not draw or replace the Spore's layout:

- `data-soil-host="wry"` and `data-soil-platform="macos|linux|windows"` on the
  document element.
- semantic CSS tokens: `--soil-space-1..4`, `--soil-radius-sm|md|lg`,
  `--soil-control-height`, `--soil-focus-width`, `--soil-focus-offset`,
  `--soil-focus-color`, `--soil-tap-highlight`.
- a low-specificity focus-visible and reduced-motion fallback. A Spore's own
  rules still win.
- `window.soilHost`: frozen `{ name, platform, tokens, close() }`. `close()`
  uses the existing `loam://close` navigation contract; it does not expose a
  process or filesystem capability.
- a `soilhostready` event after the host layer is attached.

This is a token/interaction seam, not a second UI stack. The page keeps its
HTML, CSS, components and framework.

## Probe

`--probe` is a bounded test aid for a real Wry host. After `PageLoadEvent::Finished`
it waits 900 ms, evaluates one fixed read-only script, prints one
`SOIL_PROBE {json}` line, and exits. It reports the URL, title, ready state,
host markers, token values, interactive row count and the first 180 characters
of body text. It does not inject script into production pages and is not
enabled unless the flag is present.

```sh
crates/loam-window/target/debug/loam-window \
  --url http://127.0.0.1:48903/ --probe --probe-out /tmp/docs-wry-probe.json
```

The crate is intentionally outside the root workspace: `wry` needs platform
webview libraries on Linux, and the core Loam workspace should still build on a
headless host without WebKitGTK installed.
