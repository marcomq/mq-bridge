export type AppWindow = Window & typeof globalThis & {
  __MQB_DESKTOP__?: boolean;
  appConfig?: Record<string, unknown>;
  appSchema?: Record<string, unknown>;
  [key: string]: any;
};

export function browserWindow() {
  return window as AppWindow;
}

export function currentHash() {
  return browserWindow().location.hash;
}

export function replaceHash(nextHash: string) {
  browserWindow().history.replaceState(null, "", nextHash);
}

export function onHashChange(listener: () => void) {
  browserWindow().addEventListener("hashchange", listener);
}
