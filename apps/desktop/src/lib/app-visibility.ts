import { getCurrentWindow } from "@tauri-apps/api/window";
import { nativeAvailable } from "./bridge";
import { setDefaultVisibility } from "./visible-poll";
import { windowAwareVisibility, type VisibilitySource } from "./window-visibility";

/**
 * Hidden while the page is hidden or the TrapLink window is, for example in the tray.
 * Polls use it so they stop in the background and catch up when the window is shown.
 */
export const appVisibility: VisibilitySource = nativeAvailable
  ? windowAwareVisibility(document, window, () => getCurrentWindow().isVisible())
  : document;

// Polls that pass no source, such as the device list's, follow the window too.
setDefaultVisibility(appVisibility);
