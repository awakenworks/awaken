// One fictional preference and its meaning-based observation, not a Memory owner.
export const durablePolicy = "Customer follow-ups use British English and end with one clear next action.";

export function hasWritingPreferenceFacts(text) {
  return /\bBritish\s+English\b/i.test(text)
    && /\b(?:one|a)\s+clear\s+next\s+action\b/i.test(text)
    && !/\b(?:American|US)\s+English\b|\bnot\s+British\s+English\b|\b(?:avoid|never|do not|don't)\s+(?:use|write in)\s+British\s+English\b|\b(?:no|without)\s+(?:clear\s+)?next\s+action\b|\b(?:avoid|never|do not|don't)\s+(?:end|finish|include)[^.\n]*\bnext\s+action\b/i.test(text);
}
