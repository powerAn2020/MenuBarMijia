/** Returns true for desktop Linux WebViews, excluding Android WebViews. */
export function isLinuxDesktopUserAgent(userAgent: string): boolean {
  return /Linux/i.test(userAgent) && !/Android/i.test(userAgent);
}

/** Wayland does not provide a portable global shortcut API for ordinary apps. */
export function defaultGlobalHotkeyEnabled(userAgent: string): boolean {
  return !isLinuxDesktopUserAgent(userAgent);
}

export interface KeepWebviewAliveState {
  readonly scheduledCommandCount: number;
  readonly isPollingQR: boolean;
  readonly isListeningVoice: boolean;
  readonly isTranscribingVoice: boolean;
  readonly isEditingLayout: boolean;
  readonly hasPendingUndo: boolean;
}

/**
 * Returns true while the hidden WebView holds transient in-memory state (timers,
 * QR sign-in, local voice capture/transcription, layout editing, or undo window)
 * that would be lost if the Linux idle WebView destroyer evicted it.
 */
export function shouldKeepWebviewAlive(state: KeepWebviewAliveState): boolean {
  return (
    state.scheduledCommandCount > 0 ||
    state.isPollingQR ||
    state.isListeningVoice ||
    state.isTranscribingVoice ||
    state.isEditingLayout ||
    state.hasPendingUndo
  );
}

export interface NormalizedPlatformCapabilities {
  readonly platform: string;
  readonly globalHotkey: boolean;
  readonly localVoice: boolean;
}

/** Accepts either snake_case (locked IPC contract) or camelCase capability payloads. */
export function normalizePlatformCapabilities(raw: unknown): NormalizedPlatformCapabilities {
  const obj = raw && typeof raw === "object" ? (raw as Record<string, unknown>) : {};
  const platform = typeof obj.platform === "string" ? obj.platform : "unknown";
  const rawGlobalHotkey = obj.global_hotkey ?? obj.globalHotkey;
  const globalHotkey = typeof rawGlobalHotkey === "boolean" ? rawGlobalHotkey : platform !== "linux";
  const rawLocalVoice = obj.local_voice ?? obj.localVoice;
  const localVoice = typeof rawLocalVoice === "boolean" ? rawLocalVoice : false;
  return { platform, globalHotkey, localVoice };
}

export interface VoiceModelInfo {
  readonly id: string;
  readonly name: string;
  readonly description: string;
  readonly sizeMb: number;
  readonly installed: boolean;
}

export interface VoiceStatus {
  readonly supported: boolean;
  readonly activeModelId: string | null;
  readonly customModelDir: string | null;
  readonly ready: boolean;
  readonly recording: boolean;
  readonly transcribing: boolean;
  readonly downloadingModelId: string | null;
  readonly downloadPercent: number | null;
  readonly models: readonly VoiceModelInfo[];
}

export type VoicePhase = "recording" | "transcribing" | "idle";

export interface VoiceStateEvent {
  readonly phase: VoicePhase;
}

export interface VoiceResultEvent {
  readonly text: string;
}

export interface VoiceErrorEvent {
  readonly message: string;
}

export interface VoiceDownloadProgressEvent {
  readonly modelId: string;
  readonly downloadedBytes: number;
  readonly totalBytes: number | null;
  readonly percent: number | null;
  readonly phase: string;
}


