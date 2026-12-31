import { getCurrentWindow } from "@tauri-apps/api/window";

export function TitleBar() {
  const win = getCurrentWindow();
  // macOS 用原生红绿灯（标题栏 Overlay），隐藏自绘按钮并给红绿灯留出左侧空间
  const isMac = /Mac/i.test(navigator.userAgent);
  return (
    <header className={isMac ? "titlebar mac" : "titlebar"} data-tauri-drag-region>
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
