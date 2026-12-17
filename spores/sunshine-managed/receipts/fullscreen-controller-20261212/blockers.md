1. Physical end-to-end test is pending: no physical button was pressed in this
   session. Synthetic evdev presses created the Sunshine PS5 virtual pad and Cemu
   enumerated it, but Cemu's Nintendo face-button layout maps Cross (south) to B;
   A must be remapped to Cross, or the user must press Circle for confirm.
2. Cemu drops supplementary groups, so group-only virtual pads are unreadable;
   the owner-scoped udev rule (owner ajmwagar) is required. Installed.
3. Cemu's SDL HIDAPI path does not enumerate Sunshine's uhid/evdev virtual pads;
   `SDL_JOYSTICK_HIDAPI=0` is required. Added to canvas-cemu.
4. Xbox controller was not connected during this run; its slot profile remains to
   be saved (controller1.xml) when present.
5. The scoped oneshot unit stays active after Sunshine crashes; use `systemctl
   restart canvas-sunshine-arcade`, not `start`, after a stream failure.
