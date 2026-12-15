import { getCurrentWindow } from "@tauri-apps/api/window";

export function TitleBar() {
  const win = getCurrentWindow();
  return (
    <header className="titlebar" data-tauri-drag-region>
      <div className="brand" data-tauri-drag-region>
        <span className="brand-dot" />
        Doubao2API
      </div>
      <div className="winbtns">
        <button onClick={() => win.minimize()} title="最小化">
          –
        </button>
        <button onClick={() => win.close()} title="关闭到托盘">
          ×
        </button>
      </div>
    </header>
  );
}
