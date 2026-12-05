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
--image ID      reload when this loamd image changes generation
--image-socket PATH  loamd socket (default: XDG_RUNTIME_DIR/loam/loamd.sock)
--poll-ms N     generation poll interval, default 250
--show-generation  overlay the observed image generation after each reload
--floating      explicit always-on-top; default is a normal window
--focus         request focus on launch; default is no forced focus
```

The window is a normal, resizable, minimizable macOS window by default. It is
not always-on-top and does not steal focus from the active app. `--floating`
opts into always-on-top explicitly.

With `--image`, the window keeps its own process and webview, polls the existing
loamd Unix control socket, and reloads the current page when the image
generation advances. This is a reload of the page, not a restart of the app or
the window. It does not receive a component handle, shell, or new transport.

The crate is intentionally outside the root workspace: `wry` needs platform
webview libraries on Linux, and the core Loam workspace should still build on a
headless host without WebKitGTK installed.
