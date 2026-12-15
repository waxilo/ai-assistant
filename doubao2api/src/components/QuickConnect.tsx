import type { ReactNode } from "react";

export type QuickConnectTab = "qoder" | "codex";

/** 快捷接入：Codex / Qoder 以 tab 页切换展示，chips 为状态标记。 */
export function QuickConnectPanel({
  active,
  onActive,
  tabs,
  children,
}: {
  active: QuickConnectTab;
  onActive: (tab: QuickConnectTab) => void;
  tabs: { id: QuickConnectTab; label: string; chip: ReactNode }[];
  children: ReactNode;
}) {
  return (
    <div className="panel quick-connect">
      <div className="panel-title">快捷接入</div>
      <div className="tabbar" role="tablist" aria-label="快捷接入目标">
        {tabs.map((t) => (
          <button
            key={t.id}
            type="button"
            role="tab"
            aria-selected={active === t.id}
            className={`tab ${active === t.id ? "on" : ""}`}
            onClick={() => onActive(t.id)}
          >
            <span className="tab-label">{t.label}</span>
            {t.chip}
          </button>
        ))}
      </div>
      <div className="tab-body">{children}</div>
    </div>
  );
}
