// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: The publication summary projects the reviewed Runtime, tool execution, approval, and
// @formal reason: resource plan; server publication remains authoritative.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { AgentConfig, AgentToolsetMemberCap, InputBinding, PluginCap, RuntimeCap } from "../../lib/api/types";
import { DEFAULT_DELEGATION_LIMITS, isAdvisorTarget, rosterOf } from "../../lib/agent-collaboration";
import { executionRuntimeId } from "../../lib/agent-model-selection";
import { effectiveAgentToolPermission, selectedAgentToolIds } from "../../lib/agent-toolsets";
import { runtimeToolCompatibility } from "../../lib/runtime-tool-compatibility";
import { skillReferenceId, skillReferenceVersion } from "../../lib/agent-skill-reference";
import { JsonInspector } from "@awaken/ui/core";
import { Pill } from "../ui";
import { asSmConfig, fromList, triggerText } from "./state-machine-presets";
import { webSearchProviderOptions } from "./WebSearchBehaviorEditor";

export default function PublicationSnapshotSummary({
  sourceRevision,
  resourceRevision,
  resources,
  config,
  runtimes = [],
  plugins = [],
  toolMembers = [],
}: {
  sourceRevision?: number;
  resourceRevision: number;
  resources: InputBinding[];
  config?: AgentConfig;
  runtimes?: RuntimeCap[];
  plugins?: PluginCap[];
  toolMembers?: AgentToolsetMemberCap[];
}) {
  useTranslationUpdates();
  const delegates = config ? rosterOf(config) : [];
  const advisors = (config?.multiagent?.agents ?? []).filter(isAdvisorTarget);
  const limits = config?.delegation_limits ?? DEFAULT_DELEGATION_LIMITS;
  const runtimeId = config ? executionRuntimeId(config.model) : "awaken";
  const runtime = runtimes.find((candidate) => candidate.id === runtimeId);
  const tools = config ? selectedAgentToolIds(config.tools, toolMembers) : [];
  const skillBindings = config?.skills.map((skill) => ({ id: skillReferenceId(skill), version: skillReferenceVersion(skill) }))
    .filter((skill) => skill.id) ?? [];
  const authoredStateMachine = config?.plugins.includes("state_machine")
    ? asSmConfig(config.plugin_config.state_machine) : undefined;
  const realizationFor = (toolId: string) => {
    const plugin = plugins.find((candidate) => candidate.id === toolId);
    const providerId = (config?.plugin_config[toolId] as { provider_id?: string } | undefined)?.provider_id;
    return webSearchProviderOptions(plugin?.config_schema)
      .find((provider) => provider.id === providerId)?.realization ?? "host_executed";
  };
  const supportLabel = (support: "supported" | "conditional" | "unavailable") => support === "supported"
    ? uiText("Supported")
    : support === "conditional"
      ? uiText("Needs verification")
      : uiText("Unavailable");

  return (
    <div style={{ marginTop: 16, paddingTop: 14, borderTop: "1px solid var(--line)" }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "baseline" }}>
        <strong>{uiText("Version used by new Sessions")}</strong>
        <span className="mut mono" style={{ fontSize: 11 }}>
          {uiText("Agent revision")} {sourceRevision ?? "—"}
          {" · "}
          {uiText("Resource revision")} {resourceRevision}
        </span>
      </div>
      <p className="mut" style={{ margin: "6px 0 10px" }}>
        {uiText("New Sessions keep using this reviewed Agent version and these Resource bindings, even if you edit the draft later.")}
      </p>
      {config && (
        <div className="publication-execution-plan">
          <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap" }}>
            <strong>{uiText("Execution plan")}</strong>
            <span className="mut mono">
              {runtime?.label ?? uiText("Native Awaken")}
              {(runtime?.local?.version ? uiText(" · {value0}", { values: { value0: runtime.local.version } }) : "")}
            </span>
          </div>
          <div className="publication-runtime-facts">
            <span>{uiText("Working directory")} <b className="mono">{(typeof config.model === "object" && "configuration" in config.model && config.model.configuration?.working_directory ? uiText("/{value0}", { values: { value0: config.model.configuration.working_directory } }) : "/")}</b></span>
            <span>{uiText("Tool bridge")} <Pill tone={runtimeId === "awaken" || runtime?.features?.awaken_tool_bridge === "supported" ? "ok" : "warn"}>{(runtimeId === "awaken" ? uiText("Native") : supportLabel(runtime?.features?.awaken_tool_bridge ?? "conditional"))}</Pill></span>
          </div>
          {(tools.length === 0 ? <p className="mut">{uiText("No executable tools selected.")}</p> : (
            <div className="publication-tool-plan" role="list" aria-label={uiText("Published tool execution plan")}>
              {tools.map((toolId) => {
                const compatibility = runtimeToolCompatibility(config.model, runtime, realizationFor(toolId));
                const owner = compatibility.owner === "model_provider"
                  ? uiText("Model provider")
                  : compatibility.owner === "awaken_bridge"
                    ? uiText("Awaken via ACP bridge")
                    : uiText("Native Awaken");
                const permission = effectiveAgentToolPermission(config.tools, toolId).type;
                return <div role="listitem" className="publication-tool-row" key={toolId}>
                  <strong className="mono">{toolId}</strong>
                  <span>{owner}</span>
                  <Pill tone={compatibility.support === "supported" ? "ok" : "warn"}>{supportLabel(compatibility.support)}</Pill>
                  <Pill tone={permission === "always_ask" && compatibility.approval === "supported" ? "warn" : "neutral"}>
                    {(permission === "always_ask" ? (compatibility.approval === "supported" ? uiText("HITL before use") : uiText("HITL unsupported")) : uiText("Always allow"))}
                  </Pill>
                </div>;
              })}
            </div>
          ))}
        </div>
      )}
      {authoredStateMachine && <section role="region" aria-label={uiText("State machine")}
        className="publication-execution-plan publication-policy-summary" style={{ overflowWrap: "anywhere" }}>
        <strong>{uiText("State machine")}</strong>
        {authoredStateMachine.machines.map((machine, index) => <div key={`${machine.name}-${index}`}>
          <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
            <strong>{machine.name}</strong>
            <span className="mut">{uiText("Initial")}: <code>{machine.initial}</code></span>
          </div>
          <ul style={{ margin: "8px 0", paddingInlineStart: 22 }}>
            {machine.transitions.map((transition, step) => <li key={step} style={{ marginBlock: 5 }}>
              <code>{triggerText(transition.on)}</code>{" · "}
              <code>{fromList(transition.from).join(", ")}</code>{" → "}<code>{transition.to}</code>
              {transition.on_violation && <div>
                <span>{uiText("Before run action")}: <code>{transition.on_violation.action}</code></span>
                {transition.on_violation.reason && <span>{" · "}{uiText("Reason shown to the model")}: {transition.on_violation.reason}</span>}
              </div>}
            </li>)}
          </ul>
        </div>)}
        <JsonInspector value={config?.plugin_config.state_machine} collapsed labels={{
          summary: uiText("Compare full values"), copy: uiText("Copy"), copied: uiText("Copied"),
        }} />
      </section>}
      {skillBindings.length > 0 && <section role="region" aria-label={uiText("Skill bindings")}
        className="publication-execution-plan" style={{ overflowWrap: "anywhere" }}>
        <strong>{uiText("Skill bindings")}</strong>
        <div role="list" className="row" style={{ gap: 8, flexWrap: "wrap" }}>
          {skillBindings.map(({ id, version }, index) => <code role="listitem" key={`${id}-${index}`}>
            {id}{version ? `@${version}` : ""}
          </code>)}
        </div>
        <JsonInspector value={config?.skills} collapsed labels={{
          summary: uiText("Compare full values"), copy: uiText("Copy"), copied: uiText("Copied"),
        }} />
      </section>}
      {(resources.length === 0 ? (
        <span className="mut">{uiText("No Resource bindings are included.")}</span>
      ) : (
        <div role="list" aria-label={uiText("Resources included in this publication")} className="stack" style={{ gap: 8 }}>
          {resources.map((resource) => (
            <div
              role="listitem"
              key={resource.binding_id}
              className="row"
              style={{ alignItems: "baseline", gap: 8, flexWrap: "wrap" }}
            >
              <Pill tone="neutral">{resource.target.kind}</Pill>
              <strong className="mono">{resource.mount_path}</strong>
              <span className="mut mono" style={{ fontSize: 11 }}>{resource.target.id}</span>
              <Pill tone={resource.access === "read_write" ? "warn" : "ok"}>{resource.access}</Pill>
              {resource.instructions && <span className="mut">{resource.instructions}</span>}
            </div>
          ))}
        </div>
      ))}
      {config && (
        <div className="publication-collaboration-summary">
          <div className="row" style={{ justifyContent: "space-between", alignItems: "baseline" }}>
            <strong>{uiText("Frozen collaboration roster")}</strong>
            <span className="mut mono">
              {uiText("depth")} {limits.max_depth}
              {" · "}{uiText("parallel")} {limits.max_parallel}
              {" · "}{uiText("total")} {limits.max_total}
            </span>
          </div>
          {advisors.map((advisor, index) => <p key={index}>{uiText("Advisor")}: <bdi>{advisor.model}</bdi></p>)}
          {(delegates.length === 0 ? (
            <p className="mut">{uiText("No auxiliary Agents are included.")}</p>
          ) : (
            <div className="row" role="list" aria-label={uiText("Auxiliary Agents included in this publication")} style={{ flexWrap: "wrap" }}>
              {delegates.map((target, index) => (
                <Pill role="listitem" key={`${target.id}-${index}`} tone={target.recursiveSelf ? "warn" : "agent"}>
                  {(target.recursiveSelf ? uiText("built-in auxiliary · inherited") : (target.version !== undefined ? uiText("{value0} · v{value1}", { values: { value0: target.id, value1: target.version } }) : uiText("{value0} · resolve at publish", { values: { value0: target.id } })))}
                </Pill>
              ))}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
