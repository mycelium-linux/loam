-- The Tend/Canvas entry for the qualification app. The app's real work is the
-- wasm HTTP module; this view exists so a package is complete and launchable.
return {
  name = "metrics-qual",
  version = "0.1.0",
  draw = function()
    return { { id = "metrics-qual-title", kind = "text", text = "metrics-qual" } }
  end,
}
