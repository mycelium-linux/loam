1. Physical end-to-end confirm test is still pending. No physical button was
   pressed. The cross/A mapping is corrected and visible in Cemu Input Settings.
2. Cemu was reset to a clean shader cache after the killed instances left
   "incomplete file table" caches. In this no-stream test it remained on
   "Cemu 2.6 - loading..." under llvmpipe; the synthetic confirm press was not
   completed. This is a separate Cemu/llvmpipe loading limitation, not a mapping
   failure. The corrupt cache is preserved at ~/.cache/Cemu.bak-20261213/.
3. Xbox was not physically connected; only the synthetic Xbox pad enumerated.
4. The temporary multi-pad profiles used synthetic GUIDs; production controller0
   is the actual PS5 Sunshine pad UUID.
