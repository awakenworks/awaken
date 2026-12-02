import { tap } from 'node:test/reporters';
import { CargoAdmissionRefusal } from './cargo_binary.mjs';

// Keep the native reporter and test exit on all ordinary and incomplete runs.
// Only a complete suite whose failures are all Cargo admission refusals may
// return the refusal status understood by check-all and the lander.
export default async function* runnerTestReporter(source) {
  let failures = 0;
  let refusals = 0;
  let summary;
  async function* observe() {
    for await (const event of source) {
      if (event.type === 'test:fail') {
        failures += 1;
        if (event.data.details.error.cause?.code === CargoAdmissionRefusal.errorCode) {
          refusals += 1;
        }
      }
      if (event.type === 'test:summary' && !event.data.file) summary = event.data;
      yield event;
    }
  }
  yield* tap(observe());
  if (process.exitCode === 1 && failures > 0 && failures === refusals
    && summary?.counts.failed === failures && summary.counts.cancelled === 0) {
    process.exitCode = CargoAdmissionRefusal.exitStatus;
  }
}
