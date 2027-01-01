import { describe, expect, it } from "vitest";
import { textForLocale } from "../../i18n";
import { AGENT_GLOSSARY_KEYS, agentGlossaryEntry } from "./AgentTermHelp";

describe("AgentTermHelp Glass-Box glossary", () => {
  it("defines non-empty 3-part entries for every Awaken runtime glossary term", () => {
    expect(AGENT_GLOSSARY_KEYS).toEqual([
      "durable_session",
      "state_machine",
      "client_sessions",
      "llm_gateway",
      "rust_embedded",
      "sandbox_tier",
    ]);
    for (const key of AGENT_GLOSSARY_KEYS) {
      const entry = agentGlossaryEntry(key);
      expect(entry.purpose.length).toBeGreaterThan(20);
      expect(entry.benefit.length).toBeGreaterThan(20);
      expect(entry.term.length).toBeGreaterThan(4);
    }
  });

  it.each(["zh", "ja", "ar"] as const)("localizes all glossary labels and entries in %s", (locale) => {
    for (const label of ["Purpose", "Benefit", "Term", "Glossary help"]) {
      expect(textForLocale(locale, label)).not.toBe(label);
    }
    for (const key of AGENT_GLOSSARY_KEYS) {
      const en = agentGlossaryEntry(key);
      expect(textForLocale(locale, en.purpose)).not.toBe(en.purpose);
      expect(textForLocale(locale, en.benefit)).not.toBe(en.benefit);
    }
  });
});
