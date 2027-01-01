// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Setting search reports navigation intent to the existing editor, with no commands.
import { useState, type RefObject } from "react";
import { Button, Dialog, useCommandPalette } from "@awaken/ui/core";
import { Search } from "@awaken/ui/icons";
import type { AgentConfig, PluginCap } from "../../lib/api/types";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { agentSettingTargets, filterAgentSettingTargets } from "./agent-setting-search";

export default function AgentSettingSearch({ config, plugins, onOpen, restoreFocusTo }: {
  config: AgentConfig; plugins: readonly PluginCap[]; onOpen: (path: string) => void;
  restoreFocusTo: RefObject<HTMLElement | null>;
}) {
  useTranslationUpdates();
  const [open, setOpen] = useState(false);
  const select = (path: string) => { onOpen(path); setOpen(false); };
  const palette = useCommandPalette({
    open, items: agentSettingTargets(config, plugins).map((item) => ({ ...item, label: uiText(item.label) })), filterItems: filterAgentSettingTargets,
    onOpenChange: setOpen, onSelect: (item) => select(item.path),
  });
  return <>
    <Button variant="ghost" onClick={(event) => { restoreFocusTo.current = event.currentTarget; setOpen(true); }}><Search /> {uiText("Find a setting")}</Button>
    <Dialog open={open} onOpenChange={setOpen} title={uiText("Find a setting")} closeLabel={uiText("Close")}
      restoreFocusTo={restoreFocusTo}>
      <input aria-label={uiText("Search configuration fields")} ref={palette.inputRef} className="ui-input"
        value={palette.query} onChange={(event) => palette.setQuery(event.target.value)} onKeyDown={palette.onInputKeyDown} />
      <div className="stack" style={{ marginTop: 12 }}>
        {palette.filteredItems.map((item, index) => <Button variant="ghost" key={item.path}
          data-active={index === palette.selectedIndex || undefined} onMouseEnter={() => palette.setSelectedIndex(index)}
          onClick={() => palette.activate(item)}>
          <span>{item.label} <code>{item.path}</code></span>
        </Button>)}
        {palette.filteredItems.length === 0 && <p role="status">{uiText("No matching configuration field")}</p>}
        <Button variant="secondary" onClick={() => select("source")}>{uiText("Raw configuration")}</Button>
      </div>
    </Dialog>
  </>;
}
