-- Status is a view of the native adapter, not a second lifecycle engine.
-- The host may show this row before the adapter has ever run.
return {
  title = "Steam",
  status = "managed by APT; launch with steam-managed start",
  rows = {
    { label = "Package", value = "steam-installer (APT)" },
    { label = "Client", value = "Valve Steam, official Ubuntu package" },
    { label = "Login", value = "interactive in Valve's client; Steam Guard" },
    { label = "Proton", value = "reported by adapter; never auto-downloaded by this view" },
    { label = "Library", value = "Windows NTFS library stays read-only; metadata import is bounded" },
    { label = "Import", value = "Records book fpl/avery/library; VFS CAS manifests only" },
  },
}
