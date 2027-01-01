import { describe, expect, it } from "vitest";
import { buildUiLabels } from "./ui-labels";

describe("buildUiLabels (@awaken/ui v0.41 i18n presets)", () => {
  it("composes zh-CN preset with nested L2/L3 groups while omitting details for JsonInspector", () => {
    const zh = buildUiLabels("zh");
    expect(zh.details).toBeUndefined();
    expect(zh.aiAssist?.apply).toBe("应用所选");
    expect(zh.copilotDock?.closeLabel).toBe("收起助手");
    expect(zh.dataGrid?.columnsButton).toBe("列显示");
    expect(zh.appearance?.densityCompact).toBe("紧凑高密度");
  });

  it("composes en-US preset by default while preserving JsonInspector summary contract", () => {
    const en = buildUiLabels("en");
    expect(en.details).toBeUndefined();
    expect(en.aiAssist?.apply).toBe("Apply");
    expect(en.glassBoxPipeline?.formatSummary).toBeUndefined();
    expect(en.copilotDock?.closeLabel).toBe("Close copilot");
    expect(en.dataGrid?.columnsButton).toBe("Columns");
    expect(en.toast?.regionLabel).toBeTruthy();
  });
});
