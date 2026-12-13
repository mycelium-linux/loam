# Cemu fullscreen + controller launch/test steps

## Fullscreen/capture
1. Start Xvfb :97 1280x720x24.
2. Cemu settings: `<fullscreen>true</fullscreen>`, window (0,0), size 1280x720,
   `FullscreenScaling=0`.
3. Launch Cemu with `-f` (the Spore app command now does this). Verify the host
   window is 1280x721 at 0,0, not at 40,40; compare with RetroArch `-f` 1280x720.
4. Start the scoped Sunshine unit and stream the display; the capture is the same
   16:9 frame, no Canvas-side stretch.

## Scoped services
```sh
sudo scripts/install-canvas-sunshine-service.sh
sudo systemctl restart canvas-sunshine-arcade
```
The unit runs as `ajmwagar` with `SupplementaryGroups=sunshine-input`. Install the
owner-scoped Sunshine virtual-pad udev rule; virtual pads are owner `ajmwagar`,
group `sunshine-input`, mode 0660.

## PS5/Xbox controllers
1. Pair the controller to the FireTV; confirm `DualSense Wireless Controller`
   or the Xbox pad in `adb shell dumpsys input`.
2. Start the arcade stream and Cemu. Verify host virtual pads:
   `Sunshine PS5 (virtual) pad` or `Sunshine X-Box One (virtual) pad`.
3. Cemu → Options → Input settings → Controller 1/2:
   - Emulated controller: Wii U GamePad
   - Controller: PS5 Controller [SDLController] / Xbox Controller [SDLController]
   - Map A to Cross (PS5) / A (Xbox), B to Circle/B, X to Square/X, Y to Triangle/Y.
   - Save `canvas-ps5` / `canvas-xbox`; copy to `controller0.xml` / `controller1.xml`.
4. Physical user press: press Cross/A on the controller while on the title. Space
   Game must start. Do not count adb `sendevent` as physical.
