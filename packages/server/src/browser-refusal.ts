// Browser conditional-export entry point (`"exports": { ".": { "browser": ... } }`).
// Fails closed at module load time if a frontend bundler ever pulls @awaken/server
// into a browser bundle, protecting every current and future server API by mechanism.

import { AwakenBrowserUsageError } from "./errors.js";

throw new AwakenBrowserUsageError();
