// One bounded deadline owner for a proof child and its supervising runner.
// The Skill proof now includes publication plus one real-model Session; other
// proofs retain their original admission and failure-detection window.
export const PROOF_PROCESS_OVERHEAD_MS = 30_000;
export function proofDeadlineMs(slug) {
  return slug === "10-skill-optimized-agent" ? 420_000 : 180_000;
}
