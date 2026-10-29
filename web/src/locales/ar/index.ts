import bootstrap from "./bootstrap.json" with { type: "json" };
import authoring from "./authoring.json" with { type: "json" };
import connections from "./connections.json" with { type: "json" };
import execution from "./execution.json" with { type: "json" };
import memory from "./memory.json" with { type: "json" };
import schema from "./schema.json" with { type: "json" };
import shared from "./shared.json" with { type: "json" };
import shell from "./shell.json" with { type: "json" };

export default { ...bootstrap, ...authoring, ...connections, ...execution, ...memory, ...schema, ...shared, ...shell };
