// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: MCP DTO aliases and prepared-binding projection for the console editor.
import type * as Contract from "../../../../contracts/model-config";
import type { AgentMcpServer } from "./types";
import { text as uiText } from "../../i18n";
export type McpDefinition = Contract.McpServerDefinition;
export type McpServerRow = Contract.McpServerView;
export type McpConfigurationView = Contract.McpConfigurationView;
export type McpCredentialChoice = Contract.McpCredentialChoice;
export type McpPreparedBinding = Contract.McpPreparedBinding;
export type McpInspection = Contract.McpInspectionView;
export type McpStdioToolPreview = Contract.McpStdioToolPreview;
export function mcpAddress(definition: McpDefinition): string {
  return definition.transport.type === "url" ? definition.transport.url
    : [definition.transport.command, ...(definition.transport.args ?? [])].join(" ");
}

/** One editor projection for a server-prepared binding. Preserve every
 * generated field; normalize only the existing HTTP discriminant. */
export function mcpAgentBinding(binding: Contract.AgentMcpServerBinding): AgentMcpServer {
  if (binding.type === "sandbox_stdio" && typeof binding.command === "string") {
    return structuredClone(binding) as Contract.AgentSandboxStdioMcpTransport & Pick<Contract.AgentMcpServerBinding, "name" | "credential" | "prompts_as_skills">;
  }
  if (typeof binding.url !== "string") throw new Error(uiText("Prepared MCP binding has no supported transport"));
  return { ...structuredClone(binding), url: binding.url, type: "url" };
}
