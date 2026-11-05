import { customerCall, customerEmailTextMatches } from "./customer-follow-up.mjs";

/** Fictional input only. Coordination, threads and replies retain Runtime ownership. */
export const customerTeam = Object.freeze({
  coordinator: "customer-onboarding-lead",
  specialists: Object.freeze([
    { id: "customer-date-checker", name: "Date checker", instructions: "Check the confirmed first-draft date and deliverable in the supplied brief. Reply in one short sentence naming the customer, deliverable and confirmed date. Do not delegate, invent a date or promise final delivery." },
    { id: "customer-materials-checker", name: "Materials checker", instructions: "Check which customer assets are needed and by when in the supplied brief. Reply in one short sentence naming the assets and their due date. Do not delegate or disclose internal staffing." },
  ]),
  request: `Ask Date checker and Materials checker to verify this brief, then combine their findings into an email under 80 words. ${customerCall.confirmedBrief} Keep internal notes out. Draft only, do not send.`,
});

export const customerTeamInstructions = `At the start of this task, use list_agents, then send_message exactly once to each of ${customerTeam.specialists.map(agent => agent.id).join(" and ")}. Forward the complete brief verbatim to each. These tools are asynchronous: a send receipt only admits work. After both sends, end your turn with The specialist checks have started. The Runtime will resume you when reports arrive; do not poll, follow up, acknowledge or send any more messages. If only one report is present, end your turn with One specialist report has returned. Once both actual reports are present, return only the customer email: start literally Subject:, greet the customer from the brief, confirm the first-draft deliverable and date, and request the specified assets by their due date. Keep the entire reply under 80 words. Exclude internal names, staffing notes, analysis and verification commentary. Finish literally Draft only. Not sent. If the user subsequently asks to edit this email, reuse the same returned reports and do not send any new specialist messages.`;

/** The child's terminal report is a sent-message projection, not agent.message. */
export function customerTeamReport({ primary, child, eventsByThread }) {
  return (eventsByThread[child.id] ?? []).findLast(event =>
    event.type === "agent.thread_message_sent" && typeof event.id === "string" && event.id.length > 0
    && event.to_session_thread_id === primary.id && specialistFacts(child.agent?.id, eventText(event)));
}

/** Observation only: a roster or send receipt cannot substitute for child replies. */
export function customerTeamEvidenceDefects({ threads, eventsByThread, parentReply }) {
  const defects = [];
  const roots = threads.filter(thread => thread.parent_thread_id == null);
  if (roots.length !== 1) return ["expected_one_primary"];
  const primary = roots[0];
  const parentEvents = eventsByThread[primary.id] ?? [];
  const dispatches = parentEvents.filter(event => event.type === "agent.tool_use" && event.name === "send_message");
  if (dispatches.length !== 2 || customerTeam.specialists.some(agent =>
    dispatches.filter(event => event.input?.agent_id === agent.id && !event.input?.session_thread_id).length !== 1)) {
    defects.push("specialist_dispatches");
  }
  const finalIndex = parentEvents.findLastIndex(event => event.type === "agent.message");
  if (finalIndex < 0 || eventText(parentEvents[finalIndex]) !== parentReply) defects.push("parent_reply_source");
  const children = threads.filter(thread => thread.parent_thread_id != null);
  if (children.length !== 2) defects.push("expected_two_children");
  for (const specialist of customerTeam.specialists) {
    const child = children.find(thread => thread.agent?.id === specialist.id);
    if (!child || child.parent_thread_id !== primary.id || child.session_id !== primary.session_id) {
      defects.push(`child_identity:${specialist.id}`);
      continue;
    }
    if (child.status !== "idle") defects.push(`child_not_settled:${specialist.id}`);
    const childEvents = eventsByThread[child.id] ?? [];
    const incoming = childEvents.filter(event => event.type === "agent.thread_message_received"
      && event.from_session_thread_id === primary.id).map(eventText).join("\n");
    const normalize = text => text.replace(/\s+/g, " ").trim();
    if (!normalize(incoming).includes(normalize(customerCall.confirmedBrief))) {
      defects.push(`child_input:${specialist.id}`);
    }
    const report = customerTeamReport({ primary, child, eventsByThread });
    if (!report) defects.push(`child_reply:${specialist.id}`);
    const reportIndex = parentEvents.findLastIndex(event => report && event.type === "agent.thread_message_received"
      && event.from_session_thread_id === child.id && report?.id === event.id
      && eventText(event) === eventText(report));
    if (reportIndex < 0) {
      defects.push(`parent_received_report:${specialist.id}`);
    } else if (finalIndex <= reportIndex) {
      defects.push(`parent_reply_after_report:${specialist.id}`);
    }
  }
  if (!customerEmailTextMatches(parentReply) || parentReply.trim().split(/\s+/).length >= 80
    || !/^Subject:/i.test(parentReply) || !/Draft only\. Not sent\.\s*$/.test(parentReply)) {
    defects.push("parent_email_facts_or_privacy");
  }
  return defects;
}

function eventText(event) {
  return (event?.content ?? []).map(part => part.text ?? "").join("\n");
}

function specialistFacts(id, text) {
  return id === "customer-date-checker"
    ? /2\s+November|November\s+2/i.test(text)
    : id === "customer-materials-checker" && /logo/i.test(text) && /screenshots/i.test(text) && /28\s+October|October\s+28/i.test(text);
}

/** This bounded sample must observe a whole cursor page, never partial history. */
export function completeTeamPage(value, label) {
  if (!Array.isArray(value?.data) || value.next_page !== null) {
    throw new Error(`${label} is incomplete; retain the same Session and inspect its history`);
  }
  return value.data;
}
