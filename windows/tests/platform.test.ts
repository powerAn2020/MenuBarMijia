import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  defaultGlobalHotkeyEnabled,
  isLinuxDesktopUserAgent,
  normalizePlatformCapabilities,
  shouldKeepWebviewAlive,
} from "../src/core/platform.js";

describe("Linux desktop platform boundary", () => {
  it("recognizes Linux WebKit user agents without treating Android as desktop Linux", () => {
    assert.equal(isLinuxDesktopUserAgent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36"), true);
    assert.equal(isLinuxDesktopUserAgent("Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36"), false);
    assert.equal(isLinuxDesktopUserAgent("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)"), false);
  });

  it("disables the global hotkey by default on Linux Wayland", () => {
    assert.equal(defaultGlobalHotkeyEnabled("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36"), false);
    assert.equal(defaultGlobalHotkeyEnabled("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"), true);
  });

  it("normalizes both snake_case and camelCase platform capabilities", () => {
    assert.deepEqual(
      normalizePlatformCapabilities({ platform: "linux", global_hotkey: false, local_voice: true }),
      { platform: "linux", globalHotkey: false, localVoice: true },
    );
    assert.deepEqual(
      normalizePlatformCapabilities({ platform: "windows", globalHotkey: true, localVoice: false }),
      { platform: "windows", globalHotkey: true, localVoice: false },
    );
    assert.deepEqual(normalizePlatformCapabilities(null), {
      platform: "unknown",
      globalHotkey: true,
      localVoice: false,
    });
  });

  it("keeps the WebView alive only while transient state is active", () => {
    const base = {
      scheduledCommandCount: 0,
      isPollingQR: false,
      isListeningVoice: false,
      isTranscribingVoice: false,
      isEditingLayout: false,
      hasPendingUndo: false,
    };
    assert.equal(shouldKeepWebviewAlive(base), false);
    assert.equal(shouldKeepWebviewAlive({ ...base, scheduledCommandCount: 1 }), true);
    assert.equal(shouldKeepWebviewAlive({ ...base, isPollingQR: true }), true);
    assert.equal(shouldKeepWebviewAlive({ ...base, isListeningVoice: true }), true);
    assert.equal(shouldKeepWebviewAlive({ ...base, isTranscribingVoice: true }), true);
    assert.equal(shouldKeepWebviewAlive({ ...base, isEditingLayout: true }), true);
    assert.equal(shouldKeepWebviewAlive({ ...base, hasPendingUndo: true }), true);
  });
});
