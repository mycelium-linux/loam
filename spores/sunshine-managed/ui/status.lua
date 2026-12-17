-- The status view is a projection of the native adapter, not a second lifecycle
-- engine. It must still render before the adapter has ever run.
return {
  title = "Sunshine",
  status = "managed host; use sunshine-managed-adapter.sh status",
  rows = {
    { label = "Bind", value = "LAN or overlay only; wildcard and UPnP refused" },
    { label = "Pairing", value = "one pending Moonlight client per short-lived PIN" },
    { label = "Contract", value = "fungos.sunshine.session.v1 in the instance state directory" },
    { label = "Capture", value = "x11, wlr, or kms; actual codec is reported after connect" },
    { label = "Existing desktop", value = "Sway/WayVNC, Jupyter and inference are never restarted" },
    { label = "Qualification", value = "run qualify --json for NVENC latency and negotiated codec" },
    { label = "Discovery", value = "Mycelium kind sunshine when mycelium-lease is installed" },
  },
}
