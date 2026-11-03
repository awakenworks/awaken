import { describe, expect, it } from "vitest";
import {
  PRESETS,
  asSmConfig,
  fromList,
  machineStates,
  triggerKind,
  triggerText,
  withTriggerKind,
} from "./state-machine-presets";

describe("state-machine presets", () => {
  it("shares one policy projection between editor and publication review", () => {
    // C1 null or malformed machines -> E1 bounded empty projection; C2 a
    // complete authored policy -> E2 preserve the exact machine and optional
    // continuation without a second interpretation or hidden default.
    expect(asSmConfig(null)).toEqual({ machines: [], continuation: undefined });
    expect(asSmConfig({ machines: "invalid" })).toEqual({ machines: [], continuation: undefined });
    const authored = { machines: [PRESETS[0].machine], continuation: { max_continuations: 2 } };
    expect(asSmConfig(authored)).toEqual(authored);
  });
  it("ships the three user intents", () => {
    expect(PRESETS.map((preset) => preset.key)).toEqual([
      "read-before-write",
      "background-task-reminder",
      "todo-reminder",
    ]);
    for (const preset of PRESETS) {
      expect(preset.hint.length).toBeGreaterThan(20);
      expect(preset.value.length).toBeGreaterThan(20);
    }
  });

  it("every machine references a consistent state set", () => {
    for (const preset of PRESETS) {
      const machine = preset.machine;
      const states = new Set(machineStates(machine));
      expect(states.has(machine.initial)).toBe(true);
      for (const state of machine.terminal ?? []) expect(states.has(state)).toBe(true);
      for (const transition of machine.transitions) {
        expect(states.has(transition.to)).toBe(true);
        for (const from of fromList(transition.from)) expect(states.has(from)).toBe(true);
      }
    }
  });

  it("read-before-write blocks before execution and permits repeated writes", () => {
    const machine = PRESETS[0].machine;
    expect(machine.scope).toBe("thread");
    expect(machine.key).toBe("{file_path}");
    expect(machine.key_normalizer).toBe("path");
    const write = machine.transitions.find((transition) => triggerText(transition.on).startsWith("write"))!;
    expect(triggerText(write.on)).toContain('file_path ~ "*"');
    expect(fromList(write.from)).toEqual(["read", "written"]);
    expect(write.when).toEqual({ status: "success" });
    expect(write.on_violation?.action).toBe("deny");
  });

  it("reminder presets use lifecycle facts and request-only context", () => {
    for (const key of ["background-task-reminder", "todo-reminder"]) {
      const machine = PRESETS.find((preset) => preset.key === key)!.machine;
      const reminder = machine.transitions.find((transition) => transition.emit)!;
      expect(triggerKind(reminder.on)).toBe("event");
      expect(triggerText(reminder.on)).toBe("step.before_inference");
      expect(reminder.emit?.target).toBe("context");
      expect(reminder.emit?.cooldown_steps).toBeGreaterThan(0);
      expect(Object.keys(reminder.counters ?? {})).toContain("steps");
    }
  });

  it("switching a trigger to event removes tool-only fields and forces context", () => {
    const transition = withTriggerKind(
      {
        on: "write",
        from: "read",
        to: "written",
        when: "success",
        on_violation: { action: "ask" },
        emit: { target: "conversation", content: "note", role: "assistant", cooldown_steps: 2 },
      },
      "event",
    );
    expect(triggerKind(transition.on)).toBe("event");
    expect(transition.when).toBeUndefined();
    expect(transition.on_violation).toBeUndefined();
    expect(transition.emit?.target).toBe("context");
    expect(transition.emit?.role).toBe("assistant");
    expect(transition.emit?.cooldown_steps).toBe(2);
  });

  it("keeps advanced unmatched and reminder-role policy losslessly editable", () => {
    // Causal edge: exposing an advanced field is only useful if a neighboring
    // visual edit preserves it. This guards JSON -> visual -> JSON fidelity.
    const machine = {
      ...PRESETS[0].machine,
      on_unmatched: "blocked",
      transitions: [
        {
          ...PRESETS[0].machine.transitions[0],
          emit: {
            target: "suffix_system" as const,
            content: "Read before writing.",
            role: "user" as const,
          },
        },
      ],
    };

    const edited = {
      ...machine,
      transitions: [withTriggerKind(machine.transitions[0], "tool")],
    };
    expect(edited.on_unmatched).toBe("blocked");
    expect(edited.transitions[0].emit?.role).toBe("user");
  });

  it("machineStates collects initial, terminal, from and to", () => {
    expect(new Set(machineStates(PRESETS[0].machine))).toEqual(
      new Set(["unread", "read", "written"]),
    );
  });
});
