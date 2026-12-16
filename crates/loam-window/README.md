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
--headless      create the window hidden; no focus is taken
--probe PATH    load the page, write a JSON receipt once its shell is ready,
                then exit 0 (use with --headless for a non-focusing proof)
--timeout-ms N  probe deadline, default 20000
```

The headless probe is the acceptance seam for a standalone Wry surface. It
loads the real page in an OS WebView, waits for the page's own ready signal (or
a canvas), and records the title, URL, ready state and whether `MYCELIUM` is
present. It does not open a visible window, so it cannot steal focus.

The crate is intentionally outside the root workspace: `wry` needs platform
webview libraries on Linux, and the core Loam workspace should still build on a
headless host without WebKitGTK installed.
