// @formal surface requirement=resource.memory.memory_consistency
// @formal reason: Memory store creation submits the existing memory-store API from the browser.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Button } from "@awaken/ui/core";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api, ws } from "../../lib/api/client";
import type { MemoryStore } from "../../lib/api/types";
import { Modal, TextField, useToast } from "../ui";
import ApiProblemNotice from "../app/ApiProblemNotice";

export default function CreateMemoryStoreModal({ onClose, onCreated }: { onClose: () => void; onCreated?: (store: MemoryStore) => void }) {
  useTranslationUpdates();
  const toast = useToast();
  const qc = useQueryClient();
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const create = useMutation({
    mutationFn: () =>
      api.post<MemoryStore>(ws("/v1/memory_stores"), {
        name: name || "memory-store",
        ...(description ? { description } : {}),
      }),
    onSuccess: (store) => {
      void qc.invalidateQueries({ queryKey: ["memory-stores"] });
      toast.ok(uiText("Memory store created."));
      onCreated?.(store);
      onClose();
    },
  });
  return (
    <Modal title={uiText("New memory store")} onClose={onClose}>
        <TextField label={uiText("Name")} value={name} onChange={(e) => setName(e.target.value)} placeholder={uiText("project-memory")} />
        <TextField
          label={uiText("Description")}
          value={description}
          onChange={(e) => setDescription(e.target.value)}
          placeholder={uiText("What this store remembers")}
        />
        {create.error instanceof Error && <ApiProblemNotice error={create.error} />}
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button onClick={onClose}>
            {uiText("Cancel")}
          </Button>
          <Button variant="primary" disabled={create.isPending} onClick={() => create.mutate()}>
            {uiText("Create")}
          </Button>
        </div>
    </Modal>
  );
}
