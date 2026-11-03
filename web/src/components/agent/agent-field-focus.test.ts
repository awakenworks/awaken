import { expect, it } from "vitest";
import { configurationFieldPath } from "./agent-field-focus";
import { editorDestinationForPath } from "./agent-editor-navigation";

it("normalizes diagnostic coordinates at the existing field navigation boundary", () => {
  // DT-COORD R1 dotted field -> unchanged; R2 indexed array -> same dotted
  // field; R3 JSON pointer -> decoded path; R4 unknown text -> inert Source
  // destination. Coordinates never evaluate a CSS selector or change data.
  expect(configurationFieldPath("delegation_limits.max_depth")).toBe("delegation_limits.max_depth");
  expect(configurationFieldPath("model_candidates[2].model_ref")).toBe("model_candidates.2.model_ref");
  expect(configurationFieldPath("/plugin_config/memory/selector~1instructions")).toBe("plugin_config.memory.selector/instructions");
  expect(editorDestinationForPath("/model/configuration/working_directory")).toEqual({ section: "model" });
  expect(editorDestinationForPath("tools[0].name")).toEqual({ section: "tools" });
  expect(editorDestinationForPath('unadvertised["field"]')).toEqual({ section: "instructions", utility: "source" });
});
