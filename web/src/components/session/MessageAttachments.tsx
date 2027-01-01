// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Message attachments project the committed message content, not current inputs.
import { useState } from "react";
import { Button } from "@awaken/ui/core";
import { useQuery } from "@tanstack/react-query";
import { fileMetadataQuery } from "../../lib/api/client";
import type { ContentBlock } from "../../lib/api/types";
import { inputReferences, inputReferenceDocument } from "../../lib/conversation-inputs";
import { text as uiText } from "../../i18n";
import ConversationFilePreview from "./ConversationFilePreview";

function FileAttachment({ base, id, name, onOpen }: { base: string; id: string; name: string; onOpen: () => void }) {
  const file = useQuery({ ...fileMetadataQuery(base.replace(/\/sessions\/[^/]+$/, "/files"), id), retry: false });
  // Official image sources carry no display title. Resolve the immutable File
  // name through the same cache as the input strip and preview, never a raw id.
  return <Button size="sm" onClick={onOpen}>{name !== id ? name : file.data?.filename ?? uiText("File name unavailable")}</Button>;
}

/** Projection of the original committed message, never today's mutable inputs. */
export default function MessageAttachments({ content, base }: { content: ContentBlock[]; base?: string }) {
  const [preview, setPreview] = useState<string>();
  const references = inputReferences(content);
  return <>
    {references.length > 0 && <div className="message-attachments" aria-label={uiText("Submitted materials")}>
      {references.map((reference, index) => reference.kind === "file" && base
        ? <FileAttachment key={index} base={base} id={reference.id} name={reference.name} onOpen={() => setPreview(reference.id)} />
        : <details key={index}><summary>{reference.name}</summary><code>{reference.id}</code>{reference.access && <p>{reference.access}</p>}</details>)}
    </div>}
    {content.map((block, index) => block.type === "document" && !inputReferenceDocument(block) && block.source.type === "text"
      ? <details key={index}><summary>{block.title || uiText("Document")}</summary><pre className="session-input-preview">{block.source.data}</pre></details> : null)}
    {preview && base && <ConversationFilePreview base={base} id={preview} onClose={() => setPreview(undefined)} />}
  </>;
}
